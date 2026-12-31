import { expect, jest, mock, test } from "bun:test"
import {
  matchesPreview,
  matchesPlacement,
  matchesRun,
  verifiedSelection,
} from "./approvals"

const pool = { primary: "node", model: "codex" }
const plan = {
  batch: "batch",
  goals: ["one", "two"],
  files: ["api.ts"],
  model: pool.model,
  digest: "draft",
}
const automatic = {
  ...pool,
  goal_indices: [0],
  max_starts: 1,
  replay_safe: true,
}
const scope = { goals: [["api.ts"], ["api.ts"]] }
const routed = { ...plan, automatic, scope, digest: "routed" }

test("initial previews cannot grant extra capacity or hide source files", () => {
  const fixed = {
    ...plan,
    capsule: { ...pool, goal_index: 1, replay_safe: true },
  }
  expect(matchesPreview(plan, "existing", 2)).toBe(true)
  expect(matchesPreview(fixed, "fixed", 2, pool)).toBe(true)
  expect(matchesPreview(fixed, "existing", 2, pool)).toBe(false)
  expect(matchesPreview(routed, "automatic", 2, pool)).toBe(false)
  expect(matchesPreview(plan, "automatic", 2, pool)).toBe(true)
  expect(matchesPreview({ ...plan, files: [] }, "automatic", 2, pool)).toBe(
    false,
  )
})

test("only the chosen jobs can gain the approved route in either order", () => {
  for (const i of [0, 1]) {
    const bound = { ...routed, automatic: { ...automatic, goal_indices: [i] } }
    expect(matchesPlacement(plan, bound, [i], pool)).toBe(true)
    expect(matchesPlacement(plan, bound, [1 - i], pool)).toBe(false)
  }
  expect(matchesPlacement(plan, routed, [], pool)).toBe(false)
  expect(matchesPlacement(plan, routed, [0], undefined)).toBe(false)
})

test("automatic placement requires one valid file list per job", () => {
  for (const invalid of [
    null,
    { goals: [["api.ts"]] },
    { goals: [[], ["api.ts"]] },
    { goals: [["api.ts", "api.ts"], ["api.ts"]] },
    { goals: [["secret"], ["api.ts"]] },
  ]) {
    const bound = { ...routed, scope: invalid }
    expect(matchesPlacement(plan, bound, [0], pool)).toBe(false)
    if (invalid)
      expect(matchesPreview({ ...plan, scope: invalid }, "existing", 2)).toBe(
        false,
      )
  }
  const files = ["api.ts", "private.ts"]
  const initial = { ...plan, files, scope }
  const rebinding = { ...routed, files }
  expect(matchesPlacement(initial, rebinding, [0], pool)).toBe(true)
  const changed = { goals: [["private.ts"], ["api.ts"]] }
  expect(
    matchesPlacement(initial, { ...rebinding, scope: changed }, [0], pool),
  ).toBe(false)
})

test("a second preview cannot alter the plan, pool or allowance", () => {
  for (const change of [
    { files: ["private"] },
    { goals: ["two", "one"] },
    { model: "other" },
    { digest: "draft" },
    { capsule: pool },
    { automatic: null },
    ...[
      { primary: "other" },
      { model: "other" },
      { max_starts: 2 },
      { replay_safe: false },
    ].map((overrides) => ({ automatic: { ...automatic, ...overrides } })),
  ])
    expect(matchesPlacement(plan, { ...routed, ...change }, [0], pool)).toBe(
      false,
    )
})

test("submission must return the previewed batch and one distinct job per goal", () => {
  const run = { batch: plan.batch, jobs: ["first", "second"] }
  expect(matchesRun(plan, run)).toBe(true)
  for (const change of [
    { batch: "other" },
    { jobs: ["first"] },
    { jobs: ["first", "first"] },
  ])
    expect(matchesRun(plan, { ...run, ...change })).toBe(false)
})

test("only a new digest for the same verified selection is acceptable", () => {
  const verification = { script_digest: "script", status: "pending" }
  const preview = {
    batch: "batch",
    jobs: ["one", "two"],
    digest: "selection",
    patch: "edits",
    head: "head",
    project: "sdk",
    files: ["one.ts", "two.ts"],
    applied: false,
    verification,
  }
  const result = {
    ...preview,
    digest: "verified",
    verification: { ...verification, status: "passed" },
  }
  expect(verifiedSelection(preview, result)).toBe(true)
  for (const change of [
    { digest: "selection" },
    { verification: null },
    { verification },
    { verification: { ...result.verification, script_digest: "other" } },
    { head: "other" },
    { project: "other" },
    { patch: "other" },
    { files: ["one.ts"] },
    { jobs: ["two"] },
    { batch: "other" },
    { applied: true },
  ])
    expect(verifiedSelection(preview, { ...result, ...change })).toBe(false)
})

test("a hidden tab stops asking and asks at once when it is shown", async () => {
  // Enough of React to mount a hook without a browser.
  let unmount
  mock.module("react", () => ({
    useCallback: (f) => f,
    useEffect: (f) => (unmount = f()),
    useState: (value) => [value, () => {}],
  }))
  const { useDetails, usePoll } = await import("./fleet")
  const page = Object.assign(new EventTarget(), { hidden: false })
  const fetch = mock(async () => Response.json({}))
  Object.assign(globalThis, {
    document: page,
    fetch,
    sessionStorage: { getItem: () => "token" },
    window: globalThis,
  })
  const asked = async (times) => {
    for (let i = 0; i < 20; i++) await Promise.resolve()
    expect(fetch).toHaveBeenCalledTimes(times)
    fetch.mockClear()
  }
  const turn = (hidden) => {
    page.hidden = hidden
    page.dispatchEvent(new Event("visibilitychange"))
  }
  const machine = { node: "node", this: true, connected: true }
  jest.useFakeTimers()
  try {
    for (const [mount, every] of [
      [() => usePoll("/api/fleet", 3000), 3000],
      [() => useDetails([machine], true), 60_000],
    ]) {
      mount()
      await asked(1)
      turn(true)
      for (let i = 0; i < 3; i++) {
        jest.advanceTimersByTime(every)
        await asked(0)
      }
      turn(false)
      await asked(1)
      // One timer goes on, and a short look away does not add to it.
      turn(true)
      turn(false)
      await asked(0)
      jest.advanceTimersByTime(every)
      await asked(1)
      turn(true)
      jest.advanceTimersByTime(every)
      unmount()
      turn(false)
      jest.advanceTimersByTime(every)
      await asked(0)
    }
  } finally {
    jest.useRealTimers()
  }
})
