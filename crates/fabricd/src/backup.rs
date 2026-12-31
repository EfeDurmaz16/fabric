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
use fabric_core::managed::succession::Signature;
use fabric_core::managed::{Lineage, Succession};
use fabric_journal::{JobFiles, Journal};
use fabric_net::wire::{Fault, FaultText};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::authority::AuthorityError;
use crate::batches;
use crate::clock::now_ms;
use crate::error::NodeError;
use crate::last_word::{LastWord, Moment};
use crate::local;
use crate::managed::refused;
use crate::node::{Node, lock};
use crate::transfer::{fetch_snapshot, is_complete};

/// How long one copy lasts at least before the next is taken. A list that
/// changes all the time is behind by about this much.
const REST: Duration = Duration::from_secs(3);
/// A copy that took long to move is followed by this many times as long
/// without one, so that a large list does not keep both machines busy, but
/// by no more than `REST_MAX`.
const REST_FACTOR: u32 = 5;
const REST_MAX: Duration = Duration::from_mins(1);
/// How long a request waits for the list to change.
pub(crate) const WAIT: Duration = Duration::from_secs(20);
/// What an answer may take beyond that.
pub(crate) const ANSWER: Duration = Duration::from_secs(20);
/// How much smaller than the largest copy a list must be before its manager
/// stops: what it still commits until then has to fit as well.
const HAND_OVER_ROOM: u64 = 16 * 1024 * 1024;
/// How long after a failure the backup asks again, at most.
pub(crate) const RETRY_MAX: Duration = Duration::from_secs(30);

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
    /// Whether the copy is the last one: the other machine stopped before
    /// it was taken. An answer from before that may still arrive, and does
    /// not take its place.
    pub last: bool,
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
    /// The copy described last.
    last: Option<Given>,
    files: JobFiles,
    /// The batches as they were when their directory changed last.
    batches: Option<(Option<SystemTime>, Arc<Vec<u8>>)>,
    heard: Option<Heard>,
    /// The machine asked to be the backup, until its answer is kept. It
    /// asks for the first copy as soon as it agreed.
    asked: Option<NodeId>,
}

/// A copy that was described to a machine.
#[derive(Debug)]
struct Given {
    to: NodeId,
    digest: BlockHash,
    taken_at_ms: u64,
    /// Its bytes while blocks of it may still be asked for.
    bytes: Arc<Vec<u8>>,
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
    pub(crate) kept: watch::Sender<Option<Arc<Kept>>>,
    /// When the backup of this machine was heard last.
    pub(crate) last_word: LastWord,
    /// Held while the copy on disk changes.
    pub(crate) changing: tokio::sync::Mutex<()>,
    /// Held while the copy becomes this machine's own list. A copy that
    /// arrives does not hold it, and can take long.
    pub(crate) promoting: tokio::sync::Mutex<()>,
    served: Arc<Mutex<Served>>,
    /// Held while a copy is taken, so that many asks at once take one at a
    /// time.
    copying: tokio::sync::Mutex<()>,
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
                last: false,
            })
        });
        Ok(Backup {
            dir,
            batches: batches::dir(root),
            kept: watch::Sender::new(kept),
            last_word: LastWord::default(),
            changing: tokio::sync::Mutex::new(()),
            promoting: tokio::sync::Mutex::new(()),
            served: Arc::default(),
            copying: tokio::sync::Mutex::new(()),
            node: OnceLock::new(),
        })
    }

    pub(crate) fn bind(&self, node: Weak<Node>) {
        let _ = self.node.set(node);
    }

    pub(crate) fn node(&self) -> Option<Weak<Node>> {
        self.node.get().cloned()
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
    /// A newer copy, which took this long to move.
    New(Duration),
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
                journal.appoint(to, |message| node.sign_for_journal(message))
            })
            .await?;
        lock(&self.backup.served).asked = Some(to);
        let asked = Moment::now();
        let answer = self.ask(to, BackupAsk::Keep(by.clone()), ANSWER).await;
        if matches!(answer, Ok(BackupAnswer::Keeps)) {
            self.backup.last_word.answered(asked);
            let kept = self
                .authority
                .write_journal(true, move |journal| Ok(journal.set_backup(&by)?))
                .await;
            {
                let mut served = lock(&self.backup.served);
                served.asked = None;
                served.heard = served.heard.filter(|heard| heard.by == to);
                served.last = served.last.take().filter(|given| given.to == to);
            }
            if let Some(own) = kept? {
                self.announce(&own).await;
            }
            return Ok(());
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
            Ok(BackupAnswer::CannotKeep(CannotKeep::KeepsFor(other))) if other == self.id => {
                refused(
                    Reason::BadRequest,
                    format!(
                        "{name} keeps a list of jobs that this machine had before and does not have now. To go on with it, run `fabric stop` here and `fabric takeover` on {name}"
                    ),
                )
            }
            Ok(BackupAnswer::CannotKeep(CannotKeep::KeepsFor(other))) => {
                let other = self.name_of(other).unwrap_or_else(|| other.to_string());
                refused(
                    Reason::BadRequest,
                    format!(
                        "{name} is the backup of {other} already; run `fabric backup --off` on {other} first, or `fabric takeover` on {name} if {other} is gone"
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
    /// asks next, and drops its copy. If it takes over before that, this
    /// machine stands above it once they meet. With no backup nothing is
    /// written.
    pub(crate) async fn end_backup(self: &Arc<Self>) -> Result<(), NodeError> {
        let chosen = self
            .authority
            .read_journal(|journal| {
                let Some(journal) = journal else {
                    return Ok(false);
                };
                let own = journal.succession()?.manager() == journal.authority()?;
                Ok(own && journal.has_appointed()?)
            })
            .await?;
        if !chosen {
            return Ok(());
        }
        let node = Arc::clone(self);
        let own = self
            .authority
            .write_journal(false, move |journal| {
                journal.no_backup(|message| node.sign_for_journal(message))
            })
            .await?;
        {
            let mut served = lock(&self.backup.served);
            (served.heard, served.last) = (None, None);
        }
        if let Some(own) = own {
            self.announce(&own).await;
        }
        Ok(())
    }

    fn sign_for_journal(&self, message: &[u8]) -> Result<Signature, AuthorityError> {
        self.sign(message)
            .map_err(|e| AuthorityError::Unavailable(e.to_string()))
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
            BackupAsk::Blocks { copy, at } => Ok(self.blocks(peer, copy, &at)),
            BackupAsk::HandOver(by) => self.hand_over(peer, &by).await,
            BackupAsk::Manager(list) => {
                // While this machine takes a list over, the answer is about
                // to change.
                let _promoting = self.backup.promoting.lock().await;
                let mut known = self.runner.managers.known().into_iter();
                Ok(BackupAnswer::Manager(
                    known.find(|now| now.lineage() == list),
                ))
            }
            // It makes this machine connect, so only the one it is the
            // backup of may ask.
            BackupAsk::Reach(_) if self.backup.kept().is_none_or(|kept| kept.from() != peer) => {
                Ok(BackupAnswer::NotTheBackup)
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
        if let Some(kept) = self.backup.kept() {
            // The same machine with another list may have lost the one that
            // is kept here.
            let only_here = kept.copy.is_some()
                && kept.by.lineage() != by.lineage()
                && self.runner.managers.above(&kept.by).is_none();
            if kept.from() != peer || only_here {
                return Ok(BackupAnswer::CannotKeep(CannotKeep::KeepsFor(kept.from())));
            }
            // An ask may arrive twice, and late.
            if kept.by == by {
                return Ok(BackupAnswer::Keeps);
            }
            if kept.by.lineage() == by.lineage() && kept.by.standing() > by.standing() {
                return Err(refused(
                    Reason::BadRequest,
                    "this machine was chosen again since",
                ));
            }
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
            last: false,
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
                // Not under the lock, which others take on the way: the first
                // time this reads every job.
                let mut seen = std::mem::take(&mut lock(&served).files);
                let files = journal.files(&mut seen, MAX_COPY_FILES);
                lock(&served).files = seen;
                Ok(Some(Ok((bytes, files?))))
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

    /// A copy of this machine's list for `peer` as it is now, or why there
    /// is none.
    async fn take_copy(
        &self,
        peer: NodeId,
        list: Lineage,
    ) -> Result<Result<(CopyOf, Arc<Vec<u8>>), BackupAnswer>, NodeError> {
        let _copying = self.backup.copying.lock().await;
        let (journal, files) = match self.copy_for(peer, list).await? {
            None => return Ok(Err(BackupAnswer::NotTheBackup)),
            Some(Err(len)) => return Ok(Err(BackupAnswer::TooLarge { len })),
            Some(Ok(found)) => found,
        };
        let (copy, bytes) = self.describe(journal, files).await?;
        Ok(if copy.holds() {
            Ok((copy, bytes))
        } else {
            Err(BackupAnswer::TooLarge { len: copy.len })
        })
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
        // It speaks once and may be gone while this waits.
        let mut spoke = Some(Moment::now());
        loop {
            commits.borrow_and_update();
            let (copy, bytes) = match self.take_copy(heard.by, list).await? {
                Ok(found) => found,
                Err(answer) => return Ok(answer),
            };
            if let Some(at) = spoke.take() {
                self.backup.last_word.heard(at);
            }
            let digest = copy.digest();
            {
                let mut served = lock(&self.backup.served);
                let now = now_ms();
                let copied_ms = if have == Some(digest) {
                    Some(now)
                } else {
                    let given = served.last.as_ref();
                    let given = given.filter(|given| Some(given.digest) == have);
                    let before = served.heard.filter(|last| last.by == heard.by);
                    given
                        .map(|given| given.taken_at_ms)
                        .or(before.and_then(|heard| heard.copied_ms))
                };
                served.heard = Some(Heard {
                    at_ms: now,
                    copied_ms,
                    ..heard
                });
                let known = have == Some(digest);
                served.last = Some(Given {
                    to: heard.by,
                    digest,
                    taken_at_ms: copy.taken_at_ms,
                    // Nobody asks for blocks of what they hold.
                    bytes: if known { Arc::default() } else { bytes },
                });
                if !known {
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

    fn blocks(&self, peer: NodeId, copy: BlockHash, at: &[u32]) -> BackupAnswer {
        let bytes = match &lock(&self.backup.served).last {
            Some(given) if given.to == peer && given.digest == copy => Arc::clone(&given.bytes),
            _ => return BackupAnswer::Gone,
        };
        // A large copy takes longer to move than a backup is ever silent.
        self.backup.last_word.heard(Moment::now());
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
        let (stopped, chosen) = self
            .authority
            .read_journal(move |journal| {
                let Some(journal) = journal else {
                    return Ok((false, false));
                };
                let now = journal.succession()?;
                // This machine may have signed for its backup again and not
                // heard that it agreed. Its signature is checked below.
                let chosen = journal.backup()?.map(|by| by.manager()) == Some(peer)
                    && asked.lineage() == now.lineage()
                    && asked.standing() > now.standing();
                Ok((now == asked, chosen))
            })
            .await?;
        if !(stopped || chosen) || by.manager() != peer {
            return Ok(BackupAnswer::NotTheBackup);
        }
        by.check(fabric_net::identity::signed)
            .map_err(|e| refused(Reason::BadRequest, e.to_string()))?;
        // There is no way back from the stop, so what would keep the list
        // from moving is found before it.
        if !stopped {
            match self.take_copy(peer, by.lineage()).await? {
                Ok((copy, _)) if copy.len > MAX_COPY_LEN - HAND_OVER_ROOM => {
                    return Ok(BackupAnswer::TooLarge { len: copy.len });
                }
                Ok(_) => {}
                Err(answer) => return Ok(answer),
            }
        }
        // The journal decides, before anybody hears of it: the choice may
        // have ended a moment ago.
        self.authority.hand_over(by.clone()).await?;
        let now = self
            .authority
            .read_journal(|journal| Ok(journal.map(Journal::succession).transpose()?))
            .await?;
        if now.as_ref() != Some(by) {
            return Ok(BackupAnswer::NotTheBackup);
        }
        self.runner
            .hear(by)
            .await
            .map_err(|e| NodeError::Task(e.to_string()))?;
        Ok(match self.take_copy(peer, by.lineage()).await? {
            Ok((copy, bytes)) => {
                lock(&self.backup.served).last = Some(Given {
                    to: peer,
                    digest: copy.digest(),
                    taken_at_ms: copy.taken_at_ms,
                    bytes,
                });
                BackupAnswer::Copy(copy)
            }
            Err(answer) => answer,
        })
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
            BackupAnswer::Copy(copy) => self.take_in(&kept.by, copy, false).await,
            BackupAnswer::NotTheBackup => {
                // A machine that lost its list says so too, and then this
                // copy is the only one. It goes only when a later word on
                // who manages the jobs, signed, stands above it.
                let list = kept.by.lineage();
                if let BackupAnswer::Manager(Some(now)) =
                    self.ask(from, BackupAsk::Manager(list), ANSWER).await?
                    && let Err(error) = self.runner.hear(&now).await
                {
                    tracing::warn!(of = %from, %error, "a hand-over was not taken in");
                }
                if self.runner.managers.above(&kept.by).is_none() {
                    return Err(refused(
                        Reason::Peer { peer: from },
                        "it does not know this machine as its backup, and nothing says that this ended",
                    ));
                }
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
    /// that changed, and keeps it. `last` says that the other machine
    /// stopped before it was taken.
    pub(crate) async fn take_in(
        self: &Arc<Self>,
        by: &Succession,
        described: CopyOf,
        last: bool,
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
        let started = Instant::now();
        let Some(kept) = self.backup.kept().filter(|kept| kept.by == *by) else {
            return Ok(Pulled::Ended);
        };
        if kept.last && !last {
            return Ok(Pulled::Same);
        }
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
            kept.last = last;
        });
        Ok(Pulled::New(started.elapsed()))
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
                _ => match fetch_snapshot(
                    &self.turns,
                    &self.store,
                    &*self.session(from).await?,
                    file,
                )
                .await
                {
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
        // With files still to fetch it only looks whether the list changed.
        let wait = if now.missing.is_empty() {
            WAIT
        } else {
            Duration::ZERO
        };
        let pulled = async {
            let pulled = node.pull_copy(&now, wait).await?;
            let rest = match pulled {
                Pulled::New(took) => (took * REST_FACTOR).clamp(REST, REST_MAX),
                Pulled::Again => REST,
                Pulled::Same if !now.missing.is_empty() => REST,
                Pulled::Same | Pulled::Ended => Duration::ZERO,
            };
            let next = Instant::now() + rest;
            node.fetch_files(&now.by, Some(next.max(Instant::now() + REST)))
                .await?;
            Ok::<_, NodeError>(next)
        }
        .await;
        match pulled {
            Ok(next) => {
                retry = Duration::from_secs(1);
                tokio::time::sleep_until(next.into()).await;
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
