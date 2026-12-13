export type Capsule = { primary: string; model: string }
export type Plan = {
  batch: string
  goals: string[]
  files: string[]
  digest: string
  model: string | null
  scope?: { goals: string[][] } | null
  capsule?: (Capsule & { goal_index: number; replay_safe: true }) | null
  automatic?:
    | (Capsule & {
        goal_indices: number[]
        max_starts: 1
        replay_safe: true
      })
    | null
}

export type Receipt = {
  batch: string
  jobs: string[]
  digest: string
  patch: string | null
  head: string
  project: string
  verification: { status: "pending" | "passed"; script_digest: string } | null
  applied: boolean
  files: string[]
}

const same = (left: unknown[], right: unknown[]) =>
  left.length === right.length && left.every((entry, i) => entry === right[i])

function validScope(plan: Plan) {
  const groups = plan.scope?.goals
  const files = new Set(plan.files)
  return (
    Array.isArray(groups) &&
    groups.length === plan.goals.length &&
    groups.every(
      (group) =>
        Array.isArray(group) &&
        group.length > 0 &&
        group.length === new Set(group).size &&
        group.every((file) => files.has(file)),
    )
  )
}

export function matchesPreview(
  plan: Plan,
  placement: string,
  agents: number,
  capsule?: Capsule,
) {
  if (plan.automatic || !plan.files?.length || plan.goals.length !== agents)
    return false
  if (plan.scope != null && !validScope(plan)) return false
  if (placement === "existing") return !plan.capsule
  if (!capsule) return false
  if (placement === "automatic")
    return !plan.capsule && plan.model === capsule.model
  return (
    placement === "fixed" &&
    agents >= 2 &&
    plan.capsule?.primary === capsule.primary &&
    plan.capsule.model === capsule.model &&
    plan.capsule.goal_index === agents - 1 &&
    plan.capsule.replay_safe === true
  )
}

// A second preview may add the selected route, never rewrite the proposed work.
export function matchesPlacement(
  plan: Plan,
  bound: Plan,
  eligible: number[],
  capsule?: Capsule,
) {
  const route = bound.automatic
  return (
    !!route &&
    !!capsule &&
    !bound.capsule &&
    route.primary === capsule.primary &&
    route.model === capsule.model &&
    route.max_starts === 1 &&
    route.replay_safe === true &&
    eligible.length > 0 &&
    same(route.goal_indices, eligible) &&
    bound.model === plan.model &&
    bound.model === route.model &&
    bound.digest !== plan.digest &&
    same(bound.goals, plan.goals) &&
    same(bound.files, plan.files) &&
    validScope(bound) &&
    (!plan.scope ||
      plan.scope.goals.every((group, i) => same(group, bound.scope!.goals[i])))
  )
}

export function matchesRun(plan: Plan, run: { batch: string; jobs: string[] }) {
  return (
    run.batch === plan.batch &&
    run.jobs.length === plan.goals.length &&
    new Set(run.jobs).size === run.jobs.length
  )
}

export function verifiedSelection(preview: Receipt, result: Receipt) {
  return (
    preview.verification?.status === "pending" &&
    result.verification?.status === "passed" &&
    result.verification.script_digest === preview.verification.script_digest &&
    !result.applied &&
    result.batch === preview.batch &&
    same(result.jobs, preview.jobs) &&
    result.digest !== preview.digest &&
    result.patch === preview.patch &&
    result.head === preview.head &&
    result.project === preview.project &&
    same(result.files, preview.files)
  )
}
