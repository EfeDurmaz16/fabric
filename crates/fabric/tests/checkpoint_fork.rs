//! Exercise the offline checkpoint fork through the installed CLI surface.

use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::Command;

use fabric_core::id::{JobId, NodeId};
use fabric_store::capture::{CaptureRequest, UnmeasuredKeys, capture};
use fabric_store::objects::ChunkParams;
use fabric_store::policy::IgnorePolicy;
use fabric_store::store::Store;

#[test]
fn fork_preserves_dirty_git_and_plain_workspaces() -> anyhow::Result<()> {
    for use_git in [false, true] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("source");
        fs::create_dir(&root)?;
        let git = |dir: &Path, args: &[&str]| -> anyhow::Result<Vec<u8>> {
            let out = Command::new("git").args(args).current_dir(dir).output()?;
            anyhow::ensure!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            Ok(out.stdout)
        };
        if use_git {
            git(&root, &["init", "-q"])?;
            fs::write(root.join("tracked"), "base")?;
            git(&root, &["add", "tracked"])?;
            git(
                &root,
                &[
                    "-c",
                    "user.name=Fixture",
                    "-c",
                    "user.email=test@example.org",
                    "-c",
                    "commit.gpgSign=false",
                    "commit",
                    "-qm",
                    "base",
                ],
            )?;
            fs::write(root.join("tracked"), "staged")?;
            git(&root, &["add", "tracked"])?;
            fs::write(root.join("tracked"), "unstaged")?;
        }
        fs::write(root.join("note"), "dirty")?;
        if !use_git {
            fs::create_dir(root.join("sub"))?;
            symlink("sub", root.join("sub-alias"))?;
            symlink("sub-alias/../note", root.join("note-link"))?;
            symlink("not-yet-created", root.join("dangling"))?;
        }
        let store_path = tmp.path().join("store");
        let mut store =
            Store::create(&store_path, ChunkParams::new(65536, 4096, 16384, 65536, 3)?)?;
        let captured = capture(
            &store,
            &CaptureRequest {
                root: &root,
                job_id: JobId::from_bytes([1; 16]),
                created_by: NodeId::from_bytes([2; 32]),
                created_at: 1_760_000_000_000,
                parent: None,
                policy: &IgnorePolicy::default(),
                carry_keys: &UnmeasuredKeys,
                harness_state: None,
                env_spec: None,
                allow_large_untracked: false,
            },
        )?;
        let id = store.publish(&captured.manifest)?;
        drop(store);
        #[cfg(target_os = "linux")]
        check_non_utf8_parent(tmp.path(), id, &store_path)?;
        let out = Command::new(env!("CARGO_BIN_EXE_fabric"))
            .env("FABRIC_HOME", tmp.path().join("state"))
            .args(["--json", "checkpoint-fork", &id.to_string(), "--parent"])
            .arg(tmp.path())
            .arg("--store")
            .arg(&store_path)
            .output()?;
        anyhow::ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.stderr.is_empty());
        let doc: serde_json::Value = serde_json::from_slice(&out.stdout)?;
        assert_eq!(doc["snapshot"], id.to_string());
        let a = Path::new(doc["a"].as_str().unwrap());
        let b = Path::new(doc["b"].as_str().unwrap());
        for fork in [a, b] {
            assert_eq!(fs::read(fork.join("note"))?, b"dirty");
            if !use_git {
                assert_eq!(fs::read(fork.join("note-link"))?, b"dirty");
                assert!(fork.join("dangling").is_symlink());
            }
            if use_git {
                assert_eq!(git(fork, &["show", ":tracked"])?, b"staged");
                assert_eq!(fs::read(fork.join("tracked"))?, b"unstaged");
            }
        }
        fs::write(a.join("note"), "alternative")?;
        assert_eq!(fs::read(b.join("note"))?, b"dirty");
        assert_eq!(fs::read(root.join("note"))?, b"dirty");
    }
    Ok(())
}

// Linux filesystems accept undecodable filename bytes. APFS rejects those
// names at mkdir time, before the CLI can ever receive the test directory.
#[cfg(target_os = "linux")]
fn check_non_utf8_parent(
    tmp: &Path,
    id: fabric_core::id::SnapshotId,
    store_path: &Path,
) -> anyhow::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let invalid = tmp.join(std::ffi::OsStr::from_bytes(b"fork-\xff"));
    fs::create_dir(&invalid)?;
    let invalid_out = Command::new(env!("CARGO_BIN_EXE_fabric"))
        .env("FABRIC_HOME", tmp.join("state"))
        .args(["--json", "checkpoint-fork", &id.to_string(), "--parent"])
        .arg(&invalid)
        .arg("--store")
        .arg(store_path)
        .output()?;
    assert!(!invalid_out.status.success());
    assert!(fs::read_dir(&invalid)?.next().is_none());
    Ok(())
}
