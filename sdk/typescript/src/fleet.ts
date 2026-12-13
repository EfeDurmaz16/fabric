// Node only. Keep plans, approvals and admission state with the installed CLI.
import { execFile } from "node:child_process";
import { resolve } from "node:path";
import { z } from "zod";
import { FabricError } from "./errors.ts";
import { JobId, NodeId, SnapshotId } from "./schema.ts";

const digest = z.string().regex(/^[0-9a-f]{64}$/);
const count = z.int().min(1).max(10);
const paths = z.array(z.string());
const jobs = z.array(JobId).min(1);
const selection = z.object({ batch: digest, jobs });
const model = z.string().min(1).regex(/^[^-\p{Cc}][^\p{Cc}]*$/u);
const plan = z.strictObject({
  submitted: z.literal(false), digest, batch: digest, model: model.nullable(),
  goals: z.array(z.string().min(1)).min(1).max(10), files: paths,
  scope: z.strictObject({ goals: z.array(paths) }).optional(),
  automatic: z.strictObject({
    primary: NodeId, model, goal_indices: z.array(z.int().nonnegative()).min(1),
    max_starts: z.literal(1), replay_safe: z.literal(true),
  }).optional(),
});
const submission = selection.extend({ base: SnapshotId });
const status = selection.extend({
  outcomes: z.array(z.object({
    job: JobId, state: z.string(), job_state: z.string(), harness: z.string(),
    attempt: z.string().nullable(), runner: NodeId.nullable(),
    queue_ms: z.number().nullish(), active_ms: z.number().nullish(), cost_usd: z.number().nullish(),
    route_reason: z.string().nullish(), cleanup: z.string().nullish(),
    diagnostic: z.object({ reason: z.string(), exit_code: z.number().optional(), hint: z.string() }).optional(),
  })),
});
const patch = selection.extend({
  digest, applied: z.boolean(), files: paths, head: z.string(), project: z.string().nullable(),
  patch: z.string().nullable(), patch_bytes: z.int().nonnegative(), patch_digest: digest,
  verification: z.object({ status: z.enum(["pending", "passed"]), script_digest: digest }).nullable(),
});

export type FleetPlan = z.infer<typeof plan>;
export type FleetBatch = z.infer<typeof submission>;
export type FleetStatus = z.infer<typeof status>;
export type FleetPatch = z.infer<typeof patch>;
export type Selection = { batch: string; jobs: readonly string[] };
export type Approval = { approve: string };
export type FleetOptions = {
  cwd: string;
  binary?: string;
  /** Complete child environment. Defaults to a copy of process.env. */
  env?: Record<string, string | undefined>;
};

export class FleetError extends FabricError {
  override name = "FleetError";
  readonly code: string | number | undefined;

  constructor(message: string, code?: string | number) {
    super(message);
    this.code = code;
  }
}

/** Local owner interface. Never expose this factory as an unauthenticated endpoint. */
export function fleet(options: FleetOptions) {
  const cwd = resolve(options.cwd);
  const binary = options.binary ?? "fabric";
  const env = { ...(options.env ?? process.env) };

  // Bound output and never forward stderr or the command line. Both may contain private inputs.
  function call<T>(args: string[], schema: z.ZodType<T>): Promise<T> {
    return new Promise((fulfill, reject) => {
      const child = execFile(binary, ["--json", "--non-interactive", ...args], {
        cwd, env, maxBuffer: 16 * 1024 * 1024, encoding: "utf8",
      }, (error, stdout) => {
        if (error) {
          const message = error.code === "ENOENT" ? "check the Fabric binary and project root"
            : error.code === 80 ? "start fabric serve in the selected home"
            : "check the project, selected IDs and approval in the local CLI";
          reject(new FleetError(`fabric ${args[0]} failed, ${message}`, error.code ?? undefined));
          return;
        }
        try {
          fulfill(schema.parse(JSON.parse(stdout)));
        } catch {
          reject(new FleetError(`unexpected fabric ${args[0]} response, check the CLI revision`));
        }
      });
      child.stdin?.end();
    });
  }

  async function review(input: Selection, step?: "verify" | "apply", approved?: string): Promise<FleetPatch> {
    const selected = selection.parse(input);
    const args = ["accept", selected.batch, ...selected.jobs.flatMap(job => ["--job", job])];
    if (step) args.push("--" + step, digest.parse(approved));
    const result = await call(args, patch);
    if (result.batch !== selected.batch || result.jobs.join() !== selected.jobs.join()
      || result.applied !== (step === "apply")
      || (step === "verify" && (result.verification?.status !== "passed" || result.digest === approved))
      || (step === "apply" && result.digest !== approved)) {
      throw new FleetError("unexpected acceptance receipt, inspect the working tree");
    }
    return result;
  }

  return {
    /** Uses the local planner. May cost model credits, never submits jobs. */
    async plan(objective: string, options: { agents: number; model?: string }): Promise<FleetPlan> {
      const args = ["run", "--agents", String(count.parse(options.agents))];
      if (options.model !== undefined) args.push("--model", model.parse(options.model));
      const result = await call([...args, "--", z.string().min(1).parse(objective)], plan);
      if (result.automatic || result.goals.length !== options.agents
        || (options.model !== undefined && options.model !== result.model)) {
        throw new FleetError("unexpected plan, do not approve");
      }
      return result;
    },

    /** Goal numbers start at 1. Rebind an existing preview without another model call. */
    async route(fromPlan: string, options: {
      primary?: string; eligibleGoals: readonly number[]; replaySafe: true;
    }): Promise<FleetPlan> {
      z.literal(true).parse(options.replaySafe);
      const primary = NodeId.optional().parse(options.primary);
      const goals = z.array(count).min(1).max(10).parse(options.eligibleGoals).sort((a, b) => a - b);
      const result = await call(["run", "--from-plan", digest.parse(fromPlan), "--capsule-auto", ...(primary ? [primary] : []),
        ...goals.flatMap(i => ["--eligible-goal", String(i)]), "--replay-safe"], plan);
      if (!result.scope || result.scope.goals.length !== result.goals.length || result.digest === fromPlan
        || !result.automatic || (primary && result.automatic.primary !== primary) || result.automatic.model !== result.model
        || result.automatic.goal_indices.join() !== goals.map(i => i - 1).join()) {
        throw new FleetError("unexpected route or missing file scope, do not approve");
      }
      return result;
    },

    async run({ approve }: Approval): Promise<FleetBatch> {
      return call(["run", "--approve", digest.parse(approve)], submission);
    },

    async inspect(batch: string): Promise<FleetStatus> {
      const result = await call(["ps", digest.parse(batch)], status);
      if (result.batch !== batch || result.jobs.join() !== result.outcomes.map(row => row.job).join()) {
        throw new FleetError("unexpected job list");
      }
      return result;
    },

    preview: (input: Selection) => review(input),
    /** Executes the private fabric-verify script as the current OS user. */
    verify: (input: Selection, { approve }: Approval) => review(input, "verify", approve),
    apply: (input: Selection, { approve }: Approval) => review(input, "apply", approve),
  };
}
