import { useCallback, useEffect, useState } from "react"
import { api } from "./api"
import type { Capsule } from "./approvals"

export type Activity = {
  state: string
  seq: number
  elapsed_ms: number
  background: number
  children: { id: string; parent?: string; state: string }[]
  plan_done?: number
  plan_total?: number
}

export type Job = {
  job: string
  title: string | null
  state: string
  job_state: string
  harness: string
  runner: string | null
  batch: string | null
  attempt: string | null
  queue_ms?: number | null
  active_ms?: number | null
  route_reason?: string | null
  cleanup?: string | null
  cost_usd?: number | null
  activity?: Activity
  diagnostic?: { reason: string; hint: string }
}

export type Usage = {
  attempts: number | null
  retries: number | null
  assigned_runners: number | null
  authority_span_ms: number | null
  attempt_running_ms: number | null
}

export type Fleet = {
  capsule?: Capsule
  fleet: { outcomes: Job[]; left_out: number; usage?: Usage } | null
  project: string
  writable: boolean
  error: string | null
}

export type Machine = {
  node: string
  this: boolean
  connected: boolean
  name?: string | null
  version?: string | null
  incompatible?: boolean
}
export type AgentState =
  | "ready"
  | "signed_out"
  | "locked"
  | "missing"
  | "unknown"
export type Detail = {
  os: string | null
  arch: string | null
  version: string | null
  slots: number | null
  agents: { claude: AgentState; codex: AgentState }
}

/// The part of a job's state a person acts on.
export type Phase = "ask" | "running" | "waiting" | "done" | "failed" | "lost"

const asks = [
  "waiting_for_permission",
  "waiting_for_input",
  "waiting_for_auth",
  "requires_action",
]

export function phase(job: Job): Phase {
  switch (job.state) {
    case "running":
    case "granted":
      return job.activity && asks.includes(job.activity.state)
        ? "ask"
        : "running"
    case "succeeded":
      return "done"
    case "failed":
    case "cancelled":
      return "failed"
    case "lost":
    case "unknown":
      return "lost"
    default:
      return "waiting"
  }
}

export const busy = (job: Job) => ["ask", "running"].includes(phase(job))

export const short = (id: string) => id.slice(-8)

export const named = (job: Job) => job.title ?? `Job ${short(job.job)}`

export const count = (n: number, one: string, many = one + "s") =>
  `${n} ${n === 1 ? one : many}`

export function span(ms: number) {
  const seconds = Math.round(ms / 1000)
  if (seconds < 60) return `${Math.max(seconds, 0)}s`
  const minutes = Math.floor(seconds / 60)
  if (minutes < 60) return `${minutes}m`
  const hours = Math.floor(minutes / 60)
  return hours < 48 ? `${hours}h ${minutes % 60}m` : `${Math.floor(hours / 24)}d`
}

const alphabet = "0123456789ABCDEFGHJKMNPQRSTVWXYZ"

/// A job's ID starts with the time it was made.
export const created = (job: string) =>
  [...job.slice(0, 10)].reduce((n, c) => n * 32 + alphabet.indexOf(c), 0)

export function machineName(
  node: string | null,
  machines: Machine[],
  details: Record<string, Detail | null>,
) {
  if (!node) return "Not placed yet"
  const machine = machines.find((m) => m.node === node)
  if (machine?.this) return "This machine"
  if (machine?.name) {
    const twins = machines.filter((m) => m.name === machine.name).length
    return twins > 1 ? `${machine.name} ${node.slice(4, 9)}` : machine.name
  }
  const os = details[node]?.os
  const kind =
    os === "macos" ? "Mac" : os === "linux" ? "Linux machine" : "Machine"
  return `${kind} ${node.slice(4, 9)}`
}

/// Calls `ask` after `ms`. Nobody looks at a hidden tab, so a call that comes
/// due there waits until the tab is shown. Returns what calls it off.
function later(ask: () => void, ms: number) {
  const timer = window.setTimeout(() => {
    if (!document.hidden) return ask()
    document.addEventListener("visibilitychange", ask, { once: true })
  }, ms)
  return () => {
    clearTimeout(timer)
    document.removeEventListener("visibilitychange", ask)
  }
}

/// Reads a path again and again while it is shown. An answer for another
/// path is never kept.
export function usePoll<T>(path: string | null, every: number) {
  const [state, set] = useState<{ path: string; data?: T; error?: string }>()
  const [turn, bump] = useState(0)
  useEffect(() => {
    if (!path) return
    let live = true
    let stop = () => {}
    async function tick() {
      try {
        const data = await api<T>(path!)
        if (live) set({ path: path!, data })
      } catch (err) {
        const error = err instanceof Error ? err.message : "Connection lost."
        if (live)
          set((old) => ({
            path: path!,
            data: old?.path === path ? old.data : undefined,
            error,
          }))
      } finally {
        if (live) stop = later(tick, every)
      }
    }
    void tick()
    return () => {
      live = false
      stop()
    }
  }, [path, every, turn])
  const refresh = useCallback(() => bump((n) => n + 1), [])
  const current = state?.path === path ? state : undefined
  return { data: current?.data, error: current?.error, refresh }
}

/// What each connected machine answers about its agents. It starts tools on
/// that machine, so it is asked once a minute and only while it is shown.
export function useDetails(machines: Machine[], shown: boolean) {
  const [details, set] = useState<Record<string, Detail | null>>({})
  const [turn, bump] = useState(0)
  const ids = machines
    .filter((m) => m.connected)
    .map((m) => (m.this ? "this:" : "") + m.node)
    .join(" ")
  useEffect(() => {
    if (!shown || !ids) return
    let live = true
    let stop = () => {}
    async function tick() {
      await Promise.all(
        ids.split(" ").map(async (id) => {
          const own = id.startsWith("this:")
          const node = own ? id.slice(5) : id
          const detail = await api<Detail>(
            `/api/machines/${own ? "this" : node}`,
          ).catch(() => null)
          if (live) set((old) => ({ ...old, [node]: detail }))
        }),
      )
      if (live) stop = later(tick, 60_000)
    }
    void tick()
    return () => {
      live = false
      stop()
    }
  }, [ids, shown, turn])
  const recheck = useCallback(() => {
    set({})
    bump((n) => n + 1)
  }, [])
  return { details, recheck }
}
