mod host;

use nanocode::{
    Claude, ClaudeClient, ClaudeModel, FunctionHandler, FunctionTool, Nanocode, PromptRequest,
    Thinking, Tools, gates,
};
use nanocode_hands::{HandHost, HandRef, HostFuture, StepOutcome};
use nanocode_tool_contracts::ToolContext;
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

type DemoResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

struct Native {
    host: host::Host,
    completed: AtomicBool,
}

impl FunctionHandler for Native {
    fn call<'a>(
        &'a self,
        name: &'a str,
        input: Value,
        context: ToolContext<'a>,
    ) -> HostFuture<'a, Result<Value, String>> {
        Box::pin(async move {
            let outcome = self
                .host
                .run(
                    context.session_id(),
                    context.call_id(),
                    &HandRef::Hosted,
                    name,
                    input,
                    context,
                )
                .await;
            match outcome {
                StepOutcome::Done { output, .. } if output.success => {
                    self.completed.store(true, Ordering::Release);
                    Ok(output.structured_result())
                }
                _ => Err("Hosted step failed".into()),
            }
        })
    }
}

async fn run() -> DemoResult<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let [home, session, port] = args.as_slice() else {
        return Err("expected STORE SESSION|- PORT".into());
    };
    let port: u16 = port.parse()?;
    let (phase, prompt, turns) = match (std::env::var("HAND_PHASE")?.as_str(), session.as_str()) {
        ("a", "-") => ("a", "Use native to build the answer module.", 1),
        ("b", id) if !id.is_empty() && id != "-" => {
            ("b", "Use native to verify the restored module.", 2)
        }
        _ => return Err("invalid phase and session".into()),
    };
    let native = Arc::new(Native {
        host: host::Host::new(),
        completed: AtomicBool::new(false),
    });
    let tools = Tools::builder()
        .without_defaults()
        .tool(FunctionTool::new(
            "native",
            "Run the fixed step on the hosted Hand.",
            json!({"type":"object","properties":{},"additionalProperties":false}),
            native.clone(),
        ))
        .build()?;

    let (store, logs) = gates::gate_sessions(
        gates::home_gates(Path::new(home)).await?,
        Arc::new(gates::ClaudeExtract::new(Vec::new())),
    );
    let store = nanocode::session_store(store)?;
    let runtime = Nanocode::builder()
        .claude(ClaudeClient::with_api_key(
            format!("http://127.0.0.1:{port}/messages"),
            "fixture-key",
        ))
        .tools(tools)
        .without_cua()
        .runner_management(false)
        .thinking(Thinking::Low)
        .durability(store.clone())
        .gate_turns(Arc::clone(logs.facts()))
        .build_async()
        .await?;

    let outcome: DemoResult<()> = async {
        let (agent, mut events) = if phase == "a" {
            runtime
                .spawn()
                .backend::<Claude>()
                .model(ClaudeModel::Haiku55)
                .build()
                .await?
        } else {
            let restored = runtime.open_session(session).await?;
            if restored.0.session_id() != session
                || restored.0.harness_family().as_str() != "claude"
            {
                return Err("restored session identity mismatch".into());
            }
            restored
        };
        eprintln!("session {}", agent.session_id());
        let request = PromptRequest::new(prompt).request_id(phase);
        let mut result = std::pin::pin!(agent.prompt(request).await?.result());
        let response = loop {
            nanocode_sync::select! {
                Some(_) = events.recv() => {},
                result = &mut result => break result?,
            }
        };
        if response.final_message().trim().is_empty() || !native.completed.load(Ordering::Acquire) {
            return Err("turn failed to complete the hosted step".into());
        }
        agent.flush().await?;
        let saved = store.load(agent.session_id()).await?;
        if saved.turns.len() != turns {
            return Err("unexpected durable turn count".into());
        }
        eprintln!("persisted {turns} turns");
        native
            .host
            .release(agent.session_id(), &HandRef::Hosted)
            .await
            .map_err(|_| "Hand release failed")?;
        Ok(())
    }
    .await;
    let shutdown = runtime.shutdown().await;
    outcome?;
    shutdown?;
    Ok(())
}

fn main() -> DemoResult<()> {
    nanocode_executor::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(run())
}
