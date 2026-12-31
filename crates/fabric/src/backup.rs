//! `fabric backup` and `fabric takeover`: another machine keeps a copy of
//! this one's jobs, and goes on with them when a person says so (ADR 0037).
//!
//! Invariant: nothing is taken over before the person saw how old the copy
//! is, what starts again and what cannot be reached, or passed `--yes`.

use std::process::ExitCode;
use std::time::{Duration, Instant};

use anyhow::Result;
use fabric_client::api::{BackupState, ChosenBackup, KeptCopy, Reply, Takeover, TakeoverKind};
use fabric_client::{Client, ClientError};
use fabric_core::id::NodeId;
use fabric_net::names::Names;
use serde_json::json;

use crate::{Notes, Refused, contract, names, render};

/// How long `fabric backup NODE` waits for the first copy. A longer list
/// arrives after the command ends.
const FIRST_COPY: Duration = Duration::from_secs(10);
/// A copy older than this says that the two do not reach each other.
const LATE_MS: u64 = 60_000;

#[derive(Debug, clap::Args)]
pub(crate) struct BackupArgs {
    /// The paired machine that keeps the copy. Leave it out to see how the backup stands.
    #[arg(value_parser = names::node_arg)]
    node: Option<NodeId>,
    /// Keep no copy on another machine any more.
    #[arg(long, conflicts_with = "node")]
    off: bool,
}

#[derive(Debug, clap::Args)]
pub(crate) struct TakeoverArgs {
    /// Take over without asking.
    #[arg(long)]
    yes: bool,
}

pub(crate) async fn backup(
    client: &Client,
    args: &BackupArgs,
    run: &contract::Run,
) -> Result<ExitCode> {
    let mut state = client
        .backup(args.node, args.off, |_| {})
        .await
        .map_err(Refused::from_client)?;
    if args.node.is_some() {
        let until = Instant::now() + FIRST_COPY;
        while Instant::now() < until && !copied(&state) {
            tokio::time::sleep(Duration::from_millis(200)).await;
            let now = client
                .backup(None, false, |_| {})
                .await
                .map_err(Refused::from_client)?;
            // Only the first answer says what the backup cannot reach.
            let unreached = state.backup.take().map(|backup| backup.cannot_reach);
            state = now;
            if let (Some(backup), Some(unreached)) = (state.backup.as_mut(), unreached) {
                backup.cannot_reach = unreached;
            }
        }
    }
    let reply = Reply::Backup(state);
    if run.modes.json {
        contract::print_document(run.modes, &render::document(&reply, None))?;
    } else {
        Notes::Stdout.print(&render::reply(&reply))?;
    }
    Ok(ExitCode::SUCCESS)
}

fn copied(state: &BackupState) -> bool {
    state
        .backup
        .as_ref()
        .is_none_or(|backup| backup.copied_at_ms.is_some())
}

pub(crate) async fn takeover(
    client: &Client,
    args: &TakeoverArgs,
    run: &contract::Run,
) -> Result<ExitCode> {
    let plan = client
        .takeover(None, |_| {})
        .await
        .map_err(Refused::from_client)?;
    let lines = takeover_lines(&plan);
    run.notes().print(&lines)?;
    if !args.yes
        && !contract::consent(
            run,
            "Manage these jobs from this machine now? [y/N]",
            "Nothing changed. fabric takeover needs a yes to manage these jobs from this machine.",
            || json!({ "plan": plan }),
        )?
    {
        Notes::Stderr.print(&["Nothing changed."])?;
        return Ok(ExitCode::from(1));
    }
    let done = client
        .takeover(Some(plan.how), |_| {})
        .await
        .map_err(Refused::from_client)?;
    let reply = Reply::Takeover(done);
    if run.modes.json {
        contract::print_document(run.modes, &render::document(&reply, None))?;
    } else {
        Notes::Stdout.print(&render::reply(&reply))?;
    }
    Ok(ExitCode::SUCCESS)
}

/// What `fabric ps` says about the backup: `None` where there is nothing to
/// say, and where the node is of a Fabric without one.
pub(crate) async fn line(client: &Client, run: &contract::Run) -> Result<Option<String>> {
    if run.modes.json {
        return Ok(None);
    }
    let state = match client.backup(None, false, |_| {}).await {
        Ok(state) => state,
        Err(ClientError::Unsupported { .. }) => return Ok(None),
        Err(error) => return Err(Refused::from_client(error)),
    };
    if let Some(node) = state.managed_by {
        let name = known_name(node);
        return Ok(Some(format!(
            "{name} took these jobs over and manages them now."
        )));
    }
    Ok(state.backup.as_ref().map(chosen_line))
}

/// What people here call a machine.
fn named(name: Option<&str>, node: NodeId) -> String {
    name.map_or_else(|| known_name(node), str::to_owned)
}

fn known_name(node: NodeId) -> String {
    crate::home()
        .and_then(|home| crate::state_dir(&home))
        .ok()
        .and_then(|state| {
            let all = Names::of(state.root()).all();
            let found = all.iter().find(|one| one.node == node);
            found.map(|one| one.name.to_string())
        })
        .unwrap_or_else(|| node.to_string())
}

/// How old a copy is. Seconds count here, unlike in `names::ago`.
fn age(at_ms: u64) -> String {
    match names::since(at_ms) / 1000 {
        0 => "just now".to_owned(),
        1 => "1 second ago".to_owned(),
        s if s < 60 => format!("{s} seconds ago"),
        _ => names::ago(at_ms),
    }
}

fn count(n: u64, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

fn chosen_line(backup: &ChosenBackup) -> String {
    let name = named(backup.name.as_deref(), backup.node);
    let copy = match (backup.copied_at_ms, backup.heard_at_ms) {
        (Some(at), _) if names::since(at) > LATE_MS => format!(
            "copied {}. It is off, or the two do not reach each other",
            age(at)
        ),
        (Some(at), _) => format!("copied {}", age(at)),
        (None, Some(_)) => "the first copy is on its way".to_owned(),
        (None, None) => "which has not asked for a copy since this node started".to_owned(),
    };
    let missing = match backup.files_missing {
        0 => String::new(),
        n => format!(
            "; {} not there yet",
            count(n.into(), "saved result is", "saved results are")
        ),
    };
    let own = match backup.own_unfinished {
        0 => String::new(),
        n => format!(
            " It has {} of its own, and cannot take over until they end.",
            count(n, "unfinished job", "unfinished jobs")
        ),
    };
    format!("Backup: {name}, {copy}{missing}.{own}")
}

fn kept_lines(kept: &KeptCopy) -> Vec<String> {
    let name = named(kept.name.as_deref(), kept.node);
    let mut lines = vec![match kept.copied_at_ms {
        Some(at) => format!(
            "This machine keeps a copy of the jobs of {name}, copied {}. If {name} is gone, run fabric takeover here.",
            age(at)
        ),
        None => {
            format!(
                "This machine is the backup of {name}. The first copy of its jobs is not here yet."
            )
        }
    }];
    if kept.own_unfinished > 0 {
        lines.push(format!(
            "It has {} of its own, and cannot take over until they end.",
            count(kept.own_unfinished, "unfinished job", "unfinished jobs")
        ));
    }
    lines
}

pub(crate) fn state_lines(state: &BackupState) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(node) = state.managed_by {
        let name = named(None, node);
        lines.push(format!("{name} took over the jobs of this machine and manages them now. To bring them back, run fabric backup on {name} with this machine's name, and then fabric takeover here."));
    }
    if let Some(backup) = &state.backup {
        lines.push(chosen_line(backup));
        let name = named(backup.name.as_deref(), backup.node);
        if !backup.cannot_reach.is_empty() {
            let away: Vec<_> = backup.cannot_reach.iter().map(|n| known_name(*n)).collect();
            lines.push(format!(
                "{name} does not reach {}. After a takeover, jobs there would start again on other machines or wait. To pair them, run fabric invite on {name} and the line it prints on each of them.",
                away.join(", ")
            ));
        }
        lines.push(format!(
            "If this machine is gone, run fabric takeover on {name}."
        ));
    }
    if let Some(kept) = &state.keeps {
        lines.extend(kept_lines(kept));
    }
    if lines.is_empty() {
        lines.push("No other machine keeps a copy of these jobs. To choose one, run fabric backup with its name.".to_owned());
    }
    lines
}

/// What a takeover is about to do, or did.
pub(crate) fn takeover_lines(takeover: &Takeover) -> Vec<String> {
    let name = named(takeover.name.as_deref(), takeover.from);
    let mut lines = Vec::new();
    if takeover.done {
        lines.push(format!(
            "This machine manages the jobs of {name} now: {} not finished.",
            match takeover.unfinished {
                1 => "1 is".to_owned(),
                n => format!("{n} are"),
            }
        ));
        if let Some(path) = &takeover.set_aside {
            lines.push(format!(
                "The list of finished jobs this machine had before is in {path}."
            ));
        }
        if takeover.files_missing > 0 && takeover.how == TakeoverKind::Planned {
            lines.push(format!(
                "{} still only on {name}.",
                count(
                    takeover.files_missing.into(),
                    "saved result or starting point is",
                    "saved results or starting points are"
                )
            ));
        }
        lines.push(format!(
            "It has no backup yet. When {name} is back, run fabric backup with its name here."
        ));
        return lines;
    }
    match takeover.how {
        TakeoverKind::Planned => lines.push(format!(
            "{name} answers. It stops managing its jobs and gives this machine its newest list, so no job is lost."
        )),
        TakeoverKind::Lost => {
            lines.push(format!(
                "{name} does not answer. This machine goes on with its copy, taken {}. Jobs given to {name} after that are lost.",
                age(takeover.copied_at_ms)
            ));
            lines.push(format!(
                "If {name} is only cut off, it goes on with these jobs until it reaches one of your machines, and what it does until then is not used."
            ));
        }
    }
    lines.push(match (takeover.unfinished, takeover.restarting_count) {
        (0, _) => "Every job is finished.".to_owned(),
        (n, 0) => format!("{} not finished. None of them runs now.", are(n)),
        (n, running) => format!(
            "{} not finished. {} now and {}:",
            are(n),
            count(running, "runs", "run"),
            if running == 1 {
                "starts again"
            } else {
                "start again"
            }
        ),
    });
    lines.extend(
        takeover
            .restarting
            .iter()
            .map(|job| format!("  {}  {}  {}", job.job, named(None, job.node), job.goal)),
    );
    let named_here = takeover.restarting.len() as u64;
    if takeover.restarting_count > named_here {
        lines.push(format!(
            "  and {} more",
            takeover.restarting_count - named_here
        ));
    }
    if takeover.restarting_count > 0 {
        lines.push(
            "What such a job did outside its folder, like a push or a message, can happen twice."
                .to_owned(),
        );
    }
    if !takeover.unreachable.is_empty() {
        let away: Vec<_> = takeover
            .unreachable
            .iter()
            .map(|node| known_name(*node))
            .collect();
        lines.push(format!(
            "This machine does not reach {}. Jobs there start again on other machines or wait.",
            away.join(", ")
        ));
    }
    if takeover.files_missing > 0 && takeover.how == TakeoverKind::Lost {
        lines.push(format!(
            "{} not on this machine and may be lost.",
            count(
                takeover.files_missing.into(),
                "saved result or starting point is",
                "saved results or starting points are"
            )
        ));
    }
    lines
}

fn are(jobs: u64) -> String {
    count(jobs, "job is", "jobs are")
}
