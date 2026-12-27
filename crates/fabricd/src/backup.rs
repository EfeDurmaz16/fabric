//! A machine keeps a copy of another machine's list of jobs, so that it can
//! go on with them if that one is gone (ADR 0037).
//!
//! Invariant: the copy on disk is always one the other machine had, whole.
//! It is written beside the one before it and named only once it is
//! durable, and every block is checked against the description it came
//! with. The backup asks and the other machine answers, so a backup that
//! is away costs that machine nothing.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant, SystemTime};

use fabric_client::api::Reason;
use fabric_core::id::{NodeId, SnapshotId};
use fabric_core::managed::backup::{
    BLOCK_LEN, BackupAnswer, BackupAsk, BlockHash, CannotKeep, CopyOf, MAX_BLOCKS_ASKED,
    MAX_COPY_FILES, MAX_COPY_LEN, MAX_MACHINES, hash,
};
use fabric_core::managed::{Lineage, Succession};
use fabric_journal::{JobFiles, Journal};
use fabric_net::wire::{Fault, FaultText};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::authority::AuthorityError;
use crate::batches;
use crate::clock::now_ms;
use crate::error::NodeError;
use crate::local;
use crate::managed::refused;
use crate::node::{Node, lock};
use crate::transfer::{fetch_snapshot, is_complete};

/// How long one copy lasts at least before the next is taken. A list that
/// changes all the time is behind by about this much.
const REST: Duration = Duration::from_secs(3);
/// A copy that took long to move is followed by this many times as long
/// without one, so that a large list does not keep both machines busy.
const REST_FACTOR: u32 = 20;
/// How long a request waits for the list to change.
const WAIT: Duration = Duration::from_secs(20);
/// What an answer may take beyond that.
pub(crate) const ANSWER: Duration = Duration::from_secs(20);
/// How long after a failure the backup asks again, at most.
const RETRY_MAX: Duration = Duration::from_secs(30);

/// What this machine keeps for another one.
#[derive(Debug, Clone)]
pub(crate) struct Kept {
    /// What makes this machine the manager if it takes over.
    pub by: Succession,
    /// The newest copy; `None` before the first.
    pub copy: Option<CopyOf>,
    /// Which snapshots of it are not here yet.
    pub missing: Vec<SnapshotId>,
    /// When the other machine last said that the copy is its newest, on
    /// this machine's clock.
    pub current_at_ms: Option<u64>,
}

impl Kept {
    /// The machine whose list this is.
    pub(crate) fn from(&self) -> NodeId {
        self.by.manager_before().unwrap_or(self.by.manager())
    }
}

/// `Kept` as it is on disk.
#[derive(Debug, Serialize, Deserialize)]
struct Saved {
    by: Succession,
    copy: Option<SavedCopy>,
}

#[derive(Debug, Serialize, Deserialize)]
struct SavedCopy {
    file: String,
    journal_len: u64,
    taken_at_ms: u64,
    files: Vec<SnapshotId>,
}

/// What this machine gave its own backup.
#[derive(Debug, Default)]
struct Served {
    /// The copy described last, with its bytes while blocks of it may still
    /// be asked for.
    last: Option<(BlockHash, u64, Arc<Vec<u8>>)>,
    files: JobFiles,
    /// The batches as they were when their directory changed last.
    batches: Option<(Option<SystemTime>, Arc<Vec<u8>>)>,
    heard: Option<Heard>,
    /// The machine asked to be the backup, until its answer is kept. It
    /// asks for the first copy as soon as it agreed.
    asked: Option<NodeId>,
}

/// What the backup said when it asked last.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Heard {
    pub by: NodeId,
    pub at_ms: u64,
    /// The list as it was at this time is there.
    pub copied_ms: Option<u64>,
    pub files_missing: u32,
    pub own_unfinished: u64,
}

/// The two sides of a backup on one node.
#[derive(Debug)]
pub(crate) struct Backup {
    dir: PathBuf,
    /// The batches of the list this machine manages.
    pub(crate) batches: PathBuf,
    kept: watch::Sender<Option<Arc<Kept>>>,
    /// Held while the copy on disk changes.
    pub(crate) changing: tokio::sync::Mutex<()>,
    served: Arc<Mutex<Served>>,
    /// The node this is part of, for what an ask makes it connect to.
    node: OnceLock<Weak<Node>>,
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
}

fn file_name(copy: &CopyOf) -> String {
    format!("{}.copy", hex(&copy.digest()))
}

impl Backup {
    /// Reads what this machine keeps for another. A copy that is not what
    /// it was when it was written is dropped, and fetched again.
    pub(crate) fn open(root: &Path) -> Result<Backup, NodeError> {
        let dir = root.join("backup");
        let kept = local::read::<Saved>(&dir.join("backup.json"))?.map(|saved| {
            let copy = saved.copy.and_then(|copy| {
                let bytes = std::fs::read(dir.join(&copy.file)).ok()?;
                let found = CopyOf::of(&bytes, copy.journal_len, copy.taken_at_ms, copy.files);
                (file_name(&found) == copy.file).then_some(found)
            });
            Arc::new(Kept {
                by: saved.by,
                missing: copy.as_ref().map_or_else(Vec::new, |c| c.files.clone()),
                copy,
                current_at_ms: None,
            })
        });
        Ok(Backup {
            dir,
            batches: batches::dir(root),
            kept: watch::Sender::new(kept),
            changing: tokio::sync::Mutex::new(()),
            served: Arc::default(),
            node: OnceLock::new(),
        })
    }

    pub(crate) fn bind(&self, node: Weak<Node>) {
        let _ = self.node.set(node);
    }

    pub(crate) fn kept(&self) -> Option<Arc<Kept>> {
        self.kept.borrow().clone()
    }

    /// What the backup of this machine said last.
    pub(crate) fn heard(&self) -> Option<Heard> {
        lock(&self.served).heard
    }

    /// The file of the newest copy.
    pub(crate) fn file(&self, copy: &CopyOf) -> PathBuf {
        self.dir.join(file_name(copy))
    }

    /// Where a copy is read without changing it.
    pub(crate) fn scratch(&self) -> PathBuf {
        self.dir.join("read.sqlite")
    }

    fn save(&self, by: &Succession, copy: Option<&CopyOf>) -> Result<(), NodeError> {
        crate::durable::create_private_dir(&self.dir).map_err(|e| NodeError::io(&self.dir, e))?;
        let saved = Saved {
            by: by.clone(),
            copy: copy.map(|copy| SavedCopy {
                file: file_name(copy),
                journal_len: copy.journal_len,
                taken_at_ms: copy.taken_at_ms,
                files: copy.files.clone(),
            }),
        };
        Ok(local::write(&self.dir.join("backup.json"), &saved)?)
    }

    /// Ends what this machine keeps, if it still is what `by` began.
    pub(crate) fn forget(&self, by: &Succession) -> Result<(), NodeError> {
        if self.kept().is_none_or(|kept| kept.by != *by) {
            return Ok(());
        }
        // Without this file the copies beside it are nothing.
        local::remove(&self.dir.join("backup.json"))?;
        self.kept.send_replace(None);
        self.sweep(None);
        Ok(())
    }

    /// Removes every copy but `keep`.
    fn sweep(&self, keep: Option<&CopyOf>) {
        let keep = keep.map(file_name);
        for entry in std::fs::read_dir(&self.dir).into_iter().flatten().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let copy = entry.path().extension().is_some_and(|ext| ext == "copy");
            if copy && Some(&name) != keep.as_ref() {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }

    fn note(&self, by: &Succession, change: impl FnOnce(&mut Kept)) {
        self.kept.send_modify(|kept| {
            if let Some(kept) = kept.as_mut().filter(|kept| kept.by == *by) {
                change(Arc::make_mut(kept));
            }
        });
    }
}

fn fault(error: &dyn std::fmt::Display) -> Fault {
    Fault::Internal(FaultText::truncated(&error.to_string()))
}

/// What a pull found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Pulled {
    New,
    Same,
    /// The copy described changed while its blocks were asked for.
    Again,
    /// The other machine has no use for this backup.
    Ended,
}

impl Node {
    /// Chooses `to` as the backup of this machine.
    pub(crate) async fn choose_backup(self: &Arc<Self>, to: NodeId) -> Result<(), NodeError> {
        if to == self.id {
            return Err(refused(
                Reason::BadRequest,
                "a machine cannot be its own backup",
            ));
        }
        // A machine that is away is not chosen: it could not say whether it
        // can be the backup.
        self.session(to).await?;
        let node = Arc::clone(self);
        let by = self
            .authority
            .write_journal(true, move |journal| {
                journal.appoint(to, |message| {
                    node.sign(message)
                        .map_err(|e| AuthorityError::Unavailable(e.to_string()))
                })
            })
            .await?;
        lock(&self.backup.served).asked = Some(to);
        let answer = self.ask(to, BackupAsk::Keep(by.clone()), ANSWER).await;
        if matches!(answer, Ok(BackupAnswer::Keeps)) {
            let kept = self
                .authority
                .write_journal(true, move |journal| Ok(journal.set_backup(&by)?))
                .await;
            let mut served = lock(&self.backup.served);
            served.asked = None;
            served.heard = served.heard.filter(|heard| heard.by == to);
            return Ok(kept?);
        }
        lock(&self.backup.served).asked = None;
        let name = self.name_of(to).unwrap_or_else(|| to.to_string());
        Err(match answer {
            Ok(BackupAnswer::CannotKeep(CannotKeep::OwnJobs { unfinished })) => refused(
                Reason::BadRequest,
                format!(
                    "{name} has unfinished jobs of its own ({unfinished}), so it cannot be the backup; finish or cancel them there first"
                ),
            ),
            Ok(BackupAnswer::CannotKeep(CannotKeep::KeepsFor(other))) => {
                let other = self.name_of(other).unwrap_or_else(|| other.to_string());
                refused(
                    Reason::BadRequest,
                    format!(
                        "{name} is the backup of {other} already; run `fabric backup --off` there first"
                    ),
                )
            }
            Ok(other) => refused(
                Reason::Peer { peer: to },
                format!("{name} answered {other:?}"),
            ),
            Err(e) => e,
        })
    }

    /// Ends the choice of a backup. The other machine hears of it when it
    /// asks next, and drops its copy.
    pub(crate) async fn end_backup(&self) -> Result<(), NodeError> {
        lock(&self.backup.served).heard = None;
        self.authority
            .write_journal(true, |journal| Ok(journal.no_backup()?))
            .await?;
        Ok(())
    }

    /// Asks `peer`, over a new session when the one kept is gone. Every ask
    /// may be repeated.
    pub(crate) async fn ask(
        self: &Arc<Self>,
        peer: NodeId,
        ask: BackupAsk,
        deadline: Duration,
    ) -> Result<BackupAnswer, NodeError> {
        self.call(peer, |session| {
            let ask = ask.clone();
            async move { session.backup(ask, deadline).await }
        })
        .await
    }

    pub(crate) async fn answer_backup(
        &self,
        peer: NodeId,
        ask: BackupAsk,
    ) -> Result<BackupAnswer, Fault> {
        match ask {
            BackupAsk::Keep(by) => self.keep_for(peer, by).await,
            BackupAsk::Newest {
                list,
                have,
                files_missing,
                own_unfinished,
                wait_ms,
            } => {
                let wait = Duration::from_millis(wait_ms.into()).min(WAIT);
                let heard = Heard {
                    by: peer,
                    at_ms: now_ms(),
                    copied_ms: None,
                    files_missing,
                    own_unfinished,
                };
                self.newest(heard, list, have, wait).await
            }
            BackupAsk::Blocks { copy, at } => Ok(self.blocks(copy, &at)),
            BackupAsk::HandOver(by) => self.hand_over(peer, &by).await,
            BackupAsk::Manager(list) => {
                let mut known = self.runner.managers.known().into_iter();
                Ok(BackupAnswer::Manager(
                    known.find(|now| now.lineage() == list),
                ))
            }
            BackupAsk::Reach(machines) => {
                let some = machines.into_iter().take(MAX_MACHINES);
                match self.backup.node.get().and_then(Weak::upgrade) {
                    Some(node) => Ok(BackupAnswer::CannotReach(node.cannot_reach(some).await)),
                    None => Err(NodeError::Task("the node stops".into())),
                }
            }
        }
        .map_err(|e| fault(&e))
    }

    /// Becomes the backup of `peer`.
    async fn keep_for(&self, peer: NodeId, by: Succession) -> Result<BackupAnswer, NodeError> {
        by.check(fabric_net::identity::signed)
            .map_err(|e| refused(Reason::BadRequest, e.to_string()))?;
        if by.manager() != self.id || by.manager_before() != Some(peer) {
            return Err(refused(
                Reason::BadRequest,
                "it does not name this machine as the backup of the one that asks",
            ));
        }
        let _changing = self.backup.changing.lock().await;
        if let Some(kept) = self.backup.kept()
            && kept.from() != peer
        {
            return Ok(BackupAnswer::CannotKeep(CannotKeep::KeepsFor(kept.from())));
        }
        let unfinished = self.own_unfinished().await?;
        if unfinished > 0 {
            return Ok(BackupAnswer::CannotKeep(CannotKeep::OwnJobs { unfinished }));
        }
        let before = self
            .backup
            .kept()
            .filter(|kept| kept.by.lineage() == by.lineage());
        let copy = before.as_ref().and_then(|kept| kept.copy.clone());
        self.backup.save(&by, copy.as_ref())?;
        self.backup.kept.send_replace(Some(Arc::new(Kept {
            by,
            copy,
            missing: before.map_or_else(Vec::new, |kept| kept.missing.clone()),
            current_at_ms: None,
        })));
        Ok(BackupAnswer::Keeps)
    }

    /// How many jobs this machine manages that did not finish. While there
    /// is one it cannot manage the list of another machine.
    pub(crate) async fn own_unfinished(&self) -> Result<u64, NodeError> {
        Ok(self
            .authority
            .read_journal(|journal| Ok(journal.map_or(Ok(0), Journal::unfinished)?))
            .await?)
    }

    /// A copy of this machine's list for `peer`: `Ok(None)` when `peer` has
    /// no right to it.
    async fn copy_for(
        &self,
        peer: NodeId,
        list: Lineage,
    ) -> Result<Option<Result<(Vec<u8>, Vec<SnapshotId>), u64>>, NodeError> {
        let served = Arc::clone(&self.backup.served);
        let own = self.id;
        Ok(self
            .authority
            .with_journal(false, move |journal| {
                let now = journal.succession()?;
                let asked = lock(&served).asked;
                let backup = if asked == Some(peer) {
                    asked
                } else if now.manager() == own {
                    journal.backup()?.map(|by| by.manager())
                } else {
                    Some(now.manager())
                };
                if now.lineage() != list || backup != Some(peer) {
                    return Ok(None);
                }
                let bytes = match journal.copy(MAX_COPY_LEN)? {
                    Ok(bytes) => bytes,
                    Err(len) => return Ok(Some(Err(len))),
                };
                let mut served = lock(&served);
                let files = journal.files(&mut served.files, MAX_COPY_FILES)?;
                Ok(Some(Ok((bytes, files))))
            })
            .await?)
    }

    /// Puts the batches to `journal`, and describes the two as one copy.
    async fn describe(
        &self,
        journal: Vec<u8>,
        files: Vec<SnapshotId>,
    ) -> Result<(CopyOf, Arc<Vec<u8>>), NodeError> {
        let taken = now_ms();
        let dir = self.backup.batches.clone();
        let served = Arc::clone(&self.backup.served);
        tokio::task::spawn_blocking(move || {
            // Before the files are read, so that a later change is seen.
            let changed = batches::changed(&dir);
            let before = lock(&served).batches.clone();
            let packed = match before {
                Some((at, packed)) if at == changed => packed,
                _ => {
                    let packed = batches::pack(&dir).map_err(|e| NodeError::io(&dir, e))?;
                    let packed = Arc::new(packed);
                    lock(&served).batches = Some((changed, Arc::clone(&packed)));
                    packed
                }
            };
            let journal_len = journal.len() as u64;
            let bytes = Arc::new(CopyOf::join(journal, &packed));
            Ok((CopyOf::of(&bytes, journal_len, taken, files), bytes))
        })
        .await
        .map_err(|e| NodeError::Task(e.to_string()))?
    }

    /// Whether a batch was written since the last copy. The command line
    /// writes them and tells nobody.
    fn batches_changed(&self) -> bool {
        let packed = lock(&self.backup.served).batches.as_ref().map(|b| b.0);
        packed != Some(batches::changed(&self.backup.batches))
    }

    async fn newest(
        &self,
        heard: Heard,
        list: Lineage,
        have: Option<BlockHash>,
        wait: Duration,
    ) -> Result<BackupAnswer, NodeError> {
        let until = tokio::time::Instant::now() + wait;
        if self.authority.idle() {
            return Ok(BackupAnswer::NotTheBackup);
        }
        let mut commits = self.authority.commits()?;
        loop {
            commits.borrow_and_update();
            let (bytes, files) = match self.copy_for(heard.by, list).await? {
                None => return Ok(BackupAnswer::NotTheBackup),
                Some(Err(len)) => return Ok(BackupAnswer::TooLarge { len }),
                Some(Ok(found)) => found,
            };
            let (copy, bytes) = self.describe(bytes, files).await?;
            if !copy.holds() {
                return Ok(BackupAnswer::TooLarge { len: copy.len });
            }
            let digest = copy.digest();
            {
                let mut served = lock(&self.backup.served);
                let now = now_ms();
                let copied_ms = if have == Some(digest) {
                    Some(now)
                } else {
                    let given = served.last.as_ref().filter(|(d, ..)| Some(*d) == have);
                    let before = served.heard.filter(|last| last.by == heard.by);
                    given
                        .map(|(_, taken, _)| *taken)
                        .or(before.and_then(|heard| heard.copied_ms))
                };
                served.heard = Some(Heard {
                    at_ms: now,
                    copied_ms,
                    ..heard
                });
                if have == Some(digest) {
                    // Nobody asks for blocks of what they hold.
                    served.last = Some((digest, copy.taken_at_ms, Arc::default()));
                } else {
                    served.last = Some((digest, copy.taken_at_ms, bytes));
                    return Ok(BackupAnswer::Copy(copy));
                }
            }
            loop {
                let look = until.min(tokio::time::Instant::now() + REST);
                match tokio::time::timeout_at(look, commits.changed()).await {
                    Ok(Ok(())) => break,
                    Ok(Err(_)) => return Ok(BackupAnswer::Same),
                    Err(_) if self.batches_changed() => break,
                    Err(_) if look == until => return Ok(BackupAnswer::Same),
                    Err(_) => {}
                }
            }
        }
    }

    fn blocks(&self, copy: BlockHash, at: &[u32]) -> BackupAnswer {
        let bytes = match &lock(&self.backup.served).last {
            Some((digest, _, bytes)) if *digest == copy => Arc::clone(bytes),
            _ => return BackupAnswer::Gone,
        };
        let all = bytes.chunks(BLOCK_LEN);
        let blocks: Option<Vec<_>> = at
            .iter()
            .take(MAX_BLOCKS_ASKED)
            .map(|at| {
                let block = all.clone().nth(*at as usize)?;
                Some(block.to_vec())
            })
            .collect();
        blocks.map_or(BackupAnswer::Gone, BackupAnswer::Blocks)
    }

    /// Stops managing the jobs, because the backup takes over, and gives it
    /// the list as it was at that moment.
    async fn hand_over(&self, peer: NodeId, by: &Succession) -> Result<BackupAnswer, NodeError> {
        let asked = by.clone();
        let chosen = self
            .authority
            .read_journal(move |journal| {
                let Some(journal) = journal else {
                    return Ok(false);
                };
                Ok(journal.succession()? == asked || journal.backup()? == Some(asked))
            })
            .await?;
        if !chosen || by.manager() != peer {
            return Ok(BackupAnswer::NotTheBackup);
        }
        self.runner
            .hear(by)
            .await
            .map_err(|e| NodeError::Task(e.to_string()))?;
        // `hear` tells the authority as well, and only logs when that fails.
        self.authority.hand_over(by.clone()).await?;
        match self.copy_for(peer, by.lineage()).await? {
            None => Ok(BackupAnswer::NotTheBackup),
            Some(Err(len)) => Ok(BackupAnswer::TooLarge { len }),
            Some(Ok((bytes, files))) => {
                let (copy, bytes) = self.describe(bytes, files).await?;
                lock(&self.backup.served).last = Some((copy.digest(), copy.taken_at_ms, bytes));
                Ok(BackupAnswer::Copy(copy))
            }
        }
    }

    /// Asks the machine this one is the backup of for its newest copy.
    pub(crate) async fn pull_copy(
        self: &Arc<Self>,
        kept: &Kept,
        wait: Duration,
    ) -> Result<Pulled, NodeError> {
        let ask = BackupAsk::Newest {
            list: kept.by.lineage(),
            have: kept.copy.as_ref().map(CopyOf::digest),
            files_missing: u32::try_from(kept.missing.len()).unwrap_or(u32::MAX),
            own_unfinished: self.own_unfinished().await?,
            wait_ms: u32::try_from(wait.as_millis()).unwrap_or(u32::MAX),
        };
        let from = kept.from();
        match self.ask(from, ask, wait + ANSWER).await? {
            BackupAnswer::Same => {
                self.backup
                    .note(&kept.by, |kept| kept.current_at_ms = Some(now_ms()));
                Ok(Pulled::Same)
            }
            BackupAnswer::Copy(copy) => self.take_in(&kept.by, copy).await,
            BackupAnswer::NotTheBackup => {
                let _changing = self.backup.changing.lock().await;
                self.backup.forget(&kept.by)?;
                tracing::info!(of = %from, "this machine is no longer the backup");
                Ok(Pulled::Ended)
            }
            BackupAnswer::TooLarge { len } => Err(NodeError::Task(format!(
                "the list of jobs is {len} bytes long, which is more than a backup keeps"
            ))),
            other => Err(refused(
                Reason::Peer { peer: from },
                format!("it answered {other:?} to a request for its newest copy"),
            )),
        }
    }

    /// Makes the copy `described` out of the one before it and the blocks
    /// that changed, and keeps it.
    pub(crate) async fn take_in(
        self: &Arc<Self>,
        by: &Succession,
        described: CopyOf,
    ) -> Result<Pulled, NodeError> {
        let from = by.manager_before().unwrap_or(by.manager());
        let bad = |reason: &str| {
            refused(
                Reason::Peer { peer: from },
                format!("its copy of the jobs is not whole: {reason}"),
            )
        };
        if !described.holds() {
            return Err(bad("the counts do not agree"));
        }
        let _changing = self.backup.changing.lock().await;
        let Some(kept) = self.backup.kept().filter(|kept| kept.by == *by) else {
            return Ok(Pulled::Ended);
        };
        let before = match &kept.copy {
            Some(copy) => std::fs::read(self.backup.file(copy)).unwrap_or_default(),
            None => Vec::new(),
        };
        let held: HashMap<BlockHash, &[u8]> = before
            .chunks(BLOCK_LEN)
            .map(|block| (hash(block), block))
            .collect();
        let len = usize::try_from(described.len).map_err(|e| NodeError::Task(e.to_string()))?;
        let mut blocks: Vec<Option<Vec<u8>>> = described
            .blocks
            .iter()
            .map(|block| held.get(block).map(|bytes| bytes.to_vec()))
            .collect();
        let missing: Vec<usize> = (0..blocks.len())
            .filter(|at| blocks[*at].is_none())
            .collect();
        for some in missing.chunks(MAX_BLOCKS_ASKED) {
            let ask = BackupAsk::Blocks {
                copy: described.digest(),
                at: some
                    .iter()
                    .filter_map(|at| u32::try_from(*at).ok())
                    .collect(),
            };
            let got = match self.ask(from, ask, ANSWER).await? {
                BackupAnswer::Blocks(got) if got.len() == some.len() => got,
                BackupAnswer::Gone => return Ok(Pulled::Again),
                _ => return Err(bad("it did not give the blocks asked for")),
            };
            for (at, block) in some.iter().zip(got) {
                if block.len() != described.block_len(*at) || hash(&block) != described.blocks[*at]
                {
                    return Err(bad("a block is not the one described"));
                }
                blocks[*at] = Some(block);
            }
        }
        let bytes: Vec<u8> = blocks.into_iter().flatten().flatten().collect();
        if bytes.len() != len {
            return Err(bad("its length differs"));
        }
        let node = Arc::clone(self);
        let of = by.clone();
        let copy = described.clone();
        tokio::task::spawn_blocking(move || {
            let backup = &node.backup;
            let file = backup.file(&copy);
            crate::durable::write_atomic(&file, &bytes).map_err(|e| NodeError::io(&file, e))?;
            backup.save(&of, Some(&copy))?;
            backup.sweep(Some(&copy));
            Ok::<_, NodeError>(())
        })
        .await
        .map_err(|e| NodeError::Task(e.to_string()))??;
        let held: HashSet<SnapshotId> = match &kept.copy {
            Some(copy) => {
                let missing: HashSet<_> = kept.missing.iter().collect();
                let all = copy.files.iter();
                all.filter(|file| !missing.contains(file))
                    .copied()
                    .collect()
            }
            None => HashSet::new(),
        };
        self.backup.note(by, |kept| {
            kept.missing = described
                .files
                .iter()
                .filter(|file| !held.contains(file))
                .copied()
                .collect();
            kept.copy = Some(described);
            kept.current_at_ms = Some(now_ms());
        });
        Ok(Pulled::New)
    }

    /// Fetches snapshots the copy names and this machine lacks, until none
    /// is left or `until`. One that does not come is left for a later call,
    /// and does not hold up the others.
    pub(crate) async fn fetch_files(
        self: &Arc<Self>,
        by: &Succession,
        until: Option<Instant>,
    ) -> Result<(), NodeError> {
        let from = by.manager_before().unwrap_or(by.manager());
        let missing = self
            .backup
            .kept()
            .map_or_else(Vec::new, |k| k.missing.clone());
        for file in missing {
            if until.is_some_and(|until| Instant::now() >= until) {
                break;
            }
            let here = match is_complete(&self.store, file).await {
                Ok(true) => true,
                _ => match fetch_snapshot(&self.store, &*self.session(from).await?, file).await {
                    Ok(()) => true,
                    Err(error) => {
                        tracing::info!(snapshot = %file, %error, "the backup does not have a snapshot yet");
                        false
                    }
                },
            };
            if here {
                self.backup
                    .note(by, |kept| kept.missing.retain(|one| *one != file));
            }
        }
        Ok(())
    }
}

/// Keeps the copy new for as long as this machine is a backup.
pub(crate) async fn run(node: Weak<Node>) {
    let Some(mut kept) = node.upgrade().map(|node| node.backup.kept.subscribe()) else {
        return;
    };
    let mut retry = Duration::from_secs(1);
    loop {
        let Ok(now) = kept
            .wait_for(Option::is_some)
            .await
            .map(|kept| kept.clone())
        else {
            return;
        };
        let (Some(now), Some(node)) = (now, node.upgrade()) else {
            return;
        };
        let started = Instant::now();
        // With files still to fetch it only looks whether the list changed.
        let wait = if now.missing.is_empty() {
            WAIT
        } else {
            Duration::ZERO
        };
        let pulled = async {
            let moving = Instant::now();
            let pulled = node.pull_copy(&now, wait).await?;
            let rest = match pulled {
                Pulled::New => REST.max(moving.elapsed().min(ANSWER) * REST_FACTOR),
                Pulled::Again => REST,
                Pulled::Same | Pulled::Ended => Duration::ZERO,
            };
            let until = Instant::now() + REST.max(rest);
            node.fetch_files(&now.by, Some(until)).await?;
            Ok::<_, NodeError>((pulled, rest))
        }
        .await;
        match pulled {
            Ok((pulled, rest)) => {
                retry = Duration::from_secs(1);
                let stuck = pulled == Pulled::Same && !now.missing.is_empty();
                let rest = if stuck { REST } else { rest };
                tokio::time::sleep(rest.saturating_sub(started.elapsed())).await;
            }
            Err(error) => {
                tracing::info!(of = %now.from(), %error, "the backup did not get a newer copy");
                let arrived = node.arrivals.notified();
                tokio::select! {
                    () = tokio::time::sleep(retry) => retry = (retry * 2).min(RETRY_MAX),
                    () = arrived => {}
                }
            }
        }
    }
}
