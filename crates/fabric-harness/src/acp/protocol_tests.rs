//! Local stdio agents. No provider, credentials or network.

use std::process::Stdio;
use std::sync::Arc;

use serde_json::json;

use super::activity::Options;
use super::client::SessionUpdate;
use super::*;

fn spawn(script: &str, options: Options) -> (tokio::process::Child, AcpClient) {
    let mut child = tokio::process::Command::new("/bin/sh")
        .arg("-ec")
        .arg(script)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let client = AcpClient::attach_with(
        child.stdin.take().unwrap(),
        child.stdout.take().unwrap(),
        PermissionPolicy::Deny,
        None,
        options,
    );
    (child, client)
}

#[tokio::test]
async fn preview_replay_then_live_foreground_in_either_response_order() {
    for early in [true, false] {
        let accepted = r#"echo '{"jsonrpc":"2.0","id":3,"result":{"messageId":"user1"}}'"#;
        let script = r#"
read -r init
echo "$init" | grep -q '"protocolVersion":2'
echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":2,"capabilities":{"session":{}},"info":{"name":"fixture","version":"1"}}}'
read -r resume
echo "$resume" | grep -q '"replayFrom":{"type":"start"}'
echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"root","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"old"}}}}'
echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"root","update":{"sessionUpdate":"replay_complete"}}}'
echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"root","update":{"sessionUpdate":"state_update","state":"idle"}}}'
echo '{"jsonrpc":"2.0","id":2,"result":{}}'
read -r prompt
EARLY
echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"root","update":{"sessionUpdate":"state_update","state":"idle"}}}'
echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"root","update":{"sessionUpdate":"state_update","state":"running"}}}'
echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"root","update":{"sessionUpdate":"agent_message_chunk","messageId":"m","content":{"type":"text","text":"partial"}}}}'
echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"root","update":{"sessionUpdate":"agent_message","messageId":"m","content":[{"type":"text","text":"final"}]}}}'
echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"root","update":{"sessionUpdate":"state_update","state":"idle","background":[],"stopReason":"refusal"}}}'
LATE
"#.replace("EARLY", if early {accepted} else {""}).replace("LATE", if early {""} else {accepted});
        let (mut child, client) = spawn(
            &script,
            Options {
                preview: true,
                handler: None,
            },
        );
        let root = SessionId::parse("root").unwrap();
        assert!(client.initialize().await.unwrap().resume);
        client
            .load_session(&root, &AbsPath::parse("/tmp").unwrap())
            .await
            .unwrap();
        let (events, _feed) = TurnFeed::channel();
        client.watch_turn(&root, &events).await;
        let (answer, reason) =
            tokio::time::timeout(Duration::from_secs(5), turn(&client, &root, "go"))
                .await
                .unwrap();
        assert_eq!(reason.unwrap(), StopReason::Refusal);
        assert_eq!(answer.text, "final");
        assert!(child.wait().await.unwrap().success());
    }
}

#[tokio::test]
async fn approvals_do_not_block_reader_and_cancellation_beats_late_grant() {
    for cancelled in [true, false] {
        let script = r#"
read -r prompt
echo '{"jsonrpc":"2.0","id":5,"method":"session/request_permission","params":{"sessionId":"root","toolCall":{"toolCallId":"t","kind":"read"},"options":[{"optionId":"once","kind":"allow_once"},{"optionId":"always","kind":"allow_always"}]}}'
CANCEL
echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"root","update":{"sessionUpdate":"plan","entries":[]}}}'
read -r response
echo "$response" | grep -q 'EXPECT'
echo '{"jsonrpc":"2.0","id":1,"result":{"stopReason":"end_turn"}}'
"#.replace("CANCEL",if cancelled {r#"echo '{"jsonrpc":"2.0","method":"$/cancel_request","params":{"requestId":5}}'"#} else {""})
.replace("EXPECT",if cancelled {"cancelled"} else {"once"});
        let gate = Arc::new(tokio::sync::Notify::new());
        let signal = gate.clone();
        let (mut child, client) = spawn(
            &script,
            Options {
                preview: false,
                handler: Some(Arc::new(move |request| {
                    let signal = signal.clone();
                    Box::pin(async move {
                        signal.notified().await;
                        request.kind == "read"
                    })
                })),
            },
        );
        let session = SessionId::parse("root").unwrap();
        let exchange = async {
            let drain = async {
                assert_eq!(
                    client.next_update().await.unwrap().update["sessionUpdate"],
                    "plan"
                );
                gate.notify_one();
            };
            let (result, ()) = tokio::join!(client.prompt(&session, "go"), drain);
            assert_eq!(result.unwrap(), StopReason::EndTurn);
        };
        tokio::time::timeout(Duration::from_secs(5), exchange)
            .await
            .unwrap();
        assert!(child.wait().await.unwrap().success());
    }
}

#[tokio::test]
async fn activity_is_scoped_bounded_and_omits_content() {
    let (tx, mut feed) = TurnFeed::channel();
    let mut observer = activity::Observer::default();
    observer.begin(&SessionId::parse("root").unwrap());
    observer.events = Some(tx.clone());
    let mut send = |session: &str, update| {
        observer.observe(&SessionUpdate {
            session: SessionId::parse(session).unwrap(),
            update,
        });
    };
    send("stranger", json!({"sessionUpdate":"plan","entries":[]}));
    send(
        "root",
        json!({"sessionUpdate":"subagent_update","sessionId":"secret-child","title":"secret","state":{"state":"running"}}),
    );
    send(
        "secret-child",
        json!({"sessionUpdate":"subagent_update","sessionId":"grandchild"}),
    );
    send(
        "root",
        json!({"sessionUpdate":"subagent_update","sessionId":"grandchild","state":{"state":"idle"}}),
    );
    send(
        "secret-child",
        json!({"sessionUpdate":"tool_call","toolCallId":"secret","rawInput":"secret"}),
    );
    send(
        "root",
        json!({"sessionUpdate":"plan_update","plan":{"type":"items","planId":"secret","entries":[{"status":"completed","content":"secret"}]}}),
    );
    for n in 0..100 {
        send(
            "root",
            json!({"sessionUpdate":"subagent_update","sessionId":format!("child{n}")}),
        );
    }
    drop(observer);
    drop(tx);
    let mut items = Vec::new();
    while let Some(TurnEvent::Activity(event)) = feed.next().await {
        items.push(event);
    }
    assert_eq!(items.len(), 34);
    assert!(!format!("{items:?}").contains("secret"));
    assert_eq!(items[0].state, "running");
    assert_eq!(items[0].id.as_ref().unwrap().len(), 32);
    assert_eq!(items[1].parent, items[0].id);
    assert_eq!(items[2].parent, items[0].id);
    assert_eq!(items[2].state, "executing_tool");
    assert_eq!((items[3].completed, items[3].total), (Some(1), Some(1)));
}

#[tokio::test]
async fn preview_downgrade_repeats_initialization_with_v1_fields() {
    let script = r#"
read -r init
echo "$init" | grep -q '"protocolVersion":2'
echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{}}}'
read -r init
echo "$init" | grep -q '"protocolVersion":1'
echo "$init" | grep -q '"subagents":{}'
echo '{"jsonrpc":"2.0","id":2,"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":true}}}'
"#;
    let (mut child, client) = spawn(
        script,
        Options {
            preview: true,
            handler: None,
        },
    );
    let caps = client.initialize().await.unwrap();
    assert!(caps.load_session);
    assert!(!caps.resume);
    assert!(child.wait().await.unwrap().success());
}

#[tokio::test]
async fn only_root_idle_after_foreground_finishes_even_with_a_full_feed() {
    let mut observer = activity::Observer::default();
    observer.preview = true;
    observer.begin(&SessionId::parse("root").unwrap());
    let (tx, _feed) = TurnFeed::channel();
    observer.events = Some(tx.clone());
    let (done, mut finished) = oneshot::channel();
    observer.completion = Some(done);
    let mut send = |session: &str, update| {
        observer.observe(&SessionUpdate {
            session: SessionId::parse(session).unwrap(),
            update,
        });
    };
    send(
        "root",
        json!({"sessionUpdate":"subagent_update","sessionId":"child"}),
    );
    send(
        "root",
        json!({"sessionUpdate":"state_update","state":"requires_action"}),
    );
    send(
        "child",
        json!({"sessionUpdate":"state_update","state":"idle","stopReason":"end_turn"}),
    );
    for _ in 0..200 {
        send(
            "root",
            json!({"sessionUpdate":"state_update","state":"unknown"}),
        );
    }
    assert!(matches!(
        finished.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    send(
        "root",
        json!({"sessionUpdate":"state_update","state":"idle","background":[{"type":"terminal","terminalId":"x"}]}),
    );
    assert_eq!(finished.await.unwrap(), StopReason::Other("unknown".into()));
    assert_eq!(tx.capacity(), 1);
    tx.try_send(TurnEvent::Ended(TurnReport::default()))
        .unwrap();
}
