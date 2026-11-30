import { createHash } from "node:crypto";
import { createHook, getWritable } from "workflow";

type Attempt = { number: number; worker: string };
type Checkpoint = { workspace: string; digest: string; acknowledgedBy: number };

export type Command =
  | { kind: "checkpoint"; attempt: number; workspace: string }
  | { kind: "replace"; attempt: number; worker: string }
  | { kind: "publish"; attempt: number; digest: string };

type State = {
  jobId: string;
  attempt: Attempt;
  checkpoint: Checkpoint | null;
};

export type Observation = State & {
  outcome: "started" | "acknowledged" | "duplicate" | "replaced" | "stale" | "invalid" | "published";
};

async function digestWorkspace(workspace: string): Promise<string> {
  "use step";
  return createHash("sha256").update(workspace).digest("hex");
}

async function observe(value: Observation) {
  "use step";
  const writer = getWritable<Observation>().getWriter();
  try {
    await writer.write(value);
  } finally {
    writer.releaseLock();
  }
}

export async function recoveryCoordinator(jobId: string, channel: string, initialWorker: string) {
  "use workflow";

  const state: State = {
    jobId,
    attempt: { number: 1, worker: initialWorker },
    checkpoint: null,
  };
  await observe({ ...state, outcome: "started" });

  for (let sequence = 0; ; sequence++) {
    const hook = createHook<Command>({ token: `${channel}:${sequence}` });
    const command = await hook;
    hook.dispose();

    let outcome: Observation["outcome"] = "invalid";
    if (
      command.kind === "checkpoint" &&
      command.attempt === state.checkpoint?.acknowledgedBy &&
      command.workspace === state.checkpoint.workspace
    ) {
      outcome = "duplicate";
    } else if (command.attempt !== state.attempt.number) {
      outcome = "stale";
    } else if (command.kind === "checkpoint") {
      if (state.checkpoint === null) {
        state.checkpoint = {
          workspace: command.workspace,
          acknowledgedBy: command.attempt,
          digest: await digestWorkspace(command.workspace),
        };
        outcome = "acknowledged";
      }
    } else if (command.kind === "replace") {
      if (state.checkpoint && command.worker !== state.attempt.worker) {
        state.attempt = { number: state.attempt.number + 1, worker: command.worker };
        outcome = "replaced";
      }
    } else if (state.checkpoint && command.digest === state.checkpoint.digest) {
      outcome = "published";
    }

    const observation = { ...state, outcome };
    await observe(observation);
    if (outcome === "published") return observation;
  }
}
