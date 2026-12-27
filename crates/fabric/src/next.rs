//! The command that comes after one that worked, as a failure names the one
//! that gets past it (docs/cli-contract.md, Errors).
//!
//! Only where the next step is a real one: a command that finished what was
//! asked for names none.

use anyhow::Result;
use fabric_client::api::Reply;
use fabric_core::id::JobId;
use serde_json::{Value, json};

use crate::contract::{self, Next, Run};
use crate::guard;

/// Adds `next` to the document of a success, in the shape a failure has,
/// after the ones it has already.
pub(crate) fn add(doc: &mut Value, next: &Next) {
    if guard::inside() {
        return;
    }
    if let Some(steps) = doc["next"].as_array_mut() {
        steps.push(next.document());
    } else {
        doc["next"] = json!([next.document()]);
    }
}

/// Tells a person the next command, on standard error.
pub(crate) fn note(run: &Run, next: &Next) -> Result<()> {
    if guard::inside() {
        return Ok(());
    }
    let [label, command] = next.lines();
    run.notes()
        .print(&[format!("{label}:"), format!("  {command}")])
}

pub(crate) fn preview_goal() -> Next {
    Next::text(
        "To see what a job would get, run this in a Git repository",
        "fabric run --goal <TEXT> --plan",
        Some("In a Git repository, with a task for an agent.".into()),
    )
}

/// The same `fabric run` without `--plan`.
pub(crate) fn submit(run: &Run) -> Next {
    Next::again_without(
        run,
        "--plan",
        "To start these jobs, run",
        "The user agrees to one agent run for each goal.",
    )
}

pub(crate) fn approve(digest: &str) -> Next {
    Next::text(
        "To start these jobs, run",
        &format!("fabric run --approve {digest}"),
        Some("The user agrees to these goals.".into()),
    )
}

pub(crate) fn watch(batch: &str) -> Next {
    Next::text(
        "To follow these jobs, run",
        &format!("fabric ps {batch} --watch"),
        None,
    )
}

pub(crate) fn compare(batch: &str) -> Next {
    Next::text(
        "To compare what they changed, run",
        &format!("fabric diff {batch}"),
        None,
    )
}

/// `selection` is `--all`, or `--job` for each job.
pub(crate) fn preview_patch(batch: &str, selection: &str) -> Next {
    Next::text(
        "To see this as one patch, run",
        &format!("fabric accept {batch} {selection}"),
        Some("In a clean checkout of the same commit.".into()),
    )
}

/// `option` is `--apply` or `--verify`; the text answer of `fabric accept`
/// already says so, so this is for its document.
pub(crate) fn use_patch(command: &str, option: &str, digest: &str) -> Next {
    let when = if option == "--apply" {
        "The user has read this patch and wants it."
    } else {
        "The code is trusted: its checks run on this machine without a sandbox."
    };
    Next::text(
        "To apply this patch, run",
        &format!("{command} {option} {digest}"),
        Some(when.into()),
    )
}

/// Beside `use_patch`, for a batch whose goals came from GitHub issues.
pub(crate) fn open_pull_request(command: &str, digest: &str) -> Next {
    Next::text(
        "To open one draft pull request with it, run",
        &format!("{command} --pr {digest}"),
        Some("The user has read this patch and wants it on GitHub.".into()),
    )
}

/// The step after an answer of the node.
pub(crate) fn after(reply: &Reply, job: Option<JobId>) -> Option<Next> {
    match reply {
        Reply::JobNew(created) => Some(Next::text(
            "To start its agent here, run",
            &format!("fabric job run {}", created.job),
            None,
        )),
        Reply::JobSuspend(_) => Some(Next::text(
            "To continue it here, run",
            &format!("fabric job resume {}", job?),
            None,
        )),
        _ => None,
    }
}

/// Prints `doc` with `next` in it.
pub(crate) fn print_document(run: &Run, mut doc: Value, next: Option<&Next>) -> Result<()> {
    if let Some(next) = next {
        add(&mut doc, next);
    }
    contract::print_document(run.modes, &doc)
}
