//! The review directory of an accept, with only the changed files where the
//! node and the store prove that this shows the same.
use std::collections::BTreeSet;
use std::fs::Permissions;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use anyhow::{Context, Result};
use fabric_client::Client;
use fabric_client::api::{ManagedReviewPreviewRequest, Reply, Request};
use fabric_store::changed_files::lay_out_changed_files;
use tempfile::TempDir;

use super::diff::{self, Version};

/// Reads a review like [`diff::with_preview`]. Unless the caller needs the
/// `whole` trees, `target` and `child` can lack files that are equal in both
/// and in `project`. Whatever is not proven goes to the full preview, which
/// alone refuses and explains.
pub(super) async fn review<T>(
    client: &Client,
    project: &Path,
    expected: ManagedReviewPreviewRequest,
    whole: bool,
    read: impl FnOnce(&Path) -> Result<T>,
) -> Result<T> {
    if !whole && let Ok(dir) = changed_files(client, project, expected).await {
        return read(dir.path());
    }
    diff::with_preview(client, expected, read).await
}

// Every path that is a file on one side, unless the node compared something
// else or cannot compare. A review lists files, not directories.
fn changed_paths(reply: &Reply, expected: ManagedReviewPreviewRequest) -> Option<BTreeSet<&str>> {
    let Reply::ManagedReviewDiff {
        selection,
        changes: Some(rows),
        ..
    } = reply
    else {
        return None;
    };
    let file = |side: &Option<Version>| side.as_ref().is_some_and(|v| v.kind != "directory");
    let names = rows
        .iter()
        .filter(|row| file(&row.before) || file(&row.after))
        .map(|row| row.path.as_str())
        .collect();
    (*selection == expected.into()).then_some(names)
}

// The node checks the grant before and after it hashes every object of the
// result, of its source and of the snapshot the attempt started from.
async fn changed_files(
    client: &Client,
    project: &Path,
    expected: ManagedReviewPreviewRequest,
) -> Result<TempDir> {
    let request = Request::ManagedReviewDiff {
        request: Box::new(expected),
        edit_budget: 0,
    };
    let reply = client.call(&request, |_| {}).await?;
    let changed =
        changed_paths(&reply, expected).context("this comparison needs the whole trees")?;
    let review = tempfile::Builder::new()
        .prefix("fabric-review-")
        .permissions(Permissions::from_mode(0o700))
        .tempdir()?;
    lay_out_changed_files(
        &crate::state_dir(&crate::home()?)?.store(),
        project,
        [expected.target, expected.input.result],
        &changed,
        review.path(),
    )?;
    Ok(review)
}

#[cfg(test)]
mod tests {
    use fabric_client::api::ManagedConsumerSelection;
    use fabric_core::id::{JobId, SnapshotId};
    use fabric_core::managed::review_diff::Change;
    use fabric_core::managed::{AttemptId, Generation};

    use super::*;

    #[test]
    fn only_a_full_comparison_of_this_selection_names_the_changed_files() {
        let expected = ManagedReviewPreviewRequest {
            base: SnapshotId::from_bytes([1; 32]),
            target: SnapshotId::from_bytes([2; 32]),
            input: ManagedConsumerSelection {
                job: JobId::from_bytes([3; 16]),
                attempt: AttemptId::from_bytes([3; 16]),
                generation: Generation::FIRST,
                result: SnapshotId::from_bytes([3; 32]),
            },
        };
        let side = |kind: &str| {
            Some(Version {
                kind: kind.into(),
                mode: 0o700,
                blake3: None,
            })
        };
        let row = |path: &str, before, after| Change {
            path: path.into(),
            before,
            after,
            edit: None,
        };
        let rows = vec![
            row("dir", None, side("directory")),
            row("dir/new", None, side("file")),
            row("gone", side("file"), None),
            row("link", side("directory"), side("symlink")),
        ];
        let reply = |of: ManagedReviewPreviewRequest, changes| Reply::ManagedReviewDiff {
            selection: of.into(),
            changes,
            left_out: fabric_core::managed::review_diff::LeftOut::default(),
        };
        assert_eq!(
            changed_paths(&reply(expected, Some(rows.clone())), expected),
            Some(["dir/new", "gone", "link"].into())
        );
        let mut other = expected;
        other.target = expected.base;
        for reply in [
            reply(other, Some(rows)),
            reply(expected, None),
            Reply::ManagedConsumerPlan,
        ] {
            assert_eq!(changed_paths(&reply, expected), None);
        }
    }
}
