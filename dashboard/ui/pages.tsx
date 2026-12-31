import type { ReactNode } from "react"
import {
  busy,
  count,
  created,
  named,
  phase,
  short,
  span,
  type AgentState,
  type Detail,
  type Fleet,
  type Job,
  type Machine,
} from "./fleet"
import { JobTable, MachinePicture, Progress, Tag } from "./parts"

export type Route =
  | { page: "home" | "jobs" | "reviews" | "machines" | "agents" }
  | { page: "job" | "run"; id: string }

export type Dialog =
  | { kind: "new" }
  | { kind: "review"; batch: string }
  | { kind: "invite" }
  | { kind: "signin"; agent: Agent; node: string; locked: boolean }
  | { kind: "remove"; node: string }
  | { kind: "stop"; job: string }

export type View = {
  jobs: Job[]
  machines: Machine[]
  details: Record<string, Detail | null>
  writable: boolean
  place: (node: string | null) => string
  go: (route: Route) => void
  show: (dialog: Dialog) => void
}

export type Agent = "claude" | "codex"
const AGENTS: [Agent, string, string][] = [
  ["claude", "claude-code", "Claude Code"],
  ["codex", "codex", "Codex"],
]
export const agentName = (agent: Agent) =>
  AGENTS.find(([key]) => key === agent)![2]

export function Top({
  title,
  text,
  children,
}: {
  title: string
  text?: string
  children?: ReactNode
}) {
  return (
    <div className="top">
      <div>
        <h1>{title}</h1>
        {text && <p>{text}</p>}
      </div>
      {children && <div className="actions">{children}</div>}
    </div>
  )
}

function Empty({ title, text }: { title: string; text: string }) {
  return (
    <div className="card empty">
      <h2>{title}</h2>
      <p>{text}</p>
    </div>
  )
}

const newRun = ({ writable, show }: View) =>
  writable && (
    <button className="primary" onClick={() => show({ kind: "new" })}>
      New run
    </button>
  )

const waitsFor: Record<string, string> = {
  waiting_for_permission: "asks for your permission",
  waiting_for_input: "waits for your answer",
  waiting_for_auth: "needs you to sign in",
  requires_action: "needs you",
}

const signedOut = ({ machines, details }: View) =>
  machines.flatMap(({ node }) =>
    AGENTS.flatMap(([agent]) => {
      const state = details[node]?.agents[agent]
      return state === "signed_out" || state === "locked"
        ? [{ node, agent, locked: state === "locked" }]
        : []
    }),
  )

/// What only a person can unblock.
export const needs = (view: View) =>
  view.jobs.filter((job) => phase(job) === "ask").length +
  signedOut(view).length

export function Overview(view: View) {
  const { jobs, place, go, show } = view
  const running = jobs.filter(busy)
  const waiting = needs(view)
  return (
    <>
      <Top
        title={
          running.length
            ? `${count(running.length, "job is", "jobs are")} running`
            : "Nothing is running"
        }
        text={
          waiting
            ? `${count(waiting, "thing is", "things are")} waiting for you.`
            : "Nothing is waiting for you."
        }
      >
        {newRun(view)}
      </Top>
      {waiting > 0 && (
        <div className="card need">
          {jobs
            .filter((job) => phase(job) === "ask")
            .map((job) => (
              <div className="row" key={job.job}>
                <div>
                  <Tag harness={job.harness} />{" "}
                  {waitsFor[job.activity!.state] ?? "needs you"} on{" "}
                  {place(job.runner)}
                  <p>{named(job)}</p>
                </div>
                <button
                  className="primary small"
                  onClick={() => go({ page: "job", id: job.job })}
                >
                  Look
                </button>
              </div>
            ))}
          {signedOut(view).map(({ node, agent, locked }) => (
            <div className="row" key={node + agent}>
              <div>
                {agentName(agent)} is signed out on {place(node)}
                <p>Jobs for {agentName(agent)} cannot run there yet.</p>
              </div>
              <button
                className="primary small"
                onClick={() => show({ kind: "signin", agent, node, locked })}
              >
                Sign in
              </button>
            </div>
          ))}
        </div>
      )}
      <section>
        <div className="sh">
          <h2>{running.length ? "Running" : "Latest jobs"}</h2>
          {jobs.length > 0 && (
            <button className="link" onClick={() => go({ page: "jobs" })}>
              All jobs
            </button>
          )}
        </div>
        {jobs.length ? (
          <JobTable
            jobs={(running.length ? running : jobs).slice(0, 6)}
            place={place}
            open={(id) => go({ page: "job", id })}
          />
        ) : (
          <Empty
            title="No jobs yet"
            text={
              view.writable
                ? "Start a run. You see the plan before any agent starts."
                : "Open the dashboard from a Git project to start a run."
            }
          />
        )}
      </section>
      <section>
        <div className="sh">
          <h2>Machines</h2>
          {view.writable && (
            <button className="link" onClick={() => show({ kind: "invite" })}>
              Add a machine
            </button>
          )}
        </div>
        <div className="fleet">
          {view.machines.map((machine) => (
            <MachineCard key={machine.node} machine={machine} view={view} />
          ))}
        </div>
      </section>
    </>
  )
}

const load = (jobs: Job[], node: string, detail?: Detail | null) => {
  const used = jobs.filter((job) => busy(job) && job.runner === node).length
  return detail?.slots != null
    ? `${used} of ${detail.slots} busy`
    : used
      ? count(used, "job")
      : "Free"
}

function MachineCard({ machine, view }: { machine: Machine; view: View }) {
  const detail = view.details[machine.node]
  return (
    <button
      className="card machine"
      onClick={() => view.go({ page: "machines" })}
    >
      <MachinePicture os={detail?.os} off={!machine.connected} />
      <h3>{view.place(machine.node)}</h3>
      <p>
        {machine.connected
          ? load(view.jobs, machine.node, detail)
          : "Not connected"}
      </p>
    </button>
  )
}

export function Jobs({
  view,
  search,
  setSearch,
  filter,
  setFilter,
}: {
  view: View
  search: string
  setSearch: (text: string) => void
  filter: string
  setFilter: (state: string) => void
}) {
  const { jobs, place, go } = view
  const running = jobs.filter(busy).length
  const waiting = jobs.filter((job) => phase(job) === "waiting").length
  const words = search.trim().toLowerCase()
  const visible = jobs.filter(
    (job) =>
      (filter === "all" ||
        (filter === "running" && busy(job)) ||
        phase(job) === filter) &&
      [job.job, job.title, job.harness, job.runner, job.batch]
        .join(" ")
        .toLowerCase()
        .includes(words),
  )
  return (
    <>
      <Top
        title="Jobs"
        text={`${running} running, ${waiting} waiting to start.`}
      >
        {newRun(view)}
      </Top>
      <div className="tools">
        <input
          type="search"
          aria-label="Search jobs"
          placeholder="Search by name, machine or run ID"
          value={search}
          onChange={(event) => {
            const id = event.target.value.trim()
            if (/^[0-9a-f]{64}$/.test(id)) go({ page: "run", id })
            else setSearch(event.target.value)
          }}
        />
        <select
          aria-label="Job state"
          value={filter}
          onChange={(event) => setFilter(event.target.value)}
        >
          <option value="all">All jobs</option>
          <option value="ask">Waiting for you</option>
          <option value="running">Running</option>
          <option value="waiting">Waiting to start</option>
          <option value="done">Done</option>
          <option value="failed">Failed or stopped</option>
          <option value="lost">No contact</option>
        </select>
      </div>
      {visible.length ? (
        <JobTable
          jobs={visible}
          place={place}
          open={(id) => go({ page: "job", id })}
        />
      ) : (
        <Empty
          title={jobs.length ? "No match" : "No jobs yet"}
          text={
            jobs.length
              ? "Try another word or another state."
              : "Jobs from every project on this machine show up here."
          }
        />
      )}
    </>
  )
}

export function Reviews({ view }: { view: View }) {
  const runs = new Map<string, Job[]>()
  for (const job of view.jobs)
    if (job.batch) runs.set(job.batch, [...(runs.get(job.batch) ?? []), job])
  const finished = [...runs].filter(([, jobs]) =>
    jobs.some((job) => phase(job) === "done"),
  )
  return (
    <>
      <Top
        title="Reviews"
        text="Look at what the agents changed, then apply it to your checkout."
      />
      {finished.length ? (
        <div className="card reviews">
          <div className="row head">
            <span>Run</span>
            <span>Made by</span>
            <span>Finished</span>
            <span className="right">Started</span>
          </div>
          {finished.map(([batch, jobs]) => {
            const done = jobs.filter((job) => phase(job) === "done").length
            return (
              <button
                className="row"
                key={batch}
                onClick={() => view.show({ kind: "review", batch })}
              >
                <span className="name">
                  {named(jobs[0]!)}
                  {jobs.length > 1 && (
                    <span className="mute"> and {jobs.length - 1} more</span>
                  )}
                </span>
                <span className="tags">
                  {[...new Set(jobs.map((job) => job.harness))].map((name) => (
                    <Tag key={name} harness={name} />
                  ))}
                </span>
                <span className="soft">
                  {done} of {jobs.length}
                </span>
                <span className="right mute">
                  {span(Date.now() - created(jobs[0]!.job))} ago
                </span>
              </button>
            )
          })}
        </div>
      ) : (
        <Empty
          title="Nothing to review"
          text="A run shows up here when its first job is done."
        />
      )}
    </>
  )
}

const systems: Record<string, string> = { macos: "macOS", linux: "Linux" }

export function Machines({ view }: { view: View }) {
  const { machines, details, jobs, place, show, writable } = view
  const connected = machines.filter((m) => m.connected).length
  return (
    <>
      <Top
        title="Machines"
        text={
          machines.length === 1
            ? "Only this machine so far."
            : `${connected} of ${machines.length} connected.`
        }
      >
        {writable && (
          <button className="primary" onClick={() => show({ kind: "invite" })}>
            Add a machine
          </button>
        )}
      </Top>
      <div className="card machines">
        <div className="row head">
          <span />
          <span>Name</span>
          <span>Agents ready</span>
          <span>Jobs</span>
          <span />
        </div>
        {machines.map((machine) => {
          const { node, connected, this: own } = machine
          const detail = details[node]
          const ready = AGENTS.filter(
            ([agent]) => detail?.agents[agent] === "ready",
          )
          return (
            <div className="row" key={node}>
              <MachinePicture os={detail?.os} off={!connected} />
              <div>
                {place(node)}
                <p>
                  {[
                    detail?.os && (systems[detail.os] ?? detail.os),
                    (detail?.version ?? machine.version) &&
                      `Fabric ${detail?.version ?? machine.version}`,
                    !connected && !machine.incompatible && "Not connected",
                  ]
                    .filter(Boolean)
                    .join(", ")}
                </p>
                {machine.incompatible && (
                  <p className="warn">
                    It cannot work with this machine. Install the same Fabric on
                    both.
                  </p>
                )}
              </div>
              <span className="tags">
                {ready.length ? (
                  ready.map(([agent, harness]) => (
                    <Tag key={agent} harness={harness} />
                  ))
                ) : (
                  <span className="mute">
                    {!connected
                      ? ""
                      : detail === undefined
                        ? "Checking"
                        : detail
                          ? "None"
                          : "No answer"}
                  </span>
                )}
              </span>
              <span className="soft">
                {connected ? load(jobs, node, detail) : ""}
              </span>
              <span className="right">
                {!own && writable && (
                  <button
                    className="link"
                    aria-label={`Remove ${place(node)}`}
                    onClick={() => show({ kind: "remove", node })}
                  >
                    Remove
                  </button>
                )}
              </span>
            </div>
          )
        })}
      </div>
    </>
  )
}

export function Agents({ view, recheck }: { view: View; recheck: () => void }) {
  const { machines, details, place, show } = view
  const cell = (node: string, agent: Agent, state?: AgentState) => {
    switch (state) {
      case "ready":
        return "Ready"
      case "missing":
        return <span className="mute">Not installed</span>
      case "unknown":
        return <span className="mute">Unknown</span>
      case "signed_out":
      case "locked":
        return (
          <button
            className="primary small"
            aria-label={`Sign in to ${agentName(agent)} on ${place(node)}`}
            onClick={() =>
              show({ kind: "signin", agent, node, locked: state === "locked" })
            }
          >
            Sign in
          </button>
        )
      case undefined:
        return (
          <span className="mute">
            {details[node] === null ? "No answer" : "Checking"}
          </span>
        )
    }
  }
  return (
    <>
      <Top
        title="Agents"
        text="Each machine signs in once, with the agent's own login. The login stays on that machine."
      >
        <button onClick={recheck}>Check again</button>
      </Top>
      <div className="card agents">
        <div className="row head">
          <span>Machine</span>
          {AGENTS.map(([agent, , name]) => (
            <span key={agent}>{name}</span>
          ))}
        </div>
        {machines.map(({ node, connected }) => (
          <div className="row" key={node}>
            <span>{place(node)}</span>
            {AGENTS.map(([agent, , name]) => (
              <span key={agent} data-agent={name}>
                {connected ? (
                  cell(node, agent, details[node]?.agents[agent])
                ) : (
                  <span className="mute">Not connected</span>
                )}
              </span>
            ))}
          </div>
        ))}
      </div>
    </>
  )
}

const doing: Record<string, string> = {
  idle: "Idle",
  running: "Working",
  waiting_for_model: "Waiting for the model",
  generating: "Writing",
  executing_tool: "Running a tool",
  waiting_for_permission: "Waiting for your permission",
  waiting_for_input: "Waiting for your answer",
  waiting_for_auth: "Waiting for a sign-in",
  waiting_for_dependency: "Waiting for another job",
  requires_action: "Waiting for you",
  checkpointing: "Saving its place",
  restoring: "Going on from its saved place",
  unknown: "Not saying",
}

export function JobPage({ job, view }: { job?: Job; view: View }) {
  if (!job)
    return (
      <Empty
        title="Job not found"
        text="It may be older than the list this machine keeps."
      />
    )
  const { activity } = job
  const state = phase(job)
  const open = ["ask", "running", "waiting", "lost"].includes(state)
  const facts: [string, ReactNode][] = [
    ["Agent", <Tag harness={job.harness} />],
    ["Machine", view.place(job.runner)],
  ]
  if (job.route_reason) facts.push(["Why there", job.route_reason])
  if (job.queue_ms != null) facts.push(["Waited", span(job.queue_ms)])
  if (job.active_ms != null) facts.push(["Worked", span(job.active_ms)])
  if (job.cleanup) facts.push(["Cloud machine", job.cleanup])
  if (job.cost_usd != null) facts.push(["Cost", `USD ${job.cost_usd}`])
  facts.push(["Job", <code>{job.job}</code>])
  return (
    <>
      <Top
        title={named(job)}
        text={`Started ${span(Date.now() - created(job.job))} ago`}
      >
        {job.batch && state === "done" && (
          <button
            className="primary"
            onClick={() => view.show({ kind: "review", batch: job.batch! })}
          >
            Review
          </button>
        )}
        {open && view.writable && (
          <button onClick={() => view.show({ kind: "stop", job: job.job })}>
            Stop
          </button>
        )}
      </Top>
      <div className="split">
        <div>
          <div className="card now">
            <Progress job={job} />
            {activity && open && (
              <p>
                {doing[activity.state] ?? "Working"}
                {activity.background > 0 &&
                  `, ${count(activity.background, "command")} in the background`}
              </p>
            )}
            {job.diagnostic && (
              <p>
                {job.diagnostic.reason}. {job.diagnostic.hint}
              </p>
            )}
            {activity?.state === "waiting_for_permission" && (
              <p>
                Fabric knows the kind of request, not the exact command. Check
                the agent on its machine, then decide in the terminal with{" "}
                <code>fabric managed permission</code>.
              </p>
            )}
          </div>
          {activity && activity.children.length > 0 && (
            <section>
              <div className="sh">
                <h2>Its helpers</h2>
              </div>
              <div className="card helpers">
                {activity.children.map((child) => (
                  <div className="row" key={child.id}>
                    <code>{short(child.id)}</code>
                    <span className="soft">
                      {doing[child.state] ?? "Working"}
                    </span>
                  </div>
                ))}
              </div>
            </section>
          )}
        </div>
        <dl className="facts">
          {facts.map(([name, value]) => (
            <div key={name}>
              <dt>{name}</dt>
              <dd>{value}</dd>
            </div>
          ))}
          {job.batch && (
            <div>
              <dt>Run</dt>
              <dd>
                <button
                  className="link"
                  onClick={() => view.go({ page: "run", id: job.batch! })}
                >
                  See every job in it
                </button>
              </dd>
            </div>
          )}
        </dl>
      </div>
    </>
  )
}

export function RunPage({
  id,
  fleet,
  view,
}: {
  id: string
  fleet?: Fleet
  view: View
}) {
  const jobs = fleet?.fleet?.outcomes ?? []
  const usage = fleet?.fleet?.usage
  const done = jobs.filter((job) => phase(job) === "done").length
  const facts: [string, string][] = []
  if (usage?.authority_span_ms != null)
    facts.push(["From start to end", span(usage.authority_span_ms)])
  if (usage?.attempt_running_ms != null)
    facts.push(["All agents together", span(usage.attempt_running_ms)])
  if (usage?.assigned_runners != null)
    facts.push(["Machines", String(usage.assigned_runners)])
  if (usage?.retries != null) facts.push(["Retries", String(usage.retries)])
  return (
    <>
      <Top
        title={jobs.length ? `A run of ${count(jobs.length, "job")}` : "Run"}
        text={jobs.length ? `${done} of ${jobs.length} done.` : undefined}
      >
        {done > 0 && (
          <button
            className="primary"
            onClick={() => view.show({ kind: "review", batch: id })}
          >
            Review
          </button>
        )}
      </Top>
      {jobs.length > 0 && (
        <JobTable
          jobs={jobs}
          place={view.place}
          open={(job) => view.go({ page: "job", id: job })}
        />
      )}
      {facts.length > 0 && (
        <dl className="facts wide-facts">
          {facts.map(([name, value]) => (
            <div key={name}>
              <dt>{name}</dt>
              <dd>{value}</dd>
            </div>
          ))}
        </dl>
      )}
    </>
  )
}
