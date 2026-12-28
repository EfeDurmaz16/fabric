//! Copy a source selection without exposing the Git runner or tree writer.

use std::io::{self, Read};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use fabric_core::git::GitOid;
use fabric_core::path::RelPath;
use fabric_core::snapshot::Mode;

use super::{RestoreError, TreeItem, TreeMode, cat_file, io_err, parse_tree};
use crate::capture::LARGE_UNTRACKED_LIMIT;
use crate::git::Git;
use crate::policy::{FABRICIGNORE, IgnorePolicy};
use crate::writer::{TreeWriter, WriteError};

fn refuse(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

// Apply both the checkout and HEAD policies. An uncommitted deletion of an
// exclusion must not silently expand what the committed snapshot can send.
fn excludes(policy: &mut IgnorePolicy, reader: impl Read) -> io::Result<()> {
    const LIMIT: u64 = 1 << 20;
    let mut text = String::new();
    reader.take(LIMIT + 1).read_to_string(&mut text)?;
    if text.len() as u64 > LIMIT {
        return Err(refuse(".fabricignore exceeds 1 MiB"));
    }
    for (index, line) in text.lines().enumerate() {
        let pattern = line.trim();
        if !pattern.is_empty() && !pattern.starts_with('#') {
            policy
                .add_exclude(pattern)
                .map_err(|_| refuse(format!("invalid .fabricignore line {}", index + 1)))?;
        }
    }
    Ok(())
}

fn allowed(path: &RelPath, policy: &IgnorePolicy) -> bool {
    !path.as_str().contains(char::is_control)
        && !path
            .as_str()
            .split('/')
            .any(|c| c.eq_ignore_ascii_case(".fabric"))
        && !policy.denies_anywhere(path)
}

fn copy_file(
    output: &TreeWriter,
    path: &RelPath,
    executable: bool,
    size: u64,
    body: impl Read,
) -> io::Result<()> {
    if size > LARGE_UNTRACKED_LIMIT {
        return Err(refuse(format!("{path} exceeds the 64 MiB staging limit")));
    }
    let mode = Mode::from_masked(if executable { 0o755 } else { 0o644 });
    let mut file = output.create_file(path, mode).map_err(io::Error::other)?;
    if io::copy(&mut body.take(size + 1), &mut file)? != size {
        return Err(refuse(format!("{path} changed size during staging")));
    }
    Ok(())
}

/// The committed files Fabric may send from a repository, listed from one
/// read of `HEAD` and not yet copied. A blob ID decides the bytes of a file
/// unless [`Head::replaced`] says that git answers with another object.
pub struct Head {
    git: Git,
    replaced: bool,
    entries: Vec<TreeItem>,
}

impl Head {
    /// Lists `HEAD` at `root` under the checkout's and its own `.fabricignore`.
    /// Refuses what [`stage_project`] refuses before it copies, in that order.
    pub fn read(root: &Path) -> io::Result<Head> {
        let input = TreeWriter::open(root).map_err(io::Error::other)?;
        Head::list(root, &mut checkout_policy(&input)?)
    }

    fn list(root: &Path, policy: &mut IgnorePolicy) -> io::Result<Head> {
        let git = Git::new(root);
        let answer = git
            .run(&["rev-parse", "--show-prefix", "--glob=refs/replace/*"])
            .ok()
            .and_then(|answer| String::from_utf8(answer).ok())
            .ok_or_else(|| {
                refuse("run from a Git root with a commit or select files with --include")
            })?;
        let (prefix, replacements) = answer.split_once('\n').unwrap_or((&answer, ""));
        if !prefix.is_empty() {
            return Err(refuse(
                "use the Git checkout root or select files with --include",
            ));
        }
        // One tree read pins the object IDs even if HEAD changes during export.
        // Never run checkout filters or allow archive attributes to rewrite bytes.
        let tree = git
            .run(&["ls-tree", "-r", "-z", "HEAD"])
            .map_err(|_| refuse("cannot read Git HEAD, select files with --include instead"))?;
        let mut head = Head {
            git,
            replaced: !replacements.is_empty(),
            entries: parse_tree(&tree).map_err(io::Error::other)?,
        };
        if let Some(ignore) = head
            .entries
            .iter()
            .find(|item| item.rel.as_str() == FABRICIGNORE)
        {
            if !matches!(ignore.mode, TreeMode::File | TreeMode::Exec) {
                return Err(refuse("HEAD .fabricignore must be a regular file"));
            }
            head.blobs(std::slice::from_ref(&ignore.oid), |_, _, reader| {
                excludes(policy, reader).map_err(|e| io_err(Path::new(FABRICIGNORE), e))
            })?;
        }
        head.entries.retain(|item| allowed(&item.rel, policy));
        if head
            .entries
            .iter()
            .any(|item| !matches!(item.mode, TreeMode::File | TreeMode::Exec))
        {
            return Err(refuse(
                "HEAD contains a symlink or submodule, select regular files with --include",
            ));
        }
        Ok(head)
    }

    /// Reads blobs. Without a replacement when the list was made, git is told
    /// to follow none, so one added since cannot pass for the listed bytes.
    fn blobs(
        &self,
        oids: &[GitOid],
        on_blob: impl FnMut(usize, u64, &mut dyn Read) -> Result<(), RestoreError>,
    ) -> io::Result<()> {
        let args = ["--no-replace-objects", "cat-file", "--batch"];
        let args = if self.replaced { &args[1..] } else { &args };
        cat_file(&self.git, args, oids, on_blob).map_err(io::Error::other)
    }

    /// Whether the repository has a `git replace` reference, so that a blob ID
    /// does not decide the bytes git answers with.
    #[must_use]
    pub fn replaced(&self) -> bool {
        self.replaced
    }

    /// Each file: its path, whether it is executable, and its blob.
    pub fn files(&self) -> impl ExactSizeIterator<Item = (&str, bool, &GitOid)> {
        self.entries
            .iter()
            .map(|item| (item.rel.as_str(), item.mode == TreeMode::Exec, &item.oid))
    }

    /// Copies the files `wanted` picks by their place in [`Head::files`] to `target`.
    pub fn copy(&self, target: &Path, wanted: impl Fn(usize) -> bool) -> io::Result<()> {
        let output = TreeWriter::open(target).map_err(io::Error::other)?;
        let picked = self.entries.iter().enumerate();
        let picked: Vec<_> = picked.filter(|(at, _)| wanted(*at)).collect();
        if picked.is_empty() {
            return Ok(());
        }
        let oids: Vec<_> = picked.iter().map(|(_, item)| item.oid.clone()).collect();
        self.blobs(&oids, |index, size, body| {
            let item = picked[index].1;
            copy_file(&output, &item.rel, item.mode == TreeMode::Exec, size, body)
                .map_err(|e| io_err(Path::new(item.rel.as_str()), e))
        })
    }
}

fn checkout_policy(input: &TreeWriter) -> io::Result<IgnorePolicy> {
    let mut policy = IgnorePolicy::default();
    match input.open_file(&RelPath::parse(FABRICIGNORE).map_err(io::Error::other)?) {
        Ok(file) => excludes(&mut policy, file)?,
        Err(WriteError::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(io::Error::other(error)),
    }
    Ok(policy)
}

/// Copy committed regular files or **only** the explicitly named local
/// files to a fresh private scratch directory. Never follows input links.
/// Returns the relative paths that were copied. The caller owns scratch
/// cleanup, including partial writes on error. Filtering is by name only.
pub fn stage_project(root: &Path, target: &Path, include: &[RelPath]) -> io::Result<Vec<String>> {
    let input = TreeWriter::open(root).map_err(io::Error::other)?;
    let output = TreeWriter::open(target).map_err(io::Error::other)?;
    let mut policy = checkout_policy(&input)?;
    if include.is_empty() {
        let head = Head::list(root, &mut policy)?;
        head.copy(target, |_| true)?;
        return Ok(head.files().map(|(path, ..)| path.to_owned()).collect());
    }
    let mut files = Vec::with_capacity(include.len());
    for path in include {
        if !allowed(path, &policy) {
            return Err(refuse("requested path excluded by Fabric policy"));
        }
        let file = input.open_file(path).map_err(io::Error::other)?;
        let meta = file.metadata()?;
        if meta.nlink() != 1 {
            return Err(refuse(format!("refusing hard linked input {path}")));
        }
        copy_file(&output, path, meta.mode() & 0o100 != 0, meta.len(), file)?;
        files.push(path.as_str().to_owned());
    }
    Ok(files)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    /// `git replace` answers for a blob ID with other bytes. A list made
    /// while there is a replacement says so, and one made before copies the
    /// bytes it listed.
    #[test]
    fn a_replacement_never_passes_for_the_listed_bytes() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("repository");
        fs::create_dir(&root)?;
        let git = Git::new(&root).with_date(1_760_000_000_000);
        git.run(&["init", "-q", "-b", "main"])?;
        fs::write(root.join("file"), "listed")?;
        fs::write(root.join("other"), "other")?;
        git.run(&["add", "."])?;
        git.run(&["commit", "-q", "-m", "one"])?;
        let head = Head::read(&root)?;
        assert!(!head.replaced());
        git.run(&["replace", "HEAD:file", "HEAD:other"])?;
        let copy = |head: &Head, name: &str| -> io::Result<String> {
            let target = dir.path().join(name);
            fs::create_dir(&target)?;
            head.copy(&target, |_| true)?;
            fs::read_to_string(target.join("file"))
        };
        assert_eq!(copy(&head, "before")?, "listed");
        let head = Head::read(&root)?;
        assert!(head.replaced());
        assert_eq!(copy(&head, "after")?, "other");
        Ok(())
    }
}
