//! What an accept compares: every file of a job's source and result, and the
//! owner's checkout against that source.
//!
//! Invariant: the checkout is proven by the hash of every byte of every
//! source file, never by Git's status, a size or a time. Only the bytes that
//! go into a patch are read from the review directory.
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use fabric_client::api::{ManagedReviewPreviewRequest, Op, Reply, Request, SystemPath};
use fabric_client::{Client, ClientError};
use fabric_core::managed::review_diff::{LISTING, Listing};
use fabric_core::path::RelPath;
use fabric_store::policy::IgnorePolicy;
use fabric_store::restore::hash_project;

use super::{accept, diff, source};
use crate::Refused;

/// Both sides of one reviewed result.
pub(super) struct Sides {
    /// Where the bytes of a source file are, for each file that changed.
    pub(super) target: PathBuf,
    /// Where the bytes of a result file are, for each file that changed.
    pub(super) child: PathBuf,
    /// Every file of the source.
    pub(super) before: diff::Tree,
    /// Every file of the result.
    pub(super) after: diff::Tree,
}

/// The full preview holds every file of both sides, so read them all.
impl TryFrom<&Path> for Sides {
    type Error = anyhow::Error;

    fn try_from(review: &Path) -> Result<Self> {
        let (target, child) = (review.join("target"), review.join("child"));
        Ok(Self {
            before: accept::files(&target)?,
            after: accept::files(&child)?,
            target,
            child,
        })
    }
}

impl Sides {
    // Only the authority's list says what the unchanged files hold. Without
    // it the few files here would pass for the whole source.
    fn listed(review: &Path) -> Result<Self> {
        let listing: Listing = serde_json::from_slice(
            &fs::read(review.join(LISTING)).context("cannot read the review listing")?,
        )?;
        Ok(Self {
            target: review.join("target"),
            child: review.join("child"),
            before: accept::regular(listing.target)?,
            after: accept::regular(listing.child)?,
        })
    }
}

/// Reads a result with only its changed files on disk. An older daemon, and
/// a comparison that needs the restored trees, go through the full preview.
pub(super) async fn with_sides<T>(
    client: &Client,
    expected: ManagedReviewPreviewRequest,
    read: impl FnOnce(Sides) -> Result<T>,
) -> Result<T> {
    let parent = diff::review_parent()?;
    let request = Request::ManagedReviewChanges(Box::new(expected));
    let reply = client.call(&request, |_| {}).await;
    let Some(directory) = prepared(expected, reply)? else {
        return diff::with_preview(client, expected, |root| read(root.try_into()?)).await;
    };
    let root = directory.as_path();
    diff::check_directory(root, &parent, "changes")?;
    let result = Sides::listed(root).and_then(read);
    diff::discard(root)?;
    result
}

// None asks for the full preview. A refusal is never retried that way.
fn prepared(
    expected: ManagedReviewPreviewRequest,
    reply: Result<Reply, ClientError>,
) -> Result<Option<SystemPath>> {
    match reply {
        Ok(Reply::ManagedReviewChanges {
            selection,
            directory,
        }) => {
            ensure!(selection == expected.into(), "review selection changed");
            Ok(directory)
        }
        Err(ClientError::Unsupported {
            op: Op::ManagedReviewChanges,
        }) => Ok(None),
        Err(error) => Err(Refused::from_client(error)),
        Ok(_) => bail!("review changes reply missing"),
    }
}

/// Proves that the checkout holds exactly `source`, reading every file where
/// it is. Returns the exclusions in the `.fabricignore` it read.
pub(super) fn prove_checkout(project: &Path, source: &diff::Tree) -> Result<IgnorePolicy> {
    let names = source
        .keys()
        .map(|name| Ok(RelPath::parse(name)?))
        .collect::<Result<Vec<_>>>()?;
    let (files, policy) =
        hash_project(project, &names).context("cannot verify checkout against batch source")?;
    let local = files.iter().map(|file| diff::Version {
        kind: "file".to_owned(),
        mode: if file.executable { 0o100 } else { 0 },
        blake3: Some(file.hash.to_string()),
    });
    ensure!(
        files.len() == source.len() && source.values().cloned().eq(local),
        "checkout differs from the batch source"
    );
    Ok(policy)
}

/// A private copy of the checkout, proven like the checkout itself, for a
/// script that may change it.
pub(super) fn copy_checkout(project: &Path, source: &diff::Tree) -> Result<source::Staged> {
    let names = source.keys().map(PathBuf::from).collect::<Vec<_>>();
    let copy =
        source::stage(project, &names).context("cannot verify checkout against batch source")?;
    ensure!(
        accept::files(copy.path())? == *source,
        "checkout differs from the batch source"
    );
    Ok(copy)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::process::Command;

    use fabric_client::api::ManagedConsumerSelection;
    use fabric_core::id::{ChunkId, JobId, SnapshotId};
    use fabric_core::managed::{AttemptId, Generation};

    use super::*;

    fn file(bytes: &[u8]) -> diff::Version {
        diff::Version {
            kind: "file".into(),
            mode: 0,
            blake3: Some(ChunkId::of(bytes).to_string()),
        }
    }

    #[test]
    fn only_an_absent_request_or_an_explicit_null_uses_the_full_preview() -> Result<()> {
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
        let reply = |selection: ManagedReviewPreviewRequest, directory| {
            Ok(Reply::ManagedReviewChanges {
                selection: selection.into(),
                directory,
            })
        };
        let absent = |op| Err(ClientError::Unsupported { op });
        let ready = SystemPath::parse("/state/1-2-3.changes").ok();
        assert_eq!(prepared(expected, reply(expected, ready.clone()))?, ready);
        assert_eq!(prepared(expected, reply(expected, None))?, None);
        assert_eq!(prepared(expected, absent(Op::ManagedReviewChanges))?, None);
        let mut other = expected;
        other.target = expected.base;
        for bad in [
            reply(other, ready),
            reply(other, None),
            absent(Op::ManagedReviewPreview),
            Ok(Reply::ManagedConsumerPlan),
        ] {
            assert!(prepared(expected, bad).is_err());
        }
        Ok(())
    }

    #[test]
    fn partial_trees_need_their_listing_and_a_listed_link_is_refused() -> Result<()> {
        let review = tempfile::tempdir()?;
        for side in ["target", "child"] {
            fs::create_dir(review.path().join(side))?;
        }
        assert!(Sides::listed(review.path()).is_err());
        let mut listing = Listing {
            target: [("kept".to_owned(), file(b"kept"))].into(),
            child: [("kept".to_owned(), file(b"kept"))].into(),
        };
        let write = |listing: &Listing| {
            fs::write(review.path().join(LISTING), serde_json::to_vec(listing)?)?;
            anyhow::Ok(())
        };
        write(&listing)?;
        assert_eq!(Sides::listed(review.path())?.before, listing.target);
        for (name, kind) in [("link", "symlink"), ("line\nbreak", "file")] {
            let mut entry = file(b"kept");
            entry.kind = kind.into();
            listing.child = [(name.to_owned(), entry)].into();
            write(&listing)?;
            let refused = Sides::listed(review.path()).err().context(kind)?;
            assert!(refused.to_string().contains("regular files"), "{refused}");
        }
        Ok(())
    }

    #[test]
    fn a_checkout_that_git_calls_clean_must_still_equal_the_source() -> Result<()> {
        let project = tempfile::tempdir()?;
        let root = project.path();
        let git = |args: &[&str]| -> Result<String> {
            let output = Command::new("git")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
                .args(args)
                .current_dir(root)
                .output()?;
            ensure!(output.status.success(), "{output:?}");
            Ok(String::from_utf8(output.stdout)?)
        };
        let names = ["assumed", "ignored", "plain", "skipped"];
        for name in names {
            fs::write(root.join(name), "same")?;
        }
        git(&["init", "-q"])?;
        git(&["add", "assumed", "plain", "skipped"])?;
        git(&["commit", "-qm", "base"])?;
        fs::write(root.join(".git/info/exclude"), "ignored\n")?;
        git(&["update-index", "--assume-unchanged", "assumed"])?;
        git(&["update-index", "--skip-worktree", "skipped"])?;
        let source = names.map(|name| (name.to_owned(), file(b"same")));
        let stage = tempfile::tempdir()?;
        let accept = || {
            let sides = Sides {
                target: root.to_owned(),
                child: root.to_owned(),
                before: source.clone().into(),
                after: source.clone().into(),
            };
            accept::collect(sides, root, stage.path(), &mut BTreeSet::new(), None)
        };
        accept()?;
        for name in ["assumed", "ignored", "skipped"] {
            let path = root.join(name);
            let before = fs::metadata(&path)?;
            for edit in ["byte", "mode"] {
                if edit == "byte" {
                    fs::write(&path, "sane")?;
                    fs::File::options()
                        .write(true)
                        .open(&path)?
                        .set_modified(before.modified()?)?;
                } else {
                    fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
                }
                assert_eq!(git(&["status", "--porcelain"])?, "");
                let refused = accept().err().context(name)?.to_string();
                assert_eq!(refused, "checkout differs from the batch source", "{name}");
                fs::write(&path, "same")?;
                fs::set_permissions(&path, before.permissions())?;
            }
        }
        accept()?;
        Ok(())
    }

    #[test]
    fn exclusions_come_from_the_policy_file_only_when_it_is_part_of_the_source() -> Result<()> {
        let project = tempfile::tempdir()?;
        fs::write(project.path().join(".fabricignore"), "private\n")?;
        fs::write(project.path().join("app"), "app")?;
        let mut source = diff::Tree::from([("app".to_owned(), file(b"app"))]);
        let private = RelPath::parse("private")?;
        assert!(!prove_checkout(project.path(), &source)?.denies_anywhere(&private));
        source.insert(".fabricignore".into(), file(b"private\n"));
        assert!(prove_checkout(project.path(), &source)?.denies_anywhere(&private));
        Ok(())
    }

    #[test]
    fn a_verified_copy_is_private_and_equal_to_the_source() -> Result<()> {
        let project = tempfile::tempdir()?;
        fs::write(project.path().join("app"), "app")?;
        let source = diff::Tree::from([("app".to_owned(), file(b"app"))]);
        let copy = copy_checkout(project.path(), &source)?;
        fs::write(copy.path().join("app"), "script output")?;
        assert_eq!(fs::read(project.path().join("app"))?, b"app");
        fs::write(project.path().join("app"), "edit")?;
        assert!(copy_checkout(project.path(), &source).is_err());
        fs::remove_file(project.path().join("app"))?;
        symlink("/etc/hosts", project.path().join("app"))?;
        assert!(copy_checkout(project.path(), &source).is_err());
        Ok(())
    }
}
