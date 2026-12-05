import { fork } from "node:child_process";
import { once } from "node:events";
import { setTimeout as delay } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import type { Command, Observation } from "./coordinator.js";

type Response = { id: number; value?: unknown; error?: string };

export async function openRecoveryHost(dataDir: string) {
  const child = fork(fileURLToPath(new URL("./recovery-host.mjs", import.meta.url)), {
    cwd: fileURLToPath(new URL(".", import.meta.url)),
    env: { ...process.env, WORKFLOW_LOCAL_DATA_DIR: dataDir },
    stdio: ["ignore", "ignore", "inherit", "ipc"],
  });
  let id = 0;
  try {
    const [ready]: unknown[] = await once(child, "message", { signal: AbortSignal.timeout(10_000) });
    if (typeof ready !== "object" || ready === null || !("ready" in ready) || ready.ready !== true) {
      throw new Error("Workflow host did not initialize");
    }
  } catch (error) {
    child.kill();
    throw error;
  }

  async function call(method: string, parameters: object): Promise<unknown> {
    const requestId = ++id;
    const receiver = new AbortController();
    const response = once(child, "message", {
      signal: AbortSignal.any([receiver.signal, AbortSignal.timeout(10_000)]),
    });
    try {
      await new Promise<void>((resolve, reject) => {
        child.send({ id: requestId, method, ...parameters }, (error) => {
          if (error) reject(error);
          else resolve();
        });
      });
      const [message] = await response as [Response];
      if (message.id !== requestId) throw new Error("Unexpected Workflow IPC reply");
      if (message.error) throw new Error(message.error);
      return message.value;
    } finally {
      receiver.abort();
      await response.catch(() => {});
    }
  }

  return {
    pid: child.pid,
    async start(jobId: string, channel: string, worker: string) {
      return await call("start", { args: [jobId, channel, worker] }) as string;
    },
    async status(runId: string) {
      return await call("status", { runId }) as string;
    },
    async observe(runId: string, index: number) {
      return await call("observe", { runId, index }) as Observation;
    },
    async send(runId: string, token: string, command: Command) {
      const deadline = Date.now() + 8_000;
      for (;;) {
        try {
          if (await call("hook", { token }) !== runId) {
            throw new Error("Hook belongs to another Workflow run");
          }
          break;
        } catch (error) {
          if (!(error instanceof Error) || !/hook.*(?:not found|does not exist)/i.test(error.message) ||
              Date.now() >= deadline) throw error;
          await delay(25);
        }
      }
      if (await call("send", { token, command }) !== runId) {
        throw new Error("Hook resumed another Workflow run");
      }
    },
    async result(runId: string) {
      return await call("result", { runId }) as Observation;
    },
    async stop(signal: NodeJS.Signals = "SIGTERM") {
      if (child.exitCode !== null || child.signalCode !== null) return child.signalCode;
      const exit = once(child, "exit", { signal: AbortSignal.timeout(10_000) });
      child.kill(signal);
      const [, receivedSignal] = await exit;
      return receivedSignal as NodeJS.Signals | null;
    },
  };
}
