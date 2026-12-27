//! `fabric init --at-login`: the entry that starts this node when its user
//! logs in, a launchd agent on macOS and a systemd user unit on Linux.
//!
//! Only files are written. launchd and systemd read them at the next login,
//! so nothing is started or registered now, and the node that runs is left
//! alone. The entry starts the node once and does not keep it alive:
//! otherwise `fabric stop` would not last, and a node that cannot start
//! would be started again and again.
use std::fmt::Write as _;
use std::io::{ErrorKind, Write as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result};
use fabric_client::Client;
use fabric_client::api::RefusalKind;
use fabricd::paths::{STATE_DIR_ENV, StateDir};
use serde::{Deserialize, Serialize};

use crate::setup::{Serve, replace};
use crate::{Notes, Refused, contract, init};

/// Which entry the last `--at-login` wrote.
const SAVED: &str = "at-login.json";
/// Why the last login started no node.
const NOTICE: &str = "login-notice";
/// Where launchd puts what the node prints.
const LOG: &str = "login.log";

/// Directories a node reads from its environment. A login has none of them,
/// and no secret belongs in an entry, so nothing else is copied.
const DIRS: [&str; 7] = [
    STATE_DIR_ENV,
    "CODEX_HOME",
    "CLAUDE_CONFIG_DIR",
    "CARGO_HOME",
    "RUSTUP_HOME",
    "PNPM_HOME",
    "XDG_DATA_HOME",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum Toggle {
    /// Start the node at login.
    On,
    /// Do not start it at login.
    Off,
}

#[derive(Debug, Serialize, Deserialize)]
struct Saved {
    entry: PathBuf,
    program: PathBuf,
}

#[derive(Debug, Clone, Copy)]
enum Kind {
    Launchd,
    Systemd,
}

const HERE: Kind = if cfg!(target_os = "macos") {
    Kind::Launchd
} else {
    Kind::Systemd
};

/// What an entry holds, whichever program reads it.
struct Entry {
    label: String,
    program: String,
    home: String,
    log: String,
    vars: Vec<(&'static str, String)>,
}

/// The entry's name. A node with a state directory of its own gets an entry
/// of its own.
fn label(home: &Path, state: &StateDir) -> String {
    let base = match HERE {
        Kind::Launchd => "io.github.efedurmaz16.fabric",
        Kind::Systemd => "fabric-node",
    };
    if state.root() == home.join(".fabric") {
        return base.to_owned();
    }
    let hash = ring::digest::digest(
        &ring::digest::SHA256,
        state.root().as_os_str().as_encoded_bytes(),
    );
    let short = data_encoding::HEXLOWER.encode(&hash.as_ref()[..4]);
    format!("{base}-{short}")
}

fn entry_path(home: &Path, label: &str) -> PathBuf {
    match HERE {
        Kind::Launchd => home
            .join("Library/LaunchAgents")
            .join(format!("{label}.plist")),
        Kind::Systemd => std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|dir| dir.is_absolute())
            .unwrap_or_else(|| home.join(".config"))
            .join("systemd/user")
            .join(format!("{label}.service")),
    }
}

/// The link that makes systemd start the unit with the user's session.
fn wanted(entry: &Path) -> Option<PathBuf> {
    Some(
        entry
            .parent()?
            .join("default.target.wants")
            .join(entry.file_name()?),
    )
}

/// Text an entry can hold. A control character would end a line or make the
/// file unreadable.
fn plain(value: &std::ffi::OsStr, what: &str) -> Result<String> {
    value
        .to_str()
        .filter(|text| !text.chars().any(char::is_control))
        .map(str::to_owned)
        .with_context(|| format!("{what} cannot be written to a login entry"))
}

/// The path that will still lead to this program after an upgrade: a name on
/// the `PATH` that leads to it now, such as Homebrew's link, else the file.
fn program() -> Result<PathBuf> {
    let file = std::env::current_exe()?;
    let real = file.canonicalize()?;
    let path = std::env::var_os("PATH").unwrap_or_default();
    Ok(std::env::split_paths(&path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join("fabric"))
        .find(|name| name.canonicalize().is_ok_and(|found| found == real))
        .unwrap_or(file))
}

impl Entry {
    fn render(&self, kind: Kind) -> Result<String> {
        let mut text = String::new();
        match kind {
            Kind::Launchd => {
                let mut vars = String::new();
                for (name, value) in &self.vars {
                    write!(
                        vars,
                        "\n    <key>{name}</key>\n    <string>{}</string>",
                        xml(value)
                    )?;
                }
                let (label, program) = (xml(&self.label), xml(&self.program));
                let (home, log) = (xml(&self.home), xml(&self.log));
                write!(
                    text,
                    r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<!-- Written by fabric init --at-login. fabric init --at-login off removes it. -->
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{label}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{program}</string>
    <string>serve</string>
    <string>--at-login</string>
  </array>
  <key>EnvironmentVariables</key>
  <dict>{vars}
  </dict>
  <key>WorkingDirectory</key>
  <string>{home}</string>
  <key>RunAtLoad</key>
  <true/>
  <key>LimitLoadToSessionType</key>
  <string>Aqua</string>
  <key>ProcessType</key>
  <string>Interactive</string>
  <key>StandardOutPath</key>
  <string>{log}</string>
  <key>StandardErrorPath</key>
  <string>{log}</string>
</dict>
</plist>
"#
                )?;
            }
            Kind::Systemd => {
                let mut vars = String::new();
                for (name, value) in &self.vars {
                    writeln!(vars, "Environment=\"{name}={}\"", unit(value))?;
                }
                // `$` is read in a command line only.
                let program = unit(&self.program).replace('$', "$$");
                let home = self.home.replace('%', "%%");
                write!(
                    text,
                    r#"# Written by fabric init --at-login. fabric init --at-login off removes it.
[Unit]
Description=Fabric node

[Service]
ExecStart="{program}" serve --at-login
{vars}WorkingDirectory={home}
Restart=no

[Install]
WantedBy=default.target
"#
                )?;
            }
        }
        Ok(text)
    }
}

fn xml(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Text between double quotes in a systemd unit.
fn unit(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('%', "%%")
}

/// Writes the entry, or removes it. Returns what the user should know.
pub(crate) fn turn(home: &Path, state: &StateDir, to: Toggle) -> Result<Vec<String>> {
    let label = label(home, state);
    let path = entry_path(home, &label);
    if to == Toggle::Off {
        let mut was = remove(&path)?;
        if let Some(link) = wanted(&path).filter(|_| matches!(HERE, Kind::Systemd)) {
            was |= remove(&link)?;
        }
        remove(&state.root().join(SAVED))?;
        return Ok(vec![
            if was {
                "This node no longer starts when you log in."
            } else {
                "This node was not set to start when you log in."
            }
            .to_owned(),
        ]);
    }
    if matches!(HERE, Kind::Systemd) && !Path::new("/run/systemd/system").is_dir() {
        return Err(Refused::local(
            RefusalKind::Failed,
            "no_login_start",
            "This machine does not run systemd, so Fabric cannot start the node when you log in. Run fabric init after each login.".to_owned(),
        )
        .into());
    }
    let program = program()?;
    let mut vars = vec![("PATH", plain(&init::node_path(home)?, "PATH")?)];
    for name in DIRS {
        if let Some(dir) = std::env::var_os(name).filter(|dir| Path::new(dir).is_absolute()) {
            vars.push((name, plain(&dir, name)?));
        }
    }
    let entry = Entry {
        label,
        program: plain(program.as_os_str(), "the path of this program")?,
        home: plain(home.as_os_str(), "HOME")?,
        log: plain(state.root().join(LOG).as_os_str(), "the Fabric home")?,
        vars,
    };
    let dir = path.parent().context("the login entry has no directory")?;
    std::fs::create_dir_all(dir)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(entry.render(HERE)?.as_bytes())?;
    file.persist(&path)?;
    let mut said = vec![format!(
        "This node starts when you log in, by {}. To turn that off, run fabric init --at-login off.",
        path.display()
    )];
    if let Some(link) = wanted(&path).filter(|_| matches!(HERE, Kind::Systemd)) {
        std::fs::create_dir_all(link.parent().context("the link has no directory")?)?;
        remove(&link)?;
        std::os::unix::fs::symlink(&path, &link)?;
        said.extend(lingering());
    }
    let saved = Saved {
        entry: path,
        program,
    };
    replace(state.root(), SAVED, &serde_json::to_vec(&saved)?)?;
    Ok(said)
}

/// systemd ends a user's units with the last session, unless lingering is on.
fn lingering() -> Option<String> {
    let user = std::env::var("USER").ok().filter(|user| {
        !user.is_empty()
            && user
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    });
    let on = user
        .as_ref()
        .is_some_and(|user| Path::new("/var/lib/systemd/linger").join(user).exists());
    (!on).then(|| {
        format!(
            "systemd stops the node when you log out, also at the end of an SSH session. To keep it up from boot on, turn on lingering yourself: sudo loginctl enable-linger {}.",
            user.as_deref().unwrap_or("USER")
        )
    })
}

/// Removes a file; false when there was none.
fn remove(path: &Path) -> Result<bool> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).with_context(|| format!("remove {}", path.display())),
    }
}

/// The entry in place, if the user has not removed it by hand.
fn saved(root: &Path) -> Option<Saved> {
    let bytes = std::fs::read(root.join(SAVED)).ok()?;
    let saved: Saved = serde_json::from_slice(&bytes).ok()?;
    saved.entry.exists().then_some(saved)
}

/// The file that starts this node at login, if there is one.
pub(crate) fn entry(root: &Path) -> Option<PathBuf> {
    saved(root).map(|saved| saved.entry)
}

/// Says that the start at login is broken: nothing else would, since the
/// operating system only logs it.
pub(crate) fn broken(root: &Path) -> Option<String> {
    let saved = saved(root)?;
    (!saved.program.exists()).then(|| {
        format!(
            "This node cannot start at login, because {} is gone. To use this Fabric from now on, run fabric init --at-login.",
            saved.program.display()
        )
    })
}

/// Why no node runs, as far as the last login knows.
pub(crate) fn why_not_running(root: &Path) -> Option<String> {
    broken(root).or_else(|| std::fs::read_to_string(root.join(NOTICE)).ok())
}

/// Called once a node runs.
pub(crate) fn forget_notice(root: &Path) {
    let _ = std::fs::remove_file(root.join(NOTICE));
}

/// What the entry runs: the node as it last ran, in the foreground. When it
/// cannot start, or a start could spend the user's model quota on jobs that
/// were left, it says why where the next command shows it.
pub(crate) async fn serve(
    client: &Client,
    state: StateDir,
    home: PathBuf,
    run: &contract::Run,
) -> Result<ExitCode> {
    if client.node_id(|_| {}).await.is_ok() {
        return Ok(ExitCode::SUCCESS);
    }
    let root = state.root().to_owned();
    let Some(saved) = Serve::read(&root).unwrap_or_default() else {
        return not_started(
            &root,
            "Fabric has no saved settings for it. Run fabric init.",
        );
    };
    if let Err(refusal) = init::refuse_unfinished(&state) {
        return not_started(&root, &format!("{refusal:#}"));
    }
    let taken = init::taken_port(&saved.args());
    let ended = match saved.settings() {
        Ok(args) => Box::pin(crate::serve(state, home, args, run)).await,
        Err(error) => Err(error),
    };
    if let Err(error) = &ended {
        let why = taken.map_or_else(|| format!("{error:#}"), init::port_taken);
        not_started(&root, &why)?;
    }
    ended
}

fn not_started(root: &Path, why: &str) -> Result<ExitCode> {
    let said = format!("The node did not start at the last login. {why}");
    replace(root, NOTICE, said.as_bytes())?;
    Notes::Stderr.print(&[said])?;
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry() -> Entry {
        Entry {
            label: "fabric-node".into(),
            program: "/a b/100%/$x/<fabric>&\"".into(),
            home: "/home/100%".into(),
            log: "/log".into(),
            vars: vec![("PATH", "/a\\b:/c&d:/50%".into())],
        }
    }

    #[test]
    fn a_unit_quotes_what_systemd_would_read_as_its_own() -> Result<()> {
        let text = entry().render(Kind::Systemd)?;
        assert!(
            text.contains(r#"ExecStart="/a b/100%%/$$x/<fabric>&\"" serve --at-login"#),
            "{text}"
        );
        assert!(
            text.contains(r#"Environment="PATH=/a\\b:/c&d:/50%%""#),
            "{text}"
        );
        assert!(text.contains("WorkingDirectory=/home/100%%\n"), "{text}");
        assert!(text.contains("Restart=no"), "{text}");
        Ok(())
    }

    #[test]
    fn a_plist_escapes_text_and_keeps_nothing_alive() -> Result<()> {
        let text = entry().render(Kind::Launchd)?;
        assert!(text.contains("<string>/a b/100%/$x/&lt;fabric&gt;&amp;\"</string>"));
        assert!(!text.contains("KeepAlive"));
        #[cfg(target_os = "macos")]
        {
            let file = tempfile::NamedTempFile::new()?;
            std::fs::write(file.path(), &text)?;
            let lint = std::process::Command::new("/usr/bin/plutil")
                .arg("-lint")
                .arg(file.path())
                .output()?;
            assert!(lint.status.success(), "{lint:?}");
        }
        Ok(())
    }

    #[test]
    fn a_path_with_a_line_break_is_refused() {
        assert!(plain("/a\n/b".as_ref(), "PATH").is_err());
    }
}
