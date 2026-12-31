import { useEffect, useRef, useState, type ReactNode } from "react"
import { named, phase, span, created, type Job } from "./fleet"

const AGENTS: Record<string, [string, string]> = {
  "claude-code": ["Claude Code", "claude"],
  codex: ["Codex", "codex"],
  "gemini-cli": ["Gemini CLI", "gemini"],
  opencode: ["OpenCode", "open"],
  "cursor-agent": ["Cursor", "other"],
  pi: ["Pi", "other"],
  acp: ["ACP agent", "other"],
}

const agentColor = (harness: string) => AGENTS[harness]?.[1] ?? "other"

export function Tag({ harness }: { harness: string }) {
  return (
    <span className={`tag ${agentColor(harness)}`}>
      {AGENTS[harness]?.[0] ?? harness}
    </span>
  )
}

export function Logo() {
  return (
    <svg
      width="28"
      height="28"
      viewBox="0 0 64 64"
      fill="none"
      stroke="currentColor"
      strokeWidth="4"
      aria-hidden="true"
    >
      <path d="M0 35.5L21.5 35.5A6 1.5 0 0 0 27.5 34L27.5 30A15 27.5 0 0 1 42.5 2.5L64 2.5M0 42L21.5 42A8.25 8 0 0 0 29.75 34L29.75 30A12.75 21 0 0 1 42.5 9L64 9M0 48.5L21.5 48.5A10.5 14.5 0 0 0 32 34L32 30A10.5 14.5 0 0 1 42.5 15.5L64 15.5M0 55L21.5 55A12.75 21 0 0 0 34.25 34L34.25 30A8.25 8 0 0 1 42.5 22L64 22M0 61.5L21.5 61.5A15 27.5 0 0 0 36.5 34L36.5 30A6 1.5 0 0 1 42.5 28.5L64 28.5" />
    </svg>
  )
}

/// The torn paper edge of the dark look.
export function Torn() {
  return (
    <svg width="0" height="0" className="torn" aria-hidden="true">
      <filter id="torn" x="-5%" y="-12%" width="110%" height="124%">
        <feTurbulence
          type="fractalNoise"
          baseFrequency=".09 .12"
          numOctaves="2"
          seed="4"
        />
        <feDisplacementMap
          in="SourceGraphic"
          scale="4.5"
          xChannelSelector="R"
          yChannelSelector="G"
        />
      </filter>
    </svg>
  )
}

export function MachinePicture({ os, off }: { os?: string | null; off: boolean }) {
  const mac = os === "macos"
  return (
    <svg
      className={off ? "pic off" : "pic"}
      viewBox={mac ? "6 0 84 62" : "29 0 38 62"}
      fill="currentColor"
      fillRule="evenodd"
      aria-hidden="true"
    >
      <path
        d={
          mac
            ? "M20 8h56a4 4 0 0 1 4 4v36H16V12a4 4 0 0 1 4-4Zm3 7v27h50V15ZM6 51h84v3a4 4 0 0 1-4 4H10a4 4 0 0 1-4-4Z"
            : "M33 4h30a4 4 0 0 1 4 4v46a4 4 0 0 1-4 4H33a4 4 0 0 1-4-4V8a4 4 0 0 1 4-4Zm2 8v6h26v-6Zm0 11v6h26v-6Zm0 11v6h26v-6Zm13 12a4 4 0 1 0 .1 0Z"
        }
      />
    </svg>
  )
}

export function Modal({
  label,
  close,
  writing = false,
  wide = false,
  children,
}: {
  label: string
  close: () => void
  writing?: boolean
  wide?: boolean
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
      className={wide ? "wide" : undefined}
      aria-label={label}
      aria-busy={writing}
      onCancel={(event) => {
        event.preventDefault()
        if (!writing) close()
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

export function Command({ text }: { text: string }) {
  const [copied, setCopied] = useState(false)
  return (
    <div className="cmd">
      <code tabIndex={0}>{text}</code>
      <button
        type="button"
        className="link"
        onClick={() =>
          navigator.clipboard.writeText(text).then(
            () => setCopied(true),
            () => setCopied(false),
          )
        }
      >
        {copied ? "Copied" : "Copy"}
      </button>
    </div>
  )
}

export function Progress({ job }: { job: Job }) {
  const { plan_done: done, plan_total: total } = job.activity ?? {}
  switch (phase(job)) {
    case "ask":
      return <span className="warn">Waiting for you</span>
    case "done":
      return <span className="mute">Done</span>
    case "failed":
      return (
        <span className={job.state === "failed" ? "warn" : "mute"}>
          {job.state === "failed" ? "Failed" : "Stopped"}
        </span>
      )
    case "lost":
      return <span className="warn">No contact</span>
    case "waiting":
      return (
        <span className="mute">
          {job.state === "parked" ? "No machine fits" : "Waiting to start"}
        </span>
      )
    case "running":
      if (done == null || !total) return <span className="soft">Running</span>
      return (
        <span className={`progress ${agentColor(job.harness)}`}>
          <meter min={0} max={total} value={done} aria-label="Steps done" />
          {done} of {total}
        </span>
      )
  }
}

export function JobTable({
  jobs,
  place,
  open,
}: {
  jobs: Job[]
  place: (node: string | null) => string
  open: (job: string) => void
}) {
  return (
    <div className="card jobs">
      <div className="row head">
        <span>Job</span>
        <span>Agent</span>
        <span>Machine</span>
        <span>Steps</span>
        <span className="right">Started</span>
      </div>
      {jobs.map((job) => (
        <button className="row" key={job.job} onClick={() => open(job.job)}>
          <span className="name">{named(job)}</span>
          <span>
            <Tag harness={job.harness} />
          </span>
          <span className="soft name">{place(job.runner)}</span>
          <Progress job={job} />
          <span className="right mute">
            {span(Date.now() - created(job.job))} ago
          </span>
        </button>
      ))}
    </div>
  )
}
