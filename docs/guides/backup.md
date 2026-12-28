# Go on when a machine is gone

One machine manages your jobs: the one you gave them to. It keeps the list, sends each job to a machine and takes the results. If it is off, the agents on your other machines finish what they run, and nothing new starts.

You can let a second machine keep a copy of that list. When the first one is gone, the second goes on.

## Choose a backup

On the machine that manages the jobs:

```sh
fabric backup desk
```

`desk` is the name of a machine you paired. From then on it takes a copy every few seconds while the list changes. The copy has the jobs, their results and the files each job started from. It has no key and no agent login.

If desk does not reach one of your machines, the command names it. Pair the two, or jobs there wait after a takeover. This happens with servers you added over SSH, because only the machine that added them reaches them.

`fabric ps` shows how old the copy is:

```text
Backup: desk, copied 4 seconds ago.
```

To end it, run `fabric backup --off`.

## Take over

On desk:

```sh
fabric takeover
```

It looks whether the other machine answers. Then it says what will happen and asks.

**The other machine answers.** It stops managing the jobs and gives desk its newest list. No job is lost. Use this before you travel with the laptop or replace it.

**It does not answer.** Desk goes on with its copy. Before you say yes, you see:

- how old the copy is; jobs you gave after that are lost;
- which jobs start again, because nobody can say how far they are;
- which machines desk cannot reach.

A job that starts again gets the files it started from, or its last checkpoint. What it did outside its folder is still there: a branch it pushed, a message it sent. The agent is told that a run before it was cut off and to look before it does such a thing again.

## When the other machine comes back

It hears of the takeover from the first of your machines it reaches that knows of it, stops its own runs of those jobs and takes no new ones. Until then it can work on jobs that desk gave out again. That costs model usage. Its results are not used.

The first job you give the laptop after it was off or asleep waits until desk says who manages the jobs. If desk took over, the job is refused and the message names desk. If desk does not answer within 10 seconds, the laptop takes the job and keeps asking. Should desk have taken over, that job does not go on, and you give it again on desk.

To give it the jobs back:

```sh
fabric backup laptop   # on desk
fabric takeover        # on laptop
```

## Limits

- You decide when to take over. Fabric never does it by itself: from desk, a laptop that is gone looks the same as one with no network.
- A machine manages one list. While desk has unfinished jobs of its own, it cannot be chosen, and it cannot take over.
- There is one backup. If you lose both machines, the list is lost. After a takeover there is no backup until you choose one on desk.
- All your machines need the same version of Fabric. A takeover stops when it meets one that this version cannot talk to. Run `fabric update` there, or `fabric node rm` to leave it out.
- Jobs that wait for a cloud worker made by Capsule, and jobs that do not restart by themselves, wait for you after a takeover.
- `fabric accept` and `fabric diff` work on desk. `accept` needs your project on desk too.
- Saved results that desk had not fetched yet stay on the other machine. The question names how many.
