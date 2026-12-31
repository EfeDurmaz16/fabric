//! `fabric stop`: end this machine's node.
use std::io::ErrorKind;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::Result;
use fabric_client::api::RefusalKind;
use fabric_client::{Client, ClientError};
use fabricd::error::NodeError;
use fabricd::paths::StateDir;
use serde_json::json;

use crate::{Notes, Refused, contract};

/// How long a node may take to end once it said it will.
const WAIT: Duration = Duration::from_secs(20);

#[derive(Debug, clap::Args)]
pub(crate) struct Args {
    /// Stop even if jobs run here. Their agents are ended.
    #[arg(long)]
    force: bool,
}

/// Asks the node to end itself. No pid is signalled: the saved one can
/// belong to another program by now.
pub(crate) async fn run(
    client: &Client,
    state: &StateDir,
    args: &Args,
    run: &contract::Run,
) -> Result<ExitCode> {
    let node = match client.node_stop(args.force, |_| {}).await {
        Ok(stopping) => Some(stopping.node),
        Err(ClientError::NoDaemon { source, .. })
            if matches!(
                source.kind(),
                ErrorKind::NotFound | ErrorKind::ConnectionRefused
            ) =>
        {
            None
        }
        Err(ClientError::Unsupported { .. }) => {
            return Err(Refused::local(
                RefusalKind::Failed,
                "incompatible_node",
                "The running node is of an earlier Fabric, which cannot be told to stop. End its fabric serve process yourself once; after that, fabric stop works.".to_owned(),
            )
            .into());
        }
        Err(error) => return Err(Refused::from_client(error)),
    };
    // A second forced stop finishes a first one that was cut short.
    let left = if state.root().is_dir() && (node.is_some() || args.force) {
        Some(clean_up(state).await?)
    } else {
        None
    };
    let machines = if node.is_some() {
        fabricd::ssh_machines(state)
    } else {
        Vec::new()
    };
    let (ended, unfinished) = left.map_or((0, 0), |left| (left.ended, left.unfinished));
    if run.modes.json {
        contract::print_document(
            run.modes,
            &json!({
                "stopped": node.is_some(), "node": node.map(|node| node.to_string()),
                "ended_agents": ended, "unfinished": unfinished,
                "ssh_machines": machines,
            }),
        )?;
        return Ok(ExitCode::SUCCESS);
    }
    let mut lines = vec![match node {
        Some(_) => "Stopped this machine's node. Start it again with fabric init.".to_owned(),
        None => "No node runs on this machine.".to_owned(),
    }];
    if unfinished > 0 {
        let jobs = if unfinished == 1 {
            "job waits"
        } else {
            "jobs wait"
        };
        lines.push(format!(
            "{unfinished} unfinished {jobs}. fabric init --resume starts the node and goes on with that work."
        ));
    }
    if !machines.is_empty() {
        lines.push(format!(
            "The SSH connection to {} ended too, and comes back with fabric init. Fabric and its jobs there go on.",
            machines.join(", ")
        ));
    }
    if node.is_some() && crate::login::entry(state.root()).is_some() {
        lines.push(
            "It starts again at your next login. To change that, run fabric init --at-login off."
                .to_owned(),
        );
    }
    Notes::Stdout.print(&lines)?;
    Ok(ExitCode::SUCCESS)
}

async fn clean_up(state: &StateDir) -> Result<fabricd::Left> {
    fabricd::clean_up_after_stop(state, WAIT)
        .await
        .map_err(|error| match error {
            NodeError::AlreadyRunning(_) => Refused::local(
                RefusalKind::Failed,
                "still_running",
                "A Fabric node still holds this machine's Fabric home: the one that was told to stop, or one that started since. Run fabric node id to see whether it answers.".to_owned(),
            )
            .into(),
            other => anyhow::Error::from(other),
        })
}
