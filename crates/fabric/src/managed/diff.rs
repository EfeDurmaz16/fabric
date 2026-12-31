//! Compare independent, acknowledged snapshots without approving a result.
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::process::ExitCode;

use anyhow::{Context, Result, bail, ensure};
use fabric_client::Client;
use fabric_client::api::{
    EvidenceRecord, MAX_REVIEW_BATCH, ManagedConsumerSelection, ManagedJob,
    ManagedReviewApprovalPreview, ManagedReviewFormat, ManagedReviewPreviewRequest, Op, Reply,
    Request,
};
use fabric_core::id::{ChunkId, JobId, SnapshotId};
use fabric_core::managed::GrantToken;
pub(super) use fabric_core::managed::review_diff::Version;
use fabric_core::managed::review_diff::{Change, EDIT_BUDGET, LeftOut, edit};
use fabric_store::capture::LARGE_UNTRACKED_LIMIT;
use serde::Serialize;
use serde_json::json;

use crate::{Refused, contract, next};

#[derive(Debug, clap::Args)]
pub(crate) struct Args {
    /// Local batch ID from fabric run.
    batch: String,
}

// Use the event sequence, never a runner clock. Do not substitute an older
// acknowledged snapshot when the newest capture is still being verified.
fn select(
    job: &ManagedJob,
    evidence: &[EvidenceRecord],
    base: SnapshotId,
) -> Result<Option<ManagedReviewPreviewRequest>> {
    let mut primary = job.attempts.iter().filter(|a| a.task == job.primary_task);
    let Some(last) = primary.next_back() else {
        return Ok(None);
    };
    if last.generation != job.generation || last.status != "succeeded" || job.state == "cancelled" {
        return Ok(None);
    }
    let Some(capture) = evidence
        .iter()
        .rev()
        .find(|row| row.attempt == Some(last.attempt) && row.kind == "checkpoint")
    else {
        return Ok(None);
    };
    let acknowledged = |attempt, snapshot: SnapshotId| {
        evidence.iter().rev().find(|row| {
            row.kind == "checkpoint_ack"
                && row.attempt == Some(attempt)
                && row.reference == snapshot.to_string()
        })
    };
    let result: SnapshotId = capture.reference.parse()?;
    let token = GrantToken {
        job: job.job,
        attempt: last.attempt,
        generation: last.generation,
    };
    if capture.digest.as_deref() != Some(token.output_digest(result).to_string().as_str())
        || !acknowledged(last.attempt, result)
            .is_some_and(|ack| ack.seq > capture.seq && ack.digest == capture.digest)
    {
        return Ok(None);
    }
    let initial = last
        .initial_checkpoint
        .context("missing initial checkpoint")?;
    // On recovery the preview API checks the latest grant against its own
    // initial snapshot. Trace each earlier handoff to the original goal input.
    let mut from = initial;
    let mut generation = last.generation;
    for old in primary.rev() {
        if from == base {
            break;
        }
        ensure!(
            old.status == "superseded"
                && old.generation < generation
                && acknowledged(old.attempt, from).is_some(),
            "unverified checkpoint ancestry"
        );
        generation = old.generation;
        from = old
            .initial_checkpoint
            .context("missing earlier checkpoint")?;
    }
    ensure!(from == base, "unexpected batch base");
    Ok(Some(ManagedReviewPreviewRequest {
        base: initial,
        target: base,
        input: ManagedConsumerSelection {
            job: job.job,
            attempt: last.attempt,
            generation: last.generation,
            result,
        },
    }))
}

type Tree = BTreeMap<String, Version>;

pub(super) fn file_bytes(path: &Path) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    fs::File::options()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW)
        .open(path)?
        .take(LARGE_UNTRACKED_LIMIT + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= LARGE_UNTRACKED_LIMIT,
        "review file exceeds 64 MiB"
    );
    Ok(bytes)
}

pub(super) fn tree(root: &Path) -> Result<Tree> {
    ensure!(root.symlink_metadata()?.is_dir(), "invalid review root");
    let mut paths = Tree::new();
    let mut dirs = vec![root.to_owned()];
    while let Some(dir) = dirs.pop() {
        for item in fs::read_dir(dir)? {
            let path = item?.path();
            let meta = path.symlink_metadata()?;
            let name = path
                .strip_prefix(root)?
                .to_str()
                .context("expected UTF-8 path")?;
            let (kind, digest) = if meta.is_dir() {
                dirs.push(path.clone());
                ("directory", None)
            } else if meta.is_symlink() {
                (
                    "symlink",
                    Some(ChunkId::of(
                        fs::read_link(&path)?.as_os_str().as_encoded_bytes(),
                    )),
                )
            } else {
                ensure!(meta.is_file(), "invalid review entry");
                ("file", Some(ChunkId::of(&file_bytes(&path)?)))
            };
            paths.insert(
                name.to_owned(),
                Version {
                    kind: kind.to_owned(),
                    mode: meta.permissions().mode() & 0o777,
                    blake3: digest.map(|v| v.to_string()),
                },
            );
        }
    }
    Ok(paths)
}

// Compare one contiguous span. This keeps the worst case linear in file size.
// No editor, external diff driver, or executable from a checkout runs here.
fn excerpt(root: &Path, name: &str, entry: Option<&Version>) -> Result<Option<String>> {
    let Some(entry) = entry else {
        return Ok(Some(String::new()));
    };
    if entry.kind != "file" || root.join(name).symlink_metadata()?.len() > 128 * 1024 {
        return Ok(None);
    }
    let bytes = file_bytes(&root.join(name))?;
    ensure!(
        Some(ChunkId::of(&bytes).to_string()) == entry.blake3,
        "review changed"
    );
    Ok(String::from_utf8(bytes)
        .ok()
        .filter(|text| !text.contains('\0')))
}

fn changes(root: &Path, budget: &mut usize) -> Result<Vec<Change>> {
    let target = root.join("target");
    let child = root.join("child");
    let mut original = tree(&target)?;
    let mut revised = tree(&child)?;
    let names = original
        .keys()
        .chain(revised.keys())
        .cloned()
        .collect::<BTreeSet<_>>();
    let mut result = Vec::new();
    for path in names {
        let before = original.remove(&path);
        let after = revised.remove(&path);
        if before == after {
            continue;
        }
        let edit = if *budget > 0
            && let Some(left) = excerpt(&target, &path, before.as_ref())?
            && let Some(right) = excerpt(&child, &path, after.as_ref())?
        {
            edit(&left, &right, budget)
        } else {
            None
        };
        result.push(Change {
            path,
            before,
            after,
            edit,
        });
    }
    Ok(result)
}

type Compared = (Vec<Change>, LeftOut);

// Older daemons can only materialize reviews. Never retry a refused or
// corrupt selection via the legacy operation.
async fn compare(
    client: &Client,
    expected: ManagedReviewPreviewRequest,
    budget: &mut usize,
) -> Result<Compared> {
    let mut folders = LeftOut::default();
    let request = Request::ManagedReviewDiff {
        request: Box::new(expected),
        edit_budget: u32::try_from(*budget)?,
    };
    match client.call(&request, |_| {}).await {
        Ok(Reply::ManagedReviewDiff {
            selection,
            changes,
            left_out,
        }) => {
            ensure!(selection == expected.into(), "review selection changed");
            if let Some(rows) = changes {
                debit_excerpts(&rows, budget)?;
                return Ok((rows, left_out));
            }
            folders = left_out;
        }
        Err(fabric_client::ClientError::Unsupported {
            op: Op::ManagedReviewDiff,
        }) => {}
        Err(error) => return Err(Refused::from_client(error)),
        Ok(_) => bail!("review diff reply missing"),
    }
    let rows = with_preview(client, expected, |root| changes(root, budget)).await?;
    Ok((rows, folders))
}

fn debit_excerpts(rows: &[Change], budget: &mut usize) -> Result<()> {
    for span in rows.iter().filter_map(|row| row.edit.as_ref()) {
        *budget = budget
            .checked_sub(span.bytes())
            .context("review exceeded excerpt budget")?;
    }
    Ok(())
}

// Even an explicit fallback must echo the exact selections in order. A
// refusal, truncated response or a stale selection aborts the entire diff.
fn batch_reply(
    expected: &[(usize, ManagedReviewPreviewRequest)],
    reply: Result<Reply, fabric_client::ClientError>,
    budget: &mut usize,
) -> Result<Option<Vec<Compared>>> {
    match reply {
        Ok(Reply::ManagedReviewBatchDiff {
            selections,
            changes,
            mut left_out,
        }) => {
            ensure!(
                selections.into_iter().eq(expected
                    .iter()
                    .map(|(_, r)| ManagedReviewApprovalPreview::from(*r))),
                "review selections changed"
            );
            let Some(groups) = changes else {
                return Ok(None);
            };
            if left_out.is_empty() {
                left_out.resize_with(expected.len(), LeftOut::default);
            }
            ensure!(
                groups.len() == expected.len() && left_out.len() == expected.len(),
                "review result count changed"
            );
            for group in &groups {
                debit_excerpts(group, budget)?;
            }
            Ok(Some(groups.into_iter().zip(left_out).collect()))
        }
        Err(fabric_client::ClientError::Unsupported {
            op: Op::ManagedReviewBatchDiff,
        }) => Ok(None),
        Err(error) => Err(Refused::from_client(error)),
        Ok(_) => bail!("batch review diff reply missing"),
    }
}

// The index belongs to the original batch, including unfinished jobs.
async fn compare_group(
    client: &Client,
    group: &[(usize, ManagedReviewPreviewRequest)],
    rows: &mut [Alternative],
    budget: &mut usize,
) -> Result<()> {
    if group.len() > 1 {
        let request = Request::ManagedReviewBatchDiff {
            requests: group.iter().map(|(_, r)| *r).collect(),
            edit_budget: u32::try_from(*budget)?,
        };
        let reply = client.call(&request, |_| {}).await;
        if let Some(changes) = batch_reply(group, reply, budget)? {
            for ((index, _), compared) in group.iter().zip(changes) {
                (rows[*index].changes, rows[*index].left_out) = compared;
            }
            return Ok(());
        }
    }
    for &(index, expected) in group {
        (rows[index].changes, rows[index].left_out) = compare(client, expected, budget).await?;
    }
    Ok(())
}

pub(super) async fn selection(
    client: &Client,
    id: JobId,
    base: SnapshotId,
    batch: &str,
    index: usize,
) -> Result<Option<ManagedReviewPreviewRequest>> {
    let report = client
        .inspect(id, None)
        .await
        .map_err(Refused::from_client)?;
    ensure!(report.inspection.job.job == id, "incorrect job returned");
    let key = format!("direct-fleet-v1:{batch}:{index}");
    ensure!(
        report
            .operations
            .iter()
            .any(|operation| operation.operation_key == key && operation.kind == "create_job"),
        "cannot verify this job belongs to the batch"
    );
    select(&report.inspection.job, &report.evidence, base)
}

pub(super) async fn with_preview<T>(
    client: &Client,
    expected: ManagedReviewPreviewRequest,
    read: impl FnOnce(&Path) -> Result<T>,
) -> Result<T> {
    let parent = crate::state_dir(&crate::home()?)?.root().canonicalize()?;
    let request = Request::ManagedReviewPreview(Box::new(expected));
    let Reply::ManagedReviewPreview(reply) = client
        .call(&request, |_| {})
        .await
        .map_err(Refused::from_client)?
    else {
        bail!("review reply missing");
    };
    let root = reply.directory.as_path();
    // Delete only a fresh review directory inside this authority's private state.
    let ext = match reply.format {
        ManagedReviewFormat::Plain => "review",
        ManagedReviewFormat::Git => "git-review",
    };
    let stem = root
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    let mut parts = stem.split('-');
    ensure!(
        (0..3).all(|_| parts
            .next()
            .is_some_and(|value| value.parse::<u64>().is_ok()))
            && parts.next().is_none()
            && root.parent() == Some(parent.as_path())
            && root.extension().is_some_and(|v| v == ext)
            && root.symlink_metadata()?.is_dir()
            && root.canonicalize()? == root,
        "invalid review directory"
    );
    ensure!(
        reply.input == expected.input.into()
            && reply.base == expected.base
            && reply.target == expected.target,
        "review selection changed"
    );
    let result = match reply.format {
        ManagedReviewFormat::Plain => read(root),
        ManagedReviewFormat::Git => Err(anyhow::anyhow!(
            "use managed review-preview for native Git checkpoints"
        )),
    };
    fabric_store::restore::open_up(root)?;
    fs::remove_dir_all(root)?;
    result
}

// Each scoped job starts from its own projection, even on retry. Only
// unscoped batches may fall back to the full source for ancestry checks.
#[derive(Eq, PartialEq)]
pub(super) struct Sources {
    base: SnapshotId,
    scopes: Option<super::batch::JobScopes>,
}

impl Sources {
    pub(super) fn load(batch: &str, count: usize) -> Result<Self> {
        let base = super::fleet::batch_base(batch)?;
        let scopes = super::batch::batch_scopes(batch)?;
        ensure!(
            scopes.as_ref().is_none_or(|rows| rows.len() == count),
            "goal scope count differs from batch"
        );
        Ok(Self { base, scopes })
    }

    pub(super) fn scoped(&self) -> bool {
        self.scopes.is_some()
    }

    pub(super) fn goal(&self, index: usize) -> Result<(SnapshotId, Option<&[String]>)> {
        let Some(rows) = &self.scopes else {
            return Ok((self.base, None));
        };
        let (base, names) = rows.get(index).context("missing goal scope")?;
        ensure!(!names.is_empty(), "empty goal scope");
        Ok((*base, Some(names)))
    }
}

#[derive(Serialize)]
struct Alternative {
    base: SnapshotId,
    job: String,
    input: Option<ManagedConsumerSelection>,
    changes: Vec<Change>,
    #[serde(skip_serializing_if = "LeftOut::is_empty")]
    left_out: LeftOut,
}

fn describe(version: Option<&Version>, compact: bool) -> String {
    let Some(v) = version else {
        return "absent".to_owned();
    };
    let hash = v.blake3.as_deref().unwrap_or("");
    if compact {
        format!("{} {:03o} {hash:.10}", v.kind, v.mode)
    } else {
        format!("{} {:03o} {hash}", v.kind, v.mode)
    }
}

// Say that these are no deletions. The job wrote the paths, so escape them.
fn render_left_out(out: &mut impl Write, start: &str, left_out: &LeftOut) -> Result<()> {
    for folder in &left_out.folders {
        write!(out, "{start}left out, not deleted: {:?}", folder.path)?;
        match folder.reason.as_str() {
            "setup" => writeln!(out, " (an install makes it again)")?,
            "next_build" => writeln!(out, " (the next build makes it again)")?,
            "excluded" => writeln!(out, " (excluded by .fabricignore or a secret rule)")?,
            other => writeln!(out, " ({})", other.escape_debug())?,
        }
    }
    let more = left_out.total.saturating_sub(left_out.folders.len());
    if more > 0 {
        writeln!(out, "{start}left out, not deleted: {more} more")?;
    }
    Ok(())
}

fn render(
    out: &mut impl Write,
    base: SnapshotId,
    rows: &[Alternative],
    overlaps: &[&str],
    compact: bool,
) -> Result<()> {
    let snapshot = |id: SnapshotId| {
        let mut value = id.to_string();
        if compact {
            value.truncate(10);
        }
        value
    };
    writeln!(out, "Base {}", snapshot(base))?;
    for (index, row) in rows.iter().enumerate() {
        if row.base != base {
            writeln!(out, "[{index}] scoped base {}", snapshot(row.base))?;
        }
        let Some(input) = row.input else {
            writeln!(out, "[{index}] {} no verified output yet", row.job)?;
            continue;
        };
        if !compact || row.changes.is_empty() {
            writeln!(
                out,
                "[{index}] {} checkpoint {}",
                row.job,
                snapshot(input.result)
            )?;
        }
        for change in &row.changes {
            let before = change.before.as_ref();
            let after = change.after.as_ref();
            if compact {
                write!(out, "[{index}] {:?}", change.path)?;
                if let Some(edit) = &change.edit {
                    write!(out, ":{}", edit.line)?;
                }
                writeln!(out, "  checkpoint {}", snapshot(input.result))?;
            }
            // Only elide metadata when the text itself explains the entire change.
            let text_only = change.edit.is_some()
                && before
                    .zip(after)
                    .is_some_and(|(a, b)| a.kind == b.kind && a.mode == b.mode);
            if !compact || !text_only {
                if !compact {
                    write!(out, "  {:?}", change.path)?;
                }
                writeln!(
                    out,
                    " {} -> {}",
                    describe(before, compact),
                    describe(after, compact)
                )?;
            }
            if let Some(edit) = &change.edit {
                if !compact {
                    writeln!(out, "  line {}", edit.line)?;
                }
                for (sign, text) in [('-', &edit.removed), ('+', &edit.added)] {
                    for line in text.lines() {
                        if compact {
                            // Keep shell quotes readable while escaping terminal controls.
                            let escaped = line
                                .escape_debug()
                                .to_string()
                                .replace("\\'", "'")
                                .replace("\\\"", "\"");
                            writeln!(out, "{sign} {escaped}")?;
                        } else {
                            writeln!(out, "  {sign} {}", line.escape_debug())?;
                        }
                    }
                }
            }
        }
        let start = if compact {
            format!("[{index}] ")
        } else {
            "  ".to_owned()
        };
        render_left_out(out, &start, &row.left_out)?;
    }
    for name in overlaps {
        writeln!(out, "Changed by multiple jobs: {name:?}")?;
    }
    Ok(())
}

pub(super) fn confirm(
    restored: ManagedConsumerSelection,
    current: Option<ManagedReviewPreviewRequest>,
) -> Result<()> {
    ensure!(
        current.map(|r| r.input) == Some(restored),
        "output changed while comparing jobs, run diff again"
    );
    Ok(())
}

// Each inspection opens a separate local connection. Overlap four reads
// while retaining the batch index and reporting errors in submission order.
async fn selections(
    client: &Client,
    batch: &str,
    jobs: &[(usize, JobId, SnapshotId)],
) -> Result<Vec<Option<ManagedReviewPreviewRequest>>> {
    let mut results = Vec::with_capacity(jobs.len());
    for group in jobs.chunks(4) {
        let read = |offset: usize| async move {
            match group.get(offset) {
                Some(&(index, job, base)) => selection(client, job, base, batch, index).await,
                None => Ok(None),
            }
        };
        let (a, b, c, d) = tokio::join!(read(0), read(1), read(2), read(3));
        for result in [a, b, c, d].into_iter().take(group.len()) {
            results.push(result?);
        }
    }
    Ok(results)
}

pub(crate) async fn run(client: &Client, mut args: Args, run: &contract::Run) -> Result<ExitCode> {
    args.batch = super::batch::resolve_id(&args.batch)?;
    client.node_id(|_| {}).await.map_err(Refused::from_client)?;
    let jobs = super::fleet::batch_jobs(&args.batch)?;
    let sources = Sources::load(&args.batch, jobs.len())?;
    let base = sources.base;
    let mut rows = Vec::new();
    let mut selected = Vec::new();
    let lookups = jobs
        .iter()
        .enumerate()
        .map(|(index, job)| Ok((index, job.parse()?, sources.goal(index)?.0)))
        .collect::<Result<Vec<_>>>()?;
    let requests = selections(client, &args.batch, &lookups).await?;
    for ((index, _, goal_base), (job, request)) in
        lookups.into_iter().zip(jobs.into_iter().zip(requests))
    {
        if let Some(expected) = request {
            selected.push((index, expected));
        }
        rows.push(Alternative {
            base: goal_base,
            job,
            input: request.map(|r| r.input),
            changes: Vec::new(),
            left_out: LeftOut::default(),
        });
    }
    let mut budget = EDIT_BUDGET;
    for group in selected.chunks(MAX_REVIEW_BATCH) {
        compare_group(client, group, &mut rows, &mut budget).await?;
    }
    // An earlier sibling may be superseded while a later one is restored.
    let recheck: Vec<_> = selected
        .iter()
        .map(|&(index, request)| (index, request.input.job, request.target))
        .collect();
    let current = selections(client, &args.batch, &recheck).await?;
    for ((_, request), now) in selected.iter().zip(current) {
        confirm(request.input, now)?;
    }
    let mut counts = BTreeMap::new();
    for row in &rows {
        for change in &row.changes {
            *counts.entry(change.path.as_str()).or_insert(0usize) += 1;
        }
    }
    let overlaps: Vec<_> = counts
        .into_iter()
        .filter_map(|(name, count)| (count > 1).then_some(name))
        .collect();
    let changed: Vec<_> = rows.iter().filter(|row| !row.changes.is_empty()).collect();
    let selection = if changed.len() == rows.len() {
        "--all".to_owned()
    } else {
        let jobs = changed.iter().map(|row| format!("--job {}", row.job));
        jobs.collect::<Vec<_>>().join(" ")
    };
    // With no edit there is nothing to accept.
    let next = |batch: &str| (!changed.is_empty()).then(|| next::preview_patch(batch, &selection));
    if run.modes.json {
        let doc = json!({
            "batch":args.batch, "base":base.to_string(), "alternatives":rows, "overlaps":overlaps,
        });
        next::print_document(run, doc, next(&args.batch).as_ref())?;
    } else {
        render(
            &mut std::io::stdout().lock(),
            base,
            &rows,
            &overlaps,
            run.modes.stdout_tty,
        )?;
        if let Some(next) = next(&super::batch::shown(&args.batch, run.modes)) {
            next::note(run, &next)?;
        }
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use fabric_core::managed::review_diff::{Edit, LeftOutFolder};
    use fabric_core::managed::{AttemptId, Generation, TaskId};

    #[test]
    fn terminal_groups_text_by_job_but_preserves_mode_changes_and_control_escaping() -> Result<()> {
        let base = SnapshotId::from_bytes([1; 32]);
        let job = JobId::from_bytes([2; 16]);
        let result = SnapshotId::from_bytes([3; 32]);
        let version = |mode, byte| {
            Some(Version {
                kind: "file".into(),
                mode,
                blake3: Some(ChunkId::of(&[byte]).to_string()),
            })
        };
        let mut rows = [Alternative {
            base,
            job: job.to_string(),
            input: Some(ManagedConsumerSelection {
                job,
                attempt: AttemptId::from_bytes([4; 16]),
                generation: Generation::new(1).unwrap(),
                result,
            }),
            changes: vec![Change {
                path: "doc.md".into(),
                before: version(0o644, 1),
                after: version(0o644, 2),
                edit: Some(Edit {
                    line: 3,
                    removed: "old\n".into(),
                    added: "run 'example' \"hello\"\n\x1b[2J\n".into(),
                }),
            }],
            left_out: LeftOut::default(),
        }];
        let show = |rows: &[Alternative], compact| -> Result<String> {
            let mut bytes = Vec::new();
            render(&mut bytes, base, rows, &["doc.md"], compact)?;
            Ok(String::from_utf8(bytes)?)
        };
        let tty = show(&rows, true)?;
        assert!(
            tty.contains(
                "[0] \"doc.md\":3  checkpoint 0303030303\n- old\n+ run 'example' \"hello\""
            )
        );
        assert!(!tty.contains("file 644") && !tty.contains('\x1b'));
        assert!(tty.contains("Changed by multiple jobs: \"doc.md\""));
        let piped = show(&rows, false)?;
        assert!(piped.contains(&format!("[0] {job} checkpoint {result}")));
        assert!(piped.contains(&format!("file 644 {}", ChunkId::of(&[1]))));
        assert!(piped.contains("  line 3\n  - old\n  + run \\'example\\'"));
        rows[0].changes[0].after = version(0o755, 2);
        let mode = show(&rows, true)?;
        assert!(mode.contains("file 644") && mode.contains("-> file 755"));
        Ok(())
    }

    #[test]
    fn left_out_folders_are_named_apart_from_the_changes() -> Result<()> {
        let base = SnapshotId::from_bytes([1; 32]);
        let job = JobId::from_bytes([2; 16]);
        let mut row = Alternative {
            base,
            job: job.to_string(),
            input: Some(ManagedConsumerSelection {
                job,
                attempt: AttemptId::from_bytes([4; 16]),
                generation: Generation::FIRST,
                result: SnapshotId::from_bytes([3; 32]),
            }),
            changes: Vec::new(),
            left_out: LeftOut::default(),
        };
        let show = |row: &Alternative, compact| -> Result<String> {
            let mut bytes = Vec::new();
            render(&mut bytes, base, std::slice::from_ref(row), &[], compact)?;
            Ok(String::from_utf8(bytes)?)
        };
        let (tty, piped) = (show(&row, true)?, show(&row, false)?);
        assert_eq!(tty.lines().count(), 2);
        assert_eq!(piped.lines().count(), 2);
        assert!(serde_json::to_value(&row)?.get("left_out").is_none());

        let folder = |path: &str, reason: &str| LeftOutFolder {
            path: path.into(),
            reason: reason.into(),
        };
        row.left_out = LeftOut {
            total: 7,
            folders: vec![
                folder("node_modules", "setup"),
                folder("target", "next_build"),
                folder("a\x1b[2J/.cache", "excluded"),
                folder("later", "new\x1breason"),
            ],
        };
        let lines = [
            r#"left out, not deleted: "node_modules" (an install makes it again)"#,
            r#"left out, not deleted: "target" (the next build makes it again)"#,
            r#"left out, not deleted: "a\u{1b}[2J/.cache" (excluded by .fabricignore or a secret rule)"#,
            r#"left out, not deleted: "later" (new\u{1b}reason)"#,
            "left out, not deleted: 3 more",
        ];
        for (old, compact, start) in [(tty, true, "[0] "), (piped, false, "  ")] {
            let added = lines.map(|line| format!("{start}{line}\n")).concat();
            assert_eq!(show(&row, compact)?, old + &added);
        }
        assert_eq!(
            serde_json::to_value(&row)?["left_out"]["folders"][0],
            json!({"path":"node_modules","reason":"setup"})
        );
        Ok(())
    }

    #[test]
    fn batch_replies_pin_each_selection_and_share_one_budget() -> Result<()> {
        let request = |n| ManagedReviewPreviewRequest {
            base: SnapshotId::from_bytes([1; 32]),
            target: SnapshotId::from_bytes([2; 32]),
            input: ManagedConsumerSelection {
                job: JobId::from_bytes([n; 16]),
                attempt: AttemptId::from_bytes([n; 16]),
                generation: Generation::FIRST,
                result: SnapshotId::from_bytes([n; 32]),
            },
        };
        let (a, b) = (request(3), request(4));
        let selected = [(0, a), (2, b)];
        let selections = vec![a.into(), b.into()];
        let reply = |selections, changes| {
            Ok(Reply::ManagedReviewBatchDiff {
                selections,
                changes,
                left_out: Vec::new(),
            })
        };
        let mut budget = 4;
        for invalid in [
            reply(vec![b.into(), a.into()], None),
            reply(vec![a.into()], None),
            reply(selections.clone(), Some(vec![Vec::new()])),
            Err(fabric_client::ClientError::Unsupported {
                op: Op::ManagedReviewDiff,
            }),
        ] {
            assert!(batch_reply(&selected, invalid, &mut budget).is_err());
        }
        for fallback in [
            reply(selections.clone(), None),
            Err(fabric_client::ClientError::Unsupported {
                op: Op::ManagedReviewBatchDiff,
            }),
        ] {
            assert!(batch_reply(&selected, fallback, &mut budget)?.is_none());
        }
        assert_eq!(budget, 4);
        let mut source_budget = EDIT_BUDGET;
        let change = Change {
            path: "new".into(),
            before: None,
            after: None,
            edit: edit("", "é", &mut source_budget),
        };
        let rows = vec![vec![change]; 2];
        assert_eq!(
            batch_reply(
                &selected,
                reply(selections.clone(), Some(rows.clone())),
                &mut budget
            )?,
            Some(
                rows.iter()
                    .cloned()
                    .map(|r| (r, LeftOut::default()))
                    .collect()
            )
        );
        assert_eq!(budget, 0);
        let named = |count| {
            Ok(Reply::ManagedReviewBatchDiff {
                selections: selections.clone(),
                changes: Some(vec![Vec::new(); 2]),
                left_out: (0..count)
                    .map(|total| LeftOut {
                        total,
                        folders: Vec::new(),
                    })
                    .collect(),
            })
        };
        let groups = batch_reply(&selected, named(2), &mut budget)?.unwrap();
        assert_eq!((groups[0].1.total, groups[1].1.total), (0, 1));
        assert!(batch_reply(&selected, named(1), &mut budget).is_err());
        assert!(batch_reply(&selected, reply(selections, Some(rows)), &mut budget).is_err());
        Ok(())
    }

    #[test]
    fn scoped_goals_do_not_fall_back_to_the_full_batch() -> Result<()> {
        let base = SnapshotId::from_bytes([1; 32]);
        let first = SnapshotId::from_bytes([2; 32]);
        let second = SnapshotId::from_bytes([3; 32]);
        let mut sources = Sources { base, scopes: None };
        assert_eq!(sources.goal(0)?, (base, None));
        sources.scopes = Some(vec![
            (first, vec!["one".into()]),
            (second, vec!["two".into()]),
        ]);
        assert_eq!(sources.goal(0)?.0, first);
        let (id, paths) = sources.goal(1)?;
        assert_eq!(id, second);
        assert_eq!(paths.unwrap(), ["two"]);
        assert!(sources.goal(2).is_err());
        Ok(())
    }

    #[test]
    fn separate_edits_and_binary_hashes() -> Result<()> {
        let root = tempfile::tempdir()?;
        let left = root.path().join("target");
        let right = root.path().join("child");
        fs::create_dir(&left)?;
        fs::create_dir(&right)?;
        fs::write(left.join("file"), "header\nold\nfooter\n")?;
        fs::write(right.join("binary"), [0, 42])?;
        std::os::unix::fs::symlink("/absent", right.join("link"))?;
        let mut budget = 1024;
        for replacement in ["one\n", "two\n"] {
            fs::write(right.join("file"), format!("header\n{replacement}footer\n"))?;
            let rows = changes(root.path(), &mut budget)?;
            assert_eq!(rows.len(), 3);
            assert!(rows[0].edit.is_none());
            assert_eq!(
                rows[0].after.as_ref().unwrap().blake3,
                Some(ChunkId::of(&[0, 42]).to_string())
            );
            let edit = rows[1].edit.as_ref().unwrap();
            assert_eq!(edit.line, 2);
            assert_eq!(edit.removed, "old\n");
            assert_eq!(edit.added, replacement);
            assert_eq!(rows[2].after.as_ref().unwrap().kind, "symlink");
        }
        assert_eq!(
            fs::read_to_string(left.join("file"))?,
            "header\nold\nfooter\n"
        );
        Ok(())
    }

    #[test]
    fn future_clock_old_writer_and_unacknowledged_capture_cannot_win() -> Result<()> {
        let primary = TaskId::from_bytes([1; 16]).to_string();
        let base = SnapshotId::from_bytes([2; 32]);
        let from = SnapshotId::from_bytes([3; 32]);
        let output = SnapshotId::from_bytes([4; 32]);
        let old = AttemptId::from_bytes([5; 16]);
        let current = AttemptId::from_bytes([6; 16]);
        let mut job: ManagedJob = serde_json::from_value(json!({
            "job":JobId::from_bytes([7;16]).to_string(),"revision":"7","generation":"2",
            "state":"active","goal":"private","harness":{"kind":"codex"},
            "primary_task":primary,"tasks":[],
            "attempts":[
                {"attempt":old.to_string(),"task":primary,"generation":"1","status":"superseded","initial_checkpoint":base.to_string()},
                {"attempt":current.to_string(),"task":primary,"generation":"2","status":"succeeded","initial_checkpoint":from.to_string()}
            ]
        }))?;
        let event = |seq, kind: &str, attempt, result: SnapshotId| EvidenceRecord {
            seq,
            kind: kind.to_owned(),
            attempt: Some(attempt),
            revision: seq,
            reference: result.to_string(),
            digest: Some(
                GrantToken {
                    job: job.job,
                    attempt,
                    generation: job.generation,
                }
                .output_digest(result)
                .to_string(),
            ),
            at_ms: if attempt == old { u64::MAX } else { 0 },
        };
        let mut rows = vec![
            event(1, "checkpoint_ack", old, from),
            event(2, "checkpoint", current, output),
        ];
        assert!(select(&job, &rows, base)?.is_none());
        rows.push(event(3, "checkpoint_ack", current, output));
        rows.push(event(4, "checkpoint_ack", old, base));
        let mut other_cut = rows.clone();
        for event in &mut other_cut {
            event.digest = Some("a".repeat(64));
        }
        assert!(select(&job, &other_cut, base)?.is_none());
        let selected = select(&job, &rows, base)?.unwrap();
        assert_eq!(selected.input.result, output);
        assert_eq!(selected.input.attempt, current);
        assert_eq!(selected.base, from);
        assert_eq!(selected.target, base);
        assert!(select(&job, &rows, output).is_err());
        job.attempts[0].status = "failed".into();
        assert!(select(&job, &rows, base).is_err());
        job.attempts[0].status = "superseded".into();
        rows.push(event(5, "checkpoint", current, base));
        assert!(select(&job, &rows, base)?.is_none());
        rows.pop();
        // The earlier preview was valid when materialized. Its writer was
        // superseded while the next sibling was being restored.
        confirm(selected.input, select(&job, &rows, base)?)?;
        job.generation = Generation::new(3).unwrap();
        assert!(confirm(selected.input, select(&job, &rows, base)?).is_err());
        Ok(())
    }
}
