use std::os::unix::fs::PermissionsExt;
use std::process::{Command, ExitCode};

use anyhow::{Context, Result};

use crate::contract;

#[derive(Debug, clap::Subcommand)]
pub(super) enum Demo {
    /// Run two Codex agents on Apple Silicon and Daytona via Herdr (charges may apply).
    Herdr,
}

macro_rules! assets {
    ($($path:literal),+ $(,)?) => {
        &[$(($path, include_bytes!(concat!("../../../examples/herdr/", $path)).as_slice())),+]
    };
}

fn unpack() -> Result<tempfile::TempDir> {
    let dir = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()?;
    std::fs::create_dir(dir.path().join("daytona"))?;
    for (name, content) in assets![
        "demo.py",
        "hc_setup.py",
        "toolchain.py",
        "capsule_setup.py",
        "codex_setup.py",
        "pair.py",
        "binaries.py",
        "route.py",
        "driver.py",
        "gate.py",
        "peer.py",
        "verify.py",
        "daytona/image.cjs",
        "daytona/provider.cjs",
        "daytona/connect.cjs",
        "daytona/tunnel.py",
    ] {
        std::fs::write(dir.path().join(name), content)?;
    }
    Ok(dir)
}

impl Demo {
    pub(super) fn run(self, run: &contract::Run) -> Result<ExitCode> {
        if !run.modes.interactive {
            return Err(contract::Usage(
                "Run fabric demo herdr in an interactive terminal to confirm charges.".to_owned(),
            )
            .into());
        }
        match self {
            Self::Herdr => {
                let dir = unpack()?;
                let status = Command::new("python3")
                    .args(["-E", "-s", "-B"])
                    .arg(dir.path().join("demo.py"))
                    .current_dir(dir.path())
                    .env("FABRIC_DEMO_CLI", std::env::current_exe()?)
                    .status()
                    .context("Install Python 3 and retry fabric demo herdr")?;
                Ok(if status.success() {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::FAILURE
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn unpacks_demo_outside_checkout_and_removes_files_on_drop() {
        let dir = super::unpack().unwrap();
        let path = dir.path().to_path_buf();
        for asset in ["demo.py", "hc_setup.py", "daytona/provider.cjs", "pair.py"] {
            assert!(path.join(asset).metadata().unwrap().len() > 0, "{asset}");
        }
        drop(dir);
        assert!(!path.exists());
    }
}
