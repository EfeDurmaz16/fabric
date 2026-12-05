import { createHash } from "node:crypto";
import { createHook, getWritable } from "workflow";

type Attempt = { number: number; worker: string };
type Artifact = { format: "inline"; workspace: string } | { format: "fabric"; snapshot: string };
type Checkpoint = Artifact & { digest: string; acknowledgedBy: number };

export type Command =
  | { kind: "checkpoint"; attempt: number; artifact: Artifact }
  | { kind: "replace"; attempt: number; worker: string }
  | { kind: "publish"; attempt: number; digest: string };

type State = {
  jobId: string;
  attempt: Attempt;
  checkpoint: Checkpoint | null;
};

export type Observation = State & {
  sequence: number;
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
  await observe({ ...state, sequence: 0, outcome: "started" });

  for (let sequence = 0; ; sequence++) {
    const hook = createHook<Command>({ token: `${channel}:${sequence}` });
    const command = await hook;
    hook.dispose();

    let outcome: Observation["outcome"] = "invalid";
    if (
      command.kind === "checkpoint" &&
      command.attempt === state.checkpoint?.acknowledgedBy &&
      ((command.artifact.format === "inline" &&
        state.checkpoint.format === "inline" &&
        command.artifact.workspace === state.checkpoint.workspace) ||
        (command.artifact.format === "fabric" &&
          state.checkpoint.format === "fabric" &&
          command.artifact.snapshot === state.checkpoint.snapshot))
    ) {
      outcome = "duplicate";
    } else if (command.attempt !== state.attempt.number) {
      outcome = "stale";
    } else if (command.kind === "checkpoint") {
      if (
        state.checkpoint === null &&
        (command.artifact.format === "inline" || /^[a-f0-9]{64}$/.test(command.artifact.snapshot))
      ) {
        state.checkpoint = {
          ...command.artifact,
          acknowledgedBy: command.attempt,
          digest: command.artifact.format === "fabric"
            ? command.artifact.snapshot
            : await digestWorkspace(command.artifact.workspace),
        };
        outcome = "acknowledged";
      }
    } else if (command.kind === "replace") {
      if (state.checkpoint && command.worker !== state.attempt.worker) {
        state.attempt = { number: state.attempt.number + 1, worker: command.worker };
        outcome = "replaced";
      }
    } else if (command.kind === "publish" && state.checkpoint && command.digest === state.checkpoint.digest) {
      outcome = "published";
    }

    const observation = { ...state, sequence: sequence + 1, outcome };
    await observe(observation);
    if (outcome === "published") return observation;
  }
}
