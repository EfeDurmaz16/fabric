//! The M5 managed ops of the client API (docs/managed-jobs.md, "Client
//! API"), served by the authority: a create with its acceptance and
//! policy, a submit from a source that is not a repository on this node,
//! a cancel of one task, a note, a checkpoint, a continue, the inspect
//! read, and the facade's mint, revoke and call.
//!
//! Invariant: every command goes through the authority's one writer and
//! answers after the journal committed, as the M2 ops do; a read writes
//! nothing and asks no worker. The facade's own messages are never
//! parsed here: `facade_call` hands the bytes to the authority named and
//! returns its answer unchanged. This file is owner B's beside
//! `managed.rs` (owner A's), so the two sets of ops do not share edits.

use std::sync::Arc;

use fabric_client::api::{
    Admission, FacadeEnvelope, MAX_SUBMIT_GROUP, ManagedOperation, ManagedPolicy, ManagedSource,
    NoteWire, Reason, Reply, Request, ResourceScopeWire, SnapshotSubmit, SystemPath,
};
use fabric_client::facade::{Refusal, RefusalCode, Submit};
use fabric_core::harness::HarnessKind;
use fabric_core::id::JobId;
use fabric_core::managed::facade::{JobScope, ResourceScope};
use fabric_core::managed::launch::{AutomaticPlacement, direct_fleet_key};
use fabric_core::managed::{
    Command, Envelope, Note, OperationKey, RestartPolicy, SourceBinding, TaskId, TaskKind,
};
use fabric_core::path::AbsPath;

use crate::authority::request_digest;
use crate::error::NodeError;
use crate::facade::{allowance, create_command, fidelity_bytes, remote_source, revision_bytes};
use crate::harnesses::refuse_secret_kind;
use crate::node::Node;
use crate::transfer::with_store;

fn refused(reason: Reason, message: impl Into<String>) -> NodeError {
    NodeError::Managed {
        reason: Box::new(reason),
        message: message.into(),
    }
}

/// A refusal the facade's parsers name, as a client API refusal: the
/// domain's name under `managed_refused` when it is the domain's, a bad
/// request otherwise.
fn from_refusal(refusal: &Refusal, key: &OperationKey, job: Option<JobId>) -> NodeError {
    match refusal.code {
        RefusalCode::Refused => refused(
            Reason::ManagedRefused {
                refusal: refusal.reason.clone(),
                job,
                operation_key: key.clone(),
                replayed: false,
            },
            refusal.message.clone(),
        ),
        _ => refused(Reason::BadRequest, refusal.message.clone()),
    }
}

/// A repository on this node as the journal records it.
fn repository(repo: &SystemPath) -> Result<SourceBinding, NodeError> {
    let path = repo
        .as_path()
        .to_str()
        .and_then(|text| AbsPath::parse(text).ok())
        .ok_or_else(|| {
            refused(
                Reason::BadRequest,
                format!(
                    "{} is not a normalized UTF-8 absolute path, which a managed job records",
                    repo.as_path().display()
                ),
            )
        })?;
    if !repo.as_path().is_dir() {
        return Err(refused(
            Reason::BadRequest,
            format!(
                "{} is not a directory on this node",
                repo.as_path().display()
            ),
        ));
    }
    Ok(SourceBinding::Repository { path })
}

impl Node {
    /// Serves one M5 managed op or facade op of the client API.
    #[expect(
        clippy::too_many_lines,
        reason = "one arm per op, so the whole mapping reads in one place"
    )]
    pub(crate) async fn managed_m5(self: &Arc<Self>, request: Request) -> Result<Reply, NodeError> {
        match request {
            Request::ManagedCreate {
                operation_key,
                repo,
                goal,
                harness,
                acceptance,
                policy,
            } => {
                refuse_secret_kind(&harness)?;
                let source = repository(&repo)?;
                let operation = self
                    .submit_create(operation_key, goal, harness, acceptance, source, policy)
                    .await?;
                Ok(Reply::ManagedCreate(Box::new(operation)))
            }
            Request::ManagedSubmit {
                operation_key,
                goal,
                harness,
                acceptance,
                source,
                policy,
            } => {
                refuse_secret_kind(&harness)?;
                let source = match &source {
                    ManagedSource::Repository { path } => repository(path)?,
                    ManagedSource::Directory { path } => {
                        let snapshot = self.import_directory(path, &[]).await?;
                        // That can take long enough for a sleep.
                        self.hear_backup_first().await;
                        SourceBinding::Snapshot { snapshot }
                    }
                    remote => {
                        remote_source(remote).map_err(|r| from_refusal(&r, &operation_key, None))?
                    }
                };
                if let SourceBinding::Snapshot { snapshot } = source {
                    self.refuse_lost_source(&operation_key, snapshot).await?;
                }
                let operation = self
                    .submit_create(operation_key, goal, harness, acceptance, source, policy)
                    .await?;
                Ok(Reply::ManagedSubmit(Box::new(operation)))
            }
            Request::ManagedSubmitGroup { jobs } => self.submit_snapshot_group(jobs).await,
            Request::ManagedConsumerPlan(request) => {
                self.reserve_checkpoint_consumer(*request).await?;
                Ok(Reply::ManagedConsumerPlan)
            }
            Request::ManagedConsumerAdmit(request) => {
                let operation = self.admit_checkpoint_consumer(*request).await?;
                Ok(Reply::ManagedConsumerAdmit(Box::new(operation)))
            }
            Request::ManagedReviewApprove(request) => {
                let approval = self.approve_checkpoint_review(*request).await?;
                Ok(Reply::ManagedReviewApprove(Box::new(approval)))
            }
            Request::ManagedReviewPreview(request) => {
                let review = self.review_checkpoint(*request).await?;
                Ok(Reply::ManagedReviewPreview(Box::new(review)))
            }
            Request::ManagedReviewBatchDiff {
                requests,
                edit_budget,
            } => {
                let (changes, mut left_out) =
                    self.review_batch_diff(&requests, edit_budget).await?;
                if changes.is_none() {
                    left_out.clear(); // The individual comparisons name them.
                }
                Ok(Reply::ManagedReviewBatchDiff {
                    selections: requests.into_iter().map(Into::into).collect(),
                    changes,
                    left_out,
                })
            }
            Request::ManagedReviewDiff {
                request,
                edit_budget,
            } => {
                let (changes, left_out) = self.review_diff(*request, edit_budget).await?;
                Ok(Reply::ManagedReviewDiff {
                    selection: (*request).into(),
                    changes,
                    left_out,
                })
            }
            Request::ManagedCancel {
                operation_key,
                job,
                expected_revision,
                reason,
                task,
            } => {
                let body = match task {
                    Some(task) => Command::CancelTask { task, reason },
                    None => Command::CancelJob { reason },
                };
                let operation = self
                    .managed_submit(Envelope {
                        key: operation_key,
                        job: Some(job),
                        expected: expected_revision,
                        body,
                    })
                    .await?;
                Ok(Reply::ManagedCancel(Box::new(operation)))
            }
            Request::ManagedNote {
                operation_key,
                job,
                expected_revision,
                note,
            } => {
                let note = match note {
                    NoteWire::Decision { what, reason } => Note::Decision { what, reason },
                    NoteWire::Question { text } => Note::Question { text },
                    NoteWire::Answer { question, text } => Note::Answer { question, text },
                };
                let operation = self
                    .managed_submit(Envelope {
                        key: operation_key,
                        job: Some(job),
                        expected: expected_revision,
                        body: Command::RecordNote { note },
                    })
                    .await?;
                Ok(Reply::ManagedNote(Box::new(operation)))
            }
            Request::ManagedRegister {
                operation_key,
                job,
                expected_revision,
                parent,
                label,
                class,
                program,
            } => {
                // The authority checks the program and the class (owner A's
                // rules); a build or test the parent's live attempt runs is
                // spawned by the dispatch, otherwise it rides in the next launch.
                let operation = self
                    .managed_submit(Envelope {
                        key: operation_key,
                        job: Some(job),
                        expected: expected_revision,
                        body: Command::RegisterTask {
                            parent,
                            kind: TaskKind::Child { label },
                            restart: RestartPolicy::ExplicitOnly,
                            class: class.into(),
                            program: Some(program.into()),
                        },
                    })
                    .await?;
                Ok(Reply::ManagedRegister(Box::new(operation)))
            }
            Request::ManagedCheckpoint {
                operation_key,
                job,
                expected_revision,
            } => {
                let request = request_digest(&[
                    b"checkpoint",
                    &job.to_bytes(),
                    &revision_bytes(expected_revision),
                ]);
                let key = operation_key.clone();
                let operation = self
                    .managed_submit_derived(operation_key, request, job, move |state| {
                        let attempt = state
                            .live_attempt()
                            .or_else(|| state.attempts.last())
                            .map(|a| a.id)
                            .ok_or_else(|| {
                                refused(
                                    Reason::ManagedRefused {
                                        refusal: "not_live".into(),
                                        job: Some(job),
                                        operation_key: key.clone(),
                                        replayed: false,
                                    },
                                    "the job has no attempt to checkpoint",
                                )
                            })?;
                        Ok(Envelope {
                            key,
                            job: Some(job),
                            expected: expected_revision,
                            body: Command::Checkpoint { attempt },
                        })
                    })
                    .await?;
                Ok(Reply::ManagedCheckpoint(Box::new(operation)))
            }
            Request::ManagedPreempt {
                job,
                attempt,
                urgent,
                replay_safe,
            } => {
                let operation = self.preempt(job, attempt, urgent, replay_safe).await?;
                Ok(Reply::ManagedContinue(Box::new(operation)))
            }
            Request::ManagedContinueWithHarness {
                operation_key,
                job,
                expected_revision,
                fidelity,
                pin,
                target_harness,
            } => {
                refuse_secret_kind(&target_harness)?;
                let request = request_digest(&[
                    b"continue_with_harness",
                    &job.to_bytes(),
                    &revision_bytes(expected_revision),
                    &fidelity_bytes(fidelity.as_deref()),
                    &pin.map(|p| p.to_bytes().to_vec()).unwrap_or_default(),
                    target_harness.to_string().as_bytes(),
                ]);
                let key = operation_key.clone();
                let operation = self
                    .managed_submit_derived(operation_key, request, job, move |state| {
                        Ok(Envelope {
                            key,
                            job: Some(job),
                            expected: expected_revision,
                            body: Command::ContinueWithHarness {
                                task: state.job.primary,
                                fidelity: allowance(fidelity.as_deref(), &state.job.policy),
                                pin,
                                target_harness,
                            },
                        })
                    })
                    .await?;
                Ok(Reply::ManagedContinue(Box::new(operation)))
            }
            Request::ManagedContinue {
                operation_key,
                job,
                expected_revision,
                fidelity,
                pin,
            } => {
                let request = request_digest(&[
                    b"continue",
                    &job.to_bytes(),
                    &revision_bytes(expected_revision),
                    &fidelity_bytes(fidelity.as_deref()),
                    &pin.map(|p| p.to_bytes().to_vec()).unwrap_or_default(),
                ]);
                let key = operation_key.clone();
                let operation = self
                    .managed_submit_derived(operation_key, request, job, move |state| {
                        let task: TaskId =
                            state.live_attempt().map_or(state.job.primary, |a| a.task);
                        let fidelity = allowance(fidelity.as_deref(), &state.job.policy);
                        Ok(Envelope {
                            key,
                            job: Some(job),
                            expected: expected_revision,
                            body: Command::Continue {
                                task,
                                fidelity,
                                pin,
                            },
                        })
                    })
                    .await?;
                Ok(Reply::ManagedContinue(Box::new(operation)))
            }
            Request::ManagedSupersede {
                operation_key,
                job,
                expected_revision,
                attempt,
                reason,
            } => {
                let request = request_digest(&[
                    b"supersede",
                    &job.to_bytes(),
                    &revision_bytes(expected_revision),
                    &attempt.map(|a| a.to_bytes().to_vec()).unwrap_or_default(),
                    reason.as_bytes(),
                ]);
                let key = operation_key.clone();
                let operation = self
                    .managed_submit_derived(operation_key, request, job, move |state| {
                        let attempt = unknown_or_named(state, attempt, job, &key)?;
                        Ok(Envelope {
                            key,
                            job: Some(job),
                            expected: expected_revision,
                            body: Command::Supersede { attempt, reason },
                        })
                    })
                    .await?;
                Ok(Reply::ManagedSupersede(Box::new(operation)))
            }
            Request::ManagedRecover {
                operation_key,
                job,
                expected_revision,
                attempt,
                from,
                reason,
            } => {
                let request = request_digest(&[
                    b"recover",
                    &job.to_bytes(),
                    &revision_bytes(expected_revision),
                    &attempt.map(|a| a.to_bytes().to_vec()).unwrap_or_default(),
                    &from.map(|f| f.to_bytes().to_vec()).unwrap_or_default(),
                    reason.as_bytes(),
                ]);
                let key = operation_key.clone();
                let operation = self
                    .managed_submit_derived(operation_key, request, job, move |state| {
                        let attempt = unknown_or_named(state, attempt, job, &key)?;
                        // The job's newest acknowledged checkpoint unless one
                        // is named; the domain refuses one not acknowledged.
                        let from = from
                            .or_else(|| state.acknowledged().first().map(|a| a.snapshot))
                            .ok_or_else(|| {
                                refused(
                                    Reason::ManagedRefused {
                                        refusal: "not_acknowledged".into(),
                                        job: Some(job),
                                        operation_key: key.clone(),
                                        replayed: false,
                                    },
                                    "the job has no acknowledged checkpoint to recover from",
                                )
                            })?;
                        Ok(Envelope {
                            key,
                            job: Some(job),
                            expected: expected_revision,
                            body: Command::Recover {
                                attempt,
                                from,
                                reason,
                            },
                        })
                    })
                    .await?;
                Ok(Reply::ManagedRecover(Box::new(operation)))
            }
            Request::ManagedInspect { job } => Ok(Reply::ManagedInspect(Box::new(
                self.inspect_owner(job).await?,
            ))),
            Request::ManagedImport {
                path,
                export_allowlist,
                known,
            } => {
                let snapshot = self.import_over(&path, &export_allowlist, known).await?;
                Ok(Reply::ManagedImport(fabric_client::api::Imported {
                    snapshot,
                }))
            }
            Request::FacadeMint {
                actor,
                jobs,
                resources,
                expires_ms,
            } => {
                use fabric_client::api::GrantJobsWire;
                let grant = jobs.scoped();
                let jobs = match grant.jobs {
                    GrantJobsWire::Any(_) => JobScope::AnyOwned,
                    GrantJobsWire::Jobs(jobs) => JobScope::Jobs(jobs),
                };
                let resources = match resources {
                    ResourceScopeWire::Any(_) => ResourceScope::Any,
                    ResourceScopeWire::Nodes(nodes) => ResourceScope::Nodes(nodes),
                };
                Ok(Reply::FacadeMint(
                    self.facade_mint(
                        &actor,
                        jobs,
                        grant.allow.into_iter().collect(),
                        resources,
                        expires_ms,
                    )
                    .await?,
                ))
            }
            Request::FacadeRevoke { token_id } => {
                Ok(Reply::FacadeRevoke(self.facade_revoke(&token_id).await?))
            }
            Request::FacadeCall { authority, message } => {
                let message = self.facade_forward(authority, &message).await;
                Ok(Reply::FacadeCall(FacadeEnvelope { message }))
            }
            other => Err(refused(
                Reason::Internal,
                format!("{} is not an M5 managed op", other.op()),
            )),
        }
    }

    async fn submit_snapshot_group(&self, jobs: Vec<SnapshotSubmit>) -> Result<Reply, NodeError> {
        if !(1..=MAX_SUBMIT_GROUP).contains(&jobs.len()) {
            return Err(refused(Reason::BadRequest, "invalid snapshot group length"));
        }
        let mut keys = Vec::with_capacity(jobs.len());
        let mut ready = Vec::with_capacity(jobs.len());
        let mut held = None;
        for job in jobs {
            let key = job.operation_key;
            if keys.contains(&key) {
                return Err(refused(
                    Reason::BadRequest,
                    "duplicate key in snapshot group",
                ));
            }
            refuse_secret_kind(&job.harness)?;
            crate::managed::refuse_facade_key(&key)?;
            keys.push(key.clone());
            if held != Some(job.snapshot) {
                self.refuse_lost_source(&key, job.snapshot).await?;
                held = Some(job.snapshot);
            }
            let source = SourceBinding::Snapshot {
                snapshot: job.snapshot,
            };
            ready.push(
                self.prepare_create(
                    key,
                    job.goal,
                    job.harness,
                    job.acceptance,
                    source,
                    job.policy,
                )
                .await?,
            );
        }
        let answers = self.authority.submit_group(ready).await?;
        let mut jobs = Vec::with_capacity(answers.len());
        for (operation_key, answer) in keys.into_iter().zip(answers) {
            let fabric_core::managed::StoredResult::Accepted(op) = answer.result else {
                return Err(refused(
                    Reason::Internal,
                    "unexpected rejected group member",
                ));
            };
            jobs.push(Admission {
                operation_key,
                job: op.job,
                replayed: answer.replayed,
            });
        }
        Ok(Reply::ManagedSubmitGroup { jobs })
    }

    async fn submit_create(
        &self,
        key: OperationKey,
        goal: String,
        harness: HarnessKind,
        acceptance: Vec<String>,
        source: SourceBinding,
        policy: Option<ManagedPolicy>,
    ) -> Result<ManagedOperation, NodeError> {
        let envelope = self
            .prepare_create(key, goal, harness, acceptance, source, policy)
            .await?;
        self.managed_submit(envelope).await
    }

    async fn prepare_create(
        &self,
        key: OperationKey,
        goal: String,
        harness: HarnessKind,
        acceptance: Vec<String>,
        source: SourceBinding,
        policy: Option<ManagedPolicy>,
    ) -> Result<Envelope<Command>, NodeError> {
        let submit = Submit {
            goal,
            harness,
            acceptance,
            source: ManagedSource::Empty,
            policy,
        };
        let body = create_command(&submit, source).map_err(|r| from_refusal(&r, &key, None))?;
        if let Command::CreateJob {
            policy,
            intent,
            source,
        } = &body
            && let Err(reason) = crate::dispatch::check_fleet_route(
                key.as_str(),
                policy,
                intent,
                source,
                self.capsule_pool.as_ref(),
            )
        {
            // The pool may have been removed after a committed automatic
            // submit lost its reply. Operation keys are permanent. Only an
            // existing key can proceed to the journal's full digest check.
            if AutomaticPlacement::from_create(key.as_str(), policy, intent, source).is_none()
                || !self.recorded_operation(key.clone()).await?
            {
                return Err(refused(Reason::BadRequest, reason));
            }
        }
        Ok(Envelope {
            key,
            job: None,
            expected: None,
            body,
        })
    }

    /// Refuses a new job of `fabric run` whose snapshot is no longer whole in
    /// the store. The CLI may remember a snapshot from an earlier run and
    /// answers this by importing the files again.
    async fn refuse_lost_source(
        &self,
        key: &OperationKey,
        snapshot: fabric_core::id::SnapshotId,
    ) -> Result<(), NodeError> {
        if !direct_fleet_key(key.as_str())
            || with_store(&self.store, move |store| Ok(store.holds(snapshot)?)).await?
            || self.recorded_operation(key.clone()).await?
        {
            return Ok(());
        }
        Err(refused(
            Reason::ManagedRefused {
                refusal: "source_unavailable".into(),
                job: None,
                operation_key: key.clone(),
                replayed: false,
            },
            format!("the store does not hold snapshot {snapshot}"),
        ))
    }

    async fn recorded_operation(&self, key: OperationKey) -> Result<bool, NodeError> {
        Ok(self
            .authority
            .read_journal(move |journal| {
                let Some(journal) = journal else {
                    return Ok(false);
                };
                Ok(journal.operation(&key)?.is_some())
            })
            .await?)
    }

    /// Captures `path` into a snapshot through the existing capture path
    /// (`sources::import`), leaving the directory untouched; the allowlist
    /// names the secret-looking paths that may leave with it.
    async fn import_directory(
        &self,
        path: &SystemPath,
        export_allowlist: &[String],
    ) -> Result<fabric_core::id::SnapshotId, NodeError> {
        self.import_over(path, export_allowlist, None).await
    }

    /// As `import_directory`. With `known`, `path` lacks files that snapshot holds.
    async fn import_over(
        &self,
        path: &SystemPath,
        export_allowlist: &[String],
        known: Option<fabric_core::id::SnapshotId>,
    ) -> Result<fabric_core::id::SnapshotId, NodeError> {
        let directory = path
            .as_path()
            .to_str()
            .and_then(|text| AbsPath::parse(text).ok())
            .ok_or_else(|| {
                refused(
                    Reason::BadRequest,
                    format!(
                        "{} is not a normalized UTF-8 absolute path",
                        path.as_path().display()
                    ),
                )
            })?;
        let allowlist = export_allowlist
            .iter()
            .map(|p| {
                fabric_core::path::RelPath::parse(p).map_err(|e| {
                    refused(Reason::BadRequest, format!("export_allowlist {p:?}: {e}"))
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        crate::sources::import(self, &directory, &allowlist, known)
            .await
            .map_err(|e| {
                refused(
                    Reason::BadRequest,
                    format!("import {}: {e}", directory.as_str()),
                )
            })
    }
}

/// The attempt an operator's supersede or recover names, or the job's
/// live attempt; the domain refuses one that is not `unknown`.
fn unknown_or_named(
    state: &fabric_core::managed::ManagedState,
    attempt: Option<fabric_core::managed::AttemptId>,
    job: fabric_core::id::JobId,
    key: &fabric_core::managed::OperationKey,
) -> Result<fabric_core::managed::AttemptId, NodeError> {
    attempt
        .or_else(|| state.live_attempt().map(|a| a.id))
        .ok_or_else(|| {
            refused(
                Reason::ManagedRefused {
                    refusal: "not_live".into(),
                    job: Some(job),
                    operation_key: key.clone(),
                    replayed: false,
                },
                "the job has no live attempt",
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::launch::fixture::{OTHER, REMOTE, World};
    use fabric_client::api::RecoveryName;
    use fabric_core::id::{ChunkId, SnapshotId};
    use fabric_core::managed::launch::{DIRECT_CAPSULE_AUTO, DIRECT_CODEX_MODEL};
    use fabric_core::managed::{ExitOutcome, Observation};

    #[tokio::test]
    async fn snapshot_group_retries_in_order_and_never_partially_accepts_a_conflict() {
        let (_dir, node) = crate::ops::tests::node();
        let item = |key: &str, goal: &str| SnapshotSubmit {
            operation_key: OperationKey::parse(key).unwrap(),
            goal: goal.into(),
            harness: HarnessKind::Codex,
            acceptance: vec![],
            snapshot: SnapshotId::of(b"source"),
            policy: None,
        };
        let request = Request::ManagedSubmitGroup {
            jobs: vec![item("group1", "one"), item("group2", "two")],
        };
        let wire = serde_json::to_vec(&request).unwrap();
        let request = fabric_client::frame::parse::<Request>(&wire).unwrap();
        let Reply::ManagedSubmitGroup { jobs } = node.managed_m5(request.clone()).await.unwrap()
        else {
            panic!("missing admissions")
        };
        assert_eq!(jobs.len(), 2);
        assert_ne!(jobs[0].job, jobs[1].job);
        assert!(jobs.iter().all(|a| !a.replayed));
        let Reply::ManagedSubmitGroup { jobs: repeated } = node.managed_m5(request).await.unwrap()
        else {
            panic!("missing replay")
        };
        assert_eq!(jobs.len(), repeated.len());
        for (first, retry) in jobs.iter().zip(repeated) {
            assert_eq!(retry.operation_key, first.operation_key);
            assert_eq!(retry.job, first.job);
            assert!(retry.replayed);
        }
        for jobs in [
            vec![],
            vec![item("group3", "three"), item("group2", "different")],
            vec![item("group3", "three"), item("group3", "three")],
            vec![item("group3", "three"), item("facade:x:y", "reserved")],
            vec![item("group3", "three"); MAX_SUBMIT_GROUP + 1],
        ] {
            assert!(
                node.managed_m5(Request::ManagedSubmitGroup { jobs })
                    .await
                    .is_err()
            );
            assert!(
                !node
                    .recorded_operation(OperationKey::parse("group3").unwrap())
                    .await
                    .unwrap()
            );
        }
    }

    /// A snapshot of one file.
    async fn imported(node: &Node, dir: &std::path::Path) -> SnapshotId {
        let source = dir.join("source");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join("file"), "bytes").unwrap();
        let source = SystemPath::parse(source.to_str().unwrap()).unwrap();
        node.import_directory(&source, &[]).await.unwrap()
    }

    /// The CLI may name a snapshot it remembers. A job that was admitted with
    /// it replays, and other callers get what they got before.
    #[tokio::test]
    async fn a_new_fleet_job_needs_its_snapshot_whole_in_the_store() {
        let (dir, node) = crate::ops::tests::node();
        let batch = ChunkId::of(b"batch");
        let held = imported(&node, dir.path()).await;
        let group = |keys: [String; 2], snapshot| Request::ManagedSubmitGroup {
            jobs: keys
                .map(|key| SnapshotSubmit {
                    operation_key: OperationKey::parse(&key).unwrap(),
                    goal: "Edit".into(),
                    harness: HarnessKind::Codex,
                    acceptance: vec![],
                    snapshot,
                    policy: None,
                })
                .into(),
        };
        let single = |key: &str, snapshot| Request::ManagedSubmit {
            operation_key: OperationKey::parse(key).unwrap(),
            goal: "Edit".into(),
            harness: HarnessKind::Codex,
            acceptance: vec![],
            source: ManagedSource::Snapshot { snapshot },
            policy: None,
        };
        let fleet = |index: usize| format!("direct-fleet-v1:{batch}:{index}");
        let lost = |answer: Result<Reply, NodeError>| {
            matches!(
                answer,
                Err(NodeError::Managed { reason, .. })
                    if matches!(&*reason, Reason::ManagedRefused { refusal, .. } if refusal == "source_unavailable")
            )
        };
        let gone = SnapshotId::of(b"gone");
        assert!(lost(
            node.managed_m5(group([fleet(0), fleet(1)], gone)).await
        ));
        assert!(lost(node.managed_m5(single(&fleet(2), gone)).await));
        assert!(node.managed_m5(single("another", gone)).await.is_ok());

        node.managed_m5(group([fleet(0), fleet(1)], held))
            .await
            .unwrap();
        node.managed_m5(single(&fleet(2), held)).await.unwrap();
        let object = ChunkId::of(b"bytes").to_string();
        let objects = node.cfg.state.root().join("store/objects");
        std::fs::remove_file(objects.join(&object[..2]).join(&object)).unwrap();
        assert!(lost(node.managed_m5(single(&fleet(3), held)).await));
        node.managed_m5(group([fleet(0), fleet(1)], held))
            .await
            .unwrap();
        node.managed_m5(single(&fleet(2), held)).await.unwrap();
    }

    #[tokio::test]
    async fn snapshot_group_identifies_a_refused_member_and_rolls_back_new_keys() {
        let (_dir, node) = crate::ops::tests::node();
        let first = SnapshotSubmit {
            operation_key: OperationKey::parse("first").unwrap(),
            goal: "Edit".into(),
            harness: HarnessKind::Codex,
            acceptance: vec![],
            snapshot: SnapshotId::of(b"source"),
            policy: None,
        };
        let refused = SnapshotSubmit {
            operation_key: OperationKey::parse("refused").unwrap(),
            acceptance: vec!["x".repeat(fabric_core::managed::TEXT_MAX_BYTES + 1)],
            ..first.clone()
        };
        for replayed in [false, true] {
            if replayed {
                // A single submission durably records the refusal.
                let single = Request::ManagedSubmit {
                    operation_key: refused.operation_key.clone(),
                    goal: refused.goal.clone(),
                    harness: refused.harness.clone(),
                    acceptance: refused.acceptance.clone(),
                    source: ManagedSource::Snapshot {
                        snapshot: refused.snapshot,
                    },
                    policy: None,
                };
                assert!(node.managed_m5(single).await.is_err());
            }
            let group = Request::ManagedSubmitGroup {
                jobs: vec![first.clone(), refused.clone()],
            };
            let error = node.managed_m5(group).await.unwrap_err();
            assert!(
                !node
                    .recorded_operation(first.operation_key.clone())
                    .await
                    .unwrap()
            );
            assert_eq!(
                node.recorded_operation(refused.operation_key.clone())
                    .await
                    .unwrap(),
                replayed
            );
            let NodeError::Managed { reason, .. } = error else {
                panic!("missing managed refusal");
            };
            assert_eq!(
                *reason,
                Reason::ManagedRefused {
                    refusal: "bad_policy".into(),
                    job: None,
                    operation_key: refused.operation_key.clone(),
                    replayed,
                }
            );
        }
    }

    #[tokio::test]
    async fn removed_pool_permits_only_identical_automatic_replays() {
        let (dir, node) = crate::ops::tests::node();
        let snapshot = imported(&node, dir.path()).await;
        let cfg = node.cfg.clone();
        drop(node);
        let path = cfg.state.root().join("capsule-pool.toml");
        std::fs::write(
            &path,
            format!(
                r#"
command = ["/usr/bin/false"]
ttl_ms = 120000
[routes]
"{REMOTE}" = "{OTHER}"
[overflow]
primaries = ["{REMOTE}"]
disk_bytes = 4294967296
"#
            ),
        )
        .unwrap();
        let node = Node::start(cfg.clone()).unwrap();
        let request = |index, goal: &str| Request::ManagedSubmit {
            operation_key: OperationKey::parse(&format!(
                "direct-fleet-v1:{}:{index}",
                ChunkId::of(b"plan")
            ))
            .unwrap(),
            goal: goal.to_owned(),
            harness: HarnessKind::Codex,
            acceptance: vec![
                format!("{DIRECT_CODEX_MODEL}provider/model"),
                format!("{DIRECT_CAPSULE_AUTO}{REMOTE}:1"),
            ],
            source: ManagedSource::Snapshot { snapshot },
            policy: Some(ManagedPolicy {
                recovery: Some(RecoveryName::RestartFromAcknowledged),
                ..Default::default()
            }),
        };
        let Reply::ManagedSubmit(original) = node.managed_m5(request(0, "job")).await.unwrap()
        else {
            panic!("missing create result");
        };
        let mut world = World::new();
        world.authority = node.authority.clone();
        let job = original.job.job;
        let attempt = world.granted(job, node.id).await;
        world.started(job, attempt).await;
        node.authority
            .observe_authority(
                job,
                Observation::Exited {
                    attempt,
                    generation: original.job.generation,
                    outcome: ExitOutcome::Failed { code: Some(1) },
                },
            )
            .await
            .unwrap();
        drop(world);
        drop(node);
        std::fs::remove_file(path).unwrap();
        let node = Node::start(cfg).unwrap();
        let Reply::ManagedSubmit(replayed) = node.managed_m5(request(0, "job")).await.unwrap()
        else {
            panic!("missing replay");
        };
        assert!(replayed.replayed);
        assert_eq!(replayed.operation, original.operation);
        assert_eq!(replayed.job.job, original.job.job);
        assert_eq!(replayed.job.attempts.len(), 1);
        assert!(matches!(
            node.managed_m5(request(0, "changed")).await,
            Err(NodeError::Managed { reason, .. }) if matches!(*reason, Reason::OperationConflict { .. })
        ));
        assert!(matches!(
            node.managed_m5(request(1, "new")).await,
            Err(NodeError::Managed { reason, .. }) if matches!(*reason, Reason::BadRequest)
        ));
        assert_eq!(node.authority.list().await.unwrap().len(), 1);
        assert!(node.authority.pending().await.unwrap().is_empty());
    }
}
