//! Read-only plain workspace comparisons shared by the daemon and legacy preview reader.

use serde::{Deserialize, Serialize};

use crate::snapshot::{CarryState, Remake, SnapshotManifest};

/// Maximum combined excerpt size across all jobs in one CLI comparison.
pub const EDIT_BUDGET: usize = 1024 * 1024;

/// Metadata visible in a plain diff. Modification times are deliberately ignored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Version {
    /// File, directory or symbolic link.
    pub kind: String,
    /// The low nine Unix permission bits.
    pub mode: u32,
    /// Whole-file or symlink target digest, absent for directories.
    pub blake3: Option<String>,
}

/// A single changed path in workspace order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Change {
    /// Path relative to the workspace root.
    pub path: String,
    /// Original state, absent for additions.
    pub before: Option<Version>,
    /// Result state, absent for deletions.
    pub after: Option<Version>,
    /// Optional bounded excerpt for a text edit.
    pub edit: Option<Edit>,
}

/// One contiguous changed span, with original line endings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Edit {
    /// One-based first changed line.
    pub line: usize,
    /// Text removed from the target.
    pub removed: String,
    /// Text added by the child.
    pub added: String,
}

impl Edit {
    /// Size deducted from the shared batch budget.
    pub fn bytes(&self) -> usize {
        self.removed.len() + self.added.len()
    }
}

/// How many left out folders one result names; [`LeftOut::total`] counts all.
pub const LEFT_OUT_LIMIT: usize = 32;

/// Cache folders a result names but does not hold. They are not deletions.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeftOut {
    /// How many there are, also past [`LEFT_OUT_LIMIT`].
    pub total: usize,
    /// The first ones, those that can be made again before the excluded ones.
    pub folders: Vec<LeftOutFolder>,
}

/// One folder and why its bytes are not in the result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeftOutFolder {
    /// Path relative to the workspace root.
    pub path: String,
    /// `setup` or `next_build`: what makes it again. `excluded`:
    /// `.fabricignore` or a secret rule kept all of it out.
    pub reason: String,
}

impl LeftOut {
    /// Reads the rows a capture recorded. Nothing looks at the disk.
    pub fn of(result: &SnapshotManifest) -> Self {
        let mut rows: Vec<_> = result
            .caches
            .iter()
            .filter(|cache| cache.carry == CarryState::NotCarried)
            .collect();
        rows.sort_by_key(|cache| cache.remake == Remake::Nothing);
        Self {
            total: rows.len(),
            folders: rows
                .into_iter()
                .take(LEFT_OUT_LIMIT)
                .map(|cache| LeftOutFolder {
                    path: cache.path.as_str().to_owned(),
                    reason: match cache.remake {
                        Remake::Setup { .. } => "setup",
                        Remake::NextBuild => "next_build",
                        Remake::Nothing => "excluded",
                    }
                    .to_owned(),
                })
                .collect(),
        }
    }

    /// Whether the result holds every folder it names.
    pub fn is_empty(&self) -> bool {
        self.total == 0
    }
}

/// Compare text in linear time, retaining one span only when it fits.
pub fn edit(left: &str, right: &str, budget: &mut usize) -> Option<Edit> {
    if *budget == 0 || left == right {
        return None;
    }
    let mut a: Vec<_> = left.split_inclusive('\n').collect();
    let mut b: Vec<_> = right.split_inclusive('\n').collect();
    let shared = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    while a.len() > shared && b.len() > shared && a.last() == b.last() {
        a.pop();
        b.pop();
    }
    let span = Edit {
        line: shared + 1,
        removed: a[shared..].concat(),
        added: b[shared..].concat(),
    };
    if span.bytes() > (*budget).min(16 * 1024) {
        return None;
    }
    *budget -= span.bytes();
    Some(span)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn excerpts_debit_only_returned_utf8_bytes() {
        let mut budget = 4;
        assert!(edit("same", "same", &mut budget).is_none());
        assert!(edit("", "larger", &mut budget).is_none());
        let span = edit("a\r\nx\nz", "a\r\ny\nz", &mut budget).unwrap();
        assert_eq!(
            (span.line, span.removed.as_str(), span.added.as_str()),
            (2, "x\n", "y\n")
        );
        assert_eq!(budget, 0);
        assert!(edit("", "x", &mut budget).is_none());
        let mut budget = EDIT_BUDGET;
        assert!(edit("", &"é".repeat(8193), &mut budget).is_none());
        assert_eq!(budget, EDIT_BUDGET);
    }
}
