import { useState } from "react"
import { api } from "./api"
import { named, type Fleet, type Job } from "./fleet"
import { NewRun } from "./NewRun"
import { agentName, type Agent, type Dialog } from "./pages"
import { Command, Modal } from "./parts"
import { Review } from "./Review"

const explain = (err: unknown) =>
  err instanceof Error ? err.message : "Could not reach Fabric."

function Invite({ close }: { close: () => void }) {
  const [command, setCommand] = useState("")
  const [error, setError] = useState("")
  const [busy, setBusy] = useState(false)
  async function invite() {
    setBusy(true)
    setError("")
    try {
      const made = await api<{ command: string }>("/api/invite", {})
      setCommand(made.command)
    } catch (err) {
      setError(explain(err))
    } finally {
      setBusy(false)
    }
  }
  return (
    <>
      <h2>Add a machine</h2>
      {command ? (
        <>
          <p>
            Install Fabric on the other machine, then paste this there. It works
            once, for ten minutes.
          </p>
          <Command text={command} />
          <p className="muted">
            The machine shows up here a few seconds after it joins.
          </p>
        </>
      ) : (
        <p>
          You get one line to paste on the other machine. This machine then
          answers on your network, and the two can run jobs on each other. Add
          only machines you trust.
        </p>
      )}
      {error && (
        <p className="error" role="alert">
          {error}
        </p>
      )}
      <div className="actions">
        <button onClick={close}>{command ? "Done" : "Cancel"}</button>
        {!command && (
          <button className="primary" disabled={busy} onClick={invite}>
            {busy ? "Working…" : "Make the line"}
          </button>
        )}
      </div>
    </>
  )
}

function SignIn({
  agent,
  place,
  locked,
  recheck,
  close,
}: {
  agent: Agent
  place: string
  locked: boolean
  recheck: () => void
  close: () => void
}) {
  const here = place === "This machine" ? "this machine" : place
  return (
    <>
      <h2>
        Sign in to {agentName(agent)} on {here}
      </h2>
      {locked ? (
        <p>
          The sign-in on {here} may be fine, but Fabric was started over SSH and
          cannot read it. Start Fabric from a terminal on its own screen.
        </p>
      ) : (
        <>
          <p>
            Run this in a terminal on {here} and follow the page it opens.
            Fabric never sees the login.
          </p>
          <Command
            text={agent === "codex" ? "codex login" : "claude auth login"}
          />
          {agent === "codex" && (
            <p className="muted">
              No browser on that machine? Add <code>--device-auth</code> to get a
              code for your phone.
            </p>
          )}
        </>
      )}
      <div className="actions">
        <button onClick={close}>Close</button>
        <button
          className="primary"
          onClick={() => {
            recheck()
            close()
          }}
        >
          Check again
        </button>
      </div>
    </>
  )
}

function Confirm({
  title,
  text,
  action,
  run,
  writing,
  done,
  close,
}: {
  title: string
  text: string
  action: string
  run: () => Promise<unknown>
  writing: (active: boolean) => void
  done: () => void
  close: () => void
}) {
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState("")
  async function submit() {
    setBusy(true)
    writing(true)
    setError("")
    try {
      await run()
      writing(false)
      done()
    } catch (err) {
      writing(false)
      setError(explain(err))
      setBusy(false)
    }
  }
  return (
    <>
      <h2>{title}</h2>
      <p>{text}</p>
      {error && (
        <p className="error" role="alert">
          {error}
        </p>
      )}
      <div className="actions">
        <button disabled={busy} onClick={close}>
          Cancel
        </button>
        <button className="primary" disabled={busy} onClick={submit}>
          {busy ? "Working…" : action}
        </button>
      </div>
    </>
  )
}

export function Dialogs({
  dialog,
  jobs,
  fleet,
  place,
  close,
  done,
  recheck,
}: {
  dialog: Dialog
  jobs: Job[]
  fleet: Fleet
  place: (node: string | null) => string
  close: () => void
  done: (message: string, batch?: string) => void
  recheck: () => void
}) {
  const [writing, setWriting] = useState(false)
  const frame = { close, writing }
  switch (dialog.kind) {
    case "new":
      return (
        <Modal label="New run" {...frame}>
          <NewRun writing={setWriting} done={done} capsule={fleet.capsule} />
        </Modal>
      )
    case "review":
      return (
        <Modal label="Review changes" wide {...frame}>
          <Review
            writing={setWriting}
            batch={dialog.batch}
            titles={Object.fromEntries(
              jobs.filter((job) => job.title).map((job) => [job.job, named(job)]),
            )}
            project={fleet.project}
            writable={fleet.writable}
            done={(message) => done(message)}
          />
        </Modal>
      )
    case "invite":
      return (
        <Modal label="Add a machine" {...frame}>
          <Invite close={close} />
        </Modal>
      )
    case "signin":
      return (
        <Modal label="Sign in" {...frame}>
          <SignIn
            {...dialog}
            place={place(dialog.node)}
            recheck={recheck}
            close={close}
          />
        </Modal>
      )
    case "remove":
      return (
        <Modal label="Remove a machine" {...frame}>
          <Confirm
            title={`Remove ${place(dialog.node)}?`}
            text="The connection ends now, and it can run nothing here from then on. To use it again, invite it again."
            action="Remove"
            run={() => api("/api/remove", { node: dialog.node })}
            writing={setWriting}
            done={() => done(`${place(dialog.node)} is removed.`)}
            close={close}
          />
        </Modal>
      )
    case "stop":
      return (
        <Modal label="Stop a job" {...frame}>
          <Confirm
            title="Stop this job?"
            text="The agent stops and the job cannot be started again. Your checkout does not change."
            action="Stop the job"
            run={() => api("/api/cancel", { job: dialog.job })}
            writing={setWriting}
            done={() => done("The job is stopped.")}
            close={close}
          />
        </Modal>
      )
  }
}
