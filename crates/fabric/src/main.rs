//! The Fabric CLI and the local model stand-in used by the placement demo.

use std::io::{self, BufRead, Write};
use std::process::ExitCode;

use serde_json::{Value, json};

fn main() -> ExitCode {
    // Only the temporary worker PATH has this alias of the current executable.
    if std::env::args_os().next().is_some_and(|arg| {
        std::path::Path::new(&arg).file_name() == Some("placement-demo".as_ref())
    }) {
        return match demo_agent(io::stdin().lock(), io::stdout().lock()) {
            Ok(()) => ExitCode::SUCCESS,
            Err(_) => ExitCode::FAILURE,
        };
    }
    fabric::main()
}

fn demo_agent(input: impl BufRead, mut output: impl Write) -> io::Result<()> {
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == "--version")
    {
        return writeln!(output, "placement-demo 1");
    }
    for line in input.lines() {
        let request: Value = serde_json::from_str(&line?)?;
        let Some(id) = request.get("id") else {
            continue;
        };
        let result = match request["method"].as_str() {
            Some("initialize") => json!({"protocolVersion": 1, "agentCapabilities": {}}),
            Some("session/new") => json!({"sessionId": "first"}),
            Some("session/prompt") => json!({"stopReason": "end_turn"}),
            _ => return Err(io::ErrorKind::InvalidInput.into()),
        };
        writeln!(
            output,
            "{}",
            json!({"jsonrpc": "2.0", "id": id, "result": result})
        )?;
        output.flush()?;
    }
    Ok(())
}
