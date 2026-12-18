// One process owns one hosted Hand for one turn. The parent alone has cloud keys.
use nanocode_hands::{
    ChunkError, Chunks, Fetch, GetError, HandError, HandHost, HandPhase, HandRef, HandStatus,
    HostFuture, PutError, Sha256Digest, StepOutcome, Stored, receive,
};
use nanocode_sync::oneshot;
use nanocode_tool_contracts::{ToolContext, ToolOutput};
use serde_json::{Value, json};
use std::{
    io::{self, BufRead, Read, Write},
    num::NonZeroUsize,
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::Instant,
};

const PATH: &str = "answer.mjs";
const MAX: u64 = 8192;
type Call = (Value, oneshot::Sender<Value>);

// Serialize both pipes off the async runtime. Even a cancelled call consumes its
// reply. A malformed or truncated frame permanently closes this connection.
fn serve(rx: mpsc::Receiver<Call>) -> io::Result<()> {
    for (request, reply) in rx {
        writeln!(io::stdout(), "{request}")?;
        io::stdout().flush()?;
        let mut line = String::new();
        io::stdin().lock().take(65536).read_line(&mut line)?;
        if !line.ends_with('\n') {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        let _ = reply.send(serde_json::from_str(&line).map_err(io::Error::other)?);
    }
    Ok(())
}

struct Parts(std::vec::IntoIter<Vec<u8>>);

impl Chunks for Parts {
    fn next(&mut self) -> HostFuture<'_, Result<Option<Vec<u8>>, ChunkError>> {
        Box::pin(async { Ok(self.0.next()) })
    }
}

fn parts(bytes: &[u8], size: usize) -> Box<dyn Chunks> {
    Box::new(Parts(
        bytes
            .chunks(size)
            .map(<[u8]>::to_vec)
            .collect::<Vec<_>>()
            .into_iter(),
    ))
}

pub struct Host {
    phase: String,
    wire: mpsc::SyncSender<Call>,
    session: OnceLock<String>,
    claimed: AtomicBool,
    released: AtomicBool,
}

impl Host {
    pub fn new() -> Self {
        let phase = std::env::var("HAND_PHASE").expect("missing HAND_PHASE");
        assert!(matches!(phase.as_str(), "a" | "b"));
        let (wire, rx) = mpsc::sync_channel(1);
        thread::spawn(move || {
            let _ = serve(rx);
        });
        Self {
            phase,
            wire,
            session: OnceLock::new(),
            claimed: AtomicBool::new(false),
            released: AtomicBool::new(false),
        }
    }

    fn active(&self, session: &str, hand: &HandRef) -> bool {
        hand == &HandRef::Hosted
            && !self.released.load(Ordering::SeqCst)
            && self.session.get().is_some_and(|id| id == session)
    }

    async fn call(&self, session: &str, mut msg: Value) -> Option<Value> {
        msg["phase"] = Value::from(self.phase.as_str());
        msg["session"] = Value::from(session);
        let (send, recv) = oneshot::channel();
        self.wire.try_send((msg, send)).ok()?;
        let reply = recv.await.ok()?;
        (reply["ok"].as_bool() == Some(true)).then_some(reply)
    }

    async fn restore(&self, session: &str, hand: &HandRef) -> Option<()> {
        let data = self.call(session, json!({"op":"restore"})).await?;
        let text = data["text"].as_str()?.as_bytes();
        let hash = Sha256Digest::of(text);
        if text.len() > MAX as usize || data["sha256"].as_str()? != hash.to_string() {
            return None;
        }
        self.put(session, hand, PATH, parts(text, 1024), hash)
            .await
            .ok()?;
        Some(())
    }

    async fn capture(&self, session: &str, hand: &HandRef) -> Option<()> {
        let mut file = self
            .get(session, hand, PATH, NonZeroUsize::new(1024)?)
            .await
            .ok()?;
        let (bytes, receipt) = receive(file.chunks.as_mut(), file.sha256, MAX).await.ok()?;
        if receipt.size_bytes != file.size_bytes {
            return None;
        }
        let text = String::from_utf8(bytes).ok()?;
        self.call(
            session,
            json!({"op":"capture","path":PATH,"text":text,"sha256":receipt.sha256.to_string()}),
        )
        .await?;
        Some(())
    }
}

impl HandHost for Host {
    fn status<'a>(
        &'a self,
        session: &'a str,
    ) -> HostFuture<'a, Result<Vec<HandStatus>, HandError>> {
        Box::pin(async move {
            if session.is_empty()
                || self.session.get_or_init(|| session.to_string()) != session
                || !self.active(session, &HandRef::Hosted)
                || self.call(session, json!({"op":"status"})).await.is_none()
            {
                return Err(HandError {
                    reason: "Hand unavailable".into(),
                });
            }
            Ok(vec![HandStatus {
                hand: HandRef::Hosted,
                tools: vec!["native".into()],
                phase: HandPhase::Running { since_ms: 0 },
            }])
        })
    }

    fn run<'a>(
        &'a self,
        session: &'a str,
        step: &'a str,
        hand: &'a HandRef,
        tool: &'a str,
        input: Value,
        context: ToolContext<'a>,
    ) -> HostFuture<'a, StepOutcome> {
        Box::pin(async move {
            if session != context.session_id()
                || step != context.call_id()
                || step.is_empty()
                || hand != &HandRef::Hosted
                || tool != "native"
                || input != json!({})
                || self.claimed.swap(true, Ordering::SeqCst)
                || self.status(session).await.is_err()
            {
                return StepOutcome::Refused {
                    reason: "Denied or duplicate native call".into(),
                };
            }
            let start = Instant::now();
            let result = async {
                if self.phase == "b" {
                    self.restore(session, hand).await?;
                }
                let reply = self
                    .call(session, json!({"op":"run","step":step,"tool":tool}))
                    .await?;
                let output = reply["output"].as_str()?;
                self.capture(session, hand).await?;
                Some(ToolOutput::text(output))
            }
            .await;
            let hand_ms = start.elapsed().as_millis() as u64;
            match result {
                Some(output) => StepOutcome::Done {
                    output,
                    hand_ms,
                    usd: None,
                },
                None => StepOutcome::Uncertain {
                    hand: hand.clone(),
                    reason: "Hand effect or transfer unconfirmed".into(),
                    hand_ms,
                    usd: None,
                },
            }
        })
    }

    fn put<'a>(
        &'a self,
        session: &'a str,
        hand: &'a HandRef,
        path: &'a str,
        mut chunks: Box<dyn Chunks + 'a>,
        sha256: Sha256Digest,
    ) -> HostFuture<'a, Result<Stored, PutError>> {
        Box::pin(async move {
            if path != PATH || self.phase != "b" || !self.active(session, hand) {
                return Err(PutError::Refused {
                    reason: "Invalid destination".into(),
                });
            }
            let (bytes, stored) = receive(chunks.as_mut(), sha256, MAX).await?;
            let text = String::from_utf8(bytes).map_err(|_| PutError::Refused {
                reason: "Expected UTF-8".into(),
            })?;
            let digest = sha256.to_string();
            let reply = self
                .call(
                    session,
                    json!({"op":"put","path":PATH,"text":text,"sha256":digest}),
                )
                .await;
            if !reply.is_some_and(|v| v["sha256"].as_str() == Some(digest.as_str())) {
                return Err(PutError::Uncertain {
                    reason: "Unverified write".into(),
                });
            }
            Ok(stored)
        })
    }

    fn get<'a>(
        &'a self,
        session: &'a str,
        hand: &'a HandRef,
        path: &'a str,
        chunk_bytes: NonZeroUsize,
    ) -> HostFuture<'a, Result<Fetch<'a>, GetError>> {
        Box::pin(async move {
            if path != PATH || !self.active(session, hand) {
                return Err(GetError::Refused {
                    reason: "Invalid source".into(),
                });
            }
            let reply = self.call(session, json!({"op":"get","path":PATH})).await;
            let text = reply
                .as_ref()
                .and_then(|v| v["text"].as_str())
                .filter(|s| s.len() <= MAX as usize)
                .ok_or_else(|| GetError::Io {
                    reason: "Missing or oversized source".into(),
                })?;
            Ok(Fetch {
                size_bytes: text.len() as u64,
                sha256: Sha256Digest::of(text.as_bytes()),
                chunks: parts(text.as_bytes(), chunk_bytes.get()),
            })
        })
    }

    fn release<'a>(
        &'a self,
        session: &'a str,
        hand: &'a HandRef,
    ) -> HostFuture<'a, Result<(), HandError>> {
        Box::pin(async move {
            if !self.active(session, hand)
                || self.released.swap(true, Ordering::SeqCst)
                || self.call(session, json!({"op":"release"})).await.is_none()
            {
                return Err(HandError {
                    reason: "Hand release unconfirmed".into(),
                });
            }
            Ok(())
        })
    }
}
