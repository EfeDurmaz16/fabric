import { createHash, randomUUID } from "node:crypto";

type Resolver<T> = {
  (request: { sandboxId: string; abortSignal: AbortSignal }): Promise<T>;
  release(sandboxId: string): Promise<void>;
};

export interface RecoveryAttempt<T> {
  readonly jobId: string;
  readonly attempt: 1 | 2;
  readonly sandboxId: string;
  readonly session: T;
  readonly signal: AbortSignal;
  readonly checkpoint: Uint8Array | undefined;
  /** Supply a trusted lowercase SHA-256 digest. Only the latest verified MiB or less is retained. */
  save(bytes: Uint8Array, sha256: string): void;
  /** Only the host can confirm worker loss. Do not call on a timeout or an ambiguous disconnect. */
  confirmLoss(): void;
}

/**
 * Run one replay-safe job with at most one replacement. A fresh sandbox starts
 * from the last verified checkpoint, or from scratch if none exists. Host
 * memory, checkpoint writes and the returned result are scoped to this call.
 * This cannot revoke external credentials or fence side effects in a provider.
 */
export async function runRecoverable<T extends { readonly id: string }, R>(options: {
  resolver: Resolver<T>;
  jobId: string;
  replaySafe: true;
  signal?: AbortSignal;
  run: (context: RecoveryAttempt<T>) => Promise<R>;
}): Promise<R> {
  const { resolver, jobId, replaySafe, signal: parent, run } = options;
  if (replaySafe !== true || typeof jobId !== "string" || !jobId.trim() || typeof run !== "function") {
    throw new TypeError("Expected a job ID, run callback and explicit replaySafe approval");
  }

  let checkpoint: Uint8Array | undefined;
  for (const attempt of [1, 2] as const) {
    parent?.throwIfAborted();
    const sandboxId = `fabric-${randomUUID()}`;
    const owner = new AbortController();
    const signal = parent ? AbortSignal.any([owner.signal, parent]) : owner.signal;
    const loss = new Error("Confirmed worker loss");
    const save = (bytes: Uint8Array, sha256: string) => {
      signal.throwIfAborted();
      if (!(bytes instanceof Uint8Array) || bytes.byteLength > 1024 * 1024) {
        throw new RangeError("Expected at most 1 MiB of checkpoint bytes");
      }
      // Copy before hashing. Buffer.slice() would leave shared mutable storage.
      const copy = new Uint8Array(bytes);
      if (createHash("sha256").update(copy).digest("hex") !== sha256) {
        throw new Error("Checkpoint digest mismatch");
      }
      checkpoint = copy;
    };

    let result: R;
    try {
      const session = await resolver({ sandboxId, abortSignal: signal });
      signal.throwIfAborted();
      if (session.id !== sandboxId) throw new Error("Mismatched recovery sandbox");
      const cancelled = new Promise<never>((_, reject) => {
        signal.addEventListener("abort", () => reject(signal.reason), { once: true });
      });
      const task = Promise.resolve().then(() => {
        signal.throwIfAborted();
        return run({
          jobId,
          attempt,
          session,
          sandboxId,
          signal,
          checkpoint: checkpoint?.slice(),
          save,
          confirmLoss: () => owner.abort(loss),
        });
      });
      // An unresponsive worker may never settle, or return after replacement.
      result = await Promise.race([cancelled, task]);
      signal.throwIfAborted();
    } catch (error) {
      parent?.throwIfAborted();
      if (signal.reason !== loss || attempt === 2) throw error;
      continue;
    } finally {
      owner.abort();
      // Do not admit the replacement if cleanup failed or is uncertain.
      await resolver.release(sandboxId);
    }
    parent?.throwIfAborted();
    return result;
  }
  throw new Error("Recovery attempts exhausted");
}
