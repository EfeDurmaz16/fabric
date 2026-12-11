//! Owner-only IPC for a trusted model gateway colocated with the authority.

use std::fs;
use std::io;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use fabric_core::harness::HarnessKind;
use fabric_core::id::{JobId, NodeId};
use fabric_core::managed::{AttemptId, OperationId, RecoveryPolicy, ResourceRef};
use serde::{Deserialize, Deserializer, de::Error as _};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};

use crate::authority::AuthorityError;
use crate::capsule_pool::Pool;
use crate::error::NodeError;
use crate::node::Node;

pub(crate) const SOCKET_ENV: &str = "FABRIC_CAPSULE_MODEL_GATE_SOCKET";
pub(crate) const SOCKET_NAME: &str = "model-gate.sock";
pub(crate) const MAX_CONNECTIONS: usize = 64;
const MAX_REQUEST: u64 = 1024;
const DEADLINE: Duration = Duration::from_secs(2);

pub(crate) fn path(root: &Path) -> PathBuf {
    root.join(SOCKET_NAME)
}

/// The authority already holds its owner-only state directory lock.
pub(crate) fn bind(root: &Path) -> Result<UnixListener, NodeError> {
    let socket = path(root);
    if socket.as_os_str().len() >= crate::node::MAX_SOCKET_PATH {
        return Err(NodeError::SocketPathTooLong(socket));
    }
    match fs::symlink_metadata(&socket) {
        Ok(meta) if meta.file_type().is_socket() => {
            fs::remove_file(&socket).map_err(|e| NodeError::io(&socket, e))?;
        }
        Ok(_) => {
            return Err(NodeError::io(
                &socket,
                io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "model gate path is not a socket",
                ),
            ));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(NodeError::io(&socket, e)),
    }
    let listener = UnixListener::bind(&socket).map_err(|e| NodeError::io(&socket, e))?;
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600))
        .map_err(|e| NodeError::io(socket, e))?;
    Ok(listener)
}

pub(crate) async fn accept(listener: Option<&UnixListener>) -> io::Result<UnixStream> {
    let Some(listener) = listener else {
        return std::future::pending().await;
    };
    listener.accept().await.map(|(stream, _)| stream)
}

#[derive(Deserialize)]
#[serde(tag = "op", deny_unknown_fields)]
enum Request {
    #[serde(rename = "model_gate_register")]
    Register {
        #[serde(deserialize_with = "text_id")]
        job: JobId,
        #[serde(default, deserialize_with = "optional_text_id")]
        attempt: Option<AttemptId>,
        #[serde(default, deserialize_with = "optional_text_id")]
        operation: Option<OperationId>,
        #[serde(deserialize_with = "text_id")]
        node: NodeId,
        digest: String,
    },
    #[serde(rename = "model_gate_admit")]
    Admit { digest: String, request_id: String },
    #[serde(rename = "model_gate_complete")]
    Complete { digest: String, request_id: String },
    #[serde(rename = "model_gate_fence")]
    Fence {
        #[serde(deserialize_with = "text_id")]
        job: JobId,
        #[serde(default, deserialize_with = "optional_text_id")]
        attempt: Option<AttemptId>,
        #[serde(deserialize_with = "text_id")]
        operation: OperationId,
        #[serde(deserialize_with = "text_id")]
        node: NodeId,
        #[serde(default)]
        require_disconnected: bool,
    },
}

fn text_id<'de, D, T>(input: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: FromStr,
    T::Err: std::fmt::Display,
{
    String::deserialize(input)?
        .parse()
        .map_err(D::Error::custom)
}

fn optional_text_id<'de, D, T>(input: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: FromStr,
    T::Err: std::fmt::Display,
{
    Option::<String>::deserialize(input)?
        .map(|id| id.parse().map_err(D::Error::custom))
        .transpose()
}

fn decode_hex<const N: usize>(input: &str) -> Option<[u8; N]> {
    fn nibble(byte: u8) -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            _ => None,
        }
    }

    if input.len() != N * 2 {
        return None;
    }
    let mut decoded = [0; N];
    for (byte, pair) in decoded.iter_mut().zip(input.as_bytes().chunks_exact(2)) {
        *byte = (nibble(pair[0])? << 4) | nibble(pair[1])?;
    }
    Some(decoded)
}

async fn read_request(stream: &mut UnixStream) -> Option<Request> {
    let mut reader = BufReader::new(stream.take(MAX_REQUEST + 1));
    let mut bytes = Vec::new();
    reader.read_until(b'\n', &mut bytes).await.ok()?;
    if bytes.last() != Some(&b'\n') {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

async fn register(
    node: &Node,
    pool: &Pool,
    job: JobId,
    attempt: Option<AttemptId>,
    operation: Option<OperationId>,
    worker: NodeId,
    digest: [u8; 32],
) -> Result<bool, AuthorityError> {
    let Some(state) = node.authority.job(job).await? else {
        return Ok(false);
    };
    let Some(grant) = state.attempts.iter().find(|grant| {
        attempt.is_none_or(|requested| grant.id == requested)
            && operation.is_none_or(|operation| grant.granted_by == operation)
            && grant.resource == (ResourceRef::Node { node: worker })
            && grant.generation == state.job.generation
            && grant.status.may_run()
            && state.job.policy.recovery == RecoveryPolicy::RestartFromAcknowledged
            && *state.task_harness(grant.task) == HarnessKind::Codex
    }) else {
        return Ok(false);
    };
    let (attempt, operation) = (grant.id, grant.granted_by);
    if !pool.is_prewarmed(worker) && !pool.model_gate_owner(worker, job, operation) {
        return Ok(false);
    }
    // The journal rechecks the exact grant on the writer after the lookup.
    // Model request bookkeeping does not need a scheduler wake.
    node.authority
        .with_journal(false, move |journal| {
            Ok(journal.register_model_gate(job, attempt, operation, worker, digest)?)
        })
        .await
}

async fn fence(
    node: &Node,
    pool: &Pool,
    job: JobId,
    attempt: Option<AttemptId>,
    operation: OperationId,
    worker: NodeId,
    require_disconnected: bool,
) -> Result<bool, AuthorityError> {
    if (require_disconnected && node.open_session(worker).is_some())
        || !pool.model_fence_allowed(worker, job, operation)
    {
        return Ok(false);
    }
    let Some(state) = node.authority.job(job).await? else {
        return Ok(false);
    };
    let Some(old) = state.live_attempt().filter(|grant| {
        attempt.is_none_or(|expected| grant.id == expected)
            && grant.granted_by == operation
            && grant.resource == (ResourceRef::Node { node: worker })
    }) else {
        return Ok(false);
    };
    let Some(spare) = crate::dispatch::capsule_replacement(pool, &state, old.task, worker) else {
        return Ok(false);
    };
    if !pool.is_prewarmed(spare)
        || node.open_session(spare).is_none()
        || node.authority.empty_exclusion(spare, &state.job).is_some()
        || !node.authority.runner_available_for(spare, job).await?
    {
        return Ok(false);
    }
    node.authority
        .model_fence(job, old.id, operation, worker)
        .await
}

async fn apply(node: &Node, request: Request) -> Result<bool, AuthorityError> {
    let Some(pool) = node
        .capsule_pool
        .as_ref()
        .filter(|p| p.model_gate_enabled())
    else {
        return Ok(false);
    };
    let admit = matches!(request, Request::Admit { .. });
    match request {
        Request::Register {
            job,
            attempt,
            operation,
            node: worker,
            digest,
        } => {
            let Some(digest) = decode_hex(&digest) else {
                return Ok(false);
            };
            register(node, pool, job, attempt, operation, worker, digest).await
        }
        Request::Admit { digest, request_id } | Request::Complete { digest, request_id } => {
            let (Some(digest), Some(request_id)) = (decode_hex(&digest), decode_hex(&request_id))
            else {
                return Ok(false);
            };
            node.authority
                .with_journal(false, move |journal| {
                    if admit {
                        Ok(journal.admit_model_request(digest, request_id)?)
                    } else {
                        Ok(journal.complete_model_request(digest, request_id)?)
                    }
                })
                .await
        }
        Request::Fence {
            job,
            attempt,
            operation,
            node: worker,
            require_disconnected,
        } => {
            fence(
                node,
                pool,
                job,
                attempt,
                operation,
                worker,
                require_disconnected,
            )
            .await
        }
    }
}

pub(crate) async fn serve(node: Arc<Node>, mut stream: UnixStream) {
    let uid = rustix::process::geteuid().as_raw();
    if !stream.peer_cred().is_ok_and(|cred| cred.uid() == uid) {
        return;
    }
    let _ = tokio::time::timeout(DEADLINE, async {
        let ok = match read_request(&mut stream).await {
            Some(request) => apply(&node, request).await.unwrap_or(false),
            None => false,
        };
        let reply = if ok {
            b"{\"ok\":true}\n".as_slice()
        } else {
            b"{\"ok\":false}\n".as_slice()
        };
        stream.write_all(reply).await
    })
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipc_accepts_operator_ids_in_their_canonical_text_format() {
        let job = JobId::from_bytes([1; 16]);
        let attempt = AttemptId::from_bytes([2; 16]);
        let operation = OperationId::from_bytes([3; 16]);
        let node = NodeId::from_bytes([4; 32]);
        let mut register = serde_json::json!({
            "op": "model_gate_register", "job": job.to_string(), "node": node.to_string(),
            "digest": "00".repeat(32), "attempt": null,
        });
        assert!(
            matches!(serde_json::from_value(register.clone()), Ok(Request::Register {
            job: j, node: n, attempt: None, operation: None, ..
        }) if j == job && n == node)
        );
        register["job"] = serde_json::json!(job.to_bytes());
        assert!(serde_json::from_value::<Request>(register).is_err());
        let fence = serde_json::json!({
            "op": "model_gate_fence", "job": job.to_string(), "node": node.to_string(),
            "attempt": attempt.to_string(), "operation": operation.to_string(),
            "require_disconnected": true,
        });
        assert!(matches!(serde_json::from_value(fence), Ok(Request::Fence {
            job: j, node: n, operation: op, attempt: Some(a), require_disconnected: true,
        }) if j == job && n == node && op == operation && a == attempt));
    }

    #[test]
    fn capability_bytes_are_canonical() {
        assert_eq!(decode_hex::<2>("0aff"), Some([10, 255]));
        assert_eq!(decode_hex::<2>("0aFF"), None);
        assert_eq!(decode_hex::<2>("0af"), None);
        assert_eq!(decode_hex::<2>("0afx"), None);
    }

    #[tokio::test]
    async fn a_request_requires_a_bounded_json_line() {
        let (mut server, mut client) = UnixStream::pair().unwrap();
        client
            .write_all(b"{\"op\":\"model_gate_admit\",\"digest\":\"a\",\"request_id\":\"b\"}\n")
            .await
            .unwrap();
        assert!(matches!(
            read_request(&mut server).await,
            Some(Request::Admit { .. })
        ));

        let (mut server, mut client) = UnixStream::pair().unwrap();
        let mut bytes = vec![b' '; usize::try_from(MAX_REQUEST).unwrap() + 1];
        bytes.push(b'\n');
        client.write_all(&bytes).await.unwrap();
        assert!(read_request(&mut server).await.is_none());

        let (mut server, mut client) = UnixStream::pair().unwrap();
        client.write_all(b"{}").await.unwrap();
        client.shutdown().await.unwrap();
        assert!(read_request(&mut server).await.is_none());
    }
}
