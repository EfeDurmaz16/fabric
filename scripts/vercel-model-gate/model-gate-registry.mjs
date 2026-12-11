import { constants } from "node:fs";
import { lstat, open } from "node:fs/promises";
import { isAbsolute, join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";

const digestPattern = /^[a-f0-9]{64}$/;
const id = value => typeof value === "string" && /^[A-Za-z0-9_-]{1,128}$/.test(value);
const maxBindingBytes = 1024;

async function readBinding(directory, digest) {
  let file;
  try {
    const parent = await lstat(directory);
    if (!parent.isDirectory() || parent.uid !== process.geteuid() || (parent.mode & 0o777) !== 0o700) return;
    file = await open(join(directory, digest), constants.O_RDONLY | constants.O_NOFOLLOW | constants.O_NONBLOCK);
    const mode = await file.stat();
    if (!mode.isFile() || mode.uid !== process.geteuid() || (mode.mode & 0o777) !== 0o600
      || mode.size < 1 || mode.size > maxBindingBytes) return;
    const bytes = Buffer.alloc(maxBindingBytes + 1);
    const { bytesRead } = await file.read(bytes, 0, bytes.length, 0);
    if (bytesRead !== mode.size) return;
    const binding = JSON.parse(new TextDecoder("utf-8", { fatal: true }).decode(bytes.subarray(0, bytesRead)));
    if (!binding || typeof binding !== "object" || Array.isArray(binding)) return;
    const { job, node, attempt = null, operation = null } = binding;
    if (!id(job) || !id(node) || (attempt !== null && !id(attempt)) || (operation !== null && !id(operation))
      || !Object.keys(binding).every(key => ["job", "node", "attempt", "operation"].includes(key))) return;
    return { job, node, attempt, operation, digest };
  } catch {
    return;
  } finally {
    await file?.close();
  }
}

export function registeredModelGate(gate, { directory, waitMs = 1_000, retryMs = 50 } = {}) {
  if (typeof directory !== "string" || !isAbsolute(directory)
    || !Number.isSafeInteger(waitMs) || waitMs < 1 || waitMs > 1_500
    || !Number.isSafeInteger(retryMs) || retryMs < 1 || retryMs > waitMs) {
    throw new TypeError("expected an absolute private model registry and bounded retry interval");
  }

  // Coalesce only registration. Each subsequent admission uses a unique ID
  // and must be granted atomically by the daemon.
  const pending = new Map();

  async function registerUntil(digest, signal) {
    try {
      while (!signal.aborted) {
        const binding = await readBinding(directory, digest);
        if (!signal.aborted && binding && await gate.register(binding) === true) return !signal.aborted;
        await delay(retryMs, undefined, { signal });
      }
    } catch (error) {
      if (!signal.aborted) throw error;
    }
    return false;
  }

  async function ensureRegistered(digest) {
    const existing = pending.get(digest);
    if (existing) return existing;
    if (pending.size >= 32) return false;
    const signal = AbortSignal.timeout(waitMs);
    const timeout = new Promise(resolve => signal.addEventListener("abort", () => resolve(false), { once: true }));
    const registration = registerUntil(digest, signal);
    const wait = Promise.race([timeout, registration]);
    pending.set(digest, wait);
    // Keep a timed out local call in the concurrency budget until it stops.
    const release = () => pending.delete(digest);
    registration.then(release, release);
    return wait;
  }

  return {
    async authorize(data) {
      if (!digestPattern.test(data.credentialHash)) return false;
      if (await gate.authorize(data) === true) return true;
      if (!await ensureRegistered(data.credentialHash)) return false;
      return await gate.authorize(data) === true;
    },
    complete(data) { return gate.complete(data); },
  };
}
