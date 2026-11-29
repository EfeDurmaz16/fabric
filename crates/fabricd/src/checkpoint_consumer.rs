//! Owner-only input selection, CAS preparation and atomic consumer admission.

use fabric_client::api::{
    ManagedConsumerAdmitRequest, ManagedConsumerPlan, ManagedConsumerPlanRequest,
    ManagedConsumerSelection, ManagedOperation, Reason,
};
use fabric_core::managed::{GrantToken, Intent};
use fabric_journal::{CheckpointConsumerPlan, CheckpointSelection};
use fabric_store::stage_inputs::{CheckpointInputPlan, assemble_checkpoint_consumer_source};

use crate::authority::ConsumerPreparation;
use crate::error::NodeError;
use crate::facade::policy_from;
use crate::harnesses::refuse_secret_kind;
use crate::managed::refuse_facade_key;
use crate::node::Node;
use crate::transfer::with_store;

fn plan_from(plan: ManagedConsumerPlan) -> Result<CheckpointConsumerPlan, NodeError> {
    refuse_secret_kind(&plan.harness)?;
    if plan.child_a == plan.child_b {
        return Err(NodeError::Managed {
            reason: Box::new(Reason::BadRequest),
            message: "a checkpoint consumer requires two distinct child jobs".into(),
        });
    }
    let policy = policy_from(plan.policy.as_ref()).map_err(|refusal| NodeError::Managed {
        reason: Box::new(Reason::BadRequest),
        message: refusal.message,
    })?;
    Ok(CheckpointConsumerPlan {
        children: [plan.child_a, plan.child_b],
        base: plan.base,
        intent: Intent {
            goal: plan.goal,
            harness: plan.harness,
            acceptance: plan.acceptance,
        },
        policy,
    })
}

pub(crate) fn selection(input: ManagedConsumerSelection) -> CheckpointSelection {
    CheckpointSelection {
        token: GrantToken {
            job: input.job,
            attempt: input.attempt,
            generation: input.generation,
        },
        result: input.result,
    }
}

impl Node {
    pub(crate) async fn reserve_checkpoint_consumer(
        &self,
        request: ManagedConsumerPlanRequest,
    ) -> Result<(), NodeError> {
        let key = request.operation_key;
        refuse_facade_key(&key)?;
        let plan = plan_from(request.plan)?;
        self.authority
            .write_journal(false, move |journal| {
                Ok(journal.reserve_checkpoint_consumer(&key, &plan)?)
            })
            .await?;
        Ok(())
    }

    pub(crate) async fn admit_checkpoint_consumer(
        &self,
        request: ManagedConsumerAdmitRequest,
    ) -> Result<ManagedOperation, NodeError> {
        let key = request.operation_key;
        refuse_facade_key(&key)?;
        let plan = plan_from(request.plan)?;
        let prepared = self
            .authority
            .prepare_consumer(key.clone(), plan.clone(), request.inputs.map(selection))
            .await?;
        let answer = match prepared {
            ConsumerPreparation::Replay(answer) => answer,
            ConsumerPreparation::Assemble(pairs, ids) => {
                let input_plan = CheckpointInputPlan {
                    base: plan.base,
                    jobs: plan.children,
                };
                let node = self.id;
                // The store owns private scratch and serializes publication.
                // The published snapshot retains its chunks through admission.
                let source = with_store(&self.store, move |store| {
                    assemble_checkpoint_consumer_source(
                        store, input_plan, pairs, ids.job, node, ids.at_ms,
                    )
                    .map_err(|error| NodeError::Managed {
                        reason: Box::new(Reason::BadRequest),
                        message: error.to_string(),
                    })
                })
                .await?;
                self.authority
                    .admit_consumer(key.clone(), plan, source, ids)
                    .await?
            }
        };
        self.managed_answer(key, None, answer).await
    }
}
