import { createInertiaApp } from "@inertiajs/react"
import { createRoot } from "react-dom/client"
import { useState, useEffect, useRef, type ReactNode } from "react"
import { api } from "./api"
import { Review } from "./Review"
import { NewRun } from "./NewRun"
import type { Capsule } from "./approvals"

type Activity = {
  state: string
  seq: number
  elapsed_ms: number
  background: number
  children: { id: string; parent?: string; state: string }[]
  plan_done?: number
  plan_total?: number
}

type Job = {
  job: string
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
type Usage = {
  attempts: number | null
  retries: number | null
  assigned_runners: number | null
  authority_span_ms: number | null
  attempt_running_ms: number | null
}
type Page = {
  capsule?: Capsule
  fleet: { outcomes: Job[]; left_out: number; usage?: Usage } | null
  project: string
  writable: boolean
  error: string | null
}
type Panel =
  | { kind: "new" }
  | { kind: "job"; id: string }
  | { kind: "review"; batch: string }
const short = (id: string) => id.slice(-8)
const active = (job: Job) =>
  ["running", "starting", "dispatched", "assigned"].includes(job.state)

function Modal({
  close,
  writing,
  children,
}: {
  close: () => void
  writing: boolean
  children: ReactNode
}) {
  const ref = useRef<HTMLDialogElement>(null)
  useEffect(() => {
    const modal = ref.current!
    modal.showModal()
    return () => modal.close()
  }, [])
  return (
    <dialog
      ref={ref}
      aria-label="Fleet actions"
      aria-busy={writing}
      onCancel={(event) => {
        if (writing) event.preventDefault()
        else close()
      }}
    >
      <button
        className="close"
        aria-label="Close"
        onClick={close}
        disabled={writing}
      >
        ×
      </button>
      {children}
    </dialog>
  )
}

const batchId = (value: string | null) =>
  value && /^[0-9a-f]{64}$/.test(value) ? value : ""

const elapsed = (ms?: number | null) =>
  ms == null
    ? "Unknown"
    : ms < 1000
      ? `${ms} ms`
      : `${(ms / 1000).toFixed(1)} s`

function activitySummary(activity: Activity) {
  const { state, plan_done, plan_total, background, children } = activity
  return [
    state.replaceAll("_", " "),
    plan_done != null && plan_total != null && `Plan ${plan_done}/${plan_total}`,
    background > 0 && `${background} in background`,
    children.length > 0 &&
      `${children.length} child agent${children.length === 1 ? "" : "s"}`,
  ]
    .filter(Boolean)
    .join(" · ")
}

function JobDetails({
  detail,
  batch,
  track,
  review,
}: {
  detail: Job
  batch: string
  track: (id: string) => void
  review: (id: string) => void
}) {
  return (
    <>
      <h2>Job details</h2>
      {detail.activity && (
        <dl className="decision">
          <dt>Last activity</dt>
          <dd aria-live="polite">{activitySummary(detail.activity)}</dd>
          <dt>Report</dt>
          <dd>
            #{detail.activity.seq} at {elapsed(detail.activity.elapsed_ms)} into
            the attempt
          </dd>
          {detail.activity.children.length > 0 && (
            <>
              <dt>Child agents</dt>
              <dd>
                {detail.activity.children.map((child) => (
                  <div key={child.id}>
                    <code>{short(child.id)}</code> ·{" "}
                    {child.state.replaceAll("_", " ")}
                    {child.parent && (
                      <> · parent <code>{short(child.parent)}</code></>
                    )}
                  </div>
                ))}
              </dd>
            </>
          )}
        </dl>
      )}
      {[
        "job",
        "harness",
        "state",
        "job_state",
        "runner",
        "attempt",
        "batch",
      ].map((k) => (
        <p key={k}>
          {k.replace("_", " ")}
          <br />
          <code>{String(detail[k as keyof Job] ?? "Pending")}</code>
        </p>
      ))}
      <dl className="decision">
        <dt>Placement</dt>
        <dd>
          {detail.route_reason ??
            (!batch && detail.batch ? "Track batch for details" : "Unknown")}
        </dd>
        <dt>Queue</dt>
        <dd>{elapsed(detail.queue_ms)}</dd>
        <dt>Active attempt</dt>
        <dd>{elapsed(detail.active_ms)}</dd>
        <dt>Cleanup</dt>
        <dd>{detail.cleanup ?? "Unknown"}</dd>
        <dt>Cost</dt>
        <dd>
          {detail.cost_usd == null ? "Unknown" : `USD ${detail.cost_usd}`}
        </dd>
      </dl>
      {detail.diagnostic && (
        <p className="error">
          {detail.diagnostic.reason} · {detail.diagnostic.hint}
        </p>
      )}
      {detail.batch && (
        <div className="actions">
          {batch !== detail.batch && (
            <button onClick={() => track(detail.batch!)}>Track batch</button>
          )}
          <button onClick={() => review(detail.batch!)}>Review batch</button>
        </div>
      )}
    </>
  )
}

function JobTable({
  visible,
  batch,
  track,
  setPanel,
}: {
  visible: Job[]
  batch: string
  track: (id: string) => void
  setPanel: (next: Panel) => void
}) {
  return (
    <div className="table">
      <div className="row labels">
        <span>Job</span>
        <span>Attempt status</span>
        <span>Runner</span>
        <span>Batch</span>
      </div>
      {visible.map((job) => (
        <div className="row" key={job.job}>
          <button
            className="link"
            onClick={() => setPanel({ kind: "job", id: job.job })}
          >
            {job.harness} <code>{short(job.job)}</code>
          </button>
          <span>
            <i className={job.state} />
            {job.state}
          </span>
          <code title={job.runner ?? ""}>
            {job.runner ? short(job.runner) : "Unassigned"}
          </code>
          {job.batch ? (
            <div className="bar batch-links">
              {!batch && (
                <button className="link" onClick={() => track(job.batch!)}>
                  Track <code>{short(job.batch)}</code>
                </button>
              )}
              <button
                className="link"
                aria-label={`Review batch ${short(job.batch)}`}
                onClick={() => setPanel({ kind: "review", batch: job.batch! })}
              >
                Review ›
              </button>
            </div>
          ) : (
            <span className="muted">No batch</span>
          )}
          {(job.activity ||
            job.route_reason ||
            job.queue_ms != null ||
            job.active_ms != null ||
            job.cleanup) && (
            <div className="placement muted">
              {job.activity && (
                <span>Last activity · {activitySummary(job.activity)}</span>
              )}
              {job.route_reason && <span>{job.route_reason}</span>}
              {job.queue_ms != null && (
                <span>Queue {elapsed(job.queue_ms)}</span>
              )}
              {job.active_ms != null && (
                <span>Active {elapsed(job.active_ms)}</span>
              )}
              {job.cleanup && <span>Cleanup · {job.cleanup}</span>}
            </div>
          )}
        </div>
      ))}
    </div>
  )
}

function Dashboard(initial: Page) {
  const [data, setData] = useState(initial)
  const [writing, setWriting] = useState(false)
  const [panel, setPanel] = useState<Panel>()
  const [message, notify] = useState("")
  const [search, query] = useState("")
  const [batch, setBatch] = useState(() =>
    batchId(new URLSearchParams(location.search).get("batch")),
  )
  function track(id: string) {
    setBatch(id)
    query("")
    select("All states")
    view("Jobs")
    setPanel(undefined)
    history.replaceState(history.state, "", id ? `?batch=${id}` : "/")
  }
  const [filter, select] = useState("All states")
  const [tab, view] = useState("Jobs")
  const [refresh, bump] = useState(0)
  useEffect(() => {
    let live = true
    let timer: number
    async function tick() {
      try {
        const next = await api<Page>(
          batch ? `/api/fleet?batch=${batch}` : "/api/fleet",
        )
        if (live) setData(next)
      } catch (e) {
        if (live)
          setData((old) => ({
            ...old,
            error: e instanceof Error ? e.message : "Connection lost.",
          }))
      } finally {
        if (live) timer = window.setTimeout(tick, 3000)
      }
    }
    void tick()
    return () => {
      live = false
      clearTimeout(timer)
    }
  }, [refresh, batch])
  const jobs = (data.fleet?.outcomes ?? []).filter(
    (j) => !batch || j.batch === batch,
  )
  const usage = batch && jobs.length && !data.error ? data.fleet?.usage : null
  const states = ["All states", ...new Set(jobs.map((j) => j.state))]
  const visible = jobs.filter(
    (j) =>
      (filter === states[0] || j.state === filter) &&
      [j.job, j.harness, j.runner, j.batch]
        .join(" ")
        .toLowerCase()
        .includes(search.trim().toLowerCase()),
  )
  const runners = [
    ...new Set(visible.flatMap((j) => (j.runner ? [j.runner] : []))),
  ]
  const detail =
    panel?.kind === "job" ? jobs.find((j) => j.job === panel.id) : undefined
  function done(text: string, id = batch) {
    track(id)
    notify(text)
    bump((n) => n + 1)
  }
  return (
    <>
      <header>
        <div className="wrap bar">
          <svg
            width="27"
            height="27"
            viewBox="0 0 28 28"
            fill="currentColor"
            aria-label="Fabric"
          >
            <path d="M1 8 15 1v5L1 13zm0 8 14-7v5L1 21zm0 8 14-7v5L5 27H1zM18 2l9 5v5l-9-5zm0 8 9 5v5l-9-5zm0 8 6 3-5 3-1-1z" />
          </svg>
          <strong>Fabric</strong>
          <span className="slash">/</span>
          <span className="project">{data.project}</span>
          <span className="online">
            <i className={data.error ? "failed" : "succeeded"} />
            {data.error ? "Offline" : "Connected"}
          </span>
        </div>
        <nav className="wrap">
          {["Jobs", "Runners"].map((t) => (
            <button key={t} aria-pressed={t === tab} onClick={() => view(t)}>
              {t}
            </button>
          ))}
        </nav>
      </header>
      <main className="wrap">
        <div className="title">
          <h1>{tab}</h1>
          {data.writable ? (
            <button
              className="primary"
              onClick={() => setPanel({ kind: "new" })}
            >
              + New run
            </button>
          ) : (
            <span>Read only</span>
          )}
        </div>
        {batch && (
          <div className="bar batch">
            <span>
              Batch <code>{batch}</code>
            </span>
            <button onClick={() => track("")}>All jobs</button>
          </div>
        )}
        {data.error && (
          <p className="error" role="alert">
            {data.error}
          </p>
        )}
        {message && (
          <p role="status">
            {message} <button onClick={() => notify("")}>Dismiss</button>
          </p>
        )}
        <div className="metrics">
          {[
            ["Total jobs", jobs.length],
            ["Running", jobs.filter(active).length],
            ["Succeeded", jobs.filter((j) => j.state === "succeeded").length],
            ["Failed", jobs.filter((j) => j.state === "failed").length],
          ].map(([name, count]) => (
            <div key={name}>
              {name}
              <b>{data.error ? "?" : count}</b>
            </div>
          ))}
        </div>
        {usage && (
          <p className="placement muted">
            <span>Batch elapsed {elapsed(usage.authority_span_ms)}</span>
            <span>Summed running time {elapsed(usage.attempt_running_ms)}</span>
            <span>Attempts {usage.attempts ?? "Unknown"}</span>
            <span>Retries {usage.retries ?? "Unknown"}</span>
            <span>Assigned runners {usage.assigned_runners ?? "Unknown"}</span>
          </p>
        )}
        <div className="bar tools">
          <input
            aria-label="Search fleet"
            type="search"
            placeholder={
              batch ? "Search this batch…" : "Search jobs or batch ID…"
            }
            value={search}
            onChange={(event) => {
              const id = batchId(event.target.value.trim())
              if (id) track(id)
              else query(event.target.value)
            }}
          />
          <select
            aria-label="Job state"
            value={filter}
            onChange={(e) => select(e.target.value)}
          >
            {[...new Set([...states, filter])].map((s) => (
              <option key={s}>{s}</option>
            ))}
          </select>
        </div>
        {tab === "Jobs" && visible.length > 0 ? (
          <JobTable
            visible={visible}
            batch={batch}
            track={track}
            setPanel={setPanel}
          />
        ) : tab === "Runners" && runners.length > 0 ? (
          <div className="table">
            {runners.map((r) => (
              <div className="bar runner" key={r}>
                <code>{r}</code>
                <button
                  onClick={() => {
                    view("Jobs")
                    query(r)
                  }}
                >
                  View jobs ({visible.filter((j) => j.runner === r).length})
                </button>
              </div>
            ))}
          </div>
        ) : (
          <section>
            <h2>
              {jobs.length
                ? "No matches"
                : data.error
                  ? "Fleet unavailable"
                  : "No jobs yet"}
            </h2>
            {jobs.length ? (
              <button
                onClick={() => {
                  query("")
                  select(states[0])
                  view("Jobs")
                }}
              >
                Show all jobs
              </button>
            ) : (
              <p>
                {data.writable
                  ? "Create a run to preview a plan before starting agents."
                  : "Run fabric from a Git project to see its jobs here."}
              </p>
            )}
          </section>
        )}
        <footer>
          Local node ·{" "}
          {tab === "Jobs"
            ? batch
              ? "Selected batch"
              : "All projects"
            : "Runners observed on matching jobs"}{" "}
          · Updates every 3s
          {!!data.fleet?.left_out &&
            " · " + data.fleet.left_out + " jobs omitted"}
        </footer>
      </main>
      {panel && (
        <Modal writing={writing} close={() => setPanel(undefined)}>
          {panel.kind === "new" ? (
            <NewRun writing={setWriting} done={done} capsule={data.capsule} />
          ) : panel.kind === "review" ? (
            <Review
              writing={setWriting}
              batch={panel.batch}
              project={data.project}
              writable={data.writable}
              done={done}
            />
          ) : detail ? (
            <JobDetails
              detail={detail}
              batch={batch}
              track={track}
              review={(id) => setPanel({ kind: "review", batch: id })}
            />
          ) : (
            <p>Job unavailable</p>
          )}
        </Modal>
      )}
    </>
  )
}
void createInertiaApp({
  resolve: () => Dashboard,
  setup({ el, App, props }) {
    createRoot(el).render(<App {...props} />)
  },
})
