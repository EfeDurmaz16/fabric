import { createInertiaApp } from "@inertiajs/react"
import { createRoot } from "react-dom/client"
import { useState, useEffect, useRef, type ReactNode } from "react"
import { api } from "./api"
import { Review } from "./Review"

type Job = {
  job: string
  state: string
  job_state: string
  harness: string
  runner: string | null
  batch: string | null
  attempt: string | null
  diagnostic?: { reason: string; hint: string }
}
type Capsule = { primary: string; model: string }
type Page = {
  capsule?: Capsule
  fleet: { outcomes: Job[]; left_out: number } | null
  project: string
  writable: boolean
  error: string | null
}
type Panel =
  | { kind: "new" }
  | { kind: "job"; id: string }
  | { kind: "review"; batch: string }
type Plan = {
  goals: string[]
  digest: string
  model: string | null
  capsule?: (Capsule & { goal_index: number; replay_safe: true }) | null
}
const short = (id: string) => id.slice(-8)
const active = (job: Job) =>
  ["running", "starting", "dispatched", "assigned"].includes(job.state)

function Modal({
  close,
  children,
}: {
  close: () => void
  children: ReactNode
}) {
  const ref = useRef<HTMLDialogElement>(null)
  useEffect(() => {
    const modal = ref.current!
    modal.showModal()
    return () => modal.close()
  }, [])
  return (
    <dialog ref={ref} aria-label="Fleet actions" onCancel={close}>
      <button className="close" aria-label="Close" onClick={close}>
        ×
      </button>
      {children}
    </dialog>
  )
}

function NewRun({
  done,
  capsule,
}: {
  done: (message: string) => void
  capsule?: Capsule
}) {
  const [useCapsule, setUseCapsule] = useState(false)
  const [replaySafe, setReplaySafe] = useState(false)
  const [plan, setPlan] = useState<Plan>()
  const [objective, setGoal] = useState("")
  const [agents, setAgents] = useState(2)
  const [model, setModel] = useState("")
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState("")
  const needsConsent = !!plan?.capsule && !replaySafe
  async function submit() {
    if (busy || needsConsent) return
    setError("")
    setBusy(true)
    try {
      if (plan) {
        const run = await api<{ jobs: string[] }>("/api/run", {
          digest: plan.digest,
          replay_safe: plan.capsule && replaySafe ? true : undefined,
        })
        done("Tracking " + run.jobs.length + " jobs in Fabric.")
      } else {
        setPlan(
          await api<Plan>("/api/plan", {
            objective,
            agents,
            model: model.trim() || undefined,
            capsule: useCapsule || undefined,
          }),
        )
      }
    } catch (e) {
      setError(e instanceof Error ? e.message : "Could not reach Fabric.")
    } finally {
      setBusy(false)
    }
  }
  return (
    <form
      onSubmit={(e) => {
        e.preventDefault()
        void submit()
      }}
    >
      <h2>{plan ? "Review plan" : "New run"}</h2>
      {plan ? (
        <>
          <p>{objective}</p>
          <ol>
            {plan.goals.map((goal, index) => (
              <li key={index}>{goal}</li>
            ))}
          </ol>
          <p className="muted">
            {plan.model ? (
              <>
                {plan.capsule ? "Plan and other jobs" : "Plan and jobs"} use{" "}
                <code>{plan.model}</code>.
              </>
            ) : plan.capsule ? (
              "Other jobs use worker defaults."
            ) : (
              "No model pinned. Each worker may choose a different default."
            )}{" "}
            Jobs use separate copies of Git HEAD. Model and worker charges may
            apply.
          </p>
          {plan.capsule && (
            <article>
              <p>
                Job {plan.capsule.goal_index + 1} sends Git HEAD to a Capsule
                cloud worker on{" "}
                <code title={plan.capsule.primary}>
                  {short(plan.capsule.primary)}
                </code>{" "}
                using <code>{plan.capsule.model}</code>. Fabric may retry this
                job after an interruption and incur extra charges.
              </p>
              <label className="capsule-option">
                <input
                  type="checkbox"
                  required
                  disabled={busy}
                  checked={replaySafe}
                  onChange={(e) => setReplaySafe(e.target.checked)}
                />
                The last job is safe to repeat
              </label>
            </article>
          )}
        </>
      ) : (
        <>
          <label>
            Objective
            <textarea
              name="objective"
              required
              maxLength={4096}
              value={objective}
              disabled={busy}
              onChange={(e) => setGoal(e.target.value)}
              placeholder="What should the agents work on?"
            />
          </label>
          <div className="fields">
            <label>
              Agents
              <input
                name="agents"
                type="number"
                min="1"
                max="10"
                required
                disabled={busy}
                value={agents || ""}
                onChange={(e) => {
                  setAgents(Number(e.target.value))
                  setUseCapsule(false)
                }}
              />
            </label>
            <label>
              Model
              <input
                name="model"
                value={model}
                onChange={(e) => setModel(e.target.value)}
                disabled={busy}
                placeholder="Local Codex settings"
              />
            </label>
          </div>
          {capsule && agents >= 2 && (
            <>
              <label className="capsule-option">
                <input
                  type="checkbox"
                  name="capsule"
                  checked={useCapsule}
                  disabled={busy}
                  onChange={(e) => setUseCapsule(e.target.checked)}
                />
                Run the last job on Capsule
              </label>
              {useCapsule && (
                <p className="muted">
                  Cloud worker{" "}
                  <code title={capsule.primary}>{short(capsule.primary)}</code>{" "}
                  uses <code>{capsule.model}</code>. Choose a job safe to
                  repeat. Compute and model charges may apply.
                </p>
              )}
            </>
          )}
          <p className="muted">
            Local Codex plans from your objective and sample file paths. Leave
            Model blank to use your configured model. Planning can incur
            charges. Jobs start only after approval.
          </p>
        </>
      )}
      {error && (
        <p className="error" role="alert">
          {error}
        </p>
      )}
      <div className="actions">
        {plan && (
          <button
            type="button"
            disabled={busy}
            onClick={() => {
              setError("")
              setReplaySafe(false)
              setPlan(undefined)
            }}
          >
            Edit
          </button>
        )}
        <button
          className="primary"
          disabled={busy || needsConsent || !objective.trim()}
        >
          {busy ? "Working…" : plan ? "Approve and run" : "Preview plan"}
        </button>
      </div>
    </form>
  )
}

function Dashboard(initial: Page) {
  const [data, setData] = useState(initial)
  const [panel, setPanel] = useState<Panel>()
  const [message, notify] = useState("")
  const [search, query] = useState("")
  const [filter, select] = useState("All states")
  const [tab, view] = useState("Jobs")
  const [refresh, bump] = useState(0)
  useEffect(() => {
    let live = true
    let timer: number
    async function tick() {
      try {
        const next = await api<Page>("/api/fleet")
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
  }, [refresh])
  const jobs = data.fleet?.outcomes ?? []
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
  function done(text: string) {
    setPanel(undefined)
    notify(text)
    bump((n) => n + 1)
    select(states[0])
    query("")
    view("Jobs")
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
        <div className="bar tools">
          <input
            aria-label="Search fleet"
            type="search"
            placeholder="Search jobs…"
            value={search}
            onChange={(e) => query(e.target.value)}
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
          <div className="table">
            <div className="row labels">
              <span>Job</span>
              <span>Attempt status</span>
              <span>Runner</span>
              <span>Batch</span>
            </div>
            {visible.map((j) => (
              <div className="row" key={j.job}>
                <button
                  className="link"
                  onClick={() => setPanel({ kind: "job", id: j.job })}
                >
                  {j.harness} <code>{short(j.job)}</code>
                </button>
                <span>
                  <i className={j.state} />
                  {j.state}
                </span>
                <code title={j.runner ?? ""}>
                  {j.runner ? short(j.runner) : "Unassigned"}
                </code>
                {j.batch ? (
                  <button
                    className="link"
                    onClick={() =>
                      setPanel({ kind: "review", batch: j.batch! })
                    }
                  >
                    Review <code>{short(j.batch)}</code> ›
                  </button>
                ) : (
                  <span className="muted">No batch</span>
                )}
              </div>
            ))}
          </div>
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
            ? "All projects"
            : "Runners observed on matching jobs"}{" "}
          · Updates every 3s
          {!!data.fleet?.left_out &&
            " · " + data.fleet.left_out + " jobs omitted"}
        </footer>
      </main>
      {panel && (
        <Modal close={() => setPanel(undefined)}>
          {panel.kind === "new" ? (
            <NewRun done={done} capsule={data.capsule} />
          ) : panel.kind === "review" ? (
            <Review
              batch={panel.batch}
              project={data.project}
              writable={data.writable}
              done={done}
            />
          ) : detail ? (
            <>
              <h2>Job details</h2>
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
              {detail.diagnostic && (
                <p className="error">
                  {detail.diagnostic.reason} · {detail.diagnostic.hint}
                </p>
              )}
              {detail.batch && (
                <button
                  onClick={() =>
                    setPanel({ kind: "review", batch: detail.batch! })
                  }
                >
                  Review batch
                </button>
              )}
            </>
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
