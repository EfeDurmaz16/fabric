//! Opt-in local backup. Metadata hints only schedule ordinary validated pushes.
use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use clap::Parser;
use fabric_sync::{Home, PushRequest, Target, push};

const LIMIT: usize = 2048;
const PERIOD: Duration = Duration::from_mins(1);

/// Watch a local tree. All three directories must already exist and be disjoint.
#[derive(Parser)]
struct Args {
    tree: PathBuf,
    destination: PathBuf,
    state: PathBuf,
}

fn roots(paths: [&Path; 3]) -> io::Result<[PathBuf; 3]> {
    let mut resolved = [PathBuf::new(), PathBuf::new(), PathBuf::new()];
    for (i, path) in paths.into_iter().enumerate() {
        if !path.symlink_metadata()?.is_dir() {
            return Err(io::Error::other("expected a directory, not a link"));
        }
        let root = path.canonicalize()?;
        if resolved[..i]
            .iter()
            .any(|p| root.starts_with(p) || p.starts_with(&root))
        {
            return Err(io::Error::other(
                "tree, destination and state must not overlap",
            ));
        }
        resolved[i] = root;
    }
    Ok(resolved)
}

type Sample = BTreeMap<PathBuf, (u64, SystemTime)>;

// Breadth first so a large dependency directory does not hide top-level edits.
fn sample(tree: &Path) -> io::Result<Sample> {
    let mut files = Sample::new();
    let mut dirs = VecDeque::from([tree.to_owned()]);
    let mut remaining = LIMIT;
    while let Some(dir) = dirs.pop_front() {
        if !dir.symlink_metadata()?.is_dir() {
            continue;
        }
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            remaining -= 1;
            if entry.file_name() != ".git" {
                let meta = entry.metadata()?; // DirEntry does not follow links.
                if meta.is_dir() {
                    dirs.push_back(entry.path());
                }
                files.insert(entry.path(), (meta.len(), meta.modified()?));
            }
            if remaining == 0 {
                return Ok(files);
            }
        }
    }
    Ok(files)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();
    let [tree, destination, state] = roots([&args.tree, &args.destination, &args.state])?;
    let home = Home::at(&state);
    let request = PushRequest {
        tree: tree.clone(),
        target: Target::Dir(destination.clone()),
        name: None,
        force: false,
        interactive: false,
    };

    loop {
        // Keep the pre-push sample so an edit during capture schedules another push.
        roots([&tree, &destination, &state])?;
        let mut previous = sample(&tree)?;
        let report = push(&home, &request)?;
        writeln!(
            io::stdout(),
            "{} {}/{} objects sent",
            report.snapshot,
            report.counters.objects_sent,
            report.counters.objects_needed
        )?;
        let start = Instant::now();
        let mut dirty = false;
        while start.elapsed() < PERIOD {
            std::thread::sleep(Duration::from_secs(1));
            let current = match sample(&tree) {
                Ok(current) => current,
                // An editor can rename a file between read_dir and metadata.
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    dirty = true;
                    continue;
                }
                Err(e) => return Err(e.into()),
            };
            if current != previous {
                previous = current;
                dirty = true;
            } else if dirty {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_overlap_in_both_directions() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let child = root.join("child");
        let other = root.join("other");
        fs::create_dir(&child)?;
        fs::create_dir(&other)?;
        assert!(roots([root, &child, &other]).is_err());
        assert!(roots([&child, &other, root]).is_err());
        assert!(roots([&child, &other, &other]).is_err());
        Ok(())
    }

    #[test]
    fn bounds_poll_work() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        for i in 0..=LIMIT {
            fs::write(tmp.path().join(i.to_string()), [])?;
        }
        assert_eq!(sample(tmp.path())?.len(), LIMIT);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn ignores_git_and_link_targets_but_detects_edits() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let tree = tmp.path().join("tree");
        fs::create_dir_all(tree.join(".git"))?;
        let link = tree.join("loop");
        std::os::unix::fs::symlink(&tree, &link)?;
        let before = sample(&tree)?;
        assert_eq!(before.len(), 1);
        assert!(roots([&link, &tree, tmp.path()]).is_err());
        fs::write(tree.join(".git/index"), "noise")?;
        assert_eq!(sample(&tree)?, before);
        fs::write(tree.join("work"), "work")?;
        assert_ne!(sample(&tree)?, before);
        Ok(())
    }
}
