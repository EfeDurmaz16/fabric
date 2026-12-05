//! The owner-local review path for one accepted result.

use std::fs;
use std::path::{Path, PathBuf};

use fabric_client::api::{
    ManagedReviewFormat, ManagedReviewPreviewRequest, ManagedReviewPreviewResult,
    ManagedReviewStatus, Reason, SystemPath,
};
use fabric_core::managed::AcceptedCheckpointPair;
use fabric_core::path::RelPath;
use fabric_journal::CommitError;
use fabric_store::restore::open_up;
use fabric_store::review::{ReviewDisposition, preview_checkpoint_review};
use fabric_store::review_git::preview_git_checkpoint_review;
use fabric_store::store::{Store, StoreError};

use crate::checkpoint_consumer::selection;
use crate::error::NodeError;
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

fn preview(
    store: &Store,
    pair: &AcceptedCheckpointPair,
    request: ManagedReviewPreviewRequest,
    parent: &Path,
) -> Result<(ManagedReviewPreviewResult, ReviewScratch), NodeError> {
    let parent = fs::canonicalize(parent).map_err(|error| NodeError::io(parent, error))?;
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

    let (directory, scratch, format, mut conflicts): (_, _, _, Vec<RelPath>) = if base.git.is_some()
    {
        let review =
            preview_git_checkpoint_review(store, pair, request.target, &parent).map_err(refused)?;
        let scratch = ReviewScratch(Some(review.root.clone()));
        let conflicts = review.conflict_paths().map_err(refused)?;
        (review.root, scratch, ManagedReviewFormat::Git, conflicts)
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
        (review.root, scratch, ManagedReviewFormat::Plain, conflicts)
    };
    conflicts.sort_unstable();
    conflicts.dedup();
    let conflict_count = u64::try_from(conflicts.len()).unwrap_or(u64::MAX);
    conflicts.truncate(CONFLICT_PATH_LIMIT);
    let directory = directory
        .to_str()
        .ok_or_else(|| refused("the review directory is not UTF-8"))?;
    let directory = SystemPath::parse(directory).map_err(refused)?;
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
        },
        scratch,
    ))
}

impl Node {
    async fn read_review_pair(
        &self,
        request: ManagedReviewPreviewRequest,
    ) -> Result<AcceptedCheckpointPair, NodeError> {
        let input = selection(request.input);
        match self
            .authority
            .read_journal(move |journal| {
                let journal = journal.ok_or(CommitError::ConsumerInput {
                    job: input.token.job,
                    reason: "unknown child",
                })?;
                Ok(journal.current_checkpoint_pair(input, request.base)?)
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

    pub(crate) async fn review_checkpoint(
        &self,
        request: ManagedReviewPreviewRequest,
    ) -> Result<ManagedReviewPreviewResult, NodeError> {
        let pair = self.read_review_pair(request).await?;
        let parent = self.cfg.state.root().to_owned();
        let (report, mut scratch) = with_store(&self.store, move |store| {
            preview(store, &pair, request, &parent)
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
