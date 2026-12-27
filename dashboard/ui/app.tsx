import { createInertiaApp } from "@inertiajs/react"
import { useEffect, useState } from "react"
import { createRoot } from "react-dom/client"
import { Dialogs } from "./dialogs"
import {
  created,
  machineName,
  useDetails,
  usePoll,
  type Fleet,
  type Machine,
} from "./fleet"
import { applyLook, chooseLook, currentLook } from "./look"
import {
  Agents,
  JobPage,
  Jobs,
  Machines,
  needs,
  Overview,
  Reviews,
  RunPage,
  type Dialog,
  type Route,
  type View,
} from "./pages"
import { Logo, Torn } from "./parts"

const TABS = [
  ["home", "Overview"],
  ["jobs", "Jobs"],
  ["reviews", "Reviews"],
  ["machines", "Machines"],
  ["agents", "Agents"],
] as const

function readRoute(): Route {
  const [page = "", id = ""] = location.hash.slice(1).split("/")
  if (page === "job" && /^[0-9A-Z]{26}$/.test(id)) return { page, id }
  if (page === "run" && /^[0-9a-f]{64}$/.test(id)) return { page, id }
  const tab = TABS.find(([key]) => key === page)
  if (tab) return { page: tab[0] }
  // A batch link from before this layout still opens its run.
  const batch = new URLSearchParams(location.search).get("batch") ?? ""
  return /^[0-9a-f]{64}$/.test(batch)
    ? { page: "run", id: batch }
    : { page: "home" }
}

const address = (route: Route) =>
  "id" in route ? `#${route.page}/${route.id}` : `#${route.page}`

function Dashboard(initial: Fleet) {
  const [route, setRoute] = useState(readRoute)
  const [dialog, show] = useState<Dialog>()
  const [message, notify] = useState("")
  const [search, setSearch] = useState("")
  const [filter, setFilter] = useState("all")
  const [look, setLook] = useState(currentLook)

  useEffect(() => {
    const follow = () => {
      setRoute(readRoute())
      show(undefined)
      scrollTo(0, 0)
    }
    addEventListener("hashchange", follow)
    return () => removeEventListener("hashchange", follow)
  }, [])

  const listing = usePoll<Fleet>("/api/fleet", 3000)
  const park = usePoll<{ machines: Machine[]; error: string | null }>(
    "/api/machines",
    5000,
  )
  const fleet = listing.data ?? initial
  const jobs = [...(fleet.fleet?.outcomes ?? [])].sort(
    (a, b) => created(b.job) - created(a.job) || a.job.localeCompare(b.job),
  )
  // The run holds times and places the list of all jobs leaves out, and
  // still answers for a job the list has dropped.
  const listed =
    route.page === "job" ? jobs.find((j) => j.job === route.id) : undefined
  const batch = route.page === "run" ? route.id : listed?.batch
  const run = usePoll<Fleet>(batch ? `/api/fleet?batch=${batch}` : null, 3000)
  const job =
    run.data?.fleet?.outcomes.find(
      (j) => route.page === "job" && j.job === route.id,
    ) ?? listed

  const machines = park.data?.machines ?? []
  const { details, recheck } = useDetails(
    machines,
    ["home", "machines", "agents"].includes(route.page),
  )
  const go = (next: Route) => {
    location.hash = address(next)
  }
  const view: View = {
    jobs,
    machines,
    details,
    writable: fleet.writable,
    place: (node) => machineName(node, machines, details),
    go,
    show,
  }
  const waiting = needs(view)
  const tab =
    route.page === "job" || route.page === "run" ? "jobs" : route.page
  const error =
    listing.error ??
    fleet.error ??
    (route.page === "run" ? (run.error ?? run.data?.error) : undefined) ??
    park.error ??
    park.data?.error

  return (
    <div className="app">
      <Torn />
      <aside>
        <div className="logo">
          <Logo />
          Fabric
        </div>
        <nav aria-label="Main">
          {TABS.map(([key, name]) => (
            <a
              key={key}
              href={`#${key}`}
              aria-current={key === tab ? "page" : undefined}
            >
              {name}
              {key === "home" && waiting > 0 && (
                <b aria-label={`${waiting} waiting for you`}>{waiting}</b>
              )}
            </a>
          ))}
        </nav>
        <div className="foot">
          {fleet.project && <span className="project">{fleet.project}</span>}
          <button
            onClick={() => {
              const next = look === "dark" ? "light" : "dark"
              chooseLook(next)
              setLook(next)
            }}
          >
            {look === "dark" ? "Light" : "Dark"}
          </button>
        </div>
      </aside>
      <main>
        {error && (
          <p className="notice error" role="alert">
            {error}
          </p>
        )}
        {message && (
          <p className="notice" role="status">
            {message}
            <button className="link" onClick={() => notify("")}>
              Dismiss
            </button>
          </p>
        )}
        {!listing.data && !listing.error ? (
          <p role="status">Loading…</p>
        ) : route.page === "home" ? (
          <Overview {...view} />
        ) : route.page === "jobs" ? (
          <Jobs
            view={view}
            search={search}
            setSearch={setSearch}
            filter={filter}
            setFilter={setFilter}
          />
        ) : route.page === "reviews" ? (
          <Reviews view={view} />
        ) : route.page === "machines" ? (
          <Machines view={view} />
        ) : route.page === "agents" ? (
          <Agents view={view} recheck={recheck} />
        ) : route.page === "job" ? (
          <JobPage job={job} view={view} />
        ) : (
          route.page === "run" && (
            <RunPage id={route.id} fleet={run.data} view={view} />
          )
        )}
      </main>
      {dialog && (
        <Dialogs
          key={JSON.stringify(dialog)}
          dialog={dialog}
          jobs={[...jobs, ...(run.data?.fleet?.outcomes ?? [])]}
          fleet={fleet}
          place={view.place}
          close={() => show(undefined)}
          recheck={recheck}
          done={(text, started) => {
            show(undefined)
            notify(text)
            listing.refresh()
            park.refresh()
            if (started) go({ page: "run", id: started })
          }}
        />
      )}
    </div>
  )
}

applyLook()
void createInertiaApp({
  resolve: () => Dashboard,
  setup({ el, App, props }) {
    createRoot(el).render(<App {...props} />)
  },
})
