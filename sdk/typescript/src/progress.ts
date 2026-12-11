import { z } from "zod";
import { ProtocolViolation, violation, type FacadeEvent } from "./facade.ts";
import type { FabricJobs } from "./jobs.ts";
import { AttemptId, Counter, JobId, TaskId } from "./schema.ts";

const grant = z.object({ attempt: AttemptId, generation: Counter });
const cursorSchema = z.object({
  job: JobId,
  after: Counter,
  primary: TaskId,
  submittedAtMs: z.number().int().nonnegative(),
  current: grant.nullable(),
  sawTest: z.boolean(),
});

/** Persist together with the rendered milestone. Includes no raw journal payload. */
export type ProgressCursor = z.infer<typeof cursorSchema>;
export type Progress = {
  kind: "submitted" | "assigned" | "running" | "checkpoint" | "superseded" | "first_test_result" | "cancelled" | "succeeded" | "failed";
  elapsedMs: number | null;
  cursor: ProgressCursor;
};

/** An event body is not checked by `watch`: a field this module reads is checked here. */
function field<S extends z.ZodType>(schema: S, value: unknown): z.output<S> {
  const parsed = schema.safeParse(value);
  if (!parsed.success) throw violation(parsed.error);
  return parsed.data;
}

function milestone(state: ProgressCursor, { event }: FacadeEvent): Progress["kind"] | null {
  if (event.kind === "job_cancelled") return "cancelled";
  if (event.kind === "task_finished" && event.task === state.primary) {
    const outcome = event.outcome;
    if (outcome === "succeeded" || outcome === "failed" || outcome === "cancelled") return outcome;
  }
  if (event.kind === "attempt_granted" && event.task === state.primary) {
    const next = field(grant, event);
    if (state.current && BigInt(next.generation) <= BigInt(state.current.generation)) return null;
    state.current = next;
    return "assigned";
  }
  if (!state.current || event.attempt !== state.current.attempt) return null;
  // Receipt frames identify their attempt, but carry no separate generation.
  if (event.kind === "receipts_recorded" || event.kind === "checkpoint_cut_recorded") {
    if (state.sawTest || !Array.isArray(event.receipts)) return null;
    const result = event.receipts.some((r) => r !== null && typeof r === "object" && !Array.isArray(r)
      && r.class === "test" && r.status === "exited" && r.interrupted === false && Number.isInteger(r.exit));
    if (!result) return null;
    state.sawTest = true;
    return "first_test_result";
  }
  if (event.generation !== state.current.generation) return null;
  if (event.kind === "grant_superseded") {
    state.current = null;
    return "superseded";
  }
  if (event.kind === "attempt_observed") {
    if (event.status === "running") return "running";
    // The authority keeps the job open after an exit, so this is the last event it writes unasked.
    if (event.status === "succeeded" || event.status === "failed") return event.status;
  }
  if (event.kind === "checkpoint_acknowledged") return "checkpoint";
  return null;
}

function cancels(this: ProgressCursor, { event }: FacadeEvent): boolean {
  return event.kind === "job_cancelled"
    || (event.kind === "task_finished" && event.task === this.primary && event.outcome === "cancelled");
}

/**
 * Follow one primary task. A slow reader holds one watch page, with no background fetch.
 * Ends after `succeeded` or `failed`: the live attempt exited, or the task finished.
 * A later continue is followed by a new call with the last cursor.
 */
export async function* followProgress(
  jobs: Pick<FabricJobs, "watch">,
  job: JobId,
  options: { cursor?: ProgressCursor | null; signal?: AbortSignal } = {},
): AsyncGenerator<Progress, void> {
  let state = options.cursor ? cursorSchema.parse(options.cursor) : null;
  if (state && state.job !== job) throw new ProtocolViolation("job_mismatch", "cursor names a different job");
  let after = state?.after ?? null;
  while (!options.signal?.aborted) {
    const page = await jobs.watch(job, { after, waitMs: 1000 });
    for (const [index, frame] of page.events.entries()) {
      if (options.signal?.aborted) return;
      let kind: Progress["kind"] | null;
      if (!state) {
        if (frame.event.kind !== "job_created") continue;
        state = { job, after: frame.seq, primary: field(TaskId, frame.event.primary),
          submittedAtMs: frame.at_ms, current: null, sawTest: false };
        kind = "submitted";
      } else {
        kind = milestone(state, frame);
      }
      if (!kind) continue;
      // A cancel that raced the exit is written in the same batch, right after it.
      if ((kind === "succeeded" || kind === "failed") && page.events.slice(index + 1).some(cancels, state)) continue;
      state.after = frame.seq;
      const elapsed = frame.at_ms - state.submittedAtMs;
      yield { kind, elapsedMs: elapsed < 0 ? null : elapsed, cursor: structuredClone(state) };
      if (kind === "succeeded" || kind === "failed") return;
    }
    if (page.closed === "finished") return;
    if (page.closed !== null) throw new ProtocolViolation("watch_closed", "authority closed the progress watch");
    after = page.next;
  }
}
