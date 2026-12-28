# ADR 0037: Hand over the machine that manages the jobs

Status: proposed, 2026-12-27

## Context

The machine a job was given to manages it: it holds the list of jobs in its journal ([ADR 0020](0020-managed-authority-journal.md)), sends each job to a machine and takes the results. If it is off, agents elsewhere finish what they run and keep their results, but nothing new starts. If it is lost, the list is lost.

`fabric backup NODE` keeps a copy of the list on one other machine. `fabric takeover` there makes that machine the manager. A person decides when.

## What can go wrong

The design follows from these.

1. **Two machines manage the same jobs.** A laptop sleeps, desk takes over, the laptop wakes. It does not know. It sends out jobs that desk sent out too, and takes results. This is the one that costs money and loses work.
2. **The copy is behind.** What came after the last copy is not in it.
3. **The copy is broken**, or half of an older one and half of a newer one.
4. **A job runs twice.** Nobody can tell from desk how far an agent on another machine is.
5. **An attempt's id is used twice.** The copy is a few seconds old. The laptop may have made an attempt with a number that desk makes again.
6. **Desk stops in the middle** of a takeover, or the laptop does.
7. **An old version of Fabric is in the list.** It cannot be told that the manager changed, so it goes on working for the old one.
8. **A paired machine claims the jobs** without being chosen.
9. **An old copy of the journal is put back** from a disk backup, and that machine believes it manages the jobs.
10. **The backup cannot reach a machine.** A server added over SSH is reached only from the laptop.

## Decision

### Who manages a list is signed

Each list has a name, its *lineage*: a digest of the machine that made it and of when it was made. A *succession* is the lineage and a chain of steps. Each step gives a term and the next manager, signed by the manager before it. Whoever holds one can check it without asking anybody, and nobody but the manager can name the next one.

The highest succession wins on every machine, by term and then by manager. A machine that saw a higher one refuses launches, instructions and answers from a manager below it, stops the runs that manager gave it, and keeps that across a restart. A node that was replaced writes nothing to its journal any more.

Choosing a backup signs the next step in advance. So the laptop does not have to be there when desk takes over. It also means that desk can hold that signature after another backup was chosen, or none, while desk was away. So with each such change the laptop first goes on under a new term of its own, above every one it signed for. A desk that did not hear of it can still take over while it reaches nobody. As soon as it meets any machine that did hear, it stops, and the laptop stays the manager. Jobs given on desk in between do not go on. If the owner chose or ended a backup on desk in between, desk may hold the higher term, and then the laptop is the one that stops.

A machine tells what it knows about hand-overs at the start of every session, and to every machine it is connected to when it learns something new. So the laptop hears that it was replaced from the first machine it reaches that heard of it, whichever that is. A laptop that starts with a backup chosen asks it first, once and for up to 20 seconds, before it gives out any job.

A job given to a laptop that does not know yet would be in a list that nobody goes on with. A desk that is there asks for the next copy at least every 20 seconds, except in the minute after a large one. So a laptop that has not heard from desk for 25 seconds may have been replaced. It may also have been after any sleep, however short, and after a start. Then it asks desk who manages the jobs. The first command that changes the list, or that chooses or ends a backup, waits up to 10 seconds for the answer. If desk manages the jobs, the command changes nothing. Reading the list never waits.

If desk does not answer in that time, the laptop takes the command, and the ones after it do not wait. It goes on asking until desk answers, so a network that comes back late does not hide the takeover. After another sleep the first command waits again. Only an answer ends the silence: a request from desk may have been sent before a sleep and read after it.

One gap stays. A laptop that is awake, but cut off for less than 25 seconds, does not ask, and one that cannot reach desk takes commands. If desk took over in the meantime, those jobs do not go on.

Until then the laptop can run agents for jobs that desk gave out again. No machine that heard of the takeover takes its results. This costs usage and no work.

### The copy

Desk asks and the laptop answers, so a desk that is away costs the laptop nothing. A request waits up to 20 seconds for the list to change. Desk takes at most one copy in 3 seconds, and one a minute when a copy takes long to move.

Desk drops its copy only when it holds the laptop's signed word that another backup, or none, was chosen later. A laptop whose disk lost the list also says that it knows no backup, and then the copy is all that is left.

A copy is the whole journal as SQLite serializes it, and the batches of `fabric run`, so that `fabric diff` and `fabric accept` work after a takeover. It is described by the digests of its 64 KiB blocks. Only blocks that desk lacks travel, and each is checked. Desk writes the copy beside the one before, syncs it, and then names it. The snapshots that the jobs start from and their results follow over the usual transfer.

The laptop's own commits are as they were. Without a backup nothing is read, written or sent.

The journal holds goals, results, the digests of facade tokens and the names of secrets, no value of one. No node key and no agent login is copied. Desk is a paired machine and could be given any of these jobs, so this is no new trust. It does learn of all jobs, not only those it ran.

### The takeover

`fabric takeover` first finds out whether the laptop answers. A connection can be dead for a while before it says so, so only a new one settles that.

- **It answers.** Desk takes its newest copy, the laptop stops managing on disk, and desk takes the copy of that moment. An answer from before the stop that arrives late does not replace it. No job is lost. A result that desk could not fetch stays on the laptop, and the command says so. If desk stops in between, nobody manages the jobs until the same command goes on.
- **It does not.** Desk goes on with what it has, after it said how old that is. If the laptop is back at the last moment, desk changes nothing and says so, because the laptop may have taken a job since.

It shows what restarts and which machines do not answer, and asks. Without a terminal and without `--yes` it is refused with exit code 84 and the plan in `data`. The answer to the question is for the plan shown: when a laptop that answered is gone a moment later, the takeover is refused and not done as the other kind.

The copy is checked against its digests and then as a journal. It is made to name desk as the manager under another file name, synced, and renamed over desk's own journal, which is kept as `journal.sqlite.<time>`. A stop before the rename leaves desk's journal as it was, and the command can be given again. A stop after it is finished at the next start.

Attempts that were live in the copy are marked. Their end says nothing about the machines they ran on. Each job starts again under a new attempt from its last checkpoint or its first files, and its generation makes the old attempt's results stale. New ids are random, so none of the copy is used twice.

The new attempt's agent is told that a run before it was cut off and may have acted outside its folder. This holds for every restart, not only after a takeover.

### What stops a takeover

- A machine in the list answers with a protocol this version does not speak. It cannot be told.
- Desk has unfinished jobs of its own. It would have to manage two lists.
- No copy has arrived.

### Going back to an earlier release

Schema version 10 is needed for this. The journal is copied to `journal.sqlite.v9` before the first start changes it. After a step back and another update the copy is a new one.

### The client API

`backup` and `takeover` are new. They are additive under [ADR 0018](0018-client-api.md). Both are refused [inside a Fabric job](0034-what-an-agent-may-do-with-fabric.md).

## Alternatives considered

1. **Automatic failover.** Two machines cannot tell a dead partner from a cut network. It needs a third that is always on. Rejected for now. The signed terms are what it would build on.
2. **Replicate every commit before it is acknowledged.** Nothing would be lost, and every command would wait for desk, and fail when it is away. Rejected: losing the last few seconds was accepted.
3. **Send the events and replay them.** Desk would need every reader of the journal's format, and a mistake would show only at a takeover. The bytes of the file are what the laptop itself trusts. Rejected.
4. **Merge the two lists** when the laptop comes back. Two answers to the same command cannot be merged. Rejected.

## Consequences

- Protocol version 6 does not work with 5, so all machines are updated together. In practice a version 5 machine has no session with either manager.
- Jobs whose placement is automatic over Capsule workers, and jobs with the recovery policy `block`, wait for a person after a takeover.
- Provider operations that were in flight are not repeated.
- A laptop that cannot reach desk still takes jobs. If desk had taken over, those jobs do not go on once the laptop hears of it. Refusing them would stop the laptop whenever its backup is off.
- While desk is off, the first command after each start and each sleep takes up to 10 seconds longer.
- A list of more than 512 MiB is not copied. `fabric backup` then shows no new copy, and the log of the backup says why.
- The backup cannot reach servers that were added over SSH, until they are paired with it. `fabric backup` names them.
- There is no second backup, and after a takeover there is none at all until one is chosen. If desk is lost right after the laptop stopped for it, the laptop has the list and may not go on with it: only the manager can name the next one, and that is desk.

The tests are `crates/fabric/tests/e2e/takeover.rs`: a manager that answers, one that is frozen and woken after the takeover, one that gets a job right after it started or woke, one that lost its list, and a backup that is off, replaced or ended. A backup behind an SSH connection is in `add.rs` there. Three nodes run on one host. Nothing here was tried on two physical machines yet.
