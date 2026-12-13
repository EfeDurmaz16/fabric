import { useState } from "react"
import { api } from "./api"
import {
  matchesPlacement,
  matchesPreview,
  matchesRun,
  type Capsule,
  type Plan,
} from "./approvals"

function PlanScope({
  plan,
  busy,
  replaySafe,
  consent,
}: {
  plan: Plan
  busy: boolean
  replaySafe: boolean
  consent: (value: boolean) => void
}) {
  return (
    <>
      <details>
        <summary>
          Git HEAD · {plan.files.length}{" "}
          {plan.files.length === 1 ? "file" : "files"} per job
        </summary>
        <pre tabIndex={0} aria-label="Staged files">
          {plan.files.map((file) => JSON.stringify(file)).join("\n")}
        </pre>
      </details>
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
        Model and worker charges may apply.
      </p>
      {(plan.automatic || plan.capsule) && (
        <article>
          {plan.automatic ? (
            <>
              <p>
                Capsule can receive the selected prompts and all listed files if
                no runner is free. The whole batch allows one paid start
                attempt. A failed start counts.
              </p>
              <p>
                Capsule primary <code>{plan.automatic.primary}</code>
                <br />
                Model <code>{plan.automatic.model}</code>
              </p>
            </>
          ) : (
            plan.capsule && (
              <p>
                Job {plan.capsule.goal_index + 1} sends all listed files to a
                Capsule cloud worker on <code>{plan.capsule.primary}</code>{" "}
                using <code>{plan.capsule.model}</code>. Fabric may retry this
                job after an interruption and incur extra charges.
              </p>
            )
          )}
          <label className="capsule-option">
            <input
              type="checkbox"
              required
              disabled={busy}
              checked={replaySafe}
              onChange={(e) => consent(e.target.checked)}
            />
            {plan.automatic
              ? "I approve this route and file transfer. Selected jobs are safe to repeat."
              : "The last job is safe to repeat"}
          </label>
        </article>
      )}
    </>
  )
}

export function NewRun({
  done,
  capsule,
  writing,
}: {
  done: (message: string, batch: string) => void
  capsule?: Capsule
  writing: (active: boolean) => void
}) {
  const [placement, setPlacement] = useState("existing")
  const [eligible, setEligible] = useState<number[]>([])
  const [draft, setDraft] = useState<Plan>()
  const [replaySafe, setReplaySafe] = useState(false)
  const [plan, setPlan] = useState<Plan>()
  const [objective, setGoal] = useState("")
  const [agents, setAgents] = useState(2)
  const [model, setModel] = useState("")
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState("")
  const automatic = placement === "automatic"
  const choosing = automatic && !!plan && !plan.automatic
  const chosen = new Set(plan?.automatic?.goal_indices ?? eligible)
  const blocked = choosing
    ? !eligible.length
    : !!(plan?.capsule || plan?.automatic) && !replaySafe
  async function submit() {
    if (busy || blocked) return
    setError("")
    setBusy(true)
    try {
      if (choosing && plan) {
        const bound = await api<Plan>("/api/plan", {
          from_plan: plan.digest,
          eligible_goals: eligible,
        })
        if (!matchesPlacement(plan, bound, eligible, capsule))
          throw new Error("The plan or route changed. Start a new preview.")
        setDraft(plan)
        setPlan(bound)
      } else if (plan) {
        writing(true)
        const run = await api<{ jobs: string[]; batch: string }>("/api/run", {
          digest: plan.digest,
          replay_safe: replaySafe || undefined,
          automatic: plan.automatic ? true : undefined,
        })
        if (!matchesRun(plan, run))
          throw new Error("Unexpected batch. Check fabric ps before retrying.")
        done(
          `Tracking ${run.jobs.length} ${run.jobs.length === 1 ? "job" : "jobs"} in Fabric.`,
          run.batch,
        )
      } else {
        const preview = await api<Plan>("/api/plan", {
          objective,
          agents,
          model: automatic ? capsule?.model : model.trim() || undefined,
          capsule: placement === "fixed" || undefined,
        })
        if (!matchesPreview(preview, placement, agents, capsule))
          throw new Error(
            "Check the configured route and source. Preview again.",
          )
        setPlan(preview)
      }
    } catch (e) {
      setError(e instanceof Error ? e.message : "Could not reach Fabric.")
    } finally {
      if (plan && !choosing) writing(false)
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
      <h2 aria-live="polite">
        {choosing ? "Choose eligible jobs" : plan ? "Review plan" : "New run"}
      </h2>
      {plan ? (
        <>
          <p>{objective}</p>
          {choosing ? (
            <fieldset disabled={busy}>
              <legend>Allow Capsule for these jobs</legend>
              <p className="muted">
                Choose at least one job. Every runner receives all listed files.
                Leave jobs that require a trusted runner unchecked.
              </p>
              {plan.goals.map((goal, index) => (
                <label className="capsule-option" key={goal}>
                  <input
                    type="checkbox"
                    checked={chosen.has(index)}
                    onChange={(event) => {
                      setEligible(
                        event.target.checked
                          ? [...eligible, index].sort((a, b) => a - b)
                          : eligible.filter((i) => i !== index),
                      )
                    }}
                  />
                  {goal}
                </label>
              ))}
            </fieldset>
          ) : (
            <ol>
              {plan.goals.map((goal, index) => (
                <li key={goal}>
                  {goal}
                  {plan.automatic && (
                    <div className="muted">
                      {chosen.has(index)
                        ? "Existing runners first, Capsule allowed"
                        : "Existing runners only"}
                    </div>
                  )}
                </li>
              ))}
            </ol>
          )}
          <PlanScope
            plan={plan}
            busy={busy}
            replaySafe={replaySafe}
            consent={setReplaySafe}
          />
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
                  const count = e.target.valueAsNumber
                  setAgents(Number.isInteger(count) ? count : 0)
                  if (placement === "fixed") setPlacement("existing")
                }}
              />
            </label>
            <label>
              Model
              <input
                name="model"
                value={automatic ? (capsule?.model ?? "") : model}
                onChange={(e) => setModel(e.target.value)}
                disabled={busy || automatic}
                placeholder="Local Codex settings"
              />
            </label>
          </div>
          {capsule && (
            <>
              <label>
                Placement
                <select
                  value={placement}
                  disabled={busy}
                  onChange={(event) => setPlacement(event.target.value)}
                >
                  <option value="existing">Existing runners only</option>
                  <option value="automatic">
                    Allow Capsule for selected jobs
                  </option>
                  {agents >= 2 && (
                    <option value="fixed">Run the last job on Capsule</option>
                  )}
                </select>
              </label>
              {placement !== "existing" && (
                <p className="muted">
                  {automatic
                    ? "Choose jobs after planning. All jobs use the same model."
                    : `The last job uses ${capsule.model} on Capsule.`}{" "}
                  Compute and model charges may apply.
                </p>
              )}
            </>
          )}
          <p className="muted">
            Local Codex plans from your objective and sample file paths.
            Planning can incur charges. Jobs start only after approval.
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
              if (!draft) setEligible([])
              setPlan(draft)
              setDraft(undefined)
            }}
          >
            {draft ? "Edit jobs" : "Edit"}
          </button>
        )}
        <button
          type="submit"
          className="primary"
          disabled={busy || blocked || !objective.trim()}
        >
          {busy
            ? "Working…"
            : choosing
              ? "Review placement"
              : plan
                ? "Approve and run"
                : "Preview plan"}
        </button>
      </div>
    </form>
  )
}
