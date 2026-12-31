//! What a node that runs an attempt sends its authority, accepted into
//! the journal (docs/managed-jobs.md, "Launch path"): one report per
//! observation, and a heartbeat that names every grant the node runs.
//!
//! Invariant: both go through the authority's fence and presence (ADR
//! 0028), the one place that judges a grant. `Report::check` refuses a
//! report whose observation names another attempt or generation than its
//! token before the journal is read; then `Authority::report` runs the
//! fence in the write's own transaction: a report from another node than
//! the grant's is `WrongNode`, a report at an older generation is
//! recorded as `StaleObservationRefused` and answered `StaleGeneration`,
//! a superseded or ended grant is refused and recorded, and nothing of
//! it is applied. A report or a heartbeat from the node an `unknown`
//! attempt was granted to is presence: the attempt is observed reachable
//! before the fence runs. A heartbeat is answered with the fence's
//! verdict per grant. Only a single live grant may relay agent activity
//! and receive a decision. Neither enters the journal.

use fabric_core::id::NodeId;
use fabric_core::managed::launch::{
    AgentActivity, GrantToken, Heartbeat, HeartbeatAnswer, MAX_HEARTBEAT_ATTEMPTS, Report,
    ReportAnswer, ReportRefusal,
};
use fabric_core::managed::{DomainError, ExitOutcome, Observation, OperationId};
use fabric_journal::CommitError;

use crate::authority::{Authority, AuthorityError};
use crate::managed::refusal_code;
use crate::node::Node;

fn refused(reason: ReportRefusal) -> ReportAnswer {
    ReportAnswer::Refused { reason }
}

/// Accepts `report` from `from` (`None`: this node) into the authority's
/// journal, behind the fence.
pub(crate) async fn accept(
    authority: &Authority,
    from: Option<NodeId>,
    report: Report,
) -> ReportAnswer {
    if let Err(reason) = report.check() {
        return refused(reason);
    }
    match authority
        .report(report.token, from, report.observation)
        .await
    {
        Ok(Ok(transition)) => ReportAnswer::Recorded {
            revision: transition.revision,
        },
        Ok(Err(verdict)) => refused(ReportRefusal::fenced(&verdict).unwrap_or(
            ReportRefusal::Domain {
                reason: "fence_answered_live_without_a_write".to_owned(),
            },
        )),
        Err(AuthorityError::Commit(CommitError::Domain(DomainError::UnknownJob { .. }))) => {
            refused(ReportRefusal::UnknownJob)
        }
        Err(AuthorityError::Commit(CommitError::Domain(DomainError::StaleGeneration {
            current,
            ..
        }))) => refused(ReportRefusal::StaleGeneration { current }),
        Err(AuthorityError::Commit(CommitError::Domain(e))) => refused(ReportRefusal::Domain {
            reason: refusal_code(&e).to_owned(),
        }),
        Err(_) => refused(ReportRefusal::Unavailable),
    }
}

/// The fence's verdict on each token of `beat` from `from` (`None`: this
/// node, `own`), in its order, at most `MAX_HEARTBEAT_ATTEMPTS`, through
/// `Authority::heartbeat`: presence first, then the fence. An authority
/// that cannot read its journal (closed, refused or unreadable) answers
/// no verdict, which says nothing of any grant: a journal that failed to
/// open is not a cancel.
pub(crate) async fn heartbeat(
    authority: &Authority,
    own: NodeId,
    from: Option<NodeId>,
    beat: &Heartbeat,
) -> HeartbeatAnswer {
    let sender = from.unwrap_or(own);
    let beat = Heartbeat {
        // Only the runner reads activity, after the authority judged the grant.
        activity: None,
        attempts: beat
            .attempts
            .iter()
            .take(MAX_HEARTBEAT_ATTEMPTS)
            .copied()
            .collect(),
        running: beat.running,
    };
    match authority.heartbeat(sender, beat).await {
        Ok(answer) => answer,
        Err(e) => {
            tracing::warn!(error = %e, "a heartbeat was not judged: the journal cannot be read");
            HeartbeatAnswer {
                decision: None,
                verdicts: Vec::new(),
            }
        }
    }
}

/// An activity belongs to one token. An attempt id alone cannot bind it
/// to a job and generation when a batch presents several grants.
fn live_activity<'a>(
    beat: &'a Heartbeat,
    answer: &HeartbeatAnswer,
) -> Option<(GrantToken, &'a AgentActivity)> {
    let ([token], [(attempt, verdict)]) = (beat.attempts.as_slice(), answer.verdicts.as_slice())
    else {
        return None;
    };
    if !beat.running || *attempt != token.attempt || !verdict.allows() {
        return None;
    }
    let activity = beat.activity.as_ref()?;
    activity.valid().then_some((*token, activity))
}

impl Node {
    /// `accept` for a report from `from` (`None` is this node). A recorded
    /// cut or capture starts its verification (ADR 0028).
    pub(crate) async fn accept_report(&self, from: Option<NodeId>, report: Report) -> ReportAnswer {
        let job = report.token.job;
        let token = report.token;
        let output = match &report.observation {
            Observation::Captured { snapshot, cut, .. }
                if *cut == token.output_digest(*snapshot) =>
            {
                Some(*snapshot)
            }
            _ => None,
        };
        let portable = match &report.observation {
            Observation::PortableCutPrepared { operation, .. } => Some(*operation),
            _ => None,
        };
        let captures = portable.is_some()
            || matches!(
                report.observation,
                Observation::Checkpointed { .. } | Observation::Captured { .. }
            );
        let completion = match &report.observation {
            Observation::Receipts { receipts, .. }
                if receipts
                    .iter()
                    .any(fabric_core::managed::TaskReceipt::passed) =>
            {
                Some("receipts")
            }
            _ if output.is_some() => Some("snapshot"),
            _ => None,
        };
        if matches!(
            report.observation,
            Observation::Exited {
                outcome: ExitOutcome::Failed { .. },
                ..
            }
        ) && let Some(node) = self.verifier.node()
        {
            let link = crate::launch::NodeLink(node);
            let left = crate::dispatch::leave_limited(
                &self.authority,
                &link,
                token,
                from.unwrap_or(self.id),
            );
            if let Err(error) = left.await {
                tracing::warn!(%job, attempt = %token.attempt, %error, "a job stays where its agent met a usage limit");
            }
        }
        let answer = accept(&self.authority, from, report).await;
        if let (Some(kind), ReportAnswer::Refused { reason }) = (completion, &answer) {
            tracing::info!(%job, attempt = %token.attempt, kind, ?reason, "completion report refused");
        }
        if captures && matches!(answer, ReportAnswer::Recorded { .. }) {
            self.verifier.check(job);
            if let Some(snapshot) = output {
                // Subscribe first, then read. Wait outside the writer. A slow
                // transfer is retried by the existing idempotent report path.
                let verified = async {
                    let mut commits = self.authority.commits().ok()?;
                    loop {
                        commits.borrow_and_update();
                        let state = self.authority.job(job).await.ok()??;
                        let capture = state.checkpoint(snapshot)?;
                        if capture.attempt != token.attempt
                            || capture.generation != token.generation
                            || capture.cut != token.output_digest(snapshot)
                        {
                            return None;
                        }
                        if capture.ack.is_some() {
                            return Some(());
                        }
                        commits.changed().await.ok()?;
                    }
                };
                if !matches!(
                    tokio::time::timeout(std::time::Duration::from_secs(5), verified).await,
                    Ok(Some(()))
                ) {
                    return refused(ReportRefusal::Unavailable);
                }
            }
            if let Some(operation) = portable {
                crate::faults::hit(crate::faults::Point::BeforePortableApproval).await;
                let answer = self.approve_portable_cut(job, operation).await;
                if matches!(answer, ReportAnswer::PortableAccepted { .. }) {
                    crate::faults::hit(crate::faults::Point::AfterPortableApproval).await;
                }
                return answer;
            }
        }
        answer
    }

    async fn approve_portable_cut(
        &self,
        job: fabric_core::id::JobId,
        operation: OperationId,
    ) -> ReportAnswer {
        self.authority.write_journal(false, move |journal| {
            let Some(state) = journal.job(job)? else {
                return Ok(refused(ReportRefusal::UnknownJob));
            };
            let Some(prepared) = state.portable_cut(operation) else {
                return Ok(refused(ReportRefusal::Domain { reason: "no_portable_cut".into() }));
            };
            if state.operation(operation).is_none_or(|op| op.status != fabric_core::managed::OperationStatus::Dispatched) {
                return Ok(refused(ReportRefusal::Domain { reason: "portable_switch_not_dispatched".into() }));
            }
            let snapshot = prepared.snapshot;
            if prepared.package.is_some() {
                return Ok(ReportAnswer::PortableAccepted { snapshot });
            }
            if state.checkpoint(snapshot).is_none_or(|cut| cut.ack.is_none()) {
                return Ok(ReportAnswer::PortablePending);
            }
            let package = match crate::package::build_for_continue(journal, &state, prepared.attempt, Some(snapshot)) {
                Ok(package) => package,
                Err(crate::package::BuildError::Journal(error)) => return Err(error.into()),
                Err(error) => {
                    tracing::warn!(%job, %operation, %error, "the exact portable work package was refused");
                    return Ok(refused(ReportRefusal::Domain { reason: "portable_package_refused".into() }));
                }
            };
            journal.observe_authority(job, &Observation::PortableCutApproved {
                operation,
                package: Box::new(package),
            }, crate::clock::now_ms())?;
            Ok(ReportAnswer::PortableAccepted { snapshot })
        }).await.unwrap_or_else(|error| {
            tracing::warn!(%job, %operation, %error, "the portable approval could not be read or written");
            refused(ReportRefusal::Unavailable)
        })
    }

    /// `heartbeat` for a heartbeat from `from` (`None` is this node). Each
    /// live grant's job of a running heartbeat has its unacknowledged
    /// captures verified again, so a fetch that found the runner
    /// unreachable is retried once it is back.
    pub(crate) async fn accept_heartbeat(
        &self,
        from: Option<NodeId>,
        beat: &Heartbeat,
    ) -> HeartbeatAnswer {
        let received = tokio::time::Instant::now();
        let mut answer = heartbeat(&self.authority, self.id, from, beat).await;
        if !beat.running {
            // A presentation: the node runs nothing of these grants, so
            // nothing of theirs can be fetched from it on its word.
            return answer;
        }
        let mut again = false;
        if let Some((token, activity)) = live_activity(beat, &answer) {
            again = self.runner.asks_again(token, activity);
            if self.runner.observe_activity(token, activity.clone()) {
                answer.decision = self.runner.approval_for(token, activity);
            }
        }
        if again {
            // An open question beats several times an interval. What counts
            // beats sees one of them: how full the runner is, and the tries
            // a capture has left.
            return answer;
        }
        if let Some(peer) = from {
            self.capacity_index.observe_running(peer, received, &answer);
        }
        let mut jobs: Vec<_> = beat
            .attempts
            .iter()
            .filter(|t| {
                answer
                    .verdicts
                    .iter()
                    .any(|(a, v)| *a == t.attempt && v.allows())
            })
            .map(|t| t.job)
            .collect();
        jobs.dedup();
        for job in jobs {
            self.verifier.check(job);
        }
        answer
    }
}

#[cfg(test)]
mod tests {
    use fabric_core::id::JobId;
    use fabric_core::managed::launch::AgentState;
    use fabric_core::managed::{
        AttemptStatus, FenceVerdict, Generation, ManagedEvent, ManagedState, Observation,
        OperationStatus,
    };

    use super::*;
    use crate::launch::fixture::{OTHER, OWN, REMOTE, World};

    fn token(state: &ManagedState, attempt: fabric_core::managed::AttemptId) -> GrantToken {
        crate::launch::token_of(state, attempt).unwrap()
    }

    #[tokio::test]
    async fn direct_fleet_does_not_accept_an_old_runner_exit_without_output() {
        use fabric_core::managed::{ExitOutcome, SourceBinding, apply_observation};

        let world = World::new();
        let job = world
            .created(&format!("direct-fleet-v1:{}:0", "ab".repeat(32)))
            .await;
        let attempt = world.granted(job, REMOTE).await;
        world.started(job, attempt).await;
        let mut state = world.state(job).await;
        let exit = Observation::Exited {
            attempt,
            generation: token(&state, attempt).generation,
            outcome: ExitOutcome::Succeeded,
        };
        let observed = |state: &ManagedState| {
            let transition = apply_observation(state, &exit).unwrap();
            let ManagedEvent::AttemptObserved { status, .. } = &transition.events[0] else {
                panic!("missing exit status")
            };
            status.clone()
        };
        assert_eq!(observed(&state), AttemptStatus::Succeeded);
        state.job.source = SourceBinding::Snapshot {
            snapshot: fabric_core::id::SnapshotId::of(b"input"),
        };
        assert_eq!(observed(&state), AttemptStatus::Failed);
        world.cut(job, attempt, REMOTE).await;
        state.checkpoints = world.state(job).await.checkpoints;
        assert_eq!(state.checkpoints.len(), 1);
        assert_eq!(observed(&state), AttemptStatus::Failed);
    }

    /// A report at an older generation is refused `StaleGeneration` and
    /// recorded as `StaleObservationRefused`; the attempt it names stays
    /// as it was.
    #[tokio::test]
    async fn a_report_at_an_older_generation_is_refused_and_recorded() {
        let world = World::new();
        let job = world.created("create").await;
        let first = world.granted(job, REMOTE).await;
        world.started(job, first).await;
        world.cut(job, first, REMOTE).await;
        let second = world.continued_to(job, OTHER).await;
        let state = world.state(job).await;
        let old = token(&state, first);
        let answer = accept(
            &world.authority,
            Some(REMOTE),
            Report {
                token: old,
                observation: Observation::Exited {
                    attempt: first,
                    generation: old.generation,
                    outcome: fabric_core::managed::ExitOutcome::Succeeded,
                },
            },
        )
        .await;
        let current = state.attempt(second).unwrap().generation;
        assert_eq!(
            answer,
            ReportAnswer::Refused {
                reason: ReportRefusal::StaleGeneration { current }
            }
        );
        let events = world
            .authority
            .with_journal(false, move |j| Ok(j.events(job, None, 1_000)?))
            .await
            .unwrap();
        assert!(events.iter().any(|e| matches!(
            e.frame.event,
            ManagedEvent::StaleObservationRefused { attempt, .. } if attempt == first
        )));
        let after = world.state(job).await;
        assert!(matches!(
            after.attempt(first).unwrap().status,
            AttemptStatus::Checkpointed { .. }
        ));
    }

    /// Only the node a grant names reports on it; this node's own runner
    /// reports as `None`.
    #[tokio::test]
    async fn a_report_from_another_node_than_the_grant_is_refused() {
        let world = World::new();
        let job = world.created("create").await;
        let first = world.granted(job, REMOTE).await;
        let state = world.state(job).await;
        let started = Report {
            token: token(&state, first),
            observation: Observation::Started {
                attempt: first,
                generation: Generation::FIRST,
            },
        };
        for from in [Some(OTHER), None] {
            assert_eq!(
                accept(&world.authority, from, started.clone()).await,
                ReportAnswer::Refused {
                    reason: ReportRefusal::WrongNode
                }
            );
        }
        assert_eq!(
            world.state(job).await.attempt(first).unwrap().status,
            AttemptStatus::Granted
        );
        // From the node the grant names, Started settles the grant.
        assert!(matches!(
            accept(&world.authority, Some(REMOTE), started).await,
            ReportAnswer::Recorded { .. }
        ));
        let state = world.state(job).await;
        assert_eq!(state.attempt(first).unwrap().status, AttemptStatus::Running);
        assert_eq!(state.operations[0].status, OperationStatus::Succeeded);
        // A grant on this node takes its own runner's report.
        let local = World::new();
        let job = local.created("create").await;
        let attempt = local.granted(job, OWN).await;
        let state = local.state(job).await;
        assert!(matches!(
            accept(
                &local.authority,
                None,
                Report {
                    token: token(&state, attempt),
                    observation: Observation::Started {
                        attempt,
                        generation: Generation::FIRST,
                    },
                },
            )
            .await,
            ReportAnswer::Recorded { .. }
        ));
    }

    /// A report whose observation names another attempt or generation
    /// than its token, or one a node never sends, is refused before the
    /// journal is read: nothing is written.
    #[tokio::test]
    async fn a_report_whose_token_and_observation_differ_is_refused_before_the_journal() {
        let world = World::new();
        let job = world.created("create").await;
        let first = world.granted(job, REMOTE).await;
        let state = world.state(job).await;
        let before = state.job.revision;
        let token = token(&state, first);
        let other = fabric_core::managed::AttemptId::from_bytes([9; 16]);
        let cases = [
            (
                Observation::Started {
                    attempt: other,
                    generation: token.generation,
                },
                ReportRefusal::TokenMismatch,
            ),
            (
                Observation::Started {
                    attempt: first,
                    generation: token.generation.next().unwrap(),
                },
                ReportRefusal::TokenMismatch,
            ),
            (
                Observation::Lost {
                    attempt: first,
                    generation: token.generation,
                },
                ReportRefusal::NotReportable,
            ),
        ];
        for (observation, reason) in cases {
            assert_eq!(
                accept(
                    &world.authority,
                    Some(REMOTE),
                    Report { token, observation }
                )
                .await,
                ReportAnswer::Refused { reason }
            );
        }
        // A job this authority does not have is unknown, and a domain
        // refusal is named.
        let mut unknown = token;
        unknown.job = JobId::from_bytes([42; 16]);
        assert_eq!(
            accept(
                &world.authority,
                Some(REMOTE),
                Report {
                    token: unknown,
                    observation: Observation::Started {
                        attempt: first,
                        generation: token.generation,
                    },
                }
            )
            .await,
            ReportAnswer::Refused {
                reason: ReportRefusal::UnknownJob
            }
        );
        assert_eq!(world.state(job).await.job.revision, before);
    }

    /// A heartbeat is answered per token with the fence's verdict: the
    /// live grant on its node is `Live`, a grant the job moved past is
    /// `Stale`, a grant seen from another node is `WrongNode`, and a job
    /// this authority does not hold is `UnknownJob`.
    #[tokio::test]
    async fn a_heartbeat_names_each_grant_by_the_fence() {
        let world = World::new();
        let job = world.created("create").await;
        let first = world.granted(job, REMOTE).await;
        world.started(job, first).await;
        let state = world.state(job).await;
        let live = token(&state, first);
        let stranger = GrantToken {
            job: JobId::from_bytes([42; 16]),
            ..live
        };
        let beat = Heartbeat {
            activity: None,
            attempts: vec![live, stranger],
            running: true,
        };
        let answer = heartbeat(&world.authority, OWN, Some(REMOTE), &beat).await;
        assert_eq!(
            answer.verdicts,
            vec![
                (first, FenceVerdict::Live),
                (first, FenceVerdict::UnknownJob)
            ]
        );
        let elsewhere = heartbeat(&world.authority, OWN, Some(OTHER), &beat).await;
        assert_eq!(
            elsewhere.verdicts[0],
            (
                first,
                FenceVerdict::WrongNode {
                    granted: REMOTE,
                    from: OTHER
                }
            )
        );
        world.cut(job, first, REMOTE).await;
        let second = world.continued_to(job, OTHER).await;
        let current = world.state(job).await.attempt(second).unwrap().generation;
        let answer = heartbeat(&world.authority, OWN, Some(REMOTE), &beat).await;
        assert_eq!(answer.verdicts[0], (first, FenceVerdict::Stale { current }));
        let revision = world.state(job).await.job.revision;
        let _ = heartbeat(&world.authority, OWN, Some(OTHER), &beat).await;
        assert_eq!(
            world.state(job).await.job.revision,
            revision,
            "a heartbeat wrote"
        );
    }

    #[tokio::test]
    async fn only_one_live_running_grant_can_relay_activity() {
        let world = World::new();
        let job = world.created("create").await;
        let attempt = world.granted(job, REMOTE).await;
        world.started(job, attempt).await;
        let grant = token(&world.state(job).await, attempt);
        let activity = AgentActivity {
            state: AgentState::Running,
            seq: 1,
            ..AgentActivity::default()
        };
        let mut beat = Heartbeat {
            attempts: vec![grant],
            running: true,
            activity: Some(activity.clone()),
        };
        let answer = heartbeat(&world.authority, OWN, Some(REMOTE), &beat).await;
        assert_eq!(live_activity(&beat, &answer), Some((grant, &activity)));
        let wrong_node = heartbeat(&world.authority, OWN, Some(OTHER), &beat).await;
        assert_eq!(live_activity(&beat, &wrong_node), None);
        beat.running = false;
        assert_eq!(live_activity(&beat, &answer), None);
        beat.running = true;
        beat.attempts.push(grant);
        let batch = heartbeat(&world.authority, OWN, Some(REMOTE), &beat).await;
        assert_eq!(live_activity(&beat, &batch), None);
        beat.attempts.truncate(1);
        beat.activity = Some(AgentActivity::default());
        assert_eq!(live_activity(&beat, &answer), None);
        beat.activity = Some(activity);
        world.cut(job, attempt, REMOTE).await;
        world.continued_to(job, OTHER).await;
        let stale = heartbeat(&world.authority, OWN, Some(REMOTE), &beat).await;
        assert_eq!(live_activity(&beat, &stale), None);
    }

    /// An authority whose journal it cannot open answers a heartbeat with
    /// no verdict for the tokens it cannot read, never `UnknownJob`: a
    /// node obeys `UnknownJob` by stopping the attempt, and a journal that
    /// failed to open is not a cancel.
    #[tokio::test]
    async fn a_heartbeat_to_an_authority_that_cannot_read_its_journal_names_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let state = crate::paths::StateDir::resolve(
            Some(dir.path().as_os_str()),
            std::path::Path::new("/"),
        )
        .unwrap();
        let managed = crate::authority::managed_dir(&state);
        std::fs::create_dir_all(&managed).unwrap();
        std::fs::write(managed.join(fabric_journal::FILE_NAME), b"not a journal").unwrap();
        let authority = Authority::start(&state, OWN).unwrap();
        let token = GrantToken {
            job: JobId::from_bytes([7; 16]),
            attempt: fabric_core::managed::AttemptId::from_bytes([8; 16]),
            generation: fabric_core::managed::Generation::FIRST,
        };
        assert!(
            authority.job(token.job).await.is_err(),
            "the journal is refused"
        );
        let answer = heartbeat(
            &authority,
            OWN,
            Some(REMOTE),
            &Heartbeat {
                activity: None,
                attempts: vec![token],
                running: true,
            },
        )
        .await;
        assert_eq!(answer.verdicts, Vec::new());
    }
}
