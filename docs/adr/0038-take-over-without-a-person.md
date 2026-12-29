# ADR 0038: Take over without a person

Status: proposed, 2026-12-29

A design to decide on. Nothing here is built. It extends [ADR 0037](0037-hand-over-the-managing-machine.md) and names code as of commit `b099c2c0`.

## On one page

Your laptop manages the jobs, and desk is its backup. Today, when the laptop is gone, nothing new starts until you type `fabric takeover` on desk. This ADR lets desk do that by itself, if you turn it on:

```sh
fabric backup desk --auto
```

**The price.** Desk cannot tell a closed laptop from one with a cut network. With two machines nothing can. If the laptop still works behind a cut network, both machines run the same job until they meet again. You pay for the model twice. Fabric uses one result. What an agent did outside its folder, such as a push or a message, can happen twice, and Fabric cannot stop that.

**What desk does.**

1. It waits until the laptop was silent for 10 minutes.
2. It checks that it was awake all that time, that a job is unfinished, and that it is not itself the one that is cut off.
3. It takes over with the copy it has.
4. Agents that still run on machines desk reaches go on. Only jobs nobody answers for start again.
5. It says so in `fabric ps`.

**What happens when the laptop comes back.** It hears of the takeover, stops managing, and becomes the backup. It never takes the jobs back by itself. You do that with `fabric takeover`. So the two do not swap roles each time a lid closes.

**What it does not fix.** After a takeover you give jobs on desk, because the laptop refuses them. If desk is always on, it can manage from the first day, and then a closed lid stops nothing and no job runs twice. What is missing for that is giving a job on the laptop to desk. That is the first decision below, because it may be the better thing to build first.

```mermaid
stateDiagram-v2
    [*] --> Copying
    Copying --> Silent: laptop stops answering
    Silent --> Copying: laptop answers
    Silent --> Managing: 10 minutes and all checks pass
    Managing --> Managing: laptop returns as backup
    Managing --> Copying: a person runs takeover on the laptop
```

The picture is desk's side.

## Decisions for Efe

| # | Question | Choices | Proposed |
|---|---|---|---|
| 1 | What is built first? | (a) this, (b) `fabric run` on the laptop gives the job to a desk that manages | (b). It covers the closed lid with no double run. This ADR then covers the loss of whichever machine manages |
| 2 | Is a double run accepted while the network is cut? | yes, for those who turn it on; no | Yes, off by default. If no, stop here: the rest needs it |
| 3 | How long does desk wait? | 2 minutes or more | 10 minutes, and the user can change it |
| 4 | Do agents that still run go on? | go on; start again as today | Go on. Without it each takeover throws away work on healthy machines |
| 5 | The laptop does not know if it was replaced, and you run `accept --pr` | ask; refuse; go on | Ask. With `--yes`, refuse unless a second flag says to go on |
| 6 | Does the laptop become the backup when it returns? | by itself; only when told | By itself, as a copy only |
| 7 | When is the new field added to the protocol? | before PR 215 is released; later | Before. Later it costs protocol 7 and an update of all machines |

## The failure cases and their price

"Cut" means that the laptop works and desk cannot reach it.

| Case | What happens | Price |
|---|---|---|
| Lid closed for less than the wait | Nothing. Agents elsewhere go on | Queued jobs start later |
| Lid closed for longer | Desk takes over. Jobs that ran on the laptop start again | The work those jobs did on the laptop |
| Laptop broken or lost | The same | The same, and jobs given after the last copy: about 3 seconds, up to a minute for a large list |
| Cut, and the laptop has internet | Both run the jobs that were on the laptop, and both start queued ones | Model usage twice, for as long as the cut lasts. Outside effects can happen twice |
| Cut, and the laptop has no internet | Its agents cannot reach their model | Little usage. The work since the cut |
| Desk is the one cut off, with a third machine paired | Desk reaches nobody, so it waits | None |
| Desk is the one cut off, two machines only | Desk may take over for nothing, and the laptop stops managing when they meet | The runs on the laptop, if desk started them again |
| Desk slept | It counts from zero after it wakes | A later takeover |
| A server only the laptop reaches (added over SSH) | Desk cannot ask it. Its job starts again elsewhere while the first agent goes on | One whole run |
| A result reached the laptop after the last copy | Desk does not know it, and the job runs again | One whole run. The first result stays readable on the laptop |
| Jobs given to the laptop during the cut | They run there until it hears of the takeover, then stop | They have to be given again |
| `accept --apply` on both machines | Two checkouts get two versions of the same change | A person sorts it out in git |

## Context

ADR 0037 rejected automatic failover because it needs a third machine that is always on. That holds if no job may ever run twice. This ADR asks what it costs to allow it.

Three things from ADR 0037 make it affordable. The highest signed term wins everywhere. A machine that heard of it refuses the old manager. A result from an older attempt is not accepted. So the list itself never splits for good, and only running agents and their outside effects are at stake.

## Decision

### 1. How long to wait

**10 minutes, never less than 2.** The lower limit comes from the code. The 10 is a judgement and was not measured.

- One request may take 20 seconds to wait and 20 to answer, and after a large copy desk itself does not ask for up to a minute (`crates/fabricd/src/backup.rs:41-50`). Below 2 minutes, silence can be normal.
- A restart, an update or a walk between two rooms should not move the jobs.
- Waiting costs little. Agents on other machines go on and keep their results until a manager answers (`crates/fabricd/src/runner.rs:1586-1595`). Only queued jobs and those on the laptop wait.

**Desk cannot tell a closed lid from a cut network.** The laptop can, but only afterwards, from its two clocks (`crates/fabricd/src/last_word.rs:49-91`). Desk treats both alike. A laptop that says "I am going to sleep" would settle the common case. [ADR 0008](0008-placement-and-triggers.md) left such a watcher for later, and it can be added to this design.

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
| While it runs | The laptop hears from the first machine it meets that knows (`crates/fabricd/src/handover.rs:24-66`). Its run stops if desk started the job again | Usage until then |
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

`accept --pr` is safer than it looks. The branch name comes from the batch and the jobs in it (`crates/fabric/src/managed/pull.rs:332-335`), and batches travel with the copy. So both machines choose the same branch. The second finds the pull request that is there, or is refused, because Fabric never forces a push (`:340-358`, `:451-461`). A different choice of jobs gives a different branch, and then there are two.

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

### 7. A referee or a third machine later

The signed chain does not change. A referee answers one question before desk uses the signature it holds: may term T of list L be used? It says yes to one machine only.

| Later | What is added | What stays |
|---|---|---|
| Hosted referee | One request before the takeover. The laptop has to renew with it, and stops when it cannot | Chain, copy, takeover, all of the above |
| Third machine of the user | The same question. Each machine already keeps the highest term it heard on disk (`crates/fabricd/src/managers.rs:121-141`) | The same |

The wait becomes the time the laptop has to renew. That the laptop *stops* is what ends double runs. A referee that only desk asks would not.

## The smallest version worth building

1. `fabric backup NODE --auto`, with the wait sent to desk and kept by both.
2. Desk's checks from section 1, and the takeover that exists.
3. Agents that still run go on (section 2).
4. The laptop asks desk before it starts queued jobs after a sleep. `accept --pr` asks when unsure.
5. One way only, and the laptop returns as a copy.
6. `fabric ps` on both machines says what happened, why, and which jobs started again.

Without 3 it does harm: a sleep of 11 minutes would stop healthy agents on servers. Without 4 and 6 the price is hidden from the person who pays it.

Second step: missed jobs with one command. Until then the laptop still shows them. Later: the sleep notice, asking other machines whether they hear the laptop, a referee.

It needs a trial on two physical machines before release: a closed lid overnight, a pulled cable, and a network where only the two cannot reach each other. A Mac may wake for moments with its lid closed and answer. How that affects the count is not known.

## Alternatives considered

1. **The always-on machine manages from the start.** No double runs and nothing new to decide during a failure. `fabric run` cannot give a job to another manager yet, though the job facade already carries one there ([ADR 0027](0027-job-facade-protocol.md)). It does not help when desk is lost. Decision 1.
2. **A notice instead of a takeover.** Desk tells you, and you type the command. No double run without your word, but nothing happens at night, which is when it matters.
3. **The laptop stops its agents while it is unsure.** This removes most double runs. It also stops all work on the laptop whenever desk is off for 10 minutes. ADR 0037 rejected it for commands for the same reason.
4. **Start only queued jobs, and leave the interrupted ones to a person.** Fewer double runs. But the interrupted jobs are the ones you wait for. It fits those who fear outside effects, and the recovery policy `block` gives it per job today.
5. **A referee now.** Set aside by Efe as too costly for now.

## Consequences

- With `--auto` on, "one job, one agent" no longer holds during a cut. The guide has to say so where it explains the flag.
- `docs/guides/backup.md` says that Fabric never takes over by itself. That line changes.
- `BackupAsk::Keep` has no place for the wait today (`crates/fabric-core/src/managed/backup.rs:126-159`), so the protocol changes. PR 215 already raises it to 6 and is not released.
- Jobs you give after a takeover have to be given on desk, until decision 1 (b) is built.

## Open questions

- How often is a laptop cut from desk while it still has internet? This decides how often the price is paid, and nobody measured it.
- Does the wait of 10 minutes fit real use? A count of silences on two machines for a week would tell, without any takeover.
- What was read and not run: that `accept --apply` works on a replaced machine, and that a running agent can change its manager with no new message.
