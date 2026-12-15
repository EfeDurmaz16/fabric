//! Owner-only decisions use this node's control socket and private state.
use std::{path::Path, process::ExitCode};

use anyhow::{Result, ensure};
use fabric_client::Client;
use fabric_core::id::JobId;
use fabric_core::managed::launch::AgentDecision;
use fabric_core::managed::{AttemptId, Generation, GrantToken};

use crate::{Notes, contract};

#[derive(Debug, clap::Args)]
#[command(group(clap::ArgGroup::new("decision").required(true).args(["deny", "allow_once"])))]
pub(crate) struct Args {
    /// The managed job.
    job: JobId,
    /// The running primary attempt from managed inspect.
    #[arg(long)]
    attempt: AttemptId,
    /// The generation of that grant.
    #[arg(long)]
    generation: Generation,
    /// The exact pending request ID (32 lowercase hex characters).
    #[arg(long, value_parser = request_id)]
    request: String,
    /// Reject this request.
    #[arg(long)]
    deny: bool,
    /// Allow this request once, after reviewing the proposed action.
    #[arg(long)]
    allow_once: bool,
}

fn request_id(value: &str) -> Result<String, &'static str> {
    if value.len() == 32
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        Ok(value.to_owned())
    } else {
        Err("expected 32 lowercase hexadecimal characters")
    }
}

pub(crate) async fn run(
    client: &Client,
    root: &Path,
    args: Args,
    run: &contract::Run,
) -> Result<ExitCode> {
    ensure!(
        args.deny != args.allow_once,
        "choose --deny or --allow-once"
    );
    let token = GrantToken {
        job: args.job,
        attempt: args.attempt,
        generation: args.generation,
    };
    let decision = AgentDecision {
        request: args.request,
        allow: args.allow_once,
    };
    let inspected = client.managed_inspect(token.job, |_| {}).await?;
    fabricd::record_agent_decision(root, &inspected.job, token, &decision)?;
    if run.modes.json {
        let action = if decision.allow { "allow_once" } else { "deny" };
        contract::print_document(
            run.modes,
            &serde_json::json!({
                "outcome": "recorded",
                "permission": {
                    "job": token.job.to_string(),
                    "attempt": token.attempt.to_string(),
                    "generation": token.generation.to_string(),
                    "request": decision.request,
                    "decision": action,
                },
            }),
        )?;
    } else {
        Notes::Stdout.print(&[decision.request])?;
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    #[test]
    fn permission_requires_one_choice_and_a_canonical_nonce() {
        let parses = |id: &str, flags: &[&str]| {
            let base = [
                "fabric",
                "managed",
                "permission",
                "01JABCDEFGHJKMNPQRSTVWXYZ0",
                "--attempt",
                "01JABCDEFGHJKMNPQRSTVWXYZ1",
                "--generation",
                "1",
                "--request",
                id,
            ];
            crate::Cli::try_parse_from(base.into_iter().chain(flags.iter().copied())).is_ok()
        };
        let nonce = "af".repeat(16);
        assert!(parses(&nonce, &["--deny"]));
        assert!(parses(&nonce, &["--allow-once"]));
        assert!(!parses(&nonce, &[]));
        assert!(!parses(&nonce, &["--allow-once", "--deny"]));
        for bad in ["../outside", "1", &nonce.to_uppercase(), &"x".repeat(32)] {
            assert!(!parses(bad, &["--allow-once"]));
        }
    }
}
