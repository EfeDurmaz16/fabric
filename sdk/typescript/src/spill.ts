import { z } from "zod";

const name = z.string().regex(/^[a-zA-Z0-9][a-zA-Z0-9_.-]{0,127}$/);
const duration = z.number().positive();
const decision = z.object({
  runner: name,
  local: name,
  localSlots: z.int().positive(),
  pending: z.int().nonnegative(),
});

/** Keep one history per trusted pool and comparable class of checks. */
export class SpillHistory {
  readonly #means = new Map<string, number>();

  /** Record only verified commands, including transport but excluding queueing. */
  observe(runner: string, elapsedMs: number): void {
    const previous = this.estimate(runner);
    duration.parse(elapsedMs);
    // Same half-weight as harness.ts. Avoid adding two large durations.
    this.#means.set(runner, previous === undefined ? elapsedMs : previous + (elapsedMs - previous) / 2);
  }

  estimate(runner: string): number | undefined {
    return this.#means.get(name.parse(runner));
  }

  /**
   * Consult after eligibility checks, before taking one more remote job.
   * Count queued local-compatible checks including the candidate. Assume
   * local slots are free now, so uncertain in-flight work favors staying local.
   */
  allow(input: z.input<typeof decision>): boolean {
    const { runner, local, localSlots, pending } = decision.parse(input);
    if (runner === local) throw new Error("Expected distinct local and remote runners");
    if (!pending) return false;
    const remoteMs = this.#means.get(runner);
    const localMs = this.#means.get(local);
    if (remoteMs === undefined || localMs === undefined) return true;
    return remoteMs < localMs * Math.ceil(pending / localSlots);
  }
}
