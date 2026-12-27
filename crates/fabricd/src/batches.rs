//! The batches of `fabric run`, which the command line keeps as files next
//! to the journal: which jobs one command started, and from what.
//!
//! Invariant: they belong to the list of jobs beside them. A machine that
//! takes over a list gets its batches as well, and those of the list it had
//! before go where that list went.

use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use fabric_core::id::ChunkId;
use serde::{Deserialize, Serialize};

/// The most bytes of batches that travel. The oldest stay behind.
const MAX_PACKED: usize = 32 * 1024 * 1024;

pub(crate) fn dir(root: &Path) -> PathBuf {
    root.join("batches")
}

/// One batch, on one line of JSON.
#[derive(Serialize, Deserialize)]
struct Packed {
    batch: String,
    index: String,
}

/// When a batch was written last: every write is a rename in the directory.
pub(crate) fn changed(dir: &Path) -> Option<SystemTime> {
    std::fs::metadata(dir).and_then(|meta| meta.modified()).ok()
}

/// Whether `name` is the name of a batch. Its lock and a write under way
/// lie beside it.
fn is_batch(name: &str) -> bool {
    name.parse::<ChunkId>()
        .is_ok_and(|id| id.to_string() == name)
}

/// Every batch in `dir`, the oldest first, so that a new one leaves the
/// bytes before it as they were.
pub(crate) fn pack(dir: &Path) -> io::Result<Vec<u8>> {
    let mut found = Vec::new();
    for entry in entries(dir)? {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        // One that goes away or is no text is none.
        let Ok(index) = std::fs::read_to_string(&path) else {
            continue;
        };
        let written = entry.metadata()?.modified()?;
        let mut line = serde_json::to_vec(&Packed { batch: name, index })?;
        line.push(b'\n');
        found.push((written, line));
    }
    found.sort();
    let mut room = MAX_PACKED;
    let fits = found.iter().rev().take_while(|(_, line)| {
        let fits = line.len() <= room;
        room = room.saturating_sub(line.len());
        fits
    });
    let left_out = found.len() - fits.count();
    Ok(found
        .into_iter()
        .skip(left_out)
        .flat_map(|(_, line)| line)
        .collect())
}

fn entries(dir: &Path) -> io::Result<Vec<std::fs::DirEntry>> {
    let all = match std::fs::read_dir(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        all => all?.collect::<io::Result<Vec<_>>>()?,
    };
    Ok(all
        .into_iter()
        .filter(|entry| {
            entry.file_name().to_str().is_some_and(is_batch)
                && entry.file_type().is_ok_and(|kind| kind.is_file())
        })
        .collect())
}

/// Makes `packed` the batches in `dir`. What is there and not in `packed`
/// goes to `aside`. After a crash it is done again from the start.
pub(crate) fn replace(dir: &Path, packed: &[u8], aside: &Path) -> io::Result<()> {
    let mut batches = Vec::new();
    for line in packed.split(|byte| *byte == b'\n') {
        if line.is_empty() {
            continue;
        }
        let one: Packed = serde_json::from_slice(line)?;
        if !is_batch(&one.batch) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "a batch in the copy has a name that is none",
            ));
        }
        batches.push(one);
    }
    crate::durable::create_private_dir(dir)?;
    for entry in entries(dir)? {
        let name = entry.file_name();
        // The same goals on the same files have one name on every machine,
        // and each machine's names other jobs.
        let same = batches.iter().position(|one| {
            *one.batch == *name
                && std::fs::read(entry.path()).is_ok_and(|index| index == one.index.as_bytes())
        });
        if let Some(at) = same {
            batches.swap_remove(at);
        } else {
            crate::durable::create_private_dir(aside)?;
            std::fs::rename(entry.path(), aside.join(name))?;
        }
    }
    for one in &batches {
        crate::durable::write_atomic(&dir.join(&one.batch), one.index.as_bytes())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batches_go_with_their_list_and_those_before_are_kept() {
        let root = tempfile::tempdir().unwrap();
        let (from, to) = (root.path().join("from"), root.path().join("to"));
        let aside = root.path().join("aside");
        let name = |text: &[u8]| ChunkId::of(text).to_string();
        for dir in [&from, &to] {
            std::fs::create_dir(dir).unwrap();
        }
        std::fs::write(from.join(name(b"one")), "{\n\"jobs\": []}").unwrap();
        std::fs::write(from.join(format!("{}.lock", name(b"one"))), "").unwrap();
        std::fs::write(from.join(name(b"both")), "theirs").unwrap();
        std::fs::write(to.join(name(b"both")), "ours").unwrap();
        std::fs::write(to.join(name(b"own")), "ours").unwrap();

        let packed = pack(&from).unwrap();
        for _ in 0..2 {
            replace(&to, &packed, &aside).unwrap();
            assert_eq!(entries(&to).unwrap().len(), 2);
            let read = |text: &[u8]| std::fs::read_to_string(to.join(name(text))).unwrap();
            assert_eq!(read(b"one"), "{\n\"jobs\": []}");
            assert_eq!(read(b"both"), "theirs");
            for before in [&b"own"[..], b"both"] {
                let kept = std::fs::read_to_string(aside.join(name(before)));
                assert_eq!(kept.unwrap(), "ours");
            }
        }
    }

    #[test]
    fn a_batch_with_a_path_for_a_name_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let packed = br#"{"batch":"../../escaped","index":""}"#;
        assert!(replace(&root.path().join("to"), packed, root.path()).is_err());
        assert!(!root.path().join("escaped").exists());
    }
}
