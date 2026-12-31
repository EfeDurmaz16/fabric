//! Copy a source selection without exposing the Git runner or tree writer.

use std::io::{self, Read};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use fabric_core::path::RelPath;
use fabric_core::snapshot::Mode;

use super::{TreeItem, TreeMode, cat_file_batch, io_err, parse_tree};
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
/// read of `HEAD` and not yet copied.
pub struct Head {
    git: Git,
    replaced: bool,
    entries: Vec<TreeItem>,
}

fn list_head(root: &Path, policy: &mut IgnorePolicy) -> io::Result<Head> {
    let git = Git::new(root);
    let prefix = git
        .run(&["rev-parse", "--show-prefix", "--glob=refs/replace/*"])
        .map_err(|_| refuse("run from a Git root with a commit or select files with --include"))?;
    if !prefix.starts_with(b"\n") {
        return Err(refuse(
            "use the Git checkout root or select files with --include",
        ));
    }
    // Without a replacement now, one added later must not change the bytes.
    let replaced = prefix.len() > 1;
    let git = if replaced {
        git
    } else {
        git.without_replacements()
    };
    // One tree read pins the object IDs even if HEAD changes during export.
    // Never run checkout filters or allow archive attributes to rewrite bytes.
    let tree = git
        .run(&["ls-tree", "-r", "-z", "HEAD"])
        .map_err(|_| refuse("cannot read Git HEAD, select files with --include instead"))?;
    let mut entries = parse_tree(&tree).map_err(io::Error::other)?;
    if let Some(ignore) = entries
        .iter()
        .find(|item| item.rel.as_str() == FABRICIGNORE)
    {
        if !matches!(ignore.mode, TreeMode::File | TreeMode::Exec) {
            return Err(refuse("HEAD .fabricignore must be a regular file"));
        }
        cat_file_batch(&git, std::slice::from_ref(&ignore.oid), |_, _, reader| {
            excludes(policy, reader).map_err(|e| io_err(Path::new(FABRICIGNORE), e))
        })
        .map_err(io::Error::other)?;
    }
    entries.retain(|item| allowed(&item.rel, policy));
    if entries
        .iter()
        .any(|item| !matches!(item.mode, TreeMode::File | TreeMode::Exec))
    {
        return Err(refuse(
            "HEAD contains a symlink or submodule, select regular files with --include",
        ));
    }
    Ok(Head {
        git,
        replaced,
        entries,
    })
}

impl Head {
    /// Lists `HEAD` at `root`. Refuses what [`stage_project`] refuses before it copies.
    pub fn read(root: &Path) -> io::Result<Head> {
        let input = TreeWriter::open(root).map_err(io::Error::other)?;
        list_head(root, &mut checkout_policy(&input)?)
    }

    /// Each file's path, whether it is executable, and its blob ID.
    pub fn files(&self) -> impl Iterator<Item = (&str, bool, &str)> {
        let entries = self.entries.iter();
        entries.map(|item| {
            let executable = item.mode == TreeMode::Exec;
            (item.rel.as_str(), executable, item.oid.as_str())
        })
    }

    /// The mode, blob ID and path of each file, which decide every byte of a
    /// copy. None when `git replace` can answer for a blob ID with other bytes.
    #[must_use]
    pub fn list(&self) -> Option<String> {
        let mut list = String::new();
        for item in &self.entries {
            // No path holds a NUL, so two selections never give the same text.
            let mode = if item.mode == TreeMode::Exec {
                "x "
            } else {
                "- "
            };
            list.extend([mode, item.oid.as_str(), " ", item.rel.as_str(), "\0"]);
        }
        (!self.replaced).then_some(list)
    }

    /// Copies each file whose path and blob ID are `wanted` to `target`.
    pub fn copy(&self, target: &Path, wanted: impl Fn(&str, &str) -> bool) -> io::Result<()> {
        let output = TreeWriter::open(target).map_err(io::Error::other)?;
        let entries: Vec<_> = (self.entries.iter())
            .filter(|item| wanted(item.rel.as_str(), item.oid.as_str()))
            .collect();
        let objects: Vec<_> = entries.iter().map(|entry| entry.oid.clone()).collect();
        cat_file_batch(&self.git, &objects, |index, size, body| {
            let item = entries[index];
            copy_file(&output, &item.rel, item.mode == TreeMode::Exec, size, body)
                .map_err(|e| io_err(Path::new(item.rel.as_str()), e))
        })
        .map_err(io::Error::other)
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
        let head = list_head(root, &mut policy)?;
        head.copy(target, |_, _| true)?;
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
