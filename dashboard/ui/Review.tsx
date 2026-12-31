import { useEffect, useState } from "react"
import { api } from "./api"
import { verifiedSelection, type Receipt } from "./approvals"

type Version = { kind: string; mode: number; blake3: string | null }
type Change = {
  path: string
  before: Version | null
  after: Version | null
  edit: { line: number; added: string; removed: string } | null
}
type Output = {
  job: string
  input: { result: string } | null
  changes: Change[]
}
type Diff = { batch: string; alternatives: Output[] }
type Props = {
  project: string
  batch: string
  titles: Record<string, string>
  writable: boolean
  writing: (active: boolean) => void
  done: (message: string) => void
}

const describe = (v: Version | null) =>
  v
    ? [v.kind, v.mode.toString(8), v.blake3?.slice(0, 12)].join(" ").trim()
    : "absent"

function lines(prefix: string, text: string) {
  return text
    ? text
        .replace(/\n$/, "")
        .split("\n")
        .map((line) => prefix + line + "\n")
        .join("")
    : ""
}

function FileChange({ change }: { change: Change }) {
  const { path, edit, before, after } = change
  return (
    <details>
      <summary>
        <code>
          <bdi>{path}</bdi>
        </code>{" "}
        <span className="muted">
          {!before ? "Added" : !after ? "Deleted" : "Modified"}
        </span>
      </summary>
      {edit ? (
        <pre tabIndex={0}>
          {`Line ${edit.line}\n`}
          {lines("- ", edit.removed)}
          {lines("+ ", edit.added)}
        </pre>
      ) : (
        <p className="muted">
          Text unavailable.{" "}
          <code>
            {describe(before)} → {describe(after)}
          </code>
        </p>
      )}
    </details>
  )
}

const explain = (err: unknown) =>
  err instanceof Error ? err.message : "Could not verify these changes."

export function Review(props: Props) {
  return <BatchReview key={props.batch} {...props} />
}

function BatchReview({
  project,
  batch,
  titles,
  writable,
  writing,
  done,
}: Props) {
  const path = `/api/batches/${encodeURIComponent(batch)}/diff`
  const [rows, setRows] = useState<Output[]>()
  const [selected, setSelected] = useState<string[]>([])
  const [receipt, setReceipt] = useState<Receipt>()
  const [error, setError] = useState("")
  const [busy, setBusy] = useState("")
  const [refresh, setRefresh] = useState(0)

  useEffect(() => {
    let active = true
    api<Diff>(path)
      .then((data) => {
        if (active) setRows(data.alternatives)
      })
      .catch((err) => {
        if (active) setError(explain(err))
      })
    return () => {
      active = false
    }
  }, [path, refresh])

  const chosenIds = new Set(selected)
  const chosen = rows?.filter((row) => chosenIds.has(row.job)) ?? []
  const files = chosen.flatMap((row) =>
    row.changes
      .filter(
        (c) => c.before?.kind !== "directory" && c.after?.kind !== "directory",
      )
      .map((c) => c.path),
  )
  const seen = new Set<string>()
  const overlap = files.find((file) => {
    if (seen.has(file)) return true
    seen.add(file)
    return false
  })

  const pending = receipt?.verification?.status === "pending"
  const action = pending ? "verify" : receipt ? "accept" : "preview"

  async function submit() {
    if (!writable || busy || overlap || !selected.length) return
    setError("")
    if (receipt) writing(true)
    setBusy(
      pending
        ? "Verifying selection…"
        : receipt
          ? "Applying changes…"
          : "Checking changes…",
    )
    try {
      const result = await api<Receipt>(`/api/${action}`, {
        batch,
        jobs: selected,
        digest: receipt?.digest,
      })
      if (
        result.batch !== batch ||
        result.applied !== (action === "accept") ||
        JSON.stringify(result.jobs) !== JSON.stringify(selected) ||
        !result.digest
      ) {
        throw new Error(
          "Unexpected reply. Check your working tree before retrying.",
        )
      }
      if (receipt && pending) {
        if (!verifiedSelection(receipt, result))
          throw new Error("The check or selection changed. Preview again.")
        setReceipt(result)
      } else if (receipt) {
        if (result.digest !== receipt.digest)
          throw new Error("Unexpected result. Check your Git working tree.")
        done(
          `Applied changes to ${result.files.length} ${result.files.length === 1 ? "file" : "files"}. Review them in Git.`,
        )
      } else {
        // A newer attempt may have replaced the result while the dialog was open.
        const latest = await api<Diff>(path)
        const current = latest.alternatives.filter((row) =>
          chosenIds.has(row.job),
        )
        if (
          JSON.stringify(current.map((row) => row.input)) !==
          JSON.stringify(chosen.map((row) => row.input))
        ) {
          setRows(latest.alternatives)
          setSelected([])
          throw new Error(
            "Results changed. Review the updated files and select jobs again.",
          )
        }
        if (!result.patch || !result.head || result.project !== project)
          throw new Error("Check the target and full patch with fabric accept.")
        const check = result.verification
        if (
          check !== null &&
          (check?.status !== "pending" ||
            !/^[0-9a-f]{64}$/.test(check.script_digest))
        )
          throw new Error("Unexpected check status. Preview again.")
        setReceipt(result)
      }
    } catch (err) {
      setReceipt(undefined)
      setError(explain(err))
    } finally {
      if (receipt) writing(false)
      setBusy("")
    }
  }

  return (
    <div className="review">
      <h2>Review changes</h2>
      {!rows && !error && <p role="status">Loading verified results…</p>}
      {rows && (
        <p className="muted">
          {writable
            ? "Select jobs to preview their changes in your local Git working tree."
            : "Read only. Start the dashboard with a project to apply changes."}
        </p>
      )}
      {rows?.map((row) => (
        <section key={row.job}>
          <p>
            <label>
              {writable && (
                <input
                  type="checkbox"
                  disabled={!!busy || !row.input || !row.changes.length}
                  checked={chosenIds.has(row.job)}
                  onChange={(event) => {
                    setSelected(
                      event.target.checked
                        ? [...selected, row.job]
                        : selected.filter((id) => id !== row.job),
                    )
                    setReceipt(undefined)
                    setError("")
                  }}
                />
              )}{" "}
              <span title={row.job}>
                {titles[row.job] ?? <code>{row.job.slice(-10)}</code>}
              </span>{" "}
              <span className="muted">
                {!row.input
                  ? "No verified output yet"
                  : !row.changes.length
                    ? "No changes"
                    : `${row.changes.length} ${row.changes.length === 1 ? "change" : "changes"}`}
              </span>
            </label>
          </p>
          {row.changes.map((change) => (
            <FileChange key={change.path} change={change} />
          ))}
        </section>
      ))}
      {receipt && (
        <div role="status">
          <p>
            Target <code>{project}</code>. Applying leaves files unstaged.
          </p>
          <p>
            Git HEAD <code>{receipt.head}</code>
          </p>
          <pre tabIndex={0} aria-label="Full patch">
            {receipt.patch}
          </pre>
          {receipt.files.map((file) => (
            <div key={file}>
              <code>
                <bdi>{file}</bdi>
              </code>
            </div>
          ))}
          {receipt.verification ? (
            <>
              <p>
                {pending
                  ? "Verify only trusted changes. The check runs on this host in a disposable copy with a clean environment, without a sandbox. It can execute code from the selected jobs."
                  : "The repository check passed for this selection."}
              </p>
              <details>
                <summary>Repository check</summary>
                <code>$(git rev-parse --absolute-git-dir)/fabric-verify</code>
                <p>
                  Script digest{" "}
                  <code>{receipt.verification.script_digest}</code>
                </p>
              </details>
            </>
          ) : (
            <p className="muted">
              No repository check configured. Fabric has not tested this
              selection.
            </p>
          )}
        </div>
      )}
      {overlap && (
        <p role="alert" className="error">
          Multiple jobs changed <code>{overlap}</code>. Select just one of them.
        </p>
      )}
      {error && (
        <p className="error" role="alert">
          {error}
        </p>
      )}
      <div className="actions">
        {!receipt && (
          <button
            type="button"
            disabled={!!busy || (!rows && !error)}
            onClick={() => {
              setRows(undefined)
              setSelected([])
              setError("")
              setRefresh((n) => n + 1)
            }}
          >
            Refresh results
          </button>
        )}
        {writable && (
          <button
            type="button"
            className="primary"
            disabled={!!busy || !selected.length || !!overlap}
            onClick={submit}
          >
            {busy ||
              (pending
                ? "Verify selection"
                : receipt
                  ? "Apply changes"
                  : "Preview changes")}
          </button>
        )}
      </div>
    </div>
  )
}
