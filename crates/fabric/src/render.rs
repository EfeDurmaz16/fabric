//! The human text of the CLI: one line per event, and the lines of each reply.
//!
//! Invariant: the node answers with data (ADR 0018) and the CLI turns it
//! into the words `fabric` prints, so a script that reads the CLI's output
//! and a program that reads the client API see the same facts. An event's
//! line comes from `fabric_client::sentences`, which the node's log uses
//! too; a reply's lines are made here. Each line is the one the node
//! printed before the client API existed.
//!
//! The lines hold text as the node sent it: a goal, a reason, a decision,
//! a note, an ACP harness's arguments, a peer's facts and paths from a
//! snapshot are in the words of whoever wrote them. They print through
//! `write_lines`, which escapes their control characters, so this module
//! never escapes a field itself.

use fabric_client::api::{
    CarryReport, DoctorReport, Event, GcLabel, GcReport, JobStatus, LedgerEvent, Marker,
    PreflightRow, Process, Registered, RepairOutcome, Reply, SessionRecorded, SnapshotSession,
    Suspended, View, WorkspaceState,
};
use fabric_client::sentences::{NO_SESSION, carry_lines, named, row};
use fabric_core::id::JobId;
use fabric_core::time::iso_utc;
use serde_json::{Value, json};

/// The lines an event prints: none for a kind this CLI does not know, and
/// none for the session a launch continues, which the CLI says itself once
/// the harness has started, with the settings the launch carried from the
/// session (gate finding F10).
pub(crate) fn event(event: &Event) -> Vec<String> {
    match event {
        Event::ContinuingSession { .. } => Vec::new(),
        _ => fabric_client::sentences::event(event),
    }
}

/// The lines a reply prints; a run plan and a suspend's, move's or
/// steal's lease print none, since their events said it all.
#[expect(
    clippy::too_many_lines,
    reason = "one arm per reply kind, so every line the CLI prints reads in one place"
)]
pub(crate) fn reply(reply: &Reply) -> Vec<String> {
    match reply {
        Reply::NodeId(identity) => vec![
            identity.node.to_string(),
            match &identity.name {
                Some(name) => format!("{name}, listening on {}", identity.listen),
                None => format!("listening on {}", identity.listen),
            },
        ],
        Reply::NodeAdd(paired) => vec![match &paired.addr {
            Some(addr) => format!("paired {} at {addr}", paired.node),
            None => format!(
                "paired {} with no address: it may dial this node, and this node never dials it",
                paired.node
            ),
        }],
        Reply::NodeInvite(invited) => vec![format!("fabric join {}", invited.code.as_str())],
        Reply::NodeJoin(paired) => vec![format!(
            "paired with {}",
            crate::names::label(paired.name.as_deref(), paired.node)
        )],
        Reply::NodeRemove(gone) if gone.removed => {
            let mut lines = vec![format!("removed {}", gone.node)];
            lines.extend(gone.tunnel.as_ref().map(|to| {
                format!("the SSH connection to {to} ended; Fabric still runs there. To remove it, run on that machine: fabric stop, then fabric uninstall")
            }));
            lines
        }
        Reply::NodeRemove(gone) => vec![format!("{} was not paired", gone.node)],
        Reply::NodeClose(closed) => vec![format!("listening on {}", closed.listen)],
        Reply::NodeTunnel(tunnel) => vec![format!("SSH leads there from {}", tunnel.addr)],
        Reply::NodeStop(stopping) => vec![format!("stopping {}", stopping.node)],
        Reply::Backup(state) => crate::backup::state_lines(state),
        Reply::Takeover(takeover) => crate::backup::takeover_lines(takeover),
        Reply::NodeList(list) if list.peers.is_empty() && list.left_out == 0 => {
            vec![
                "no paired nodes; run `fabric invite` here and the line it prints on the other machine".to_owned(),
            ]
        }
        Reply::NodeList(list) => (list.left_out > 0)
            .then(|| {
                format!(
                    "the first {} paired nodes are left out; the other {} fill one answer",
                    list.left_out,
                    list.peers.len()
                )
            })
            .into_iter()
            .chain(crate::names::newest_first(&list.peers).map(|peer| {
                let addrs = match peer.addrs.as_slice() {
                    [] => "-".to_owned(),
                    addrs => addrs.join(","),
                };
                let state = if peer.connected {
                    "connected"
                } else {
                    "not connected"
                };
                let joined = peer
                    .joined_ms
                    .map(|ms| format!(", joined {}", crate::names::ago(ms)))
                    .unwrap_or_default();
                let node = crate::names::label(peer.name.as_deref(), peer.node);
                let version = peer
                    .version
                    .as_deref()
                    .filter(|version| peer.incompatible || *version != env!("CARGO_PKG_VERSION"))
                    .map(|version| {
                        let here = env!("CARGO_PKG_VERSION");
                        let cannot = if peer.incompatible {
                            "; the two cannot work together, so run fabric update on the older one"
                        } else {
                            ""
                        };
                        format!(", runs Fabric {version} and this machine {here}{cannot}")
                    })
                    .unwrap_or_default();
                let ssh = peer
                    .tunnel
                    .as_ref()
                    .map(|tunnel| match &tunnel.down {
                        None => format!(", through ssh {}", tunnel.destination),
                        Some(why) => {
                            format!(", ssh {} is not connected: {why}", tunnel.destination)
                        }
                    })
                    .unwrap_or_default();
                format!("{node} {addrs} ({state}{ssh}{joined}{version})")
            }))
            .collect(),
        Reply::NodePing(pong) => vec![format!(
            "{} answered in {} ms over {}; its clock is {} ms from this one",
            pong.node, pong.rtt_ms, pong.wire, pong.clock_skew_ms
        )],
        Reply::JobNew(created) => vec![
            created.job.to_string(),
            format!(
                "root {}: a clone of {} under ~/fabric/jobs, the same path on every node with this home (ADR 0011)",
                created.root.display(),
                created.repo.display()
            ),
            format!(
                "harness {}; this node owns the job at epoch {}",
                created.harness, created.epoch
            ),
        ],
        Reply::JobList(list)
            if list.jobs.is_empty() && list.closed.is_empty() && list.left_out == 0 =>
        {
            vec!["no jobs; make one with `fabric job new --repo <path> --goal <text>`".to_owned()]
        }
        Reply::JobList(list) => (list.left_out > 0)
            .then(|| {
                format!(
                    "the {} oldest jobs are left out; the latest {} fill one answer, and `fabric job status <job>` shows any job",
                    list.left_out,
                    list.jobs.len() + list.closed.len()
                )
            })
            .into_iter()
            .chain(list.jobs.iter().map(|job| {
                format!(
                    "{} {} epoch {} {}",
                    job.job, job.standing, job.epoch, job.goal
                )
            }))
            .chain(
                list.closed
                    .iter()
                    .map(|closed| format!("{} closed: {}", closed.job, closed.error)),
            )
            .collect(),
        Reply::JobStatus(status) => job_status(status),
        Reply::JobLog(log) => {
            let left_out = usize::try_from(log.left_out).unwrap_or(usize::MAX);
            let cut = (left_out > 0).then(|| {
                format!(
                    "the first {left_out} records are left out; the latest {} fill one answer",
                    log.records.len()
                )
            });
            cut.into_iter()
                .chain(log.records.iter().enumerate().map(|(n, record)| {
                    format!(
                        "{:>4} epoch {} at {} {}",
                        left_out.saturating_add(n),
                        record.epoch,
                        iso_utc(record.at),
                        ledger_event(&record.event)
                    )
                }))
                .collect()
        }
        Reply::JobDecide(decided) => vec![format!("recorded: {}", decided.text)],
        Reply::Doctor {
            report: DoctorReport::Facts { facts },
        } => facts
            .iter()
            .map(|fact| format!("{}: {}", fact.name, fact.value.replace('\n', " / ")))
            .collect(),
        Reply::Doctor {
            report: DoctorReport::Compared { peer, rows, carry },
        } => rows
            .iter()
            .map(row)
            .chain(carry.iter().flat_map(|carry| carry_report(*peer, carry)))
            .collect(),
        Reply::HarnessStarted(registered) => vec![self::registered(registered)],
        Reply::HarnessSession(recorded) => vec![session_recorded(recorded)],
        Reply::ManagedCreate(operation)
        | Reply::ManagedCancel(operation)
        | Reply::ManagedSubmit(operation)
        | Reply::ManagedConsumerAdmit(operation)
        | Reply::ManagedNote(operation)
        | Reply::ManagedRegister(operation)
        | Reply::ManagedCheckpoint(operation)
        | Reply::ManagedContinue(operation)
        | Reply::ManagedSupersede(operation)
        | Reply::ManagedRecover(operation) => {
            let mut lines = fabric_client::sentences::managed_job(&operation.job);
            if operation.replayed {
                lines.push(format!(
                    "operation {} answered again for key {}",
                    operation.operation, operation.operation_key
                ));
            }
            lines
        }
        Reply::ManagedStatus(job) => fabric_client::sentences::managed_job(job),
        Reply::ManagedInspect(inspection) => inspection_lines(inspection),
        Reply::ManagedDrain(report) => {
            let mode = if report.cordoned { "cordoned" } else { "accepting grants" };
            let mut lines = vec![format!("{}: {mode}, {} managed blockers", report.node,
                report.blockers.len().saturating_add(report.left_out as usize))];
            lines.extend(report.blockers.iter().map(|b| format!("job {} attempt {}: {}", b.job, b.attempt, b.reason)));
            if let Some(job) = report.requested {
                lines.push(format!("handoff requested for {job}; verify with fabric managed inspect {job}"));
            }
            lines
        }
        Reply::ManagedPlacementPlan(plan) => placement_plan_lines(plan),
        Reply::Inspect(report) => inspect_lines(report),
        Reply::AuditExport(page) => page
            .records
            .iter()
            .map(|record| serde_json::to_string(record).unwrap_or_default())
            .collect(),
        Reply::ManagedSubmitGroup { jobs } => jobs.iter().map(|a| a.job.to_string()).collect(),
        Reply::ManagedConsumerPlan => vec!["reserved checkpoint consumer plan".to_owned()],
        Reply::ManagedReviewPreview(review) => {
            let mut lines = vec![format!(
                "{:?} review of job {} attempt {} generation {}: {:?}, {} conflicting paths",
                review.format, review.input.job, review.input.attempt, review.input.generation,
                review.status, review.conflict_count,
            ), format!("base {} result {} target {}", review.base, review.input.result, review.target)];
            if let Some(candidate) = &review.candidate {
                lines.push(format!("candidate {} target commit {} staged tree {}",
                    candidate.id, candidate.target_commit, candidate.staged_tree
                ));
            }
            lines.extend(review.conflict_paths.iter().map(|path| format!("conflict: {:?}", path.as_str())));
            lines
        }
        Reply::ManagedReviewBatchDiff { changes, .. } => vec![match changes {
            Some(rows) => format!("{} comparisons", rows.len()),
            None => "batch requires individual comparisons".to_owned(),
        }],
        Reply::ManagedReviewDiff { changes, .. } => vec![match changes {
            Some(paths) => format!("{} changed paths", paths.len()),
            None => "comparison requires a materialized preview".to_owned(),
        }],
        Reply::ManagedReviewApprove(approval) => vec![format!(
            "approval {} for candidate {}{}", approval.approval, approval.candidate.id,
            if approval.replayed { " (replayed)" } else { "" },
        )],
        Reply::ManagedImport(imported) => vec![format!("imported snapshot {}", imported.snapshot)],
        Reply::FacadeMint(minted) => vec![
            format!("token {}", minted.token_id),
            format!(
                "bearer {} (shown once; the node keeps only its digest)",
                minted.bearer
            ),
        ],
        Reply::FacadeRevoke(revoked) => vec![if revoked.revoked {
            "revoked; new facade messages under it are refused and an open watch ends".to_owned()
        } else {
            "nothing revoked: the token is unknown or was already revoked".to_owned()
        }],
        // One line: the answer as the authority wrote it, compact, since a
        // printed line keeps no newline of its own.
        Reply::FacadeCall(envelope) => {
            vec![serde_json::to_string(&envelope.message).unwrap_or_default()]
        }
        Reply::ManagedList(list) => list
            .jobs
            .iter()
            .flat_map(fabric_client::sentences::managed_job)
            .collect(),
        Reply::JobRepair(repaired) => vec![match &repaired.outcome {
            RepairOutcome::Unforked => format!(
                "the chains no longer fork; the freeze is lifted, and {}'s later records come with the next catch-up",
                repaired.peer
            ),
            RepairOutcome::Adopted {
                epoch,
                kept,
                orphans,
            } => {
                let pinned = if orphans.is_empty() {
                    "no snapshot only it named".to_owned()
                } else {
                    let ids: Vec<String> = orphans.iter().map(ToString::to_string).collect();
                    format!("its snapshots {}, pinned", ids.join(", "))
                };
                format!(
                    "the fork rule picked {}'s chain at epoch {epoch}; this node took it and kept its own ledger at {} with {pinned}",
                    repaired.peer,
                    kept.display()
                )
            }
            RepairOutcome::Unrecognized => {
                format!("the node repaired the fork with {} in a way this client does not know", repaired.peer)
            }
        }],
        Reply::JobExport(exported) => {
            let chain: Vec<String> = exported.chain.iter().map(ToString::to_string).collect();
            vec![format!(
                "exported {} as snapshot {}, pinned with its bundle chain {}; the job's head is unchanged",
                exported.root.display(),
                exported.snapshot,
                chain.join(" <- ")
            )]
        }
        Reply::JobExportPsf(exported) => {
            let mut lines = vec![format!(
                "wrote {} as a portable session: snapshot {}, offered fidelity {}, document digest {}",
                exported.dir.display(),
                exported.snapshot,
                exported.fidelity,
                exported.digest
            )];
            if !exported.attachments.is_empty() {
                lines.push(format!("attachments: {}", exported.attachments.join(", ")));
            }
            if !exported.left_behind.is_empty() {
                lines.push(format!(
                    "left behind on this node, recreate them where it is read: {}",
                    exported.left_behind.join(", ")
                ));
            }
            lines
        }
        Reply::Gc(report) => gc_lines(report).0,
        Reply::JobRun(_)
        | Reply::JobResume(_)
        | Reply::JobSuspend(_)
        | Reply::JobMove(_)
        | Reply::JobSteal(_)
        | Reply::HarnessExited
        | Reply::ManagedWait(_)
        | Reply::LaunchCheck => Vec::new(),
    }
}

/// Whose an item of a `gc` report is, in words: the job, then the tenure
/// or the attempt and the node its label names.
fn gc_whose(label: &GcLabel) -> String {
    let mut words = vec![format!("job {}", label.job)];
    words.extend(label.epoch.map(|epoch| format!("epoch {epoch}")));
    words.extend(label.attempt.map(|attempt| format!("attempt {attempt}")));
    words.extend(
        label
            .generation
            .map(|generation| format!("generation {generation}")),
    );
    words.extend(label.node.map(|node| format!("node {node}")));
    words.join(" ")
}

/// Where an item of a `gc` report is: its path, its process group, or
/// the create and locator of a provider resource.
fn gc_where(
    path: Option<&std::path::Path>,
    pid: Option<std::num::NonZeroU32>,
    operation: Option<String>,
    locator: Option<&str>,
) -> String {
    match (path, pid, operation) {
        (Some(path), _, _) => path.display().to_string(),
        (None, Some(pid), _) => format!("process group {pid}"),
        (None, None, Some(operation)) => match locator {
            Some(locator) => format!("operation {operation} at {locator}"),
            None => format!("operation {operation}"),
        },
        (None, None, None) => "-".to_owned(),
    }
}

/// A `gc` report as rows: one per residual (`<kind> <state> <where>
/// <whose>`), the result, and the notes: what it keeps and why, the live
/// set's size, and the next step.
pub(crate) fn gc_lines(report: &GcReport) -> (Vec<String>, Vec<String>) {
    let rows = report
        .residuals
        .iter()
        .map(|residual| {
            let line = format!(
                "{} {} {} {}",
                residual.kind,
                residual.state,
                gc_where(
                    residual.path.as_deref(),
                    residual.pid,
                    residual.operation.map(|op| op.to_string()),
                    residual.locator.as_deref()
                ),
                gc_whose(&residual.label)
            );
            match &residual.detail {
                Some(detail) => format!("{line}: {detail}"),
                None => line,
            }
        })
        .collect();
    let mut notes: Vec<String> = report
        .kept
        .iter()
        .map(|kept| {
            let whose = kept
                .label
                .as_ref()
                .map(|label| format!(" {}", gc_whose(label)))
                .unwrap_or_default();
            format!(
                "kept {} {}{whose}: {}",
                kept.kind,
                gc_where(
                    kept.path.as_deref(),
                    None,
                    kept.operation.map(|op| op.to_string()),
                    None
                ),
                kept.reason
            )
        })
        .collect();
    notes.push(format!(
        "the live set holds {} items, never listed and never removed",
        report.live.len()
    ));
    if report.residuals.is_empty() {
        notes.push("no residuals: crashed or ended work left nothing to remove".to_owned());
    } else if !report.removing {
        notes.push("a dry run: remove the residuals listed with `fabric gc --yes`".to_owned());
    }
    (rows, notes)
}

/// The line for a launch the node recorded.
pub(crate) fn registered(registered: &Registered) -> String {
    format!(
        "Resumed recorded at epoch {}; {} runs as pid {}",
        registered.epoch, registered.harness, registered.pid
    )
}

/// The line for a session the node recorded for a running harness.
pub(crate) fn session_recorded(recorded: &SessionRecorded) -> String {
    format!("recorded {} session {}", recorded.harness, recorded.session)
}

/// What `peer` would do with each ignored path of a job's latest snapshot.
fn carry_report(peer: fabric_core::id::NodeId, carry: &CarryReport) -> Vec<String> {
    let Some(snapshot) = carry.snapshot else {
        return vec![
            "no snapshot yet; a move decides each ignored path once it has suspended the job"
                .to_owned(),
        ];
    };
    let header = format!(
        "what {peer} would do with each ignored path of snapshot {snapshot}; a move decides again on the snapshot it takes:"
    );
    let mut lines: Vec<String> = std::iter::once(header)
        .chain(carry_lines(&carry.paths, &carry.more, false))
        .collect();
    if !carry.session_captured {
        lines.push(NO_SESSION.to_owned());
    }
    lines
}

/// Why `doctor --peer` fails as a preflight would: the rows that stop a
/// move made without `--force`, else the paths the peer can neither use
/// nor make again; `None` when a move would go ahead.
pub(crate) fn refused_move(rows: &[PreflightRow], carry: Option<&CarryReport>) -> Option<String> {
    let blocking = blocking(rows);
    let what = if blocking.is_empty() {
        let carry = carry.filter(|carry| !carry.refused.is_empty())?;
        format!(
            "the target can neither use nor rebuild {}",
            named(&carry.refused, carry.refused_more)
        )
    } else {
        blocking.join(", ")
    };
    Some(format!(
        "the preflight refused the move: {what}; `fabric job move` and `fabric job resume` take --force to waive what can be waived"
    ))
}

/// The facts of the rows that stop a move made without `--force`.
fn blocking(rows: &[PreflightRow]) -> Vec<&str> {
    rows.iter()
        .filter(|row| row.outcome.blocks(false))
        .map(|row| row.fact.as_str())
        .collect()
}

/// The sentence of the first part of `status` the node could not read, in
/// the order its lines print. The CLI prints the lines before it and then
/// fails with it, as it did when the node itself stopped there.
pub(crate) fn first_unreadable(status: &JobStatus) -> Option<&str> {
    if let View::Unreadable { error } = &status.view {
        return Some(error);
    }
    if let Some(error) = &status.workspace_unreadable {
        return Some(error);
    }
    if let Process::Unreadable { error } = &status.process {
        return Some(error);
    }
    None
}

/// The lines of `status`, up to the first part the node could not read.
fn job_status(status: &JobStatus) -> Vec<String> {
    let id = status.job;
    let mut lines = vec![
        format!("job {id}"),
        format!("goal: {}", status.goal),
        format!("harness: {}", status.harness),
        format!(
            "owner: {}{} at epoch {}",
            status.owner,
            if status.owner == status.node {
                " (this node)"
            } else {
                ""
            },
            status.epoch
        ),
    ];
    lines.push(match &status.view {
        View::Unreadable { .. } => return lines,
        View::Frozen { peer, epoch } => format!(
            "this node: frozen; {peer}'s ledger at epoch {epoch} does not continue this node's, so the job was stolen while this node ran it. This copy never runs again; run `fabric job resume {id}` on {peer} to continue there"
        ),
        View::Owner => "this node: owner".to_owned(),
        View::Departing { move_id, target } => format!(
            "this node: departing to {target} under move {move_id}; frozen until {target} answers. Run `fabric job move {id} --to {target}` to ask again, or `fabric job steal {id} --force` on another node"
        ),
        View::Departed { owner, epoch } => format!(
            "this node: departed; {owner} owns the job at epoch {epoch} and this copy never runs"
        ),
        View::Replica { owner, .. } => {
            format!("this node: replica; run `fabric job resume {id}` to pull it from {owner}")
        }
    });
    lines.push(match &status.snapshot {
        None => "snapshot: none yet".to_owned(),
        Some(snapshot) if snapshot.suspended => {
            format!("snapshot: {} (suspended in it)", snapshot.id)
        }
        Some(snapshot) => format!("snapshot: {} (resumed since)", snapshot.id),
    });
    if let Some(snapshot) = &status.snapshot
        && let Some(session) = &snapshot.session
    {
        let id = snapshot.id;
        lines.push(match session {
            SnapshotSession::Captured => format!("session: captured in snapshot {id}"),
            SnapshotSession::NotCaptured => format!("session: {NO_SESSION}"),
            SnapshotSession::Unreadable { error } => {
                format!("session: snapshot {id} could not be read: {error}")
            }
        });
    }
    if !status.no_copy_on.is_empty() {
        let peers: Vec<_> = status.no_copy_on.iter().map(ToString::to_string).collect();
        lines.push(format!(
            "no copy yet on: {}; this node keeps trying while this machine is awake",
            peers.join(", ")
        ));
    }
    if status.workspace_unreadable.is_some() {
        return lines;
    }
    lines.push(match &status.workspace {
        None => "workspace: none on this node".to_owned(),
        Some(workspace) => {
            let root = workspace.root.display();
            match &workspace.state {
                WorkspaceState::Current { marker } => {
                    format!("workspace: {root} ({})", marker_words(marker))
                }
                WorkspaceState::Stale { left_at } => format!(
                    "workspace: {root} was left at epoch {left_at}, before this node's tenure; `fabric job resume {id}` sets it aside and restores the latest snapshot"
                ),
                WorkspaceState::AwaitingDecision { target } => format!(
                    "workspace: {root} is clean at the snapshot offered to {target} and waits for its decision"
                ),
                WorkspaceState::CleanCopy => format!(
                    "workspace: {root} is clean at a published snapshot; this node never runs it and moves it aside when it next settles the job"
                ),
                WorkspaceState::Orphan => format!(
                    "workspace: {root} is an orphan: it may hold changes made after the last snapshot this node published, and nothing here deletes it"
                ),
            }
        }
    });
    lines.push(match &status.process {
        Process::Unreadable { .. } => return lines,
        Process::Running { pid, epoch } => {
            format!("harness: running as pid {pid} since epoch {epoch}")
        }
        Process::GroupRemains { pid } => format!(
            "harness: pid {pid} exited and processes it started still run in its group; `fabric job suspend {id}` stops them"
        ),
        Process::Unconfirmed { pid } => format!(
            "harness: pid {pid} leads a process group and its start time could not be read, so whether it is still the harness is not known"
        ),
        Process::NotRunning => "harness: not running".to_owned(),
    });
    lines.push(format!("records: {}", status.records));
    lines
}

fn marker_words(marker: &Marker) -> String {
    match marker {
        Marker::Live => "live: the harness may have changed it since the last snapshot".to_owned(),
        Marker::Suspending => "a suspend did not finish".to_owned(),
        Marker::Clean { snapshot } => format!("clean at snapshot {snapshot}"),
        Marker::Restoring { snapshot } => format!("a restore of {snapshot} did not finish"),
    }
}

fn ledger_event(event: &LedgerEvent) -> String {
    match event {
        LedgerEvent::Created {
            created_by,
            harness,
            goal,
        } => format!("Created by {created_by} under {harness}: {goal}"),
        LedgerEvent::MoveStarted { move_id, target } => {
            format!("MoveStarted {move_id} toward {target}")
        }
        LedgerEvent::MoveImported { move_id, from } => {
            format!("MoveImported {move_id} from {from}")
        }
        LedgerEvent::MoveAborted { move_id } => format!("MoveAborted {move_id}"),
        LedgerEvent::Stolen { by, from, reason } => format!("Stolen by {by} from {from}: {reason}"),
        LedgerEvent::SnapshotPublished { snapshot, .. } => format!("SnapshotPublished {snapshot}"),
        LedgerEvent::Suspended { snapshot } => format!("Suspended in {snapshot}"),
        LedgerEvent::Resumed { node, harness, .. } => format!("Resumed on {node} under {harness}"),
        LedgerEvent::EnvSpecChanged { env_spec } => format!("EnvSpecChanged {env_spec}"),
        LedgerEvent::DecisionRecorded { text } => format!("DecisionRecorded: {text}"),
        LedgerEvent::Note { text } => format!("Note: {text}"),
        LedgerEvent::Unrecognized => "a record of a kind this fabric does not know".to_owned(),
    }
}

/// The lines of `fabric inspect`: the managed inspection, then each
/// generation, operation and evidence row, and the last report.
fn inspect_lines(report: &fabric_client::api::InspectReport) -> Vec<String> {
    let mut lines = inspection_lines(&report.inspection);
    for generation in &report.generations {
        lines.push(format!(
            "generation {}: attempt {} granted by {} ({}){}",
            generation.generation,
            generation.attempt,
            generation.granted_by,
            generation.granted_by_kind,
            generation
                .supersedes
                .map_or_else(String::new, |g| format!(", supersedes {g}"))
        ));
    }
    for attempt in &report.attempts {
        lines.push(format!(
            "attempt {} on {}: {}",
            attempt.attempt, attempt.node, attempt.status
        ));
    }
    if report.operations_omitted > 0 {
        lines.push(format!(
            "{} older operations not shown: fabric audit export has them",
            report.operations_omitted
        ));
    }
    for operation in &report.operations {
        lines.push(match &operation.refusal {
            Some(refusal) => format!(
                "operation {} {} {}: refused {refusal}",
                operation.operation, operation.kind, operation.operation_key
            ),
            None => format!(
                "operation {} {} {}: {}",
                operation.operation, operation.kind, operation.operation_key, operation.status
            ),
        });
    }
    if report.evidence_omitted > 0 {
        lines.push(format!(
            "{} older evidence rows not shown: fabric audit export has them",
            report.evidence_omitted
        ));
    }
    for evidence in &report.evidence {
        lines.push(format!(
            "evidence {} {} at event {}",
            evidence.kind, evidence.reference, evidence.seq
        ));
    }
    if let Some(last) = &report.last_report {
        lines.push(format!(
            "last report: {} at event {}, {}",
            last.kind,
            last.seq,
            iso_utc(last.at_ms)
        ));
    }
    lines
}

fn candidate_line(candidate: &fabric_client::api::CandidateWire) -> String {
    use fabric_client::api::{ExclusionWire, RankWire, VerdictWire};
    let verdict = match &candidate.verdict {
        VerdictWire::Eligible { rank } => format!(
            "eligible ({})",
            rank.iter()
                .map(|r| match r {
                    RankWire::Named(name) => name.clone(),
                    RankWire::Detailed(map) => serde_json::to_string(map).unwrap_or_default(),
                })
                .collect::<Vec<_>>()
                .join(", ")
        ),
        VerdictWire::Excluded { reasons } => format!(
            "excluded ({})",
            reasons
                .iter()
                .map(|r| match r {
                    ExclusionWire::Named(name) => name.clone(),
                    ExclusionWire::Detailed(map) => match map
                        .get("harness_limited")
                        .and_then(|limit| limit["until_ms"].as_u64())
                    {
                        Some(until) => format!("harness_limited until {}", iso_utc(until)),
                        None => serde_json::to_string(map).unwrap_or_default(),
                    },
                })
                .collect::<Vec<_>>()
                .join(", ")
        ),
    };
    format!("  {}: {verdict}", candidate.node)
}

fn placement_plan_lines(plan: &fabric_client::api::PlacementPlan) -> Vec<String> {
    let mut lines = vec![
        format!(
            "initial placement preview for {} at revision {} (registered nodes only)",
            plan.job, plan.revision
        ),
        match plan.recommended {
            Some(node) => format!("recommended node: {node}"),
            None => "no eligible node".to_owned(),
        },
    ];
    for entry in &plan.candidates {
        let mut line = candidate_line(&entry.candidate);
        if let Some(measured) = &entry.measurement {
            use std::fmt::Write as _;
            let load = measured.load_1m_milli.map_or_else(
                || "unavailable".to_owned(),
                |milli| format!("{}.{:03}", milli / 1000, milli % 1000),
            );
            let _ = write!(
                line,
                ", {}/{}, {} free bytes, load {load}",
                measured.os, measured.arch, measured.free_disk_bytes,
            );
        }
        lines.push(line);
    }
    lines
}

/// The lines an inspection prints after the job's own: whether it waits
/// for a placement, each placement with its chosen node and why the rest
/// were excluded, each continuation with the fidelity achieved, the
/// notes, and what provider operations block or may remain.
fn inspection_lines(inspection: &fabric_client::api::Inspection) -> Vec<String> {
    let mut lines = fabric_client::sentences::managed_job(&inspection.job);
    if let Some(consumer) = &inspection.checkpoint_consumer {
        lines.push(format!("consumer base {}", consumer.base));
        lines.push(format!("consumer source {}", consumer.source));
        for input in &consumer.inputs {
            lines.push(format!(
                "consumer input {} attempt {} generation {} result {}",
                input.job, input.attempt, input.generation, input.result
            ));
        }
    }
    if inspection.parked {
        lines.push("parked: no node was eligible at the last placement; nothing runs".to_owned());
    }
    for placement in &inspection.placements {
        lines.push(match placement.chosen {
            Some(node) => format!(
                "placement {} ({}): chose {node}",
                placement.seq, placement.kind
            ),
            None => format!(
                "placement {} ({}): no eligible node",
                placement.seq, placement.kind
            ),
        });
        for candidate in &placement.candidates {
            lines.push(candidate_line(candidate));
        }
    }
    for attempt in &inspection.job.attempts {
        if let Some(node) = attempt.assigned_runner {
            let evidence = attempt.running_observation_seq.map_or_else(
                || "no running observation recorded".to_owned(),
                |seq| format!("running observed at event {seq}"),
            );
            lines.push(format!(
                "attempt {} assigned to {node}: {evidence}",
                attempt.attempt
            ));
        }
    }
    for continuation in &inspection.continuations {
        lines.push(format!(
            "continuation: attempt {} continued {} at fidelity {}{}",
            continuation.attempt,
            continuation.from,
            continuation.achieved,
            continuation
                .package
                .as_deref()
                .map_or(String::new(), |p| format!(" with package {p}"))
        ));
    }
    for note in &inspection.notes {
        lines.push(format!(
            "note at revision {}: {}",
            note.revision,
            serde_json::to_string(&note.note).unwrap_or_default()
        ));
    }
    lines.extend(provider_lines(inspection));
    lines
}

/// What an inspection shows of provider operations: each with what it
/// acts on and how it ended, what blocks a replacement, and what may remain.
fn provider_lines(inspection: &fabric_client::api::Inspection) -> Vec<String> {
    let mut lines = Vec::new();
    for op in &inspection.provider_operations {
        lines.push(format!(
            "provider operation {}: {} {} {} ({}){}",
            op.operation,
            op.profile,
            op.action,
            op.effect,
            op.status,
            op.locator
                .as_deref()
                .map_or(String::new(), |l| format!(" at {l}"))
        ));
        if let Some(cleans) = op.cleans {
            lines.push(format!("  cleans up after {cleans}"));
        }
        if let Some(target) = &op.target {
            lines.push(format!("  sent to {target}"));
        }
        if let Some(searched) = &op.searched {
            lines.push(format!("  searched {searched}"));
        }
        if let Some(reason) = &op.abandon_reason {
            lines.push(format!("  abandoned: {reason}"));
        }
    }
    for blocker in &inspection.blockers {
        lines.push(format!(
            "blocks a replacement: {} {} ({})",
            blocker.kind, blocker.operation, blocker.status
        ));
    }
    for residual in &inspection.residuals {
        lines.push(format!(
            "may remain: the resource of {} ({}){}",
            residual.creating,
            residual.status,
            match (&residual.locator, &residual.searched) {
                (Some(locator), _) => format!(" at {locator}"),
                (None, Some(searched)) => format!(", not found in {searched}"),
                (None, None) => String::new(),
            }
        ));
    }
    lines
}

#[cfg(test)]
mod tests {
    use fabric_client::api::Outcome;

    use super::*;

    /// A goal, a reason, a decision, a note or an ACP harness's arguments
    /// are in the words of the node that wrote the record, a paired peer
    /// included, and `job status`, `job ls` and `job log` print them. An
    /// ANSI or OSC sequence, a C1 control or a line break among them must
    /// print as visible escapes, never reach the terminal (Codex review of
    /// #8, issue #23). The lines escape where they are written
    /// (`write_lines`), as every line the CLI prints does (review of PR
    /// #27).
    #[test]
    fn ledger_text_prints_with_its_control_characters_escaped() {
        use fabric_client::api::{JobList, JobLog, JobSummary, LogRecord, Standing};
        use fabric_core::harness::{HarnessKind, ProgramName};
        use fabric_core::id::{Epoch, EventId, JobId, NodeId};

        let hostile = "fix\u{1b}]0;owned\u{7}\u{1b}[2J\u{9b}31m\r\nowner: forged";
        let escaped = r"fix\u{1b}]0;owned\u{7}\u{1b}[2J\u{9b}31m\r\nowner: forged";
        let job = JobId::from_bytes([1; 16]);
        let node = NodeId::from_bytes([2; 32]);
        let harness = HarnessKind::Acp {
            program: ProgramName::parse("agent").unwrap(),
            args: vec![hostile.to_owned()],
        };
        let status = JobStatus {
            job,
            node,
            goal: hostile.to_owned(),
            harness: harness.clone(),
            owner: node,
            epoch: Epoch::FIRST,
            view: View::Owner,
            snapshot: None,
            workspace: None,
            workspace_unreadable: None,
            process: Process::NotRunning,
            records: 5,
            no_copy_on: Vec::new(),
        };
        let list = JobList {
            jobs: vec![JobSummary {
                job,
                standing: Standing::Owner,
                epoch: Epoch::FIRST,
                goal: hostile.to_owned(),
            }],
            closed: Vec::new(),
            left_out: 0,
        };
        let record = |event| LogRecord {
            id: EventId::from_bytes([3; 16]),
            epoch: Epoch::FIRST,
            at: 0,
            event,
        };
        let log = JobLog {
            left_out: 0,
            records: vec![
                record(LedgerEvent::Created {
                    created_by: node,
                    harness: harness.clone(),
                    goal: hostile.to_owned(),
                }),
                record(LedgerEvent::Resumed {
                    node,
                    snapshot: None,
                    harness,
                }),
                record(LedgerEvent::Stolen {
                    by: node,
                    from: node,
                    reason: hostile.to_owned(),
                }),
                record(LedgerEvent::DecisionRecorded {
                    text: hostile.to_owned(),
                }),
                record(LedgerEvent::Note {
                    text: hostile.to_owned(),
                }),
            ],
        };
        for (answer, holding) in [
            (Reply::JobStatus(Box::new(status)), 2),
            (Reply::JobList(list), 1),
            (Reply::JobLog(log), 5),
        ] {
            let mut printed = Vec::new();
            crate::write_lines(&mut printed, &reply(&answer)).unwrap();
            let printed = String::from_utf8(printed).unwrap();
            let lines: Vec<&str> = printed.lines().collect();
            assert!(
                lines.iter().all(|line| !line.chars().any(char::is_control)),
                "{lines:?}"
            );
            assert_eq!(
                lines.iter().filter(|line| line.contains(escaped)).count(),
                holding,
                "{lines:?}"
            );
        }
    }

    fn row(fact: &str, outcome: Outcome) -> PreflightRow {
        PreflightRow {
            fact: fact.to_owned(),
            here: None,
            peer: None,
            outcome,
            note: String::new(),
        }
    }

    /// `doctor --peer --job` fails as the move it previews would, with the
    /// sentence the move's own refusal has: a node reports the paths a
    /// peer can neither use nor make again, and before the client API it
    /// refused with them itself, exit 84. A row that stops the move comes
    /// first, as in a move.
    #[test]
    fn doctor_fails_on_a_refused_path_as_the_move_would() {
        let carry = CarryReport {
            refused: vec!["node_modules".to_owned(), "a/node_modules".to_owned()],
            refused_more: 3,
            ..CarryReport::default()
        };
        let waived =
            "; `fabric job move` and `fabric job resume` take --force to waive what can be waived";
        assert_eq!(
            refused_move(&[row("os", Outcome::Warn)], Some(&carry)),
            Some(format!(
                "the preflight refused the move: the target can neither use nor rebuild node_modules, a/node_modules and 3 more{waived}"
            ))
        );
        assert_eq!(
            refused_move(&[row("claude", Outcome::Refuse)], Some(&carry)),
            Some(format!("the preflight refused the move: claude{waived}"))
        );
        assert_eq!(
            refused_move(&[row("os", Outcome::Warn)], Some(&CarryReport::default())),
            None
        );
        assert_eq!(refused_move(&[row("os", Outcome::Warn)], None), None);
    }
}

/// A reply as a command prints it in words: the result, for standard
/// output, and the notes around it, for standard error.
pub(crate) struct Answer {
    pub(crate) result: Vec<String>,
    pub(crate) notes: Vec<String>,
}

/// Splits a reply's lines into the result and the notes
/// (docs/cli-contract.md, Streams): a read prints its data, a change
/// prints the bare identifier of what it changed or made, and a hint, a
/// count of left-out rows or a sentence about the change is a note. `job`
/// is the job the request named, for a change whose reply does not.
pub(crate) fn answer(reply: &Reply, job: Option<JobId>) -> Answer {
    let mut lines = self::reply(reply);
    let id = |text: String, notes| Answer {
        result: vec![text],
        notes,
    };
    // The first line, when the reply printed a cut or an empty-list hint first.
    let first_is_note = match reply {
        Reply::NodeList(list) => list.left_out > 0 || list.peers.is_empty(),
        Reply::JobList(list) => {
            list.left_out > 0 || (list.jobs.is_empty() && list.closed.is_empty())
        }
        Reply::JobLog(log) => log.left_out > 0,
        _ => false,
    };
    match reply {
        Reply::Gc(report) => {
            let (result, notes) = gc_lines(report);
            Answer { result, notes }
        }
        Reply::NodeId(identity) => id(identity.node.to_string(), lines.split_off(1)),
        Reply::NodeAdd(paired) | Reply::NodeJoin(paired) => id(paired.node.to_string(), lines),
        Reply::NodeRemove(gone) => id(gone.node.to_string(), lines),
        Reply::NodeClose(closed) => id(closed.listen.to_string(), lines),
        Reply::NodeTunnel(tunnel) => id(tunnel.addr.clone(), lines),
        Reply::NodeStop(stopping) => id(stopping.node.to_string(), lines),
        Reply::JobNew(created) => id(created.job.to_string(), lines.split_off(1)),
        Reply::ManagedCreate(operation)
        | Reply::ManagedCancel(operation)
        | Reply::ManagedSubmit(operation)
        | Reply::ManagedConsumerAdmit(operation)
        | Reply::ManagedNote(operation)
        | Reply::ManagedRegister(operation)
        | Reply::ManagedCheckpoint(operation)
        | Reply::ManagedContinue(operation)
        | Reply::ManagedSupersede(operation)
        | Reply::ManagedRecover(operation) => {
            id(operation.job.job.to_string(), lines.split_off(1))
        }
        Reply::ManagedImport(imported) => id(imported.snapshot.to_string(), lines),
        Reply::ManagedConsumerPlan | Reply::FacadeRevoke(_) => Answer {
            result: Vec::new(),
            notes: lines,
        },
        Reply::ManagedReviewApprove(approval) => id(approval.approval.to_string(), lines),
        Reply::ManagedReviewPreview(review) => id(review.directory.to_string(), lines),
        Reply::JobExport(exported) => id(exported.snapshot.to_string(), lines),
        Reply::JobExportPsf(exported) => id(exported.digest.clone(), lines),
        Reply::JobSuspend(suspended) => suspend(suspended, job),
        Reply::JobMove(_)
        | Reply::JobSteal(_)
        | Reply::JobDecide(_)
        | Reply::JobRepair(_) => Answer {
            result: job.map(|job| vec![job.to_string()]).unwrap_or_default(),
            notes: lines,
        },
        Reply::NodeList(_) | Reply::JobList(_) | Reply::JobLog(_)
            if first_is_note && !lines.is_empty() =>
        {
            let rest = lines.split_off(1);
            Answer {
                result: rest,
                notes: lines,
            }
        }
        // A read prints its data. No arm catches the rest, so a reply
        // added later fails to compile until it says which kind it is.
        Reply::ManagedSubmitGroup { .. }
        | Reply::ManagedReviewDiff { .. }
        | Reply::ManagedReviewBatchDiff { .. }
        | Reply::NodeList(_)
        | Reply::NodePing(_)
        | Reply::NodeInvite(_)
        | Reply::Backup(_)
        | Reply::Takeover(_)
        | Reply::JobList(_)
        | Reply::JobStatus(_)
        | Reply::JobLog(_)
        | Reply::Doctor { .. }
        | Reply::ManagedStatus(_)
        | Reply::ManagedList(_)
        | Reply::ManagedInspect(_)
        | Reply::ManagedWait(_)
        | Reply::ManagedDrain(_)
        | Reply::ManagedPlacementPlan(_)
        | Reply::Inspect(_)
        | Reply::AuditExport(_)
        // A mint's result is the token and its bearer, shown this once;
        // a facade answer is the authority's JSON, which is the contract.
        | Reply::FacadeMint(_)
        | Reply::FacadeCall(_)
        // A launch's own replies: `job run` and `job resume` hand
        // standard output to the harness and never answer with these.
        | Reply::JobRun(_)
        | Reply::JobResume(_)
        | Reply::HarnessStarted(_)
        | Reply::HarnessSession(_)
        | Reply::HarnessExited
        | Reply::LaunchCheck => Answer {
            result: lines,
            notes: Vec::new(),
        },
    }
}

/// Prints the job, and what happens next when a machine has no copy yet.
fn suspend(suspended: &Suspended, job: Option<JobId>) -> Answer {
    let missing = job.filter(|_| !suspended.no_copy_on.is_empty());
    let keeps_trying = missing.map(|job| {
        format!(
            "this node keeps trying while this machine is awake; `fabric job status {job}` names each machine until its copy is there"
        )
    });
    Answer {
        result: job.map(|job| vec![job.to_string()]).unwrap_or_default(),
        notes: keeps_trying.into_iter().collect(),
    }
}

/// A reply as the one JSON document of `--json` (docs/cli-contract.md,
/// JSON): the client API's own fields, keyed by the noun, with the
/// outcome of a change. `job` is the job the request named.
pub(crate) fn document(reply: &Reply, job: Option<JobId>) -> Value {
    let mut fields = serde_json::to_value(reply).unwrap_or_default();
    if let Some(object) = fields.as_object_mut() {
        object.remove("kind");
    }
    let with_job = |mut fields: Value| {
        if let (Some(object), Some(job)) = (fields.as_object_mut(), job) {
            object.insert("job".to_owned(), Value::from(job.to_string()));
        }
        fields
    };
    match reply {
        Reply::NodeId(_) | Reply::NodePing(_) => json!({ "node": fields }),
        Reply::NodeInvite(_) => json!({ "invite": fields }),
        Reply::NodeJoin(_) => json!({ "node": fields, "outcome": "joined" }),
        Reply::NodeRemove(_) => json!({ "node": fields, "outcome": "removed" }),
        Reply::NodeClose(_) => json!({ "node": fields, "outcome": "closed" }),
        Reply::NodeTunnel(_) => json!({ "tunnel": fields }),
        Reply::NodeStop(_) => json!({ "node": fields, "outcome": "stopping" }),
        Reply::Backup(_) => json!({ "backup": fields }),
        Reply::Takeover(_) => json!({ "takeover": fields, "outcome": "taken_over" }),
        Reply::NodeAdd(_) => json!({ "node": fields, "outcome": "added" }),
        Reply::JobNew(_) => json!({ "job": fields, "outcome": "created" }),
        Reply::JobStatus(_) | Reply::ManagedStatus(_) | Reply::ManagedInspect(_) => {
            json!({ "job": fields })
        }
        Reply::ManagedDrain(_) => json!({ "drain": fields }),
        Reply::ManagedPlacementPlan(_) => json!({ "placement_plan": fields }),
        Reply::JobSuspend(_) => json!({ "job": with_job(fields), "outcome": "suspended" }),
        Reply::JobMove(_) => json!({ "job": with_job(fields), "outcome": "moved" }),
        Reply::JobSteal(_) => json!({ "job": with_job(fields), "outcome": "stolen" }),
        Reply::JobDecide(_) => json!({ "job": with_job(fields), "outcome": "recorded" }),
        Reply::JobRepair(_) => json!({ "job": with_job(fields), "outcome": "repaired" }),
        Reply::JobExport(_) => json!({ "snapshot": with_job(fields), "outcome": "exported" }),
        Reply::JobExportPsf(_) => json!({ "container": with_job(fields), "outcome": "exported" }),
        // The report's own fields are keyed by their nouns (`live`,
        // `residuals`, `kept`); a dry run is a read and has no outcome,
        // with the lists below, and so is a removal that left a residual
        // it listed, whose failure carries the report as its data.
        Reply::Gc(report) if report.removing && report.residuals.iter().all(|r| r.state == "removed") => {
            let mut fields = fields;
            if let Some(object) = fields.as_object_mut() {
                object.insert("outcome".to_owned(), Value::from("removed"));
            }
            fields
        }
        Reply::ManagedCreate(operation)
        | Reply::ManagedCancel(operation)
        | Reply::ManagedSubmit(operation)
        | Reply::ManagedConsumerAdmit(operation)
        | Reply::ManagedNote(operation)
        | Reply::ManagedRegister(operation)
        | Reply::ManagedCheckpoint(operation)
        | Reply::ManagedContinue(operation)
        | Reply::ManagedSupersede(operation)
        | Reply::ManagedRecover(operation) => {
            let outcome = match (reply, operation.replayed) {
                (_, true) => "unchanged",
                (Reply::ManagedCreate(_) | Reply::ManagedSubmit(_) | Reply::ManagedConsumerAdmit(_), false) => "created",
                (Reply::ManagedCancel(_), false) => "canceled",
                (Reply::ManagedNote(_), false) => "recorded",
                (Reply::ManagedRegister(_), false) => "registered",
                _ => "requested",
            };
            json!({ "operation": fields, "outcome": outcome })
        }
        Reply::ManagedSubmitGroup { jobs } => json!({ "jobs": jobs }),
        Reply::ManagedConsumerPlan => json!({ "outcome": "reserved" }),
        Reply::ManagedReviewPreview(_) => json!({ "preview": fields }),
        Reply::ManagedReviewDiff { .. } | Reply::ManagedReviewBatchDiff { .. } => json!({ "diff": fields }),
        Reply::ManagedReviewApprove(approval) => json!({
            "approval": fields,
            "outcome": if approval.replayed { "unchanged" } else { "approved" },
        }),
        Reply::ManagedImport(_) => json!({ "snapshot": fields, "outcome": "imported" }),
        Reply::FacadeMint(_) => json!({ "token": fields, "outcome": "minted" }),
        Reply::FacadeRevoke(revoked) => json!({
            "token": fields,
            "outcome": if revoked.revoked { "revoked" } else { "unchanged" },
        }),
        // The authority's message as it wrote it (docs/facade-protocol.md).
        Reply::FacadeCall(envelope) => envelope.message.clone(),
        // The inspect schema of docs/observability.md, under one key.
        Reply::Inspect(_) => json!({ "inspection": fields }),
        // A list's fields are already keyed by its noun, and a doctor's
        // report is its own. No arm catches the rest, so a reply added
        // later fails to compile until it names its noun and outcome.
        Reply::NodeList(_)
        | Reply::JobList(_)
        | Reply::JobLog(_)
        | Reply::ManagedList(_)
        | Reply::Gc(_)
        | Reply::AuditExport(_)
        | Reply::Doctor { .. }
        // A launch's own replies, which no `--json` command answers with.
        | Reply::JobRun(_)
        | Reply::JobResume(_)
        | Reply::HarnessStarted(_)
        | Reply::HarnessSession(_)
        | Reply::HarnessExited
        | Reply::ManagedWait(_)
        | Reply::LaunchCheck => fields,
    }
}

#[cfg(test)]
mod contract_tests {
    use fabric_client::api::{JobCreated, JobList, Reply};
    use fabric_core::harness::HarnessKind;
    use fabric_core::id::{Epoch, JobId};

    use super::{answer, document};

    fn created() -> (JobId, Reply) {
        let job: JobId = "01JABCDEFGHJKMNPQRSTVWXYZ0".parse().unwrap();
        let reply = Reply::JobNew(JobCreated {
            job,
            root: "/home/u/fabric/jobs/x/work".into(),
            repo: "/home/u/repo".into(),
            harness: HarnessKind::Codex,
            epoch: Epoch::FIRST,
        });
        (job, reply)
    }

    /// A change prints its bare id on stdout and its sentences as notes,
    /// so `id=$(fabric job new ...)` holds the id alone.
    #[test]
    fn a_change_answers_with_its_bare_id() {
        let (job, reply) = created();
        let said = answer(&reply, None);
        assert_eq!(said.result, vec![job.to_string()]);
        assert_eq!(said.notes.len(), 2);
        let doc = document(&reply, None);
        assert_eq!(doc["outcome"], "created");
        assert_eq!(doc["job"]["job"], job.to_string());
    }

    /// An empty list is no result at all, with its hint as a note.
    #[test]
    fn an_empty_list_prints_nothing_but_its_hint() {
        let reply = Reply::JobList(JobList {
            jobs: Vec::new(),
            closed: Vec::new(),
            left_out: 0,
        });
        let said = answer(&reply, None);
        assert!(said.result.is_empty());
        assert_eq!(said.notes.len(), 1);
        assert_eq!(document(&reply, None)["jobs"], serde_json::json!([]));
    }

    /// A gc report prints one row per residual on standard output and what
    /// it keeps as notes; a dry run is a read with no outcome, a removal a
    /// change with `removed`.
    #[test]
    fn a_gc_report_prints_its_residuals_as_rows_and_the_rest_as_notes() {
        use fabric_client::api::{GcKept, GcLabel, GcReport, GcResidual};
        let job: JobId = "01JABCDEFGHJKMNPQRSTVWXYZ0".parse().unwrap();
        let label = GcLabel {
            job,
            epoch: Some(Epoch::FIRST),
            node: None,
            task: None,
            attempt: None,
            generation: None,
        };
        let report = |removing: bool| {
            Reply::Gc(GcReport {
                removing,
                live: Vec::new(),
                residuals: vec![GcResidual {
                    kind: "harness_state_next".into(),
                    path: Some("/s/jobs/x/harness-state.next".into()),
                    pid: None,
                    operation: None,
                    locator: None,
                    label: label.clone(),
                    state: if removing { "removed" } else { "found" }.into(),
                    detail: None,
                }],
                kept: vec![GcKept {
                    kind: "departed_copy".into(),
                    path: Some("/h/departed/1".into()),
                    operation: None,
                    label: Some(label.clone()),
                    reason: "preserved".into(),
                }],
            })
        };
        let said = answer(&report(false), None);
        assert_eq!(
            said.result,
            vec![format!(
                "harness_state_next found /s/jobs/x/harness-state.next job {job} epoch 1"
            )]
        );
        assert!(
            said.notes[0].starts_with("kept departed_copy /h/departed/1"),
            "{:?}",
            said.notes
        );
        assert!(said.notes.iter().any(|n| n.contains("fabric gc --yes")));
        let doc = document(&report(false), None);
        assert!(doc.get("outcome").is_none(), "{doc}");
        assert_eq!(doc["residuals"][0]["kind"], "harness_state_next");
        assert_eq!(document(&report(true), None)["outcome"], "removed");
        // A removal that left a residual is no change done: the failure
        // carries this document as its data, with no outcome.
        let mut incomplete = report(true);
        if let Reply::Gc(report) = &mut incomplete {
            "approval_required".clone_into(&mut report.residuals[0].state);
        }
        let doc = document(&incomplete, None);
        assert!(doc.get("outcome").is_none(), "{doc}");
    }
}
