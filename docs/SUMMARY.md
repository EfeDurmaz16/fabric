# Summary

[Overview](README.md)

# Start here

- [Install](start/install.md)
- [Install the fleet bundle](fleet-install.md)
- [Prepare a Capsule route](fleet-readiness.md)
- [First fleet](start/first-fleet.md)
- [Test a fleet archive](zero-fleet-smoke.md)
- [Compare outputs](fleet-diff.md)
- [Plan, run and accept](fleet-console.md)
- [Route jobs](fleet-routing.md)
- [Use Fabric from a coding agent](agents.md)
- [First move](start/first-move.md)
- [What moves and what does not](start/what-moves.md)

# Fluid fleet

- [Fluid sprint](fluid-sprint.md)
- [Observe agent activity](agent-awareness.md)
  - [ACP sessions](agent-acp.md)
  - [Permission decisions](agent-permission.md)
  - [Watch in Rex](agent-rex.md)
  - [Admit work during waits](agent-scheduling.md)
  - [Measure activity and yield capacity](fleet-activity.md)
- [Local versioned workspaces](workspaces.md)
- [Hand a reviewed checkpoint to a fresh harness](fleet-context.md)
- [Which goal should get the next free slot?](fleet-schedule.md)
- [Prepare dependencies for independent jobs](fleet-cache.md)
- [Build a pinned Fabric worker image](fleet-images.md)
- [Local workload identity for managed attempts](fleet-identity.md)
- [Fluid placement lab](fluid-lab.md)
- [Incremental snapshot transfer](delta-transfer.md)

# Concepts

- [Job](concepts/job.md)
- [Snapshot](concepts/snapshot.md)
- [Ledger](concepts/ledger.md)
- [Node](concepts/node.md)
- [Authority](concepts/authority.md)
- [Managed job](concepts/managed-job.md)
- [Attempt](concepts/attempt.md)
- [Fence](concepts/fence.md)
- [Residuals](concepts/residuals.md)
- [Glossary](glossary.md)

# Guides

- [Two Macs](guides/two-macs.md)
- [Add a cloud machine](guides/cloud-machine.md)
- [Go on when a machine is gone](guides/backup.md)
- [Headless turns](guides/headless.md)
- [From GitHub issues to one pull request](guides/issues.md)
- [Modal VM checkpoint](guides/modal-handoff.md)
- [Managed jobs](guides/managed-jobs.md)
- [Compare verified runs](fleet-usage.md)
- [Fleet limits](fleet-budget.md)
- [Queue overflow](warm-capacity.md)
- [Checkpoint routing](checkpoint-routing.md)
- [Warm capacity planning](fleet-capacity.md)
- [Compare waiting and starting a worker](fleet-forecast.md)
- [Fleet experiments](fleet-design-notes.md)
- [Sync alone](guides/sync-alone.md)

# Reference

- [CLI](reference/cli.md)
- [Client API](reference/client-api.md)
- [TypeScript SDK](reference/ts-sdk.md)
- [Protocols](reference/protocols.md)
  - [Architecture](architecture.md)
  - [Network protocol](net.md)
  - [Managed jobs and the journal](managed-jobs.md)
  - [Provider bridge](bridge-protocol.md)
  - [Portable Session Format](portable-session-format.md)
  - [Observability](observability.md)
- [Evidence](reference/evidence.md)
- [Releases](release.md)

# Decisions

- [ADR index](adr/README.md)
<!-- adr:begin -->
  - [ADR 0001: The job is the unit of work](adr/0001-job-as-unit-of-work.md)
  - [ADR 0002: Job ledger and record](adr/0002-job-ledger-and-record.md)
  - [ADR 0003: Exactly one live copy](adr/0003-exactly-one-live-copy.md)
  - [ADR 0004: Content-addressed snapshots](adr/0004-content-addressed-snapshots.md)
  - [ADR 0005: Transport and node identity](adr/0005-transport-and-node-identity.md)
  - [ADR 0006: Harness adapters](adr/0006-harness-adapters.md)
  - [ADR 0007: Environment spec](adr/0007-environment-spec.md)
  - [ADR 0008: Placement and triggers](adr/0008-placement-and-triggers.md)
  - [ADR 0009: Engineering conventions](adr/0009-engineering-conventions.md)
  - [ADR 0010: Name and scope boundaries](adr/0010-name-and-scope-boundaries.md)
  - [ADR 0011: Path identity](adr/0011-path-identity.md)
  - [ADR 0012: Dependency carry](adr/0012-dependency-carry.md)
  - [ADR 0013: The network protocol as built](adr/0013-network-protocol-as-built.md)
  - [ADR 0014: The store as built](adr/0014-store-as-built.md)
  - [ADR 0015: Harness trait as built](adr/0015-harness-trait-as-built.md)
  - [ADR 0016: The node and the CLI as built](adr/0016-node-and-cli-as-built.md)
  - [ADR 0018: The client API](adr/0018-client-api.md)
  - [ADR 0019: Managed jobs, tasks, attempts and operations](adr/0019-managed-job-task-attempt.md)
  - [ADR 0020: The managed authority, its journal and fencing eligibility](adr/0020-managed-authority-journal.md)
  - [ADR 0021: Versioned provider bridge to a Capsule worker](adr/0021-capsule-provider-bridge.md)
  - [ADR 0022: Reconciliation of provider operations and cleanup authorization](adr/0022-reconciliation-and-cleanup-authorization.md)
  - [ADR 0023: Managed task lifecycle, containment and the checkpoint cut](adr/0023-managed-task-lifecycle-and-checkpoint-cut.md)
  - [ADR 0024: The portable work package and continuation fidelity](adr/0024-work-package-and-continuation-fidelity.md)
  - [ADR 0025: Source bindings, secret references and the export policy](adr/0025-source-bindings-and-secret-references.md)
  - [ADR 0026: Resource placement among registered nodes](adr/0026-resource-placement.md)
  - [ADR 0027: The job facade: authenticated remote job operations over the node link](adr/0027-job-facade-protocol.md)
  - [ADR 0028: Capability-gated unexpected-loss recovery](adr/0028-unexpected-loss-recovery.md)
  - [ADR 0029: The Portable Session Format v1](adr/0029-portable-session-format.md)
  - [ADR 0030: Residuals and `fabric gc`](adr/0030-residuals-and-gc.md)
  - [ADR 0031: Operation spans, inspect and the audit export](adr/0031-observability-spans-inspect-and-audit-export.md)
  - [ADR 0032: Compress SSH push metadata against the shared head](adr/0032-incremental-ssh-metadata.md)
  - [ADR 0033: Pair two nodes with a one-time invite](adr/0033-pair-with-a-one-time-invite.md)
  - [ADR 0034: What an agent may do with the fabric command](adr/0034-what-an-agent-may-do-with-fabric.md)
  - [ADR 0035: Add a machine over SSH](adr/0035-add-a-machine-over-ssh.md)
  - [ADR 0036: GitHub issues to one draft pull request](adr/0036-github-issues-to-one-draft-pull-request.md)
  - [ADR 0037: Hand over the machine that manages the jobs](adr/0037-hand-over-the-managing-machine.md)
  - [ADR 0038: Take over without a person](adr/0038-take-over-without-a-person.md)
<!-- adr:end -->

# Project

- [Roadmap](roadmap.md)
- [Contributing](contributing.md)
