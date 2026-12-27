//! `fabric update` against a release made here. `curl` and `gh` are fakes
//! on a `PATH` of their own, so nothing leaves the machine: the fake `curl`
//! serves files by the last part of the URL and only over HTTPS, and the
//! fake `gh` passes or fails an attestation as the test says.
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};

use crate::placement::answer;
use crate::world::{Env, Fallible, Node, Wire, alive, finish, text, write_executable};

const PROGRAMS: [&str; 2] = ["fabric", "fabric-dashboard"];
/// A release newer than any build of this tree.
const NEW: &str = "999.0.0";

fn target() -> String {
    let os = if cfg!(target_os = "macos") {
        "apple-darwin"
    } else {
        "unknown-linux-gnu"
    };
    format!("{}-{os}", std::env::consts::ARCH)
}

fn sha256(path: &Path) -> Fallible<String> {
    let digest = ring::digest::digest(&ring::digest::SHA256, &fs::read(path)?);
    Ok(data_encoding::HEXLOWER.encode(digest.as_ref()))
}

/// A machine where `install.sh` put this build and a dashboard, and the
/// release server it sees.
pub struct Machine {
    pub env: Arc<Env>,
    pub bin: PathBuf,
    pub receipt: PathBuf,
    pub state: PathBuf,
    tools: PathBuf,
    www: PathBuf,
}

impl Machine {
    pub fn new() -> Fallible<Self> {
        let env = Env::new()?;
        let machine = Self {
            bin: env.home.join(".local/bin"),
            receipt: env.home.join(".local/share/fabric/installed"),
            state: env.root.join("user"),
            tools: env.root.join("tools"),
            www: env.root.join("www"),
            env,
        };
        for dir in [&machine.bin, &machine.tools, &machine.www] {
            fs::create_dir_all(dir)?;
        }
        fs::create_dir_all(machine.receipt.parent().ok_or("no parent")?)?;
        for tool in ["tar", "gzip", "cat"] {
            let real = ["/usr/bin", "/bin"]
                .iter()
                .map(|dir| Path::new(dir).join(tool))
                .find(|path| path.exists())
                .ok_or("a tool is missing")?;
            std::os::unix::fs::symlink(real, machine.tools.join(tool))?;
        }
        machine.tool(
            "curl",
            &format!(
                r#"www='{}'
echo "$*" >>"$www/curl.log"
proto='' out='' url=''
while [ $# -gt 0 ]; do
    case "$1" in
        --proto) proto=$2; shift ;;
        -o) out=$2; shift ;;
        https://*) url=$1 ;;
    esac
    shift
done
[ "$proto" = '=https' ] && [ -f "$www/${{url##*/}}" ] || {{ echo 'curl: (22) not found' >&2; exit 22; }}
if [ -n "$out" ]; then cat "$www/${{url##*/}}" >"$out"; else cat "$www/${{url##*/}}"; fi
"#,
                machine.www.display()
            ),
        )?;
        // The build under test, under a second name, as the installed one.
        let fabric = machine.bin.join("fabric");
        if fs::hard_link(machine.env.fabric(), &fabric).is_err() {
            fs::copy(machine.env.fabric(), &fabric)?;
        }
        write_executable(
            &machine.bin.join("fabric-dashboard"),
            b"#!/bin/sh\necho old\n",
        )?;
        machine.receipt_for(&PROGRAMS)?;
        Ok(machine)
    }

    /// Writes the record `install.sh` would.
    pub fn receipt_for(&self, names: &[&str]) -> Fallible {
        let mut text = "# test\n".to_owned();
        for name in names {
            writeln!(text, "{}  {name}", sha256(&self.bin.join(name))?)?;
        }
        Ok(fs::write(&self.receipt, text)?)
    }

    fn tool(&self, name: &str, script: &str) -> Fallible {
        let guard = crate::world::WARM_GUARD;
        write_executable(
            &self.tools.join(name),
            format!("#!/bin/sh\n{guard}{script}").as_bytes(),
        )
    }

    fn gh(&self, exit: u8) -> Fallible {
        self.tool(
            "gh",
            &format!(
                "[ \"$1\" != --version ] || exit 0\necho \"$*\" >>'{}/gh.log'\necho 'the certificate is not ours' >&2\nexit {exit}\n",
                self.www.display()
            ),
        )
    }

    /// Publishes a release whose `fabric` says it is `says`.
    fn publish(&self, version: &str, says: &str, programs: &[&str]) -> Fallible {
        let name = format!("fabric-{}", target());
        let dir = self.www.join(&name);
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir(&dir)?;
        for program in programs {
            write_executable(
                &dir.join(program),
                format!("#!/bin/sh\necho {says}\n").as_bytes(),
            )?;
        }
        let archive = self.www.join(format!("{name}.tar.gz"));
        let packed = Command::new("tar")
            .arg("-czf")
            .arg(&archive)
            .arg("-C")
            .arg(&self.www)
            .arg(&name)
            .status()?;
        if !packed.success() {
            return Err("tar failed".into());
        }
        let digest = format!("sha256:{}", sha256(&archive)?);
        fs::write(
            self.www.join(&digest),
            json!({ "attestations": [{ "bundle": { "mediaType": "test" } }] }).to_string(),
        )?;
        self.announce(version, &json!(digest))
    }

    fn announce(&self, version: &str, digest: &Value) -> Fallible {
        let name = format!("fabric-{}.tar.gz", target());
        let latest = json!({ "tag_name": format!("v{version}"), "assets": [{ "name": name, "digest": digest }] });
        Ok(fs::write(self.www.join("latest"), latest.to_string())?)
    }

    fn log(&self, name: &str) -> String {
        fs::read_to_string(self.www.join(name)).unwrap_or_default()
    }

    /// Runs the program at `path` as this user, with the fakes alone on the `PATH`.
    pub fn run_at(&self, path: &Path, args: &[&str]) -> Fallible<(bool, String)> {
        let mut command = self.env.command(path, &self.state);
        command
            .args(args)
            .env("PATH", &self.tools)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let output = finish(command.spawn()?, Duration::from_mins(1))?;
        Ok((output.status.success(), text(&output)))
    }

    pub fn ok(&self, args: &[&str]) -> Fallible<String> {
        let (passed, said) = self.run_at(&self.bin.join("fabric"), args)?;
        if !passed {
            return Err(format!("fabric {} failed:\n{said}", args.join(" ")).into());
        }
        Ok(said)
    }

    pub fn refused(&self, args: &[&str]) -> Fallible<String> {
        let (passed, said) = self.run_at(&self.bin.join("fabric"), args)?;
        if passed {
            return Err(format!("fabric {} succeeded:\n{said}", args.join(" ")).into());
        }
        Ok(said)
    }

    /// The digest of each program and every name beside them.
    pub fn programs(&self) -> Fallible<(Vec<String>, Vec<String>)> {
        let digests = PROGRAMS
            .iter()
            .map(|name| sha256(&self.bin.join(name)))
            .collect::<Fallible<_>>()?;
        let mut names = Vec::new();
        for entry in fs::read_dir(&self.bin)? {
            names.push(entry?.file_name().to_string_lossy().into_owned());
        }
        names.sort();
        Ok((digests, names))
    }
}

#[test]
fn update_replaces_both_programs_and_leaves_the_node_alone() -> Fallible {
    let mut machine = Machine::new()?;
    machine.gh(0)?;
    machine.publish(NEW, NEW, &PROGRAMS)?;
    let mut node = Node::new(&machine.env, "owner", Wire::TcpTls)?;
    node.start(None)?;
    node.state().clone_into(&mut machine.state);
    // What an update that was killed left.
    fs::create_dir(machine.bin.join(".fabric-update.killed"))?;

    let before = machine.programs()?.0;
    let found: Value = answer(&machine.ok(&["update", "--check", "--json"])?)?;
    assert_eq!(found["update_available"], true, "{found}");
    assert_eq!(found["command"], "fabric update", "{found}");
    assert_eq!(machine.programs()?.0, before);

    let said = machine.ok(&["update"])?;
    let pid = node.daemon_pid().ok_or("no node")?;
    assert!(said.contains(&format!("to {NEW}.")), "{said}");
    assert!(said.contains("release workflow built it"), "{said}");
    assert!(
        said.contains(&format!("kill {pid}, then run fabric init")),
        "{said}"
    );
    assert!(alive(i32::try_from(pid)?));

    let (after, names) = machine.programs()?;
    let new = sha256(
        &machine
            .www
            .join(format!("fabric-{}", target()))
            .join("fabric"),
    )?;
    assert_eq!(after, [new.clone(), new.clone()]);
    assert_eq!(names, PROGRAMS);
    let record = fs::read_to_string(&machine.receipt)?;
    assert!(record.contains(&format!("{new}  fabric\n")), "{record}");
    assert!(!record.contains(&before[0]), "{record}");
    let gh = machine.log("gh.log");
    for part in [
        "--repo EfeDurmaz16/fabric ",
        "--signer-workflow EfeDurmaz16/fabric/.github/workflows/release.yml",
        &format!("--source-ref refs/tags/v{NEW}"),
    ] {
        assert!(gh.contains(part), "{gh}");
    }
    let urls = machine.log("curl.log");
    assert!(
        urls.contains(&format!(
            "https://github.com/EfeDurmaz16/fabric/releases/download/v{NEW}/fabric-{}.tar.gz",
            target()
        )),
        "{urls}"
    );
    Ok(())
}

#[test]
fn an_update_that_fails_a_check_changes_nothing() -> Fallible {
    let machine = Machine::new()?;
    let before = machine.programs()?;
    let record = fs::read(&machine.receipt)?;
    let archive = machine.www.join(format!("fabric-{}.tar.gz", target()));
    let refused = |why: &str, reason: &str| -> Fallible {
        let said = machine.refused(&["update", "--json"])?;
        assert!(said.contains(reason), "{why}: {said}");
        assert!(said.contains("Nothing was changed"), "{why}: {said}");
        assert_eq!(machine.programs()?, before, "{why}");
        assert_eq!(fs::read(&machine.receipt)?, record, "{why}");
        Ok(())
    };

    machine.gh(0)?;
    refused("no server", "download_failed")?;
    machine.publish(NEW, NEW, &PROGRAMS)?;
    let digest = sha256(&archive)?;
    machine.announce(NEW, &Value::Null)?;
    refused("no digest", "release_not_verified")?;
    machine.announce(NEW, &json!(format!("sha256:{}", "0".repeat(64))))?;
    refused("another digest", "release_not_verified")?;
    machine.announce("1.0.0/../../../evil", &json!(format!("sha256:{digest}")))?;
    refused("a tag that is no version", "release_not_verified")?;
    machine.announce(NEW, &json!(format!("sha256:{digest}")))?;
    machine.gh(1)?;
    refused("another builder", "the certificate is not ours")?;
    machine.gh(0)?;
    fs::write(
        machine.www.join(format!("sha256:{digest}")),
        r#"{"attestations":[]}"#,
    )?;
    refused("no attestation", "release_not_verified")?;
    machine.publish(NEW, "998.0.0", &PROGRAMS)?;
    refused("another version", "release_not_verified")?;
    machine.publish(NEW, NEW, &["fabric"])?;
    refused("half a release", "release_not_verified")?;
    Ok(())
}

#[test]
fn update_without_the_github_cli_checks_the_digest_and_says_so() -> Fallible {
    let machine = Machine::new()?;
    machine.publish("0.0.1", "0.0.1", &PROGRAMS)?;
    let old = answer(&machine.ok(&["update", "--json"])?)?;
    assert_eq!(old["updated"], false, "an older release: {old}");

    machine.publish(NEW, NEW, &PROGRAMS)?;
    let done = answer(&machine.ok(&["update", "--json"])?)?;
    assert_eq!(done["updated"], true, "{done}");
    assert_eq!(done["checked"], json!(["sha256"]), "{done}");
    assert_eq!(done["node_restart_needed"], false, "{done}");
    Ok(())
}

#[test]
fn a_fabric_the_installer_did_not_place_names_who_updates_it() -> Fallible {
    let machine = Machine::new()?;
    let before = machine.programs()?;
    let brew = machine.env.root.join("Cellar/fabric-node/1/bin");
    let cargo = machine.env.home.join(".cargo/bin");
    for dir in [&brew, &cargo] {
        fs::create_dir_all(dir)?;
        fs::rename(machine.bin.join("fabric"), dir.join("fabric"))?;
        fs::hard_link(dir.join("fabric"), machine.bin.join("fabric"))?;
    }
    fs::write(machine.env.home.join(".cargo/.crates.toml"), "")?;
    for (dir, update, remove) in [
        (&brew, "brew upgrade", "brew uninstall"),
        (&cargo, "cargo install", "cargo uninstall"),
    ] {
        for (command, wanted) in [("update", update), ("uninstall", remove)] {
            let (passed, said) = machine.run_at(&dir.join("fabric"), &[command])?;
            assert!(!passed && said.contains(wanted), "{said}");
        }
    }
    // The user's own build over the installed one.
    machine.receipt_for(&["fabric-dashboard"])?;
    for command in ["update", "uninstall"] {
        let said = machine.refused(&[command])?;
        assert!(said.contains("the file changed since"), "{said}");
    }
    assert_eq!(machine.log("curl.log"), "");
    assert_eq!(machine.programs()?, before);
    Ok(())
}
