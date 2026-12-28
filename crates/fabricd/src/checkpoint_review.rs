//! Owner-local review of authority-acknowledged results.

use std::fs;
use std::path::{Path, PathBuf};

use fabric_client::api::{
    ManagedReviewApproval, ManagedReviewApproveRequest, ManagedReviewCandidate,
    ManagedReviewFormat, ManagedReviewPreviewRequest, ManagedReviewPreviewResult,
    ManagedReviewStatus, Reason, SystemPath,
};
use fabric_core::id::SnapshotId;
use fabric_core::managed::review_diff::{Change, EDIT_BUDGET, LISTING};
use fabric_core::managed::{
    AcceptedCheckpointPair, GitReviewCandidate, OperationId, ReviewSelection,
};
use fabric_core::path::RelPath;
use fabric_core::snapshot::SnapshotManifest;
use fabric_journal::{CheckpointReviewApproval, CommitError, Journal, ReviewApprovalRequest};
use fabric_store::restore::open_up;
use fabric_store::review::{ReviewDisposition, preview_checkpoint_review};
use fabric_store::review_changes::prepare_review_changes;
use fabric_store::review_git::{GitCheckpointReview, preview_git_checkpoint_review};
use fabric_store::store::{Store, StoreError};

use crate::checkpoint_consumer::selection;
use crate::error::NodeError;
use crate::managed::refuse_facade_key;
use crate::node::Node;
use crate::transfer::with_store;

const CONFLICT_PATH_LIMIT: usize = 32;

fn refused(message: impl std::fmt::Display) -> NodeError {
    NodeError::Managed {
        reason: Box::new(Reason::BadRequest),
        message: message.to_string(),
    }
}

// The scratch stays owned until the second authority check succeeds.
struct ReviewScratch(Option<PathBuf>);

impl Drop for ReviewScratch {
    fn drop(&mut self) {
        if let Some(root) = self.0.take() {
            let _ = open_up(&root);
            if let Err(error) = fs::remove_dir_all(&root) {
                tracing::warn!(path = %root.display(), %error, "could not remove rejected review");
            }
        }
    }
}

// Fills a review directory below the given parent.
type Prepare<T> = fn(
    &Store,
    &AcceptedCheckpointPair,
    ManagedReviewPreviewRequest,
    &Path,
) -> Result<(T, ReviewScratch), NodeError>;

// The base, result and target of a review whose scratch directory may be
// created under `parent`.
fn review_manifests(
    store: &Store,
    pair: &AcceptedCheckpointPair,
    request: ManagedReviewPreviewRequest,
    parent: &Path,
) -> Result<[SnapshotManifest; 3], NodeError> {
    let base = store.manifest(pair.base())?;
    let result = store.manifest(pair.result())?;
    let target = match store.manifest(request.target) {
        Err(error @ StoreError::UnknownSnapshot(_)) => return Err(refused(error)),
        result => result?,
    };
    for manifest in [&base, &result, &target] {
        let path = Path::new(manifest.root.as_str());
        let original = fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
        if parent.starts_with(&original) {
            return Err(refused(
                "the node's review directory would be inside a captured workspace",
            ));
        }
    }
    Ok([base, result, target])
}

fn preview(
    store: &Store,
    pair: &AcceptedCheckpointPair,
    request: ManagedReviewPreviewRequest,
    parent: &Path,
) -> Result<(ManagedReviewPreviewResult, ReviewScratch), NodeError> {
    let parent = fs::canonicalize(parent).map_err(|error| NodeError::io(parent, error))?;
    let [base, ..] = review_manifests(store, pair, request, &parent)?;
    let (directory, scratch, format, mut conflicts, candidate): (_, _, _, Vec<RelPath>, _) =
        if base.git.is_some() {
            let review = preview_git_checkpoint_review(store, pair, request.target, &parent)
                .map_err(refused)?;
            let scratch = ReviewScratch(Some(review.root.clone()));
            let conflicts = review.conflict_paths().map_err(refused)?;
            let candidate = git_candidate(*pair, request.target, &review).map(wire_candidate);
            (
                review.root,
                scratch,
                ManagedReviewFormat::Git,
                conflicts,
                candidate,
            )
        } else {
            let review =
                preview_checkpoint_review(store, pair, request.target, &parent).map_err(refused)?;
            let scratch = ReviewScratch(Some(review.root.clone()));
            let conflicts = review
                .changes
                .into_iter()
                .filter(|change| change.disposition == ReviewDisposition::Conflict)
                .map(|change| change.path)
                .collect();
            (
                review.root,
                scratch,
                ManagedReviewFormat::Plain,
                conflicts,
                None,
            )
        };
    conflicts.sort_unstable();
    conflicts.dedup();
    let conflict_count = u64::try_from(conflicts.len()).unwrap_or(u64::MAX);
    conflicts.truncate(CONFLICT_PATH_LIMIT);
    let directory = system_path(&directory)?;
    Ok((
        ManagedReviewPreviewResult {
            base: pair.base(),
            target: request.target,
            input: request.input.into(),
            format,
            status: if conflict_count == 0 {
                ManagedReviewStatus::Ready
            } else {
                ManagedReviewStatus::Conflicted
            },
            conflict_count,
            conflict_paths: conflicts,
            directory,
            candidate,
        },
        scratch,
    ))
}

fn system_path(directory: &Path) -> Result<SystemPath, NodeError> {
    let directory = directory
        .to_str()
        .ok_or_else(|| refused("the review directory is not UTF-8"))?;
    SystemPath::parse(directory).map_err(refused)
}

// The changed files and the list the caller proves its checkout against, or
// nothing when only the full preview can show this comparison.
fn changes(
    store: &Store,
    pair: &AcceptedCheckpointPair,
    request: ManagedReviewPreviewRequest,
    parent: &Path,
) -> Result<(Option<SystemPath>, ReviewScratch), NodeError> {
    let parent = fs::canonicalize(parent).map_err(|error| NodeError::io(parent, error))?;
    let [base, result, target] = review_manifests(store, pair, request, &parent)?;
    let Some(changes) =
        prepare_review_changes(store, pair, [&base, &target, &result], &parent).map_err(refused)?
    else {
        return Ok((None, ReviewScratch(None)));
    };
    let scratch = ReviewScratch(Some(changes.root.clone()));
    let path = changes.root.join(LISTING);
    let listing = serde_json::to_vec(&changes.listing).map_err(refused)?;
    fs::write(&path, listing).map_err(|error| NodeError::io(&path, error))?;
    Ok((Some(system_path(&changes.root)?), scratch))
}

fn git_candidate(
    pair: AcceptedCheckpointPair,
    target: SnapshotId,
    review: &GitCheckpointReview,
) -> Option<GitReviewCandidate> {
    Some(GitReviewCandidate {
        selection: ReviewSelection {
            token: pair.token(),
            base: pair.base(),
            result: pair.result(),
            target,
        },
        target_commit: review.target_commit.clone(),
        staged_tree: review.staged_tree.clone()?,
    })
}

fn wire_candidate(candidate: GitReviewCandidate) -> ManagedReviewCandidate {
    ManagedReviewCandidate {
        id: candidate.id(),
        target_commit: candidate.target_commit,
        staged_tree: candidate.staged_tree,
    }
}

fn approval_reply(
    request: ManagedReviewApproveRequest,
    approval: CheckpointReviewApproval,
    replayed: bool,
) -> ManagedReviewApproval {
    ManagedReviewApproval {
        approval: approval.approval,
        operation_key: request.operation_key,
        preview: request.preview.into(),
        candidate: wire_candidate(approval.candidate),
        approved_ms: approval.approved_ms,
        replayed,
    }
}

enum ApprovalPreparation {
    Replay(CheckpointReviewApproval),
    Rebuild(AcceptedCheckpointPair),
}

fn require_review_pair(
    journal: Option<&Journal>,
    request: ManagedReviewPreviewRequest,
) -> Result<AcceptedCheckpointPair, CommitError> {
    let input = selection(request.input);
    journal
        .ok_or(CommitError::ConsumerInput {
            job: input.token.job,
            reason: "unknown child",
        })?
        .current_checkpoint_pair(input, request.base)
}

impl Node {
    pub(crate) async fn approve_checkpoint_review(
        &self,
        request: ManagedReviewApproveRequest,
    ) -> Result<ManagedReviewApproval, NodeError> {
        refuse_facade_key(&request.operation_key)?;
        let selected = selection(request.preview.input);
        let approval_request = ReviewApprovalRequest {
            selection: ReviewSelection {
                token: selected.token,
                base: request.preview.base,
                result: selected.result,
                target: request.preview.target,
            },
            expected: request.candidate,
        };
        let key = request.operation_key.clone();
        let preview = request.preview;
        let prepared = self
            .authority
            .read_journal(move |journal| {
                if let Some(journal) = journal
                    && let Some(stored) =
                        journal.replay_checkpoint_review_approval(&key, approval_request)?
                {
                    return Ok(ApprovalPreparation::Replay(stored));
                }
                Ok(ApprovalPreparation::Rebuild(require_review_pair(
                    journal, preview,
                )?))
            })
            .await?;
        let pair = match prepared {
            ApprovalPreparation::Replay(stored) => {
                return Ok(approval_reply(request, stored, true));
            }
            ApprovalPreparation::Rebuild(pair) => pair,
        };
        let parent = self.cfg.state.root().to_owned();
        let target = request.preview.target;
        let candidate = with_store(&self.store, move |store| {
            let review =
                preview_git_checkpoint_review(store, &pair, target, &parent).map_err(refused)?;
            let _scratch = ReviewScratch(Some(review.root.clone()));
            git_candidate(pair, target, &review)
                .ok_or_else(|| refused("approval requires a clean staged Git review"))
        })
        .await?;
        let key = request.operation_key.clone();
        let (approval, replayed) = self
            .authority
            .write_journal(false, move |journal| {
                Ok(journal.approve_checkpoint_review(
                    &key,
                    approval_request,
                    candidate,
                    OperationId::from_bytes(ulid::Ulid::generate().to_bytes()),
                    crate::clock::now_ms(),
                )?)
            })
            .await?;
        Ok(approval_reply(request, approval, replayed))
    }

    async fn read_review_pair(
        &self,
        request: ManagedReviewPreviewRequest,
    ) -> Result<AcceptedCheckpointPair, NodeError> {
        Ok(self.read_review_pairs(vec![request]).await?[0].0)
    }

    // All selections are checked in one authority read. A superseded grant
    // invalidates the whole reply, even if that job would need a preview.
    async fn read_review_pairs(
        &self,
        requests: Vec<ManagedReviewPreviewRequest>,
    ) -> Result<Vec<(AcceptedCheckpointPair, SnapshotId)>, NodeError> {
        match self
            .authority
            .read_journal(move |journal| {
                requests
                    .into_iter()
                    .map(|request| Ok((require_review_pair(journal, request)?, request.target)))
                    .collect()
            })
            .await
        {
            Ok(pair) => Ok(pair),
            Err(crate::authority::AuthorityError::Commit(CommitError::ConsumerInput {
                job,
                reason,
            })) => Err(refused(format!(
                "child {job} cannot be previewed: {reason}"
            ))),
            Err(error) => Err(error.into()),
        }
    }

    pub(crate) async fn review_diff(
        &self,
        request: ManagedReviewPreviewRequest,
        edit_budget: u32,
    ) -> Result<Option<Vec<Change>>, NodeError> {
        Ok(self
            .review_batch_diff(&[request], edit_budget)
            .await?
            .and_then(|mut changes| changes.pop()))
    }

    pub(crate) async fn review_batch_diff(
        &self,
        requests: &[ManagedReviewPreviewRequest],
        edit_budget: u32,
    ) -> Result<Option<Vec<Vec<Change>>>, NodeError> {
        if requests.is_empty() || requests.len() > fabric_client::api::MAX_REVIEW_BATCH {
            return Err(refused("invalid review batch size"));
        }
        if edit_budget as usize > EDIT_BUDGET {
            return Err(refused("review excerpt budget exceeds 1 MiB"));
        }
        let pairs = self.read_review_pairs(requests.to_vec()).await?;
        let changes = with_store(&self.store, move |store| {
            let changes = fabric_store::diff::verified_batch_changes(store, &pairs, edit_budget)
                .map_err(refused)?;
            // Reserve envelope space and a conservative bound for each
            // fixed-width selection. Never return a truncated comparison.
            let overhead = 4096 + pairs.len() * 1024;
            if let Some(rows) = &changes
                && serde_json::to_vec(rows).map_err(refused)?.len()
                    > fabric_client::frame::MAX_FRAME - overhead
            {
                return Ok(None);
            }
            Ok(changes)
        })
        .await?;
        self.read_review_pairs(requests.to_vec()).await?;
        Ok(changes)
    }

    pub(crate) async fn review_checkpoint(
        &self,
        request: ManagedReviewPreviewRequest,
    ) -> Result<ManagedReviewPreviewResult, NodeError> {
        self.prepare_review(request, preview).await
    }

    pub(crate) async fn review_changes(
        &self,
        request: ManagedReviewPreviewRequest,
    ) -> Result<Option<SystemPath>, NodeError> {
        self.prepare_review(request, changes).await
    }

    async fn prepare_review<T: Send + 'static>(
        &self,
        request: ManagedReviewPreviewRequest,
        prepare: Prepare<T>,
    ) -> Result<T, NodeError> {
        let pair = self.read_review_pair(request).await?;
        let parent = self.cfg.state.root().to_owned();
        let (report, mut scratch) = with_store(&self.store, move |store| {
            prepare(store, &pair, request, &parent)
        })
        .await?;
        if let Err(error) = self.read_review_pair(request).await {
            // Rejected materialization can be large, so clean it off the async runtime.
            let _ = tokio::task::spawn_blocking(move || drop(scratch)).await;
            return Err(error);
        }
        let _ = scratch.0.take();
        Ok(report)
    }
}
