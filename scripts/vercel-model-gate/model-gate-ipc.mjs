import { lstat } from "node:fs/promises";
import { createConnection } from "node:net";
import { dirname, isAbsolute } from "node:path";

const unauthorized = () => new Error("local model gate unavailable");
const isDigest = value => typeof value === "string" && /^[a-f0-9]{64}$/.test(value);
const isRequestId = value => typeof value === "string" && /^[a-f0-9]{32}$/.test(value);

export function createModelGateIpc({
  socketPath = process.env.FABRIC_CAPSULE_MODEL_GATE_SOCKET,
  timeoutMs = 2_400,
} = {}) {
  if (typeof socketPath !== "string" || !isAbsolute(socketPath)
    || !Number.isSafeInteger(timeoutMs) || timeoutMs < 1 || timeoutMs > 5_000) {
    throw new TypeError("expected an absolute private Unix socket path");
  }

  async function rpc(message) {
    const wire = JSON.stringify(message);
    if (Buffer.byteLength(wire) > 1024) throw unauthorized();
    try {
      const [directory, socket] = await Promise.all([lstat(dirname(socketPath)), lstat(socketPath)]);
      if (!directory.isDirectory() || !socket.isSocket() || directory.uid !== process.geteuid()
        || socket.uid !== process.geteuid() || (directory.mode & 0o077) || (socket.mode & 0o077)) {
        throw unauthorized();
      }
    } catch {
      throw unauthorized();
    }

    return new Promise((resolve, reject) => {
      const socket = createConnection({ path: socketPath });
      const timeout = setTimeout(() => fail(), timeoutMs);
      let reply = "";
      function fail() {
        clearTimeout(timeout);
        socket.destroy();
        reject(unauthorized());
      }
      socket.once("connect", () => socket.end(wire + "\n"));
      socket.on("data", chunk => {
        if (reply.length + chunk.length > 64) { fail(); return; }
        reply += chunk.toString("latin1");
      });
      socket.once("error", fail);
      socket.once("close", hadError => {
        if (hadError) fail();
        else if (!socket.readableEnded) fail();
      });
      socket.once("end", () => {
        clearTimeout(timeout);
        const answer = /^\{\s*"ok"\s*:\s*(true|false)\s*\}\n$/.exec(reply);
        if (!answer) { fail(); return; }
        resolve(answer[1] === "true");
      });
    });
  }

  async function attemptOp(op, { credentialHash, requestId }) {
    if (!isDigest(credentialHash) || !isRequestId(requestId)) throw unauthorized();
    return rpc({ op, digest: credentialHash, request_id: requestId });
  }

  return {
    authorize(data) { return attemptOp("model_gate_admit", data); },
    complete(data) { return attemptOp("model_gate_complete", data); },
    register({ job, attempt = null, operation, node, digest }) {
      if (!isDigest(digest)) throw unauthorized();
      return rpc({ op: "model_gate_register", job, attempt, operation, node, digest });
    },
    fenceDisconnected({ job, attempt, operation, node }) {
      return rpc({ op: "model_gate_fence", job, attempt, operation, node, require_disconnected: true });
    },
    fence({ job, attempt, operation, node }) {
      return rpc({ op: "model_gate_fence", job, attempt, operation, node });
    },
  };
}
