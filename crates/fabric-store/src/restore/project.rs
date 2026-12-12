//! Copy a source selection without exposing the Git runner or tree writer.

use std::io::{self, Read};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use fabric_core::path::RelPath;
use fabric_core::snapshot::Mode;

use super::{TreeMode, cat_file_batch, io_err, parse_tree};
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

fn from_head(
    root: &Path,
    output: &TreeWriter,
    policy: &mut IgnorePolicy,
) -> io::Result<Vec<String>> {
    let git = Git::new(root);
    let prefix = git
        .run_text(&["rev-parse", "--show-prefix"])
        .map_err(|_| refuse("run from a Git root with a commit or select files with --include"))?;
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
    let objects: Vec<_> = entries.iter().map(|entry| entry.oid.clone()).collect();
    cat_file_batch(&git, &objects, |index, size, body| {
        let item = &entries[index];
        copy_file(output, &item.rel, item.mode == TreeMode::Exec, size, body)
            .map_err(|e| io_err(Path::new(item.rel.as_str()), e))
    })
    .map_err(io::Error::other)?;
    Ok(entries
        .into_iter()
        .map(|e| e.rel.as_str().to_owned())
        .collect())
}

/// Copy committed regular files or **only** the explicitly named local
/// files to a fresh private scratch directory. Never follows input links.
/// Returns the relative paths that were copied. The caller owns scratch
/// cleanup, including partial writes on error. Filtering is by name only.
pub fn stage_project(root: &Path, target: &Path, include: &[RelPath]) -> io::Result<Vec<String>> {
    let input = TreeWriter::open(root).map_err(io::Error::other)?;
    let output = TreeWriter::open(target).map_err(io::Error::other)?;
    let mut policy = IgnorePolicy::default();
    match input.open_file(&RelPath::parse(FABRICIGNORE).map_err(io::Error::other)?) {
        Ok(file) => excludes(&mut policy, file)?,
        Err(WriteError::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(io::Error::other(error)),
    }
    if include.is_empty() {
        return from_head(root, &output, &mut policy);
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
