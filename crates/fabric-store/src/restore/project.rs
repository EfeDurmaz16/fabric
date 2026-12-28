//! Copy a source selection without exposing the Git runner or tree writer.

use std::fs::{File, Metadata};
use std::io::{self, Read};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use fabric_core::id::{ChunkHasher, ChunkId};
use fabric_core::path::RelPath;
use fabric_core::snapshot::Mode;

use super::{TreeMode, cat_file_batch, io_err, parse_tree};
use crate::capture::LARGE_UNTRACKED_LIMIT;
use crate::git::Git;
use crate::objects::map_blocks;
use crate::policy::{FABRICIGNORE, IgnorePolicy};
use crate::writer::{TreeReader, TreeWriter, WriteError};

// What one reader holds of a file, whatever its size.
const PIECE: usize = 256 * 1024;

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

fn check_size(path: &RelPath, size: u64) -> io::Result<()> {
    if size > LARGE_UNTRACKED_LIMIT {
        return Err(refuse(format!("{path} exceeds the 64 MiB staging limit")));
    }
    Ok(())
}

fn changed_size(path: &RelPath) -> io::Error {
    refuse(format!("{path} changed size during staging"))
}

fn copy_file(
    output: &TreeWriter,
    path: &RelPath,
    executable: bool,
    size: u64,
    body: impl Read,
) -> io::Result<()> {
    check_size(path, size)?;
    let mode = Mode::from_masked(if executable { 0o755 } else { 0o644 });
    let mut file = output.create_file(path, mode).map_err(io::Error::other)?;
    if io::copy(&mut body.take(size + 1), &mut file)? != size {
        return Err(changed_size(path));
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

fn checkout_policy(input: &TreeWriter) -> io::Result<IgnorePolicy> {
    let mut policy = IgnorePolicy::default();
    match input.open_file(&RelPath::parse(FABRICIGNORE).map_err(io::Error::other)?) {
        Ok(file) => excludes(&mut policy, file)?,
        Err(WriteError::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(io::Error::other(error)),
    }
    Ok(policy)
}

// A named input is refused for the same reasons whether it is copied or read.
fn open_named<'a>(
    input: &mut TreeReader<'a>,
    path: &'a RelPath,
    policy: &IgnorePolicy,
) -> io::Result<(File, Metadata)> {
    if !allowed(path, policy) {
        return Err(refuse("requested path excluded by Fabric policy"));
    }
    let file = input.open_file(path).map_err(io::Error::other)?;
    let meta = file.metadata()?;
    if meta.nlink() != 1 {
        return Err(refuse(format!("refusing hard linked input {path}")));
    }
    Ok((file, meta))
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
        return from_head(root, &output, &mut policy);
    }
    let mut files = Vec::with_capacity(include.len());
    let mut reader = input.reader();
    for path in include {
        let (file, meta) = open_named(&mut reader, path, &policy)?;
        copy_file(&output, path, meta.mode() & 0o100 != 0, meta.len(), file)?;
        files.push(path.as_str().to_owned());
    }
    Ok(files)
}

/// One file as [`stage_project`] would have copied it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HashedFile {
    /// Whether the owner may execute it.
    pub executable: bool,
    /// The hash of all its bytes.
    pub hash: ChunkId,
}

// The hash and the length of everything `body` gives. Only a caller that has
// to parse the same bytes passes `keep`.
fn hash_pieces(
    mut body: impl Read,
    piece: &mut [u8],
    mut keep: Option<&mut Vec<u8>>,
) -> io::Result<(ChunkId, u64)> {
    let mut hasher = ChunkHasher::default();
    let mut size = 0;
    loop {
        let bytes = match body.read(piece) {
            Ok(0) => return Ok((hasher.finish(), size)),
            Ok(read) => &piece[..read],
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        hasher.update(bytes);
        size += bytes.len() as u64;
        if let Some(kept) = &mut keep {
            kept.extend_from_slice(bytes);
        }
    }
}

/// Read every named local file where it is, with the checks and refusals of
/// [`stage_project`] and without its copy. Returns the files in the order
/// asked, and the exclusions of `.fabricignore` when it is one of them,
/// parsed from the bytes that were hashed.
pub fn hash_project(
    root: &Path,
    include: &[RelPath],
) -> io::Result<(Vec<HashedFile>, IgnorePolicy)> {
    let input = TreeWriter::open(root).map_err(io::Error::other)?;
    let policy = checkout_policy(&input)?;
    let hash = |part: &[RelPath]| -> io::Result<(Vec<HashedFile>, Option<Vec<u8>>)> {
        let mut reader = input.reader();
        let mut files = Vec::with_capacity(part.len());
        let mut listed = None;
        let mut piece = vec![0; PIECE];
        for path in part {
            let (file, meta) = open_named(&mut reader, path, &policy)?;
            check_size(path, meta.len())?;
            let mut kept = (path.as_str() == FABRICIGNORE).then(Vec::new);
            let body = file.take(meta.len() + 1);
            let (hash, size) = hash_pieces(body, &mut piece, kept.as_mut())?;
            if size != meta.len() {
                return Err(changed_size(path));
            }
            files.push(HashedFile {
                executable: meta.mode() & 0o100 != 0,
                hash,
            });
            listed = listed.or(kept);
        }
        Ok((files, listed))
    };
    let mut files = Vec::with_capacity(include.len());
    let mut own = IgnorePolicy::default();
    // Blocks come back in the order asked, so the first refusal is the one
    // a copy would have stopped at.
    for block in map_blocks(include, 32, hash) {
        let (part, listed) = block?;
        files.extend(part);
        if let Some(bytes) = listed {
            excludes(&mut own, bytes.as_slice())?;
        }
    }
    Ok((files, own))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};

    use super::*;

    fn paths(names: &[String]) -> Vec<RelPath> {
        names.iter().map(|n| RelPath::parse(n).unwrap()).collect()
    }

    #[test]
    fn a_file_of_several_pieces_is_hashed_and_parsed_whole() -> io::Result<()> {
        let project = tempfile::tempdir()?;
        let mut large = vec![b'a'; PIECE];
        large.resize(2 * PIECE, b'b');
        large.push(b'c');
        let exclusions = format!("{}last\n", "# comment\n".repeat(PIECE / 8));
        fs::write(project.path().join("large"), &large)?;
        fs::write(project.path().join(FABRICIGNORE), &exclusions)?;
        let names = [FABRICIGNORE, "large"].map(str::to_owned);
        let (files, own) = hash_project(project.path(), &paths(&names))?;
        assert_eq!(files[0].hash, ChunkId::of(exclusions.as_bytes()));
        assert_eq!(files[1].hash, ChunkId::of(&large));
        assert!(own.denies_anywhere(&RelPath::parse("last").unwrap()));
        Ok(())
    }

    #[test]
    fn a_file_read_in_place_is_refused_exactly_like_a_copied_one() -> io::Result<()> {
        let outside = tempfile::tempdir()?;
        fs::write(outside.path().join("secret"), "outside")?;
        let project = tempfile::tempdir()?;
        let root = project.path();
        // More than one block, in two directories, so readers run together.
        let mut names = (0..80)
            .map(|i| format!("{}/{i:02}", if i % 2 == 0 { "even" } else { "odd" }))
            .collect::<Vec<_>>();
        names.push("top".into());
        names.sort_unstable();
        for name in &names {
            fs::create_dir_all(root.join(name).parent().unwrap())?;
            fs::write(root.join(name), name)?;
        }
        fs::set_permissions(root.join("odd/33"), fs::Permissions::from_mode(0o755))?;
        let (files, _) = hash_project(root, &paths(&names))?;
        for (name, file) in names.iter().zip(&files) {
            assert_eq!(file.hash, ChunkId::of(name.as_bytes()), "{name}");
            assert_eq!(file.executable, name == "odd/33", "{name}");
        }
        assert_eq!(files.len(), names.len());

        fs::write(root.join(".fabricignore"), "excluded\n")?;
        for name in ["excluded", ".env", "twin"] {
            fs::write(root.join(name), "local")?;
        }
        fs::hard_link(root.join("twin"), root.join("other-name"))?;
        symlink(outside.path().join("secret"), root.join("link"))?;
        symlink(outside.path(), root.join("linked-dir"))?;
        fs::File::create(root.join("large"))?.set_len(LARGE_UNTRACKED_LIMIT + 1)?;
        let refusal = |names: &[String]| {
            let copy = tempfile::tempdir().unwrap();
            let copied = stage_project(root, copy.path(), &paths(names)).unwrap_err();
            let hashed = hash_project(root, &paths(names)).unwrap_err();
            assert_eq!(hashed.to_string(), copied.to_string());
            hashed.to_string()
        };
        let bad = [
            "excluded",
            ".env",
            "twin",
            "link",
            "linked-dir/secret",
            "large",
            "missing",
            "even",
        ];
        for name in bad {
            let expected = refusal(&[name.to_owned()]);
            // The first refusal in the order asked wins, whichever thread
            // meets its own first.
            let mut listed = names.clone();
            listed.insert(40, name.to_owned());
            listed.extend(bad.map(str::to_owned));
            assert_eq!(refusal(&listed), expected, "{name}");
        }
        fs::write(root.join(".fabricignore"), "[bad]\n")?;
        assert!(refusal(&names).contains("invalid .fabricignore line 1"));
        Ok(())
    }
}
