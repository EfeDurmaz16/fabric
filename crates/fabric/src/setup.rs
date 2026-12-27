//! What setup remembers in the Fabric home: how the node was last started,
//! and which agent new jobs use.
use std::io::Write;
use std::net::SocketAddr;
use std::path::Path;

use anyhow::{Context, Result};
use clap::ValueEnum;
use fabricd::otel::OtlpEndpoint;
use serde::{Deserialize, Serialize};

use crate::Wire;

const SERVE: &str = "serve.json";
const AGENT: &str = "agent";

/// The agents `fabric init` can set up, the default first.
pub(crate) const AGENTS: [&str; 2] = ["codex", "claude"];

/// The settings of the last ordinary `fabric serve`, and its process.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Serve {
    listen: SocketAddr,
    wire: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    otlp_endpoint: Option<String>,
    /// Current only while the node answers.
    pub(crate) pid: u32,
}

impl Serve {
    pub(crate) fn new(listen: SocketAddr, wire: Wire, otlp: Option<&OtlpEndpoint>) -> Self {
        Self {
            listen,
            wire: wire
                .to_possible_value()
                .map(|value| value.get_name().to_owned())
                .unwrap_or_default(),
            // It prints where it posts; `serve` takes the URL before that path.
            otlp_endpoint: otlp.map(|endpoint| {
                let url = endpoint.to_string();
                url.strip_suffix("/v1/traces").unwrap_or(&url).to_owned()
            }),
            pid: std::process::id(),
        }
    }

    pub(crate) fn write(&self, root: &Path) -> Result<()> {
        replace(root, SERVE, &serde_json::to_vec(self)?)
    }

    /// Makes the next start listen on `listen`, if the saved address is one
    /// only this machine reaches. Returns false when nothing was saved, so
    /// there was nothing to change.
    pub(crate) fn widen(root: &Path, listen: SocketAddr) -> Result<bool> {
        let Some(mut saved) = Self::read(root)? else {
            return Ok(false);
        };
        if saved.listen.ip().is_loopback() && !listen.ip().is_loopback() {
            saved.listen = listen;
            saved.write(root)?;
        }
        Ok(true)
    }

    /// Makes the next start use the port of `listen`, which a tunnel leads
    /// to, if the saved address leaves the port to the system.
    pub(crate) fn pin(root: &Path, listen: SocketAddr) -> Result<bool> {
        let Some(mut saved) = Self::read(root)? else {
            return Ok(false);
        };
        if saved.listen.port() == 0 && saved.listen.ip() == listen.ip() {
            saved.listen = listen;
            saved.write(root)?;
        }
        Ok(true)
    }

    /// Makes the next start listen on this machine only. False when nothing
    /// was saved to change.
    pub(crate) fn narrow(root: &Path) -> Result<bool> {
        let Some(mut saved) = Self::read(root)? else {
            return Ok(false);
        };
        if !saved.listen.ip().is_loopback() {
            saved.listen = SocketAddr::from(([127, 0, 0, 1], 0));
            saved.write(root)?;
        }
        Ok(true)
    }

    pub(crate) fn forget(root: &Path) -> Result<()> {
        match std::fs::remove_file(root.join(SERVE)) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        }
    }

    /// The saved settings, or `None` when no node saved any. A file that
    /// does not read is an error: a guess could open or close a port.
    pub(crate) fn read(root: &Path) -> Result<Option<Self>> {
        let Some(bytes) = crate::managed::accept::read_owned(&root.join(SERVE))? else {
            return Ok(None);
        };
        serde_json::from_slice(&bytes)
            .with_context(|| format!("read {}", root.join(SERVE).display()))
            .map(Some)
    }

    /// The same, for a start in this process.
    pub(crate) fn settings(&self) -> Result<crate::ServeArgs> {
        let endpoint = self.otlp_endpoint.as_ref();
        Ok(crate::ServeArgs {
            standby_for: None,
            listen: self.listen,
            wire: Wire::from_str(&self.wire, false).map_err(anyhow::Error::msg)?,
            otlp_endpoint: endpoint.map(|url| url.parse()).transpose()?,
            at_login: false,
        })
    }

    /// The arguments that start the node the same way.
    pub(crate) fn args(&self) -> Vec<String> {
        let mut args = vec![
            "serve".to_owned(),
            "--listen".to_owned(),
            self.listen.to_string(),
            "--wire".to_owned(),
            self.wire.clone(),
        ];
        if let Some(endpoint) = &self.otlp_endpoint {
            args.extend(["--otlp-endpoint".to_owned(), endpoint.clone()]);
        }
        args
    }
}

/// The agent new jobs use when a command names none.
pub(crate) fn agent(root: &Path) -> String {
    std::fs::read_to_string(root.join(AGENT))
        .ok()
        .filter(|name| AGENTS.contains(&name.as_str()))
        .unwrap_or_else(|| AGENTS[0].to_owned())
}

pub(crate) fn save_agent(root: &Path, name: &str) -> Result<()> {
    replace(root, AGENT, name.as_bytes())
}

/// A reader sees the old file or the new one, and only this user can.
pub(crate) fn replace(root: &Path, name: &str, bytes: &[u8]) -> Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(root)?;
    file.write_all(bytes)?;
    file.persist(root.join(name))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_saved_node_starts_with_the_same_arguments() -> Result<()> {
        let dir = tempfile::tempdir()?;
        assert!(Serve::read(dir.path())?.is_none());
        let endpoint: OtlpEndpoint = "http://127.0.0.1:4318".parse()?;
        let listen = "0.0.0.0:7777".parse()?;
        Serve::new(listen, Wire::TcpTls, Some(&endpoint)).write(dir.path())?;
        let args = Serve::read(dir.path())?.context("nothing saved")?.args();
        assert_eq!(
            args[..5],
            ["serve", "--listen", "0.0.0.0:7777", "--wire", "tcp-tls"]
        );
        assert_eq!(args[6].parse::<OtlpEndpoint>()?, endpoint);
        std::fs::write(dir.path().join(SERVE), "{}")?;
        assert!(Serve::read(dir.path()).is_err());
        Serve::forget(dir.path())?;
        assert!(Serve::read(dir.path())?.is_none());
        Ok(())
    }

    #[test]
    fn a_reachable_address_replaces_a_saved_loopback_one_only() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let (open, other) = ("0.0.0.0:7777".parse()?, "0.0.0.0:9".parse()?);
        assert!(!Serve::widen(root, open)?);
        Serve::new("127.0.0.1:0".parse()?, Wire::Auto, None).write(root)?;
        for listen in [open, other, "127.0.0.1:5".parse()?] {
            assert!(Serve::widen(root, listen)?);
            assert_eq!(Serve::read(root)?.context("not saved")?.listen, open);
        }
        Ok(())
    }

    #[test]
    fn a_tunnel_fixes_a_port_the_system_picked_and_opens_nothing() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let picked = "127.0.0.1:5".parse()?;
        assert!(!Serve::pin(root, picked)?);
        for (saved, next) in [
            ("127.0.0.1:0", "127.0.0.1:5"),
            ("0.0.0.0:7777", "0.0.0.0:7777"),
            ("127.0.0.1:9", "127.0.0.1:9"),
        ] {
            Serve::new(saved.parse()?, Wire::Auto, None).write(root)?;
            assert!(Serve::pin(root, picked)?);
            assert_eq!(
                Serve::read(root)?.context("not saved")?.listen,
                next.parse()?
            );
        }
        Ok(())
    }

    #[test]
    fn a_closed_node_keeps_its_own_loopback_port() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        assert!(!Serve::narrow(root)?);
        for (saved, next) in [
            ("0.0.0.0:7777", "127.0.0.1:0"),
            ("127.0.0.1:5", "127.0.0.1:5"),
        ] {
            Serve::new(saved.parse()?, Wire::Quic, None).write(root)?;
            assert!(Serve::narrow(root)?);
            let kept = Serve::read(root)?.context("not saved")?;
            assert_eq!(kept.listen, next.parse()?);
            assert_eq!(kept.wire, "quic");
        }
        Ok(())
    }

    #[test]
    fn an_unknown_saved_agent_is_not_used() -> Result<()> {
        let dir = tempfile::tempdir()?;
        assert_eq!(agent(dir.path()), "codex");
        save_agent(dir.path(), "claude")?;
        assert_eq!(agent(dir.path()), "claude");
        std::fs::write(dir.path().join(AGENT), "other")?;
        assert_eq!(agent(dir.path()), "codex");
        Ok(())
    }
}
