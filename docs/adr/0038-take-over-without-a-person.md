# ADR 0038: Take over without a person

Status: proposed, 2026-12-29

A design to decide on. Nothing here is built. It extends [ADR 0037](0037-hand-over-the-managing-machine.md) and names code as of commit `b099c2c0`.

## On one page

Your laptop manages the jobs, and desk is its backup. Today, when the laptop is gone, nothing new starts until you type `fabric takeover` on desk. This ADR lets desk do that by itself, if you turn it on:

```sh
fabric backup desk --auto
```

One machine, whichever it is:

```mermaid
stateDiagram-v2
    [*] --> Manager
    [*] --> Backup: chosen by the manager
    Backup --> Suspects: manager stops answering
    Suspects --> Backup: manager answers
    Suspects --> TakesOver: 5 minutes and checks pass
    TakesOver --> Backup: it answers after all
    TakesOver --> Manager: list is its own now
    Manager --> Replaced: hears of a higher term
    Replaced --> Backup: new manager chooses it
    Backup --> Manager: a person runs takeover
```

**The price.** Desk cannot tell a closed laptop from one it cannot reach. If the laptop still works, both machines run the same job until they meet again. You pay for the model twice. Fabric uses one result. What an agent did outside its folder, such as a push or a message, can happen twice, and Fabric cannot stop that.

**The likely way to pay it is not a broken network.** It is you, taking the laptop to another place. Fabric has no relay and does not cross NAT ([ADR 0005](0005-transport-and-node-identity.md), [ADR 0010](0010-name-and-scope-boundaries.md)). So a laptop in a cafe and desk at home are both online and cannot reach each other, unless they share a private network such as Tailscale. With `--auto`, desk would take over 5 minutes after you left, while you work.

**The better answer to that case is that the two reach each other.** Efe wants to build that, or to use a part of something that exists. It is separate work and is not designed here. Section 8 says what this design still needs once it is there. Until then, or beside it, a ref in a git repository of yours can tell desk that the laptop is alive (section 7).

**What it does not fix.** After a takeover you give jobs on desk, because the laptop refuses them. If desk is always on, it can manage from the first day, and then a closed lid stops nothing and no job runs twice. What is missing for that is giving a job on the laptop to desk. The laptop has to reach desk for it.

## Decided by Efe, 2026-12-29

| Decision | What the code says about it |
|---|---|
| Desk waits for 5 minutes of silence | It works: below 2 minutes silence can be normal, 5 is above that. But a system update or a coffee break can last longer. Then the jobs move, and those that ran on the laptop start again |
| When the laptop comes back, desk stays the manager | No problem in the code. **Together with 5 minutes it will be felt:** after a break the laptop refuses `fabric run` and names desk, until you move the jobs back. This is the strongest reason for question 1 below |
| Automatic takeover is off by default | No problem. Whoever turns it on accepts that a job can run twice |

## Still to decide

| # | Question | Choices | Proposed |
|---|---|---|---|
| 1 | What is built first? | (a) this, (b) `fabric run` on the laptop gives the job to a desk that manages | (b). It covers the closed lid with no double run, and it takes the sting out of "desk stays the manager". Its price: a laptop that does not reach desk cannot give any job, so away from home it needs section 8 or a private network |
| 2 | Is the git referee built? | never; as a bridge until the machines reach each other; for good, beside it | Wait. If reachability comes soon, the referee has little left to do (section 8). Until one of the two is there, `--auto` says that it is for machines that reach each other from everywhere |
| 3 | Do agents that still run go on after a takeover? | go on; start again as today | Go on. Without it each takeover throws away work on healthy machines |
| 4 | The laptop does not know if it was replaced, and you run `accept --pr` | ask; refuse; go on | Ask. With `--yes`, refuse unless a second flag says to go on |
| 5 | Does the laptop become the backup when it returns? | by itself; only when told | By itself, as a copy only |
| 6 | When is the new field added to the protocol? | before PR 215 is released; later | Before. Later it costs protocol 7 and an update of all machines |

## What happens, case by case

"Desk starts a job" means on any machine it reaches. "Server" is a third machine.

### A closed lid

```mermaid
sequenceDiagram
    participant L as Laptop
    participant D as Desk
    participant S as Server
    L->>D: copy of the list
    Note over L: lid closes
    Note over S: agent goes on
    loop 5 minutes
        D--xL: no answer
    end
    Note over D: checks pass, takes over
    D->>S: I manage now
    S->>D: this job still runs here
    Note over D: starts what ran on the laptop
    Note over D: starts queued jobs
```

Lost: the work of jobs that ran on the laptop. Nothing runs twice while the lid is closed.

### The network is cut and both are awake

```mermaid
sequenceDiagram
    participant L as Laptop
    participant D as Desk
    Note over L: runs job A
    L--xD: network cut
    Note over L: goes on with job A
    Note over D: 5 minutes of silence
    Note over D: takes over, starts job A
    Note over L,D: job A runs twice
    L->>D: network is back
    D->>L: I manage now, term 2
    Note over L: stops its job A
    D->>D: result of job A is used
```

Lost: the usage of one run, for as long as the cut lasts.

### The laptop is taken to another place

```mermaid
sequenceDiagram
    participant L as Laptop in a cafe
    participant G as Internet
    participant D as Desk at home
    L->>G: online, agents work
    D->>G: online
    L--xD: no way through NAT
    Note over D: 5 minutes of silence
    Note over D: takes over
    Note over L,D: both start jobs for hours
    Note over L: comes home
    D->>L: I manage now, term 2
    Note over L: stops, its results are not used
```

This is the same as a cut, but it can last a whole day, both sides have internet, and it happens each time you leave with unfinished jobs. If both reach a server, the laptop hears from it at once, because word of a takeover passes on (`crates/fabricd/src/handover.rs:24-66`).

### The old manager comes back

```mermaid
sequenceDiagram
    participant L as Laptop
    participant D as Desk
    Note over L: wakes, a job is queued
    L->>D: who manages the list?
    D->>L: I do, term 2
    Note over L: list becomes read-only
    L->>D: job B still runs here
    alt job B was started again
        D->>L: stop it
    else not yet
        D->>L: go on, report to me
    end
    D->>L: be my backup
    Note over L: keeps a copy, never takes over alone
```

### Jobs given to the old manager during the cut

```mermaid
sequenceDiagram
    actor P as Person
    participant L as Laptop
    participant D as Desk
    Note over D: took over
    P->>L: fabric run job C
    Note over L: 10 seconds, no answer from desk
    L->>P: started, with a warning
    L->>D: they meet again
    D->>L: I manage now
    Note over L: stops job C
    D->>L: give me your old list
    D->>P: job C was missed
    P->>D: fabric takeover --missed
    Note over D: starts job C once
```

### Both sides push or open a pull request

```mermaid
sequenceDiagram
    participant L as Laptop
    participant H as GitHub
    participant D as Desk
    Note over L,D: job A ran on both
    rect rgb(230, 245, 230)
        Note over L,D: fabric accept --pr
        L->>H: push branch issues-1f3a
        H->>L: created
        D->>H: is issues-1f3a there?
        H->>D: yes
        Note over D: stops, one pull request
    end
    rect rgb(250, 230, 230)
        Note over L,D: the agent itself
        L->>H: push branch fix-login
        D->>H: push branch login-fix
        Note over H: two branches, nobody notices
    end
```

## Error modes

| What happens | How it is noticed | What is lost | What Fabric does | What the user sees |
|---|---|---|---|---|
| **Lid closed under 5 minutes** | Laptop answers again | Nothing | Counts from zero | Nothing |
| **Lid closed longer** | 5 minutes of silence | Work of the jobs on the laptop | Desk takes over and starts them again | `fabric ps` on both: when, why, which jobs |
| **Cut, or laptop in another place** | By desk: not at all. By the laptop: when it meets a machine that heard | Usage twice. Outside effects can happen twice | Stops the laptop's runs, refuses its results | The same, and on the laptop which runs were dropped |
| **Relay down, once there is one** | Desk has no connection to its relay | Nothing, if desk notices. Else as for a cut | Desk does not take over while it has no connection to its relay, even if the laptop is really gone | "Not taking over: desk reaches no relay" |
| **Desk is the one cut off** | It reaches none of the other machines | Nothing. With two machines only: the laptop's runs | Desk waits. With two machines it cannot know, and takes over for nothing | "Not taking over: desk reaches no machine" |
| **The copy is old** | The laptop's list has jobs that desk does not know | Up to about 3 seconds of jobs, up to a minute for a large list. A result that came after the copy is made again | Desk goes on with what it has | Age of the copy. Later the missed jobs |
| **The copy is broken** | Its digest, then a check of the journal (`takeover.rs:462-478`, `crates/fabric-journal/src/management.rs:318-322`) | Time, until the laptop is back | Desk changes nothing and takes a new copy when it can | "Not taking over: the copy is damaged" |
| **Desk stops in the middle** | At its next start | Time | One rename decides (`management.rs:334`). Before it: the count starts again. After it: desk finishes and tells the others before it starts a job (`takeover.rs:511-529`) | The takeover, a little later |
| **Both machines restart** | Laptop asks desk before it starts anything, for up to 20 seconds | Nothing, if they reach each other | Desk counts from zero. If desk took over before, the laptop hears it | A start that takes a little longer |
| **Desk reaches only some machines** | It asks each one | One whole run for each job on a machine it does not reach | Those jobs start again elsewhere. The first agent goes on until its machine hears | Their names, when `--auto` is turned on and after the takeover |
| **Clocks differ** | Not needed | Nothing | Each machine measures time spans with its own clocks. A clock that jumps looks like a sleep, and desk counts again | Nothing |
| **Short sleeps again and again** | Each time awake, the laptop answers | Queued jobs start late | No takeover, since 5 minutes never pass | "Laptop was silent 9 times today", if that is added |
| **Desk slept** | Its two clocks (`last_word.rs:88`) | Time | Counts from zero | Nothing |
| **An old Fabric version in the list** | It answers with another protocol (`takeover.rs:165-184`) | Time, until it is updated or removed | Desk does not take over. It could not tell that machine | "Not taking over: server runs an older Fabric", already while the laptop is there |
| **`accept --apply` on both** | Git, when the two checkouts meet | A person's time | Nothing | A conflict in git |

The names of messages are examples. What matters: **each time desk does not take over, it says why, and before it is needed if it can be known.**

## Context

ADR 0037 rejected automatic failover because it needs a third machine that is always on. That holds if no job may ever run twice. This ADR asks what it costs to allow it, and where a third place already exists.

Three things from ADR 0037 make it affordable. The highest signed term wins everywhere. A machine that heard of it refuses the old manager. A result from an older attempt is not accepted. So the list itself never splits for good, and only running agents and their outside effects are at stake.

## Decision

### 1. How long to wait

**5 minutes, never less than 2.** Efe chose the 5. The lower limit comes from the code.

- One request may take 20 seconds to wait and 20 to answer, and after a large copy desk itself does not ask for up to a minute (`crates/fabricd/src/backup.rs:41-50`). Below 2 minutes, silence can be normal.
- Waiting costs little. Agents on other machines go on and keep their results until a manager answers (`crates/fabricd/src/runner.rs:1586-1595`). Only queued jobs and those on the laptop wait.

**Desk cannot tell a closed lid from a laptop out of reach.** The laptop can, but only afterwards, from its two clocks (`crates/fabricd/src/last_word.rs:49-91`). Desk treats both alike. A laptop that says "I am going to sleep" would settle the common case. [ADR 0008](0008-placement-and-triggers.md) left such a watcher for later, and it can be added to this design.

Desk takes over only if all of these hold:

| Check | Why | In the code today |
|---|---|---|
| Desk was awake for the whole wait | Else it wakes, sees an old answer and takes over at once | `Moment::slept`, `last_word.rs:88` |
| A job in the copy is unfinished | Else nothing is gained, and roles move every night | `takeover.rs:574` |
| A new connection to the laptop fails, twice | An open one can be dead or slow | `takeover.rs:267-270`, `:442` |
| Desk has a network, and reaches another paired machine if there is one | Else desk is probably the one that is cut off | new |
| What stops a takeover today does not hold | Own unfinished jobs, another protocol, another backup chosen, no copy | `takeover.rs:325-358`, `:165-184` |

When a check fails, desk says which in `fabric ps` and tries again.

### 2. Which jobs start

**Today all of them.** A machine that hears of the new manager stops every agent the old one started (`runner.rs:551-560`). About 20 seconds later desk starts the jobs again.

**Proposed: an agent that still runs goes on.** The machine reports it to desk instead of stopping it. The copy already holds what desk needs to recognise it: job, attempt and generation. Desk's heartbeat check accepts that same token from the same machine (`crates/fabricd/src/authority.rs:1918`). No new message is needed.

| Where the job was | After the takeover |
|---|---|
| On a machine desk reaches | Goes on, and reports to desk |
| On desk itself | Goes on |
| On the laptop, back before desk started the job again | Goes on |
| On the laptop, still away | Starts again |
| On a machine desk does not reach | Starts again |
| Queued | Starts |
| Finished there, not reported yet | Its result goes to desk |
| Recovery policy `block` | Waits for a person, as today |

Desk gives the machines the same 20 seconds as today to report before it starts a job again.

The work is in the runner. Whom an attempt reports to is fixed at launch in four places: the attempt (`runner.rs:349`), its reporter (`:1569`), its heartbeat group (`runner/heartbeat.rs:31-64`) and the record on disk (`runner.rs:591-609`). All have to follow the new manager. Desk's own runs need a case of their own, because desk today counts them as silent on purpose (`authority.rs:1854-1858`, `dispatch.rs:2043-2047`).

A job that starts again begins with its last checkpoint. `fabric run` makes none by itself, so in practice it begins with its first files.

This also helps the manual `fabric takeover`, and could be built alone.

### 3. Where a double run is noticed

| Step | What notices it | What is lost |
|---|---|---|
| Before the agent starts | A machine that heard of desk refuses the laptop's launch (`runner.rs:569-589`, `:640-648`). The laptop itself does not refuse until it hears | Nothing, or a run on the laptop |
| While it runs | The laptop hears from the first machine it meets that knows (`handover.rs:24-66`). Its run stops if desk started the job again | Usage until then |
| When a result is reported | A replaced manager records nothing (`authority.rs:1521`), and desk refuses an older generation | That run |
| ... while the cut lasts | Nothing. The laptop records its own agent's result, so both lists have one | Seen only when they meet |
| When it is accepted | `accept --pr`: GitHub, see below. `accept --apply`: nothing. The review only reads the journal (`crates/fabricd/src/checkpoint_review.rs:272`), and reading works on a replaced machine (`authority.rs:1210-1218`) | A person's time |
| When something left the machine | Fabric does not see it | Whatever it did, twice |

**One gap to close.** After a start, the laptop asks desk before it sends out jobs (`takeover.rs:511-529`). After a sleep only commands do that (`ops.rs:165`), so a queued job can start on waking before the laptop hears that it was replaced. The dispatcher should ask first after a sleep too.

### 4. Effects outside the machine

The laptop needs to know when it might have been replaced. So `--auto` is also a promise: desk does not take over by itself before the wait is over. The laptop knows the wait, and when desk last heard from it at the latest. Until that time plus the wait it is surely the manager, unless a person ran `fabric takeover` on desk. After it, it is **unsure**.

| Effect | Who does it | While the laptop is unsure |
|---|---|---|
| `accept --pr` | Fabric | Asks first, and `--yes` alone is refused |
| New cloud machine | Fabric | Held until desk answers or a person says so |
| Queued job | Fabric | Starts. Holding it would stop the laptop whenever desk is off |
| `accept --apply` | Fabric, in your checkout | Goes on, with a warning |
| Push, pull request, message, deploy | The agent | **Cannot be held.** The agent runs as you, with your logins ([ADR 0034](0034-what-an-agent-may-do-with-fabric.md)) |

**Can a lock on the git remote help?** A lock on one of the two machines cannot, since they do not see each other. The remote can, and `accept --pr` already uses it so ([ADR 0036](0036-github-issues-to-one-draft-pull-request.md), decision 9):

- The branch name comes from the batch and the jobs in it (`crates/fabric/src/managed/pull.rs:332-335`). Batches travel with the copy, so both machines choose the same name.
- The push is not forced (`:451-461`), so GitHub lets one of the two win. The other finds the pull request, or is refused with `branch_exists` (`:340-358`).
- **If the winner dies after the push**, the branch holds the whole patch, so no work is lost. The other machine is refused, and the message says to open the pull request from that branch. Fabric could offer to do that. It is a small change.

A separate lock for each job, taken before the push, would add one case: the same job accepted on both sides in different selections, which gives two branches today. But a winner that dies between the lock and the push leaves a lock with nothing behind it, and a person has to clear it. The branch is the better lock, because it is taken and filled in one step. **Proposed: no separate lock.** `accept --pr` is run by a person, so two different selections at once are rare.

What no lock on the remote covers: a push the agent does itself, under a name it made up, and anything that is not on that remote, such as a message, a deploy or another repository.

For the agent only advice is left. One that starts again is told to look before it pushes or sends (`runner.rs:317-335`). After an automatic takeover the text should add that the earlier run may still be going on.

### 5. Jobs given to the laptop during the cut

They can be shown and given again. The laptop keeps its whole list, read-only, after it was replaced (`crates/fabric-journal/src/management.rs:263-275`, `authority.rs:1223`). It already serves that list to the machine that replaced it (`backup.rs:544-545`). Desk fetches it once and compares job ids. What only the laptop has was missed.

- `fabric ps` lists them on both machines. A job that finished on the laptop is shown with its result.
- `fabric takeover --missed` on desk gives the unfinished ones again, from the files they started with. The key of each new job comes from the old job's id, so giving the command twice makes one job.
- It is a command and not automatic. Such a job may have acted outside its folder, or may no longer be wanted.

The two lists are not merged. ADR 0037 rejected that, and this does not need it.

### 6. When the laptop comes back

Desk stays the manager and makes the laptop its backup, **without** `--auto`. A person moves the jobs back with `fabric takeover` on the laptop, which loses nothing when both answer.

Automatic in both directions would swap roles at each long sleep. It would also run out: a list may change hands 256 times (`crates/fabric-core/src/managed/succession.rs:19-21`), about four months at two a day.

So `--auto` is meant for a backup that is always on. `fabric backup --auto` should say so, and name the machines that desk does not reach.

### 7. A git ref as the referee

The signed chain does not change. A referee answers one question before desk uses the signature it holds: is the laptop still there? Any place that both reach, and that changes a value only if it is still the old one, can answer it. Git has that: `git push --force-with-lease=REF:OLD`. With an empty `OLD` the ref must not exist yet.

```mermaid
sequenceDiagram
    participant L as Laptop in a cafe
    participant R as Ref in your repository
    participant D as Desk at home
    loop each minute
        L->>R: swap n for n+1
    end
    D->>R: read
    R->>D: it changed, laptop is alive
    Note over D: does not take over
    Note over L: lid closes
    D->>R: read for 5 minutes
    R->>D: no change
    D->>R: swap n for desk, term 2
    R->>D: done
    Note over D: takes over
    Note over L: wakes
    L->>R: swap n for n+1
    R->>L: refused, desk has term 2
    Note over L: stops managing
```

**What it gives.** In the cafe case desk does not take over at all, so nothing runs twice. And the laptop learns that it was replaced from the ref, without reaching desk, because the ref can carry the signed chain. The chain also means that somebody with access to the repository can disturb, but cannot become the manager.

**The time limits.** The laptop counts from before it sent its last good swap, and stops starting jobs after 4 minutes. Desk counts from when it first saw the value, and swaps after 5. So the laptop stops first, whatever the two clocks say. A push with no answer counts as failed. The laptop's count includes sleep.

**One hole in the idea.** To stop *starting* jobs is not enough. An agent that already runs on the laptop goes on, and desk starts its job again. To close this too, the laptop would have to stop its agents after 4 minutes without the remote. Proposed: leave it open. It needs a laptop with internet for its model and without the remote, which is rare, and stopping would punish every outage of the remote.

| Cost | What happens |
|---|---|
| Remote down for both | Desk cannot swap, so it does not take over. The laptop starts nothing new after 4 minutes, unless desk answers it directly |
| Laptop without internet | It cannot renew, and desk takes over. Its agents cannot reach their model either |
| Login | The node, not a person, pushes each minute. It needs git access in the background. A key that asks for a touch or a password does not work. Today Fabric pushes only in a command you run |
| Rate | One push a minute. GitHub recommends at most [6 a minute for a repository](https://docs.github.com/en/repositories/creating-and-managing-repositories/repository-limits). One ref for each list, in a repository of its own, stays below |
| Leftovers | About 1440 small commits a day that nothing points to. The host removes them when it wants to |
| What it reveals | When your laptop is awake, the ids of the machines and how often the jobs moved. No goal, no code. It belongs in a private repository |
| Ref deleted | Counts as "do not know". Desk does not take over by itself |

**Tried:** with two local clones and a bare repository, 30 races to create a ref and 30 races to swap one each had exactly one winner, and a late swap was refused. **Not tried:** GitHub itself, and whether it takes a ref outside `refs/heads`. A branch would start workflows that run on each push.

**Is it worth it in the first version?** No. It brings background logins and a new way to stop, and all of the first version is needed with or without it. Whether it is worth building at all depends on section 8, because most of what it gives comes from the cafe case.

A hosted referee or a third machine of yours can take the same place later: the same question, the same limits, another address. Each machine already keeps the highest term it heard on disk (`crates/fabricd/src/managers.rs:121-141`).

### 8. When the machines can reach each other from everywhere

This is separate work. [ADR 0005](0005-transport-and-node-identity.md) names iroh as the first thing to try: it finds a direct way through NAT, or passes the traffic over a relay. [ADR 0013](0013-network-protocol-as-built.md) names `Endpoint` as the place to swap, with no change to the core. The takeover sees only whether a machine answers, so nothing in this ADR depends on how it is reached.

**What it changes.** In the cafe case the laptop answers. Desk does not take over, commands and copies go on, and nothing runs twice.

**What the takeover still needs,** relay or not:

| Part | Why |
|---|---|
| The 5 minutes, the checks and the takeover | A closed lid and a broken laptop stay silent over a relay too |
| Agents that still run go on | They are on machines desk reaches, now more of them |
| Laptop asks desk before it starts queued jobs after a sleep | It was replaced while it slept |
| Desk stays the manager, laptop as a copy | The same |
| `accept --pr` asks when unsure | Rarely used, but needed for the cases below |
| **One new check:** desk is connected to its relay. To reach a machine on its own network is not enough | Else a relay that is down looks like a laptop that is gone |

**What is left when they still cannot reach each other:**

| Case | Double run? | Does the git ref help? |
|---|---|---|
| Laptop has no internet | Hardly. Its agents do not reach their model, unless the model runs on the laptop | No. It cannot renew either |
| Desk has no internet | Hardly, for the same reason. The new check stops the takeover | No. Desk cannot swap |
| Relay down, both online, no direct way | No. The new check stops the takeover | It would allow one when the laptop is really gone |
| Relay reached by desk, blocked for the laptop only | **Yes** | Yes, if the laptop reaches the remote |
| Laptop online, but Fabric on it hangs or was stopped | Its agents may go on for a while | No. It does not renew |

So the referee is left with one rare case of a double run. That speaks against building it, if reachability comes. What speaks for it: it is small, needs no relay, and can be there sooner. A relay could also say whether the laptop is connected to it. That is a hint and not a lock, and belongs to the other work.

One thing for that work to weigh: ADR 0005 rejected a hub that has to stay awake. A relay is needed only when there is no direct way, but then it is one.

## The smallest version worth building

1. `fabric backup NODE --auto`, off by default, with the 5 minutes sent to desk and kept by both. Until section 8 is there it says that the two must reach each other from everywhere you take the laptop.
2. Desk's checks from section 1, and the takeover that exists.
3. Agents that still run go on (section 2).
4. The laptop asks desk before it starts queued jobs after a sleep. `accept --pr` asks when unsure.
5. One way only, and the laptop returns as a copy.
6. `fabric ps` on both machines says what happened, why, and which jobs started again.

Without 3 it does harm: a sleep of 6 minutes would stop healthy agents on servers. Without 4 and 6 the price is hidden from the person who pays it.

Second step: missed jobs with one command. Until then the laptop still shows them. Later: the sleep notice, asking other machines whether they hear the laptop, and the git referee if it is chosen. Reachability is work of its own, and `--auto` should not be recommended for a laptop that leaves the house before it or the referee is there.

It needs a trial on two physical machines before release: a closed lid overnight, a pulled cable, and the laptop on a phone network. A Mac may wake for moments with its lid closed and answer. How that affects the count is not known.

## Alternatives considered

1. **The always-on machine manages from the start.** No double runs and nothing new to decide during a failure. `fabric run` cannot give a job to another manager yet, though the job facade already carries one there ([ADR 0027](0027-job-facade-protocol.md)). It does not help when desk is lost. It also needs the laptop to reach desk each time a job is given. Question 1.
2. **A notice instead of a takeover.** Desk tells you, and you type the command. No double run without your word, but nothing happens at night, which is when it matters.
3. **The laptop stops its agents while it is unsure.** This removes most double runs. It also stops all work on the laptop whenever desk is off for 5 minutes. ADR 0037 rejected it for commands for the same reason. With a referee it costs less, because a desk that is off no longer matters.
4. **Start only queued jobs, and leave the interrupted ones to a person.** Fewer double runs. But the interrupted jobs are the ones you wait for. It fits those who fear outside effects, and the recovery policy `block` gives it per job today.
5. **A hosted referee now.** Set aside by Efe as too costly for now. The git ref needs no server.

## Consequences

- With `--auto` on, "one job, one agent" no longer holds during a cut. The guide has to say so where it explains the flag.
- `docs/guides/backup.md` says that Fabric never takes over by itself. That line changes.
- `BackupAsk::Keep` has no place for the wait today (`crates/fabric-core/src/managed/backup.rs:126-159`), so the protocol changes. PR 215 already raises it to 6 and is not released.
- Jobs you give after a takeover have to be given on desk, until question 1 (b) is built.

## Open questions

- How often is the laptop out of reach of desk while it has internet? A count of silences on two machines for a week would tell, without any takeover. It would also show whether 5 minutes fits.
- If the git referee is chosen: does GitHub take a ref outside `refs/heads` that is pushed each minute?
- How long does a connection take to come back after the laptop changes networks, once there is a relay? It has to be well below 5 minutes.
- What was read and not run: that `accept --apply` works on a replaced machine, and that a running agent can change its manager with no new message.
