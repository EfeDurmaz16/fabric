//! Exercise SSH negotiation, publication and recovery through the real CLI.
//! The ssh stand-in only selects the server environment and executes serve.

#![allow(
    clippy::unwrap_used,
    reason = "a failed unwrap inside a test is the test failing"
)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use fabric_store::store::{Store, StoreError};
use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_fabric-sync");

struct Pair {
    dir: tempfile::TempDir,
    name: &'static str,
}

impl Pair {
    fn new(name: &'static str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let ssh = dir.path().join("ssh");
        fs::write(
            &ssh,
            r#"#!/bin/sh
set -eu
while [ "$1" != "--" ]; do shift; done
shift 2
unset FABRIC_SYNC_FAULT
export FABRIC_SYNC_INCREMENTAL="$TEST_SERVER_INCREMENTAL"
exec /bin/sh -c "exec $1"
"#,
        )
        .unwrap();
        fs::set_permissions(ssh, fs::Permissions::from_mode(0o700)).unwrap();
        let tree = dir.path().join("source");
        fs::create_dir(&tree).unwrap();
        // Distinct ids and a manifest large enough to benefit from its predecessor.
        for i in 0..128 {
            fs::write(tree.join(format!("file-{i}")), format!("{name}-{i}")).unwrap();
        }
        Self { dir, name }
    }

    fn command(&self, op: &str, tree: &str) -> Command {
        let root = self.dir.path();
        let mut cmd = Command::new(BIN);
        cmd.arg(op)
            .arg(format!("box:{}", root.join("remote").display()))
            .args(["--name", self.name, "--json", "--tree"])
            .arg(root.join(tree))
            .env("HOME", root)
            .env("FABRIC_SYNC_HOME", root.join(format!("{tree}-home")))
            .env("FABRIC_SYNC_CHUNK_PROFILE", "default")
            .env("FABRIC_SYNC_SSH", root.join("ssh"))
            .env("FABRIC_SYNC_REMOTE", BIN)
            .env("FABRIC_SYNC_INCREMENTAL", "1")
            .env("TEST_SERVER_INCREMENTAL", "1")
            .env_remove("FABRIC_SYNC_FAULT")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    }

    fn push(&self) -> Command {
        self.command("push", "source")
    }

    fn seed_and_edit(&self) -> Value {
        let first = success(&self.push().output().unwrap());
        fs::write(self.dir.path().join("source/file-0"), self.name).unwrap();
        first
    }

    fn check_pull(&self, tree: &str, pushed: &Value, expected: &str) {
        let pulled = success(&self.command("pull", tree).output().unwrap());
        assert_eq!(pulled["outcome"], "pulled");
        assert_eq!(pulled["sync"]["snapshot"], pushed["sync"]["snapshot"]);
        let tree = self.dir.path().join(tree);
        assert_eq!(fs::read_to_string(tree.join("file-0")).unwrap(), expected);
        assert_eq!(
            fs::read_to_string(tree.join("file-127")).unwrap(),
            format!("{}-127", self.name)
        );
    }
}

fn success(output: &Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn check_mode(pushed: &Value, mode: &str) {
    assert_eq!(pushed["outcome"], "pushed");
    let wire = &pushed["sync"]["wire"];
    assert_eq!(wire["mode"], mode, "{wire}");
    assert!(wire["sent_bytes"].as_u64().unwrap() > 0, "{wire}");
    assert!(wire["received_bytes"].as_u64().unwrap() > 0, "{wire}");
    assert_eq!(wire["retries"], 0, "{wire}");
    if mode == "legacy" {
        assert_eq!(wire["dictionary_frames"], 0, "{wire}");
        assert_eq!(wire["compressed_frames"], 0, "{wire}");
    } else {
        let dictionaries = wire["dictionary_frames"].as_u64().unwrap();
        let compressed = wire["compressed_frames"].as_u64().unwrap();
        assert!(dictionaries > 0 && dictionaries <= compressed, "{wire}");
    }
}

#[test]
fn concurrent_pushes_keep_their_own_bases_and_named_heads() {
    let pairs = [Pair::new("alpha"), Pair::new("beta")];
    for pair in &pairs {
        pair.seed_and_edit();
    }
    let clients = pairs.each_ref().map(|pair| pair.push().spawn().unwrap());
    for (pair, client) in pairs.iter().zip(clients) {
        let pushed = success(&client.wait_with_output().unwrap());
        check_mode(&pushed, "incremental");
        assert_eq!(pushed["sync"]["name"], pair.name);
        assert_eq!(pushed["sync"]["objects_sent"], 1);
        pair.check_pull("restored", &pushed, pair.name);
    }
}

#[test]
fn either_peer_can_decline_incremental_pushes() {
    for setting in ["TEST_SERVER_INCREMENTAL", "FABRIC_SYNC_INCREMENTAL"] {
        let pair = Pair::new("app");
        pair.seed_and_edit();
        let pushed = success(&pair.push().env(setting, "0").output().unwrap());
        check_mode(&pushed, "legacy");
        pair.check_pull("restored", &pushed, pair.name);
    }
}

#[test]
fn an_interrupted_push_preserves_the_old_head_and_reuses_delivered_objects() {
    let pair = Pair::new("app");
    let first = pair.seed_and_edit();
    let cut = pair
        .push()
        .env("FABRIC_SYNC_FAULT", "copy.mid_objects")
        .output()
        .unwrap();
    assert_eq!(cut.status.signal(), Some(9), "{cut:?}");

    // The client died without waiting for serve to see EOF and drop its lock.
    let store = pair.dir.path().join("remote/store");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match Store::open(&store) {
            Err(StoreError::Locked { .. }) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            result => {
                drop(result.unwrap());
                break;
            }
        }
    }
    pair.check_pull("before", &first, "app-0");
    let retry = success(&pair.push().output().unwrap());
    assert_eq!(retry["sync"]["objects_sent"], 0);
    assert_ne!(retry["sync"]["snapshot"], first["sync"]["snapshot"]);
    pair.check_pull("after", &retry, pair.name);
}

#[test]
fn one_miss_disables_dictionaries_for_all_remaining_batches() {
    let pair = Pair::new("app");
    for n in 128..1040 {
        fs::write(
            pair.dir.path().join(format!("source/file-{n}")),
            n.to_string(),
        )
        .unwrap();
    }
    let first = pair.seed_and_edit();
    let snapshot = first["sync"]["snapshot"].as_str().unwrap().parse().unwrap();
    let root = pair.dir.path().join("remote/store");
    let (_, chunks) = Store::open(&root)
        .unwrap()
        .manifest_chunks(snapshot)
        .unwrap();
    let hash = chunks[0].to_string();
    let manifest = root.join("objects").join(&hash[..2]).join(hash);
    let aside = pair.dir.path().join("held");
    fs::rename(&manifest, &aside).unwrap();
    let pushed = success(&pair.push().output().unwrap());
    fs::rename(&aside, &manifest).unwrap();
    let wire = &pushed["sync"]["wire"];
    // Two batches and one manifest. Only the first batch needs a retry.
    assert_eq!(wire["dictionary_frames"], 1, "{wire}");
    assert_eq!(wire["retries"], 1, "{wire}");
    assert_eq!(wire["compressed_frames"], 4, "{wire}");
    assert_eq!(pushed["sync"]["objects_sent"], 1);
    pair.check_pull("restored", &pushed, pair.name);
}

#[test]
fn two_names_in_one_store_stay_distinct_after_lock_contention() {
    let alpha = Pair::new("alpha");
    let beta = Pair::new("beta");
    alpha.seed_and_edit();
    let remote = alpha.dir.path().join("remote");
    std::os::unix::fs::symlink(&remote, beta.dir.path().join("remote")).unwrap();
    beta.seed_and_edit();
    let held = Store::open(&remote.join("store")).unwrap();
    let refused = beta.push().output().unwrap();
    drop(held);
    let error: Value = serde_json::from_slice(&refused.stderr).unwrap();
    assert_eq!(error["reason"], "store_busy");
    assert_eq!(error["retryable"], true);
    let a = success(&alpha.push().output().unwrap());
    let b = success(&beta.push().output().unwrap());
    check_mode(&a, "incremental");
    check_mode(&b, "incremental");
    alpha.check_pull("restored", &a, "alpha");
    beta.check_pull("restored", &b, "beta");
}
