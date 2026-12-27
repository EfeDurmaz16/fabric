//! What put this copy of Fabric on the machine, and the files that belong
//! to it. `fabric update` and `fabric uninstall` touch only the files
//! `install.sh` recorded, and only while they are still the recorded ones.
use std::fmt::Write as _;
use std::fs;
use std::io::{ErrorKind, Read, Write as _};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use fabric_client::api::RefusalKind;
use fabric_client::{Client, ClientError};
use fabricd::paths::StateDir;
use serde_json::json;

use crate::Refused;
use crate::setup::Serve;

/// The two programs a release holds, in the order they are replaced: the
/// version of `fabric` is what tells an update whether it is needed, so it
/// changes last.
pub(crate) const PROGRAMS: [&str; 2] = ["fabric-dashboard", "fabric"];

/// The lines `install.sh` adds to a startup file.
const PATH_LINES: [&str; 2] = [
    r#"export PATH="$HOME/.local/bin:$PATH" # Added by the Fabric installer"#,
    r#"set -gx PATH "$HOME/.local/bin" $PATH # Added by the Fabric installer"#,
];

/// Where this copy came from.
#[derive(Debug)]
pub(crate) enum Origin {
    /// `install.sh`, which recorded it.
    Installer(Installed),
    /// Another program or person, who has to change it.
    Other(Other),
}

/// The files of an install that `install.sh` made.
#[derive(Debug)]
pub(crate) struct Installed {
    /// The directory of both programs.
    pub(crate) bin: PathBuf,
    /// The record: a line `<sha256>  <name>` for each file.
    pub(crate) receipt: PathBuf,
    record: String,
}

#[derive(Debug)]
pub(crate) struct Other {
    /// A word for programs.
    pub(crate) by: &'static str,
    why: String,
    update: String,
    uninstall: String,
}

impl Other {
    fn refusal(&self, reason: &str, what: &str, command: &str) -> anyhow::Error {
        let mut refusal = Refused::local(
            RefusalKind::Failed,
            reason,
            format!("{} Nothing was changed. {what} {command}", self.why),
        );
        refusal.data = Some(json!({ "installed_by": self.by, "command": command }));
        refusal.into()
    }

    pub(crate) fn update_refusal(&self) -> anyhow::Error {
        self.refusal("not_updatable", "To update it:", &self.update)
    }

    pub(crate) fn uninstall_refusal(&self) -> anyhow::Error {
        self.refusal("not_uninstallable", "To remove it:", &self.uninstall)
    }

    pub(crate) fn update_command(&self) -> &str {
        &self.update
    }
}

/// Finds out where the running program came from.
pub(crate) fn origin(home: &Path) -> Result<Origin> {
    let exe = std::env::current_exe()?.canonicalize()?;
    let dir = exe.parent().context("locate this Fabric")?;
    if exe.iter().any(|part| part == "Cellar") {
        return Ok(Origin::Other(Other {
            by: "homebrew",
            why: "Homebrew installed this Fabric.".into(),
            update: "brew upgrade EfeDurmaz16/tap/fabric-node".into(),
            uninstall: "brew uninstall EfeDurmaz16/tap/fabric-node".into(),
        }));
    }
    let bin = home.join(".local/bin");
    if bin.canonicalize().is_ok_and(|bin| bin == dir) && exe.ends_with("fabric") {
        let receipt = home.join(".local/share/fabric/installed");
        let installed = Installed::read(bin, receipt)?;
        if installed.owns("fabric")? {
            return Ok(Origin::Installer(installed));
        }
    }
    if dir.ends_with("bin")
        && dir
            .parent()
            .is_some_and(|root| root.join(".crates.toml").is_file())
    {
        return Ok(Origin::Other(Other {
            by: "cargo",
            why: "Cargo installed this Fabric.".into(),
            update: format!(
                "cargo install --locked --git {} fabric",
                crate::update::REPOSITORY
            ),
            uninstall: "cargo uninstall fabric".into(),
        }));
    }
    Ok(Origin::Other(Other {
        by: "unknown",
        why: format!(
            "The Fabric installer did not put {} there, or the file changed since.",
            exe.display()
        ),
        update: format!(
            "replace it the way you installed it, or use the installer: {}/blob/main/docs/start/install.md",
            crate::update::REPOSITORY
        ),
        uninstall: format!("delete {} yourself", exe.display()),
    }))
}

impl Installed {
    pub(crate) fn read(bin: PathBuf, receipt: PathBuf) -> Result<Self> {
        let record = match fs::read_to_string(&receipt) {
            Ok(record) => record,
            Err(e) if e.kind() == ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e).with_context(|| format!("read {}", receipt.display())),
        };
        Ok(Self {
            bin,
            receipt,
            record,
        })
    }

    /// Whether the file at `name` is the one that was recorded.
    pub(crate) fn owns(&self, name: &str) -> Result<bool> {
        let path = self.bin.join(name);
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_file() => {}
            Ok(_) => return Ok(false),
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
        }
        let line = format!("{}  {name}", sha256(&path)?);
        Ok(self.record.lines().any(|recorded| recorded == line))
    }

    /// Records the programs in `dir` as this install's, beside the ones
    /// recorded before when `keep`: during a change either can be in place.
    pub(crate) fn record(&self, dir: &Path, keep: bool) -> Result<()> {
        let mut text = format!(
            "# The files Fabric put in {}, by SHA-256.\n",
            self.bin.display()
        );
        for name in PROGRAMS {
            writeln!(text, "{}  {name}", sha256(&dir.join(name))?)?;
        }
        if keep {
            text += &self.record;
        }
        let parent = self
            .receipt
            .parent()
            .context("the record has no directory")?;
        let mut file = tempfile::NamedTempFile::new_in(parent)?;
        file.write_all(text.as_bytes())?;
        file.as_file().sync_all()?;
        file.persist(&self.receipt)?;
        Ok(())
    }

    /// Keeps two changes of this install apart until the file is dropped.
    pub(crate) fn lock(&self) -> Result<fs::File> {
        let dir = fs::File::open(&self.bin)?;
        match dir.try_lock() {
            Ok(()) => Ok(dir),
            Err(fs::TryLockError::WouldBlock) => Err(Refused::local(
                RefusalKind::Failed,
                "install_busy",
                "Another fabric update or fabric uninstall is at work. Run this again when it is done.".into(),
            )
            .into()),
            Err(fs::TryLockError::Error(e)) => Err(e.into()),
        }
    }
}

/// The SHA-256 of a file, as lowercase hex.
pub(crate) fn sha256(path: &Path) -> Result<String> {
    let read = |path: &Path| -> std::io::Result<String> {
        let mut file = fs::File::open(path)?;
        let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
        let mut buffer = vec![0; 1 << 16];
        loop {
            match file.read(&mut buffer)? {
                0 => break,
                n => digest.update(&buffer[..n]),
            }
        }
        Ok(data_encoding::HEXLOWER.encode(digest.finish().as_ref()))
    };
    read(path).with_context(|| format!("read {}", path.display()))
}

/// Whether a node of this Fabric home runs. One that answers with an error
/// runs; only a socket that cannot be trusted leaves it open.
pub(crate) async fn node_runs(client: &Client) -> Result<bool> {
    match client.node_id(|_| {}).await {
        Err(ClientError::NoDaemon { source, .. })
            if matches!(
                source.kind(),
                ErrorKind::NotFound | ErrorKind::ConnectionRefused
            ) =>
        {
            Ok(false)
        }
        Err(error @ ClientError::Untrusted { .. }) => Err(error.into()),
        _ => Ok(true),
    }
}

/// How the user stops the running node.
pub(crate) fn how_to_stop(state: &StateDir) -> String {
    Serve::read(state.root()).ok().flatten().map_or_else(
        || "stop its fabric serve process".to_owned(),
        |saved| format!("stop it with kill {}", saved.pid),
    )
}

/// The startup files that hold a line `install.sh` added.
pub(crate) fn startup_files(home: &Path) -> Vec<PathBuf> {
    let dir = |name: &str| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|dir| dir.is_absolute())
    };
    let mut files: Vec<PathBuf> = [
        ".zshrc",
        ".bash_profile",
        ".bash_login",
        ".profile",
        ".bashrc",
    ]
    .iter()
    .map(|name| home.join(name))
    .collect();
    files.push(home.join(".config/fish/config.fish"));
    files.extend(dir("ZDOTDIR").map(|dir| dir.join(".zshrc")));
    files.extend(dir("XDG_CONFIG_HOME").map(|dir| dir.join("fish/config.fish")));
    files.retain(|file| fs::read(file).is_ok_and(|text| without_path_line(&text).is_some()));
    files.sort();
    files.dedup();
    files
}

/// `text` without the lines `install.sh` added, `None` when it has none.
fn without_path_line(text: &[u8]) -> Option<Vec<u8>> {
    let kept: Vec<u8> = text
        .split_inclusive(|byte| *byte == b'\n')
        .filter(|line| {
            let line = line.strip_suffix(b"\n").unwrap_or(line);
            !PATH_LINES.iter().any(|ours| ours.as_bytes() == line)
        })
        .flatten()
        .copied()
        .collect();
    (kept.len() < text.len()).then_some(kept)
}

/// Takes the added line out of `file`.
pub(crate) fn remove_path_line(file: &Path) -> Result<()> {
    let Some(kept) = without_path_line(&fs::read(file)?) else {
        return Ok(());
    };
    // A reader, and a crash, see the old file or the new one.
    let dir = file.parent().context("the startup file has no directory")?;
    let mut new = tempfile::NamedTempFile::new_in(dir)?;
    new.write_all(&kept)?;
    new.as_file()
        .set_permissions(fs::metadata(file)?.permissions())?;
    new.as_file().sync_all()?;
    new.persist(file)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_installer_adds_the_lines_that_uninstall_removes() {
        let installer = include_str!("../../../install.sh");
        let mark = " # Added by the Fabric installer";
        assert!(installer.contains(&format!("marked=\"$line{mark}\"")));
        for line in PATH_LINES {
            let line = line.strip_suffix(mark).unwrap();
            assert!(installer.contains(&format!("line='{line}'")), "{line}");
        }
    }
}
