//! What the `fabric` command refuses inside a Fabric job.
//!
//! An agent that a job runs has the `fabric` command on its `PATH` and the
//! node's socket within reach, so `fabric run` there would start jobs from
//! a job, each of which could start more. The node marks the environment of
//! every process it starts for a job ([`IN_JOB_ENV`]), and this module
//! refuses there every command that is not listed as one that reads or only
//! leaves a note.
//!
//! A command added later is refused until someone lists it: the match ends
//! in "refused", not in "allowed".
//!
//! This stops accidents. It is no security boundary: an agent that wants to
//! can clear the variable or talk to the socket itself (docs/agents.md).

use anyhow::Result;
use fabric_client::api::RefusalKind;
use fabric_core::env::IN_JOB_ENV;

use crate::managed::{FacadeCommand, ManagedCommand};
use crate::{Command, JobCommand, NodeCommand, Refused, codex_runner, contract, skills, workspace};

/// Refuses `command` when this process runs inside a Fabric job and the
/// command could start work, add a machine, stop the node or apply a patch.
pub(crate) fn check(command: &Command, run: &contract::Run) -> Result<()> {
    if !inside() || allowed(command) {
        return Ok(());
    }
    // The quoted command is the failure's next step (`Run::refused`).
    Err(Refused::local(
        RefusalKind::Failed,
        "inside_job",
        format!(
            "Can't use {} inside a Fabric job. Finish the work in this folder: Fabric collects it, and the person who started the job takes it from there. To see the jobs, run `fabric ps`.",
            run.path()
        ),
    )
    .into())
}

/// Whether a node started this process, or one above it, for a job.
pub(crate) fn inside() -> bool {
    std::env::var_os(IN_JOB_ENV).is_some_and(|mark| !mark.is_empty())
}

/// The commands that read, or write only a note or a copy of their own.
fn allowed(command: &Command) -> bool {
    match command {
        Command::Ps(_)
        | Command::Diff(_)
        | Command::Inspect(_)
        | Command::Audit(_)
        | Command::Doctor { .. }
        | Command::CheckpointFork(_)
        | Command::Psf(_)
        | Command::Node(NodeCommand::Id | NodeCommand::Ls | NodeCommand::Ping { .. })
        | Command::Job(
            JobCommand::Status { .. }
            | JobCommand::Ls
            | JobCommand::Log { .. }
            | JobCommand::Import { .. },
        )
        | Command::Managed(
            ManagedCommand::Status { .. }
            | ManagedCommand::Ls
            | ManagedCommand::Inspect { .. }
            | ManagedCommand::PlacementPlan { .. }
            | ManagedCommand::Note { .. },
        )
        | Command::Facade(FacadeCommand::Inspect { .. } | FacadeCommand::Watch { .. })
        | Command::CodexRunner(codex_runner::RunnerCommand::Status { .. }) => true,
        Command::Workspace(command) => !matches!(command, workspace::Command::Accept { .. }),
        Command::Init(args) => args.check,
        Command::Gc(args) => !args.yes,
        Command::Skills(command) => matches!(command, skills::Command::Add { plan: true }),
        _ => false,
    }
}
