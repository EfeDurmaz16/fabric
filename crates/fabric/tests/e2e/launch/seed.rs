//! A real authority and two runner daemons. Only Codex is a fixture.
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};

use fabric_client::Client;
use fabric_client::api::SystemPath;
use fabric_core::id::{JobId, SnapshotId};

use super::until;
use crate::partition::{isolated_home, workspace};
use crate::world::{Env, Fallible, Node, Wire, pair};

async fn import(env: &Env, client: &Client, label: &str) -> Fallible<SnapshotId> {
    let path = env.root.join(label);
    fs::create_dir(&path)?;
    fs::write(path.join("payload"), label)?;
    Ok(client
        .managed_import(
            SystemPath::parse(path.to_str().ok_or("non-UTF-8 path")?)?,
            Vec::new(),
            |_| {},
        )
        .await?
        .snapshot)
}

async fn run(
    authority: &Node,
    runner: &Node,
    client: &Client,
    snapshot: SnapshotId,
    goal: &str,
    expected: &str,
) -> Fallible {
    let output = authority.ok(&[
        "managed",
        "create",
        "--snapshot",
        &snapshot.to_string(),
        "--goal",
        goal,
        "--harness",
        "codex",
        "--disk-bytes",
        "1048576",
        "--operation-key",
        goal,
        "--pin",
        &runner.id,
    ])?;
    let job: JobId = output.lines().next().ok_or("no job id")?.parse()?;
    until(
        [authority, runner],
        client,
        job,
        "successful launch",
        |inspection| {
            inspection
                .job
                .attempts
                .iter()
                .any(|attempt| attempt.status == "succeeded")
        },
    )
    .await?;
    assert_eq!(
        fs::read_to_string(workspace(runner, job).join("payload"))?,
        expected
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn seed_serves_one_approved_base_and_misses_another() -> Fallible {
    let env = Env::new()?;
    env.install_fake_codex()?;
    let mut authority = Node::new(&env, "authority", Wire::TcpTls)?;
    let mut seed = Node::new(&env, "seed", Wire::TcpTls)?;
    let mut runner = Node::new(&env, "runner", Wire::TcpTls)?;
    for node in [&mut seed, &mut runner] {
        let home = isolated_home(node);
        fs::create_dir(&home)?;
        node.daemon_env("HOME", home.into_os_string());
        node.daemon_env("FABRIC_LOG", "info".into());
        node.daemon_env("FAKE_CODEX_BURST_DELAY", "0.1".into());
    }
    authority.start(None)?;
    seed.start(None)?;
    pair(&authority, &seed)?;
    let client = Client::new(authority.state().join("fabric.sock"));
    let hit = import(&env, &client, "shared").await?;
    let miss = import(&env, &client, "missing").await?;
    let private = import(&env, &client, "private").await?;
    run(&authority, &seed, &client, hit, "prime", "shared").await?;
    fs::set_permissions(runner.state(), fs::Permissions::from_mode(0o700))?;
    let mut policy = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(runner.state().join("seed.toml"))?;
    writeln!(
        policy,
        "authority='{}'\nseed='{}'\nsnapshots=['{hit}','{miss}']",
        authority.id, seed.id
    )?;
    drop(policy);
    runner.start(None)?;
    pair(&authority, &runner)?;
    pair(&runner, &seed)?;
    run(&authority, &runner, &client, hit, "use-seed", "shared").await?;
    let log = runner.log();
    assert!(
        log.lines()
            .any(|line| line.contains("managed seed fetch") && line.contains("hit")),
        "{log}"
    );
    assert!(
        log.lines().any(|line| line.contains("fetched")
            && line.contains(&seed.id)
            && line.contains(&hit.to_string())),
        "{log}"
    );
    run(&authority, &runner, &client, miss, "use-origin", "missing").await?;
    run(
        &authority,
        &runner,
        &client,
        private,
        "skip-seed",
        "private",
    )
    .await?;
    let log = runner.log();
    assert_eq!(log.matches("managed seed fetch").count(), 2, "{log}");
    assert!(
        log.lines()
            .any(|line| line.contains("managed seed fetch") && line.contains("fallback")),
        "{log}"
    );
    for snapshot in [miss, private] {
        assert!(
            log.lines().any(|line| line.contains("fetched")
                && line.contains(&authority.id)
                && line.contains(&snapshot.to_string())),
            "{log}"
        );
    }
    Ok(())
}
