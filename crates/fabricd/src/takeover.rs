//! The backup goes on with the jobs in place of the machine that managed
//! them (ADR 0037).
//!
//! Invariant: before this machine acts as the manager, its journal says on
//! disk that it is. A machine that still answers stops first and gives its
//! last copy, so nothing is lost. For one that does not, a person decides:
//! from here a machine that is gone looks the same as one that is cut off.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use fabric_client::api::{
    BackupState, ChosenBackup, KeptCopy, Reason, Restarting, Takeover, TakeoverKind,
};
use fabric_core::id::NodeId;
use fabric_core::managed::backup::{BackupAnswer, BackupAsk, CopyOf};
use fabric_core::managed::{ResourceRef, Succession};
use fabric_journal::Journal;

use crate::backup::{ANSWER, Kept, Pulled};
use crate::batches;
use crate::clock::now_ms;
use crate::error::NodeError;
use crate::managed::refused;
use crate::node::Node;

/// The most jobs named in an answer.
const NAMED: usize = 100;
/// How much of a goal names its job.
const GOAL_CHARS: usize = 80;
/// How long a machine may take to answer whether it is there.
const REACH: Duration = Duration::from_secs(10);
/// How long it may take over a connection that is open.
const OPEN_ANSWERS: Duration = Duration::from_secs(4);
/// How often a copy that changed while it was read is asked for again.
const TRIES: usize = 5;
/// How long a manager with a backup waits for it when it starts: if the
/// backup took over in the meantime, this machine hears it before it
/// starts anything.
const HEAR_FIRST: Duration = Duration::from_secs(20);

impl Node {
    /// Chooses or ends the backup of this machine, and says how it stands.
    pub(crate) async fn backup_request(
        self: &Arc<Self>,
        to: Option<NodeId>,
        off: bool,
    ) -> Result<BackupState, NodeError> {
        match (to, off) {
            (Some(_), true) => {
                return Err(refused(
                    Reason::BadRequest,
                    "a backup is chosen or ended, not both",
                ));
            }
            (Some(to), false) => self.choose_backup(to).await?,
            (None, true) => self.end_backup().await?,
            (None, false) => {}
        }
        self.backup_state(to.is_some()).await
    }

    async fn backup_state(self: &Arc<Self>, reach: bool) -> Result<BackupState, NodeError> {
        let (chosen, managed_by) = self
            .authority
            .read_journal(|journal| {
                let Some(journal) = journal else {
                    return Ok((None, None));
                };
                let manager = journal.succession()?.manager();
                let elsewhere = (manager != journal.authority()?).then_some(manager);
                Ok((journal.backup()?.map(|by| by.manager()), elsewhere))
            })
            .await?;
        let own_unfinished = self.own_unfinished().await?;
        let backup = match chosen.filter(|_| managed_by.is_none()) {
            Some(node) => {
                let heard = self.backup.heard();
                Some(ChosenBackup {
                    node,
                    name: self.name_of(node),
                    heard_at_ms: heard.map(|heard| heard.at_ms),
                    copied_at_ms: heard.and_then(|heard| heard.copied_ms),
                    files_missing: heard.map_or(0, |heard| heard.files_missing),
                    own_unfinished: heard.map_or(0, |heard| heard.own_unfinished),
                    cannot_reach: if reach {
                        self.backup_cannot_reach(node).await?
                    } else {
                        Vec::new()
                    },
                })
            }
            None => None,
        };
        let keeps = self.backup.kept().map(|kept| KeptCopy {
            node: kept.from(),
            name: self.name_of(kept.from()),
            copied_at_ms: copied_at(&kept),
            files_missing: u32::try_from(kept.missing.len()).unwrap_or(u32::MAX),
            own_unfinished,
        });
        Ok(BackupState {
            backup,
            keeps,
            managed_by,
        })
    }

    /// Which machines this one works with its backup cannot reach. Their
    /// jobs would wait after a takeover.
    async fn backup_cannot_reach(
        self: &Arc<Self>,
        backup: NodeId,
    ) -> Result<Vec<NodeId>, NodeError> {
        let machines: Vec<NodeId> = self
            .peers
            .snapshot()
            .iter()
            .map(fabric_net::peers::PeerEntry::node)
            .filter(|node| *node != backup)
            .take(fabric_core::managed::backup::MAX_MACHINES)
            .collect();
        if machines.is_empty() {
            return Ok(Vec::new());
        }
        match self
            .ask(backup, BackupAsk::Reach(machines), REACH + ANSWER)
            .await?
        {
            BackupAnswer::CannotReach(nodes) => Ok(nodes),
            other => Err(refused(
                Reason::Peer { peer: backup },
                format!("it answered {other:?} to which machines it reaches"),
            )),
        }
    }

    /// Those of `machines` that do not answer this one, or cannot be
    /// understood.
    pub(crate) async fn cannot_reach(
        self: &Arc<Self>,
        machines: impl IntoIterator<Item = NodeId>,
    ) -> Vec<NodeId> {
        let mut asked = tokio::task::JoinSet::new();
        for machine in machines {
            if machine == self.id {
                continue;
            }
            let node = Arc::clone(self);
            asked.spawn(async move {
                node.forget_misunderstood(machine);
                let there = tokio::time::timeout(REACH, async {
                    let session = node.session(machine).await.ok()?;
                    session.ping(REACH).await.ok()
                })
                .await;
                (!matches!(there, Ok(Some(())))).then_some(machine)
            });
        }
        let mut away: Vec<NodeId> = asked.join_all().await.into_iter().flatten().collect();
        away.sort_unstable();
        away
    }

    /// Refuses while one of `machines` answered with a Fabric this one
    /// cannot talk to: it cannot be told who manages the jobs.
    fn all_understood(&self, machines: &[NodeId]) -> Result<(), NodeError> {
        let names: Vec<String> = machines
            .iter()
            .filter(|machine| self.misunderstood(**machine))
            .map(|machine| {
                self.name_of(*machine)
                    .unwrap_or_else(|| machine.to_string())
            })
            .collect();
        if names.is_empty() {
            return Ok(());
        }
        Err(refused(
            Reason::BadRequest,
            format!(
                "nothing changed: {} runs a version of Fabric that this one cannot talk to, so it cannot be told who manages the jobs. Run `fabric update` on the older of the two, or `fabric node rm` with its name here, and then `fabric takeover` again",
                names.join(", ")
            ),
        ))
    }

    /// Makes this machine the manager of the jobs it keeps a copy of, or
    /// says what that would do when `go` is `None`.
    pub(crate) async fn takeover(
        self: &Arc<Self>,
        go: Option<TakeoverKind>,
    ) -> Result<Takeover, NodeError> {
        let kept = self.backup.kept().ok_or_else(|| {
            refused(
                Reason::BadRequest,
                "this machine keeps no copy of another machine's jobs; on the machine that manages them, run `fabric backup` with this machine's name",
            )
        })?;
        if self.manages_by(&kept.by).await? {
            let _changing = self.backup.changing.lock().await;
            self.finish_takeover(&kept).await?;
            return Err(refused(
                Reason::BadRequest,
                "this machine manages these jobs already",
            ));
        }
        let from = kept.from();
        let name = self.name_of(from).unwrap_or_else(|| from.to_string());
        let kind = self.last_manager(&kept, &name).await?;
        if go == Some(TakeoverKind::Planned) && kind == TakeoverKind::Lost {
            return Err(refused(
                Reason::Unreachable { peer: from },
                format!(
                    "{name} does not answer any more, so jobs given since the last copy would be lost; nothing changed. To see what is in the copy, run `fabric takeover` again"
                ),
            ));
        }
        let away = self.can_take_over(&kept, &name).await?;
        if go.is_none() {
            return self.plan(kind, &away).await;
        }
        if kind == TakeoverKind::Planned {
            self.fetch_files(&kept.by, None).await?;
            self.end_last_manager(&kept).await.map_err(|error| {
                let message = format!(
                    "{name} may have stopped managing the jobs, but its last copy did not arrive: {error}. Run `fabric takeover` again"
                );
                refused(Reason::Peer { peer: from }, message)
            })?;
        }
        let done = async {
            let plan = self.plan(kind, &away).await?;
            let set_aside = self.promote().await?;
            Ok(Takeover {
                done: true,
                set_aside: set_aside.map(|path| path.display().to_string()),
                ..plan
            })
        };
        done.await.map_err(|error| match kind {
            // For the time in between nobody manages the jobs.
            TakeoverKind::Planned => refused(
                Reason::BadRequest,
                format!(
                    "{name} does not manage the jobs any more, and this machine does not yet: {error}. Then run `fabric takeover` again"
                ),
            ),
            TakeoverKind::Lost => error,
        })
    }

    /// Whether the journal here already is the one `by` hands over.
    async fn manages_by(&self, by: &Succession) -> Result<bool, NodeError> {
        let by = by.clone();
        Ok(self
            .authority
            .read_journal(move |journal| {
                Ok(match journal {
                    Some(journal) => journal.succession()? == by,
                    None => false,
                })
            })
            .await?)
    }

    /// Whether `machine` answers now. A connection can be dead for a while
    /// before it says so, so only a new one settles that it does not.
    async fn answers(self: &Arc<Self>, machine: NodeId) -> bool {
        // There may be one from each side.
        for _ in 0..2 {
            let Some(session) = self.open_session(machine) else {
                break;
            };
            if session.ping(OPEN_ANSWERS).await.is_ok() {
                return true;
            }
            self.forget(machine, &session);
        }
        self.cannot_reach([machine]).await.is_empty()
    }

    /// Whether the machine this one is the backup of answers. When it does,
    /// its newest copy is here afterwards.
    async fn last_manager(
        self: &Arc<Self>,
        kept: &Kept,
        name: &str,
    ) -> Result<TakeoverKind, NodeError> {
        let from = kept.from();
        for _ in 0..TRIES {
            if !self.answers(from).await {
                self.all_understood(&[from])?;
                return Ok(TakeoverKind::Lost);
            }
            let now = self.backup.kept().filter(|now| now.by == kept.by);
            let pulled = match now {
                Some(now) => self.pull_copy(&now, Duration::ZERO).await,
                None => Ok(Pulled::Ended),
            };
            match pulled {
                Ok(Pulled::New(_) | Pulled::Same) => return Ok(TakeoverKind::Planned),
                Ok(Pulled::Again) | Err(NodeError::Unreachable { .. }) => {}
                Ok(Pulled::Ended) => {
                    return Err(refused(
                        Reason::BadRequest,
                        format!(
                            "{name} has another backup or none now, so this machine does not take over"
                        ),
                    ));
                }
                Err(error) => {
                    return Err(refused(
                        Reason::Peer { peer: from },
                        format!(
                            "{name} answers, but gives no copy of its jobs: {error}. To go on with the copy that is here, run `fabric stop` on {name} first"
                        ),
                    ));
                }
            }
        }
        Err(refused(
            Reason::Peer { peer: from },
            format!("the jobs on {name} change too fast to copy them; try again in a moment"),
        ))
    }

    /// Refuses what keeps this machine from managing the list of `kept`,
    /// which is that of `name`. Returns which of the others do not answer.
    async fn can_take_over(
        self: &Arc<Self>,
        kept: &Kept,
        name: &str,
    ) -> Result<Vec<NodeId>, NodeError> {
        let own = self.own_unfinished().await?;
        if own > 0 {
            return Err(refused(
                Reason::BadRequest,
                format!(
                    "this machine has unfinished jobs of its own ({own}), and it can manage one list; finish or cancel them first"
                ),
            ));
        }
        let peers = self.peers.snapshot();
        let machines = peers.iter().map(fabric_net::peers::PeerEntry::node);
        let away = self
            .cannot_reach(machines.filter(|node| *node != kept.from()))
            .await;
        self.all_understood(&away)?;
        // The others say what they know when they are reached.
        if self.runner.managers.above(&kept.by).is_some() {
            return Err(refused(
                Reason::BadRequest,
                format!(
                    "{name} chose another backup or none after this machine, or another machine took over; nothing changed"
                ),
            ));
        }
        Ok(away)
    }

    /// What a takeover from the copy that is here does, while the machines
    /// `away` do not answer.
    async fn plan(&self, kind: TakeoverKind, away: &[NodeId]) -> Result<Takeover, NodeError> {
        let none = || {
            refused(
                Reason::BadRequest,
                "no copy of the jobs has arrived here yet, so there is nothing to go on with",
            )
        };
        let (kept, copy, looked) = {
            // A newer copy takes the file of the one before it away.
            let _changing = self.backup.changing.lock().await;
            let kept = self.backup.kept().ok_or_else(none)?;
            let copy = kept.copy.clone().ok_or_else(none)?;
            let bytes = self.kept_bytes(&copy).await?;
            let described = copy.clone();
            let scratch = self.backup.scratch();
            let looked =
                tokio::task::spawn_blocking(move || look(described.split(&bytes).0, &scratch))
                    .await
                    .map_err(|e| NodeError::Task(e.to_string()))??;
            (kept, copy, looked)
        };
        let running: BTreeSet<NodeId> = looked.restarting.iter().map(|job| job.node).collect();
        Ok(Takeover {
            from: kept.from(),
            name: self.name_of(kept.from()),
            how: kind,
            done: false,
            copied_at_ms: copied_at(&kept).unwrap_or(copy.taken_at_ms),
            unfinished: looked.unfinished,
            restarting_count: looked.restarting.len() as u64,
            unreachable: away
                .iter()
                .filter(|node| running.contains(node))
                .copied()
                .collect(),
            restarting: looked.restarting.into_iter().take(NAMED).collect(),
            files_missing: u32::try_from(kept.missing.len()).unwrap_or(u32::MAX),
            set_aside: None,
        })
    }

    /// Has the last manager stop, and takes in the list as it was then.
    async fn end_last_manager(self: &Arc<Self>, kept: &Kept) -> Result<(), NodeError> {
        for _ in 0..TRIES {
            let ask = BackupAsk::HandOver(kept.by.clone());
            let copy = match self.ask(kept.from(), ask, ANSWER).await? {
                BackupAnswer::Copy(copy) => copy,
                BackupAnswer::TooLarge { len } => {
                    return Err(NodeError::Task(format!(
                        "the list of jobs is {len} bytes long, which is more than can move"
                    )));
                }
                other => {
                    return Err(refused(
                        Reason::Peer { peer: kept.from() },
                        format!("it answered {other:?}"),
                    ));
                }
            };
            match self.take_in(&kept.by, copy, true).await? {
                Pulled::New(_) | Pulled::Same => {
                    // The other machine has stopped, so from here on this
                    // one goes on whatever else fails.
                    if let Err(error) = self.fetch_files(&kept.by, None).await {
                        tracing::warn!(%error, "some results stay on the last manager");
                    }
                    return Ok(());
                }
                Pulled::Again => {}
                Pulled::Ended => break,
            }
        }
        Err(NodeError::Task("the copy changed while it was read".into()))
    }

    /// Makes the newest copy this machine's own list.
    async fn promote(self: &Arc<Self>) -> Result<Option<PathBuf>, NodeError> {
        // The list this machine had goes aside, and with it the word that
        // another machine may take it over.
        self.end_backup().await?;
        let _changing = self.backup.changing.lock().await;
        let gone = || NodeError::Task("the copy is no longer here".into());
        let kept = self.backup.kept().ok_or_else(gone)?;
        let copy = kept.copy.clone().ok_or_else(gone)?;
        let bytes = self.kept_bytes(&copy).await?;
        let journal = copy.split(&bytes).0.to_vec();
        let before = self.authority.take_over(journal, kept.by.clone()).await?;
        tracing::info!(from = %kept.from(), term = %kept.by.term(), "this machine manages the jobs now");
        self.finish_takeover(&kept).await?;
        Ok(before)
    }

    /// The bytes of `copy`, if they still are what arrived.
    async fn kept_bytes(&self, copy: &CopyOf) -> Result<Vec<u8>, NodeError> {
        let file = self.backup.file(copy);
        let copy = copy.clone();
        tokio::task::spawn_blocking(move || {
            let bytes = std::fs::read(&file).map_err(|e| NodeError::io(&file, e))?;
            let found = CopyOf::of(&bytes, copy.journal_len, 0, Vec::new());
            if found.digest() == copy.digest() {
                return Ok(bytes);
            }
            Err(NodeError::Task(format!(
                "{} is not the copy that arrived",
                file.display()
            )))
        })
        .await
        .map_err(|e| NodeError::Task(e.to_string()))?
    }

    /// What follows once the journal says that this machine manages the
    /// jobs of `kept`. A stop in between does it again at the next start.
    async fn finish_takeover(self: &Arc<Self>, kept: &Kept) -> Result<(), NodeError> {
        self.announce(&kept.by).await;
        if let Some(copy) = &kept.copy {
            let bytes = self.kept_bytes(copy).await?;
            let dir = self.backup.batches.clone();
            let aside = crate::authority::managed_dir(&self.cfg.state)
                .join(format!("batches.{}", kept.by.term()));
            let copy = copy.clone();
            tokio::task::spawn_blocking(move || {
                batches::replace(&dir, copy.split(&bytes).1, &aside)
                    .map_err(|e| NodeError::io(&dir, e))
            })
            .await
            .map_err(|e| NodeError::Task(e.to_string()))??;
        }
        self.backup.forget(&kept.by)
    }

    /// Keeps on this machine, and tells the others, who manages the jobs.
    pub(crate) async fn announce(self: &Arc<Self>, now: &Succession) {
        if let Err(error) = self.runner.hear(now).await {
            tracing::warn!(%error, "this machine did not keep who manages the jobs");
        }
        self.tell_the_others();
    }

    /// What a start does before it dispatches anything: it finishes a
    /// takeover that a stop cut short, and lets a backup that took over say
    /// so.
    pub(crate) async fn before_dispatch(self: &Arc<Self>) {
        let read = self
            .authority
            .read_journal(|journal| {
                let Some(journal) = journal else {
                    return Ok(None);
                };
                Ok(Some((journal.succession()?, journal.backup()?)))
            })
            .await;
        let Ok(Some((now, backup))) = read else {
            return;
        };
        if now.handed_over() {
            self.announce(&now).await;
            let _changing = self.backup.changing.lock().await;
            if let Some(kept) = self.backup.kept().filter(|kept| kept.by == now)
                && let Err(error) = self.finish_takeover(&kept).await
            {
                tracing::warn!(%error, "a takeover is not finished; fabric takeover tries again");
            }
        }
        if let Some(backup) = backup.filter(|_| now.manager() == self.id) {
            let ask = BackupAsk::Manager(now.lineage());
            let answer = self.ask(backup.manager(), ask, HEAR_FIRST);
            match tokio::time::timeout(HEAR_FIRST, answer).await {
                Ok(Ok(BackupAnswer::Manager(Some(now)))) => {
                    if let Err(error) = self.runner.hear(&now).await {
                        tracing::warn!(%error, "what the backup says about who manages the jobs does not hold");
                    }
                }
                Ok(Ok(BackupAnswer::Manager(None))) => {}
                _ => {
                    tracing::info!(backup = %backup.manager(), "the backup does not answer; this machine goes on with its jobs");
                }
            }
        }
    }
}

/// When the copy was last known to be all there is.
fn copied_at(kept: &Kept) -> Option<u64> {
    let taken = kept.copy.as_ref().map(|copy| copy.taken_at_ms)?;
    Some(kept.current_at_ms.unwrap_or(taken).min(now_ms()))
}

struct Looked {
    unfinished: u64,
    restarting: Vec<Restarting>,
}

/// Reads the journal of a copy through a file of its own: opening one
/// writes to it, and the copy stays as it arrived.
fn look(journal: &[u8], scratch: &std::path::Path) -> Result<Looked, NodeError> {
    let failed = |e: &dyn std::fmt::Display| {
        NodeError::Task(format!("the copy of the jobs does not read: {e}"))
    };
    let clear = || {
        for suffix in ["", "-wal", "-shm"] {
            let mut path = scratch.as_os_str().to_owned();
            path.push(suffix);
            let _ = std::fs::remove_file(path);
        }
    };
    clear();
    std::fs::write(scratch, journal).map_err(|e| NodeError::io(scratch, e))?;
    let journal = Journal::open(scratch).map_err(|e| failed(&e))?;
    let mut restarting = Vec::new();
    for job in journal.jobs().map_err(|e| failed(&e))? {
        let Some(state) = journal.job(job).map_err(|e| failed(&e))? else {
            continue;
        };
        if let Some(live) = state.live_attempt() {
            let ResourceRef::Node { node } = live.resource;
            let goal = state.job.intent.goal.lines().next().unwrap_or_default();
            restarting.push(Restarting {
                job,
                node,
                goal: goal.chars().take(GOAL_CHARS).collect(),
            });
        }
    }
    let unfinished = journal.unfinished_in_list().map_err(|e| failed(&e))?;
    drop(journal);
    clear();
    Ok(Looked {
        unfinished,
        restarting,
    })
}

#[cfg(test)]
mod tests {
    use fabric_core::managed::backup::MAX_COPY_LEN;

    use super::*;
    use crate::managers::tests::{handed, identity};
    use crate::ops::tests::node;

    /// Keeps a list that began at `at_ms` as the only copy on `node`.
    fn keep(node: &Node, dir: &std::path::Path, at_ms: u64) {
        let laptop = identity(dir, "laptop");
        let path = dir.join(format!("{at_ms}.sqlite"));
        let mut journal = Journal::create(&path, laptop.node_id(), at_ms).unwrap();
        let bytes = journal.copy(MAX_COPY_LEN).unwrap().unwrap();
        let copy = CopyOf::of(&bytes, bytes.len() as u64, at_ms, Vec::new());
        let file = node.backup.file(&copy);
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, bytes).unwrap();
        node.backup.kept.send_replace(Some(Arc::new(Kept {
            by: handed(&journal.succession().unwrap(), &laptop, node.id),
            copy: Some(copy),
            missing: Vec::new(),
            current_at_ms: None,
            last: false,
        })));
    }

    /// A newer copy takes the place of the one before it, whose file goes.
    #[tokio::test]
    async fn a_plan_is_made_of_the_copy_that_came_while_it_waited() {
        let (dir, node) = node();
        keep(&node, dir.path(), 1_000);
        let arriving = node.backup.changing.lock().await;
        let mut plan = Box::pin(node.plan(TakeoverKind::Lost, &[]));
        tokio::select! {
            biased;
            _ = &mut plan => panic!("it did not wait for the copy"),
            () = tokio::task::yield_now() => {}
        }
        keep(&node, dir.path(), 2_000);
        drop(arriving);
        assert_eq!(plan.await.unwrap().copied_at_ms, 2_000);
    }
}
