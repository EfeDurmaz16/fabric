//! The system's `ssh`, as Fabric runs it (ADR 0035).
//!
//! Invariant: the user's own SSH configuration, keys, agent and list of
//! known hosts decide who is reached and how. Fabric passes no option that
//! changes the check of a host key, and reads no key and no password. A
//! destination is checked before it becomes an argument, so it can never
//! be read as an option, and it stands after `--`.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use tokio::process::Command;

/// The longest destination that is accepted.
const MAX_LEN: usize = 255;

/// Options of every connection. One shared with another `ssh` (`ControlPath`)
/// would end, or live on, with that one. A server that stops answering is
/// given up after 45 seconds.
const OPTIONS: [&str; 7] = [
    "-T",
    "-a",
    "-x",
    "-oControlPath=none",
    "-oConnectTimeout=15",
    "-oServerAliveInterval=15",
    "-oServerAliveCountMax=3",
];

/// A machine as the user names it to `ssh`: `host`, `user@host`, or a
/// `Host` of the user's `ssh_config`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Destination(String);

/// Why a text is no destination.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct NotADestination(&'static str);

impl FromStr for Destination {
    type Err = NotADestination;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let (user, host) = match text.split_once('@') {
            Some((user, host)) => (Some(user), host),
            None => (None, text),
        };
        if host.is_empty() || user == Some("") || text.len() > MAX_LEN {
            return Err(NotADestination(
                "name the machine as ssh does: HOST, USER@HOST, or a Host of your ~/.ssh/config",
            ));
        }
        if host.starts_with('-') || user.is_some_and(|user| user.starts_with('-')) {
            return Err(NotADestination(
                "a user or host cannot start with -, which ssh would read as an option",
            ));
        }
        let plain = |c: char| c.is_ascii_alphanumeric() || "._-".contains(c);
        if !user.unwrap_or_default().chars().all(plain)
            || !host.chars().all(|c| plain(c) || c == ':')
        {
            return Err(NotADestination(
                "only letters, digits, dots, dashes and underscores can be in a user or host; give anything else a Host name in ~/.ssh/config and use that",
            ));
        }
        if host.matches(':').count() == 1 {
            return Err(NotADestination(
                "leave the port out; set Port for this Host in ~/.ssh/config",
            ));
        }
        Ok(Self(text.to_owned()))
    }
}

impl TryFrom<String> for Destination {
    type Error = NotADestination;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        text.parse()
    }
}

impl From<Destination> for String {
    fn from(destination: Destination) -> Self {
        destination.0
    }
}

impl fmt::Display for Destination {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Whether `ssh` may ask the user for something.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Prompt {
    /// It asks on the terminal: whether to trust a new host, or a passphrase.
    Terminal,
    /// It fails instead.
    Never,
}

fn ssh(prompt: Prompt) -> Command {
    let mut command = Command::new("ssh");
    command.args(OPTIONS);
    if prompt == Prompt::Never {
        command.arg("-oBatchMode=yes");
    }
    command
}

/// `ssh` that runs `script`, a line for the user's shell on `to`. The
/// forwards of the user's own configuration are left out, since another
/// connection may hold their ports.
#[must_use]
pub fn command(to: &Destination, script: &str, prompt: Prompt) -> Command {
    let mut command = ssh(prompt);
    command
        .args(["-oClearAllForwardings=yes", "--", &to.0, script])
        .kill_on_drop(true);
    command
}

/// `ssh` that only leads the port `local` of this machine's loopback to
/// the port `remote` of the loopback on `to`. It ends when it cannot listen.
pub(crate) fn tunnel(to: &Destination, local: u16, remote: u16) -> Command {
    let mut command = ssh(Prompt::Never);
    command
        .args(["-N", "-oExitOnForwardFailure=yes", "-L"])
        .arg(format!("127.0.0.1:{local}:127.0.0.1:{remote}"))
        .args(["--", &to.0])
        .kill_on_drop(true);
    command
}

/// What `ssh` said last on standard error, for a person, or `None` when it
/// said nothing. Its warnings, which begin with `**`, are no reason.
#[must_use]
pub fn reason(stderr: &str) -> Option<String> {
    let line = stderr
        .lines()
        .map(str::trim)
        .rfind(|line| !line.is_empty() && !line.starts_with("**"))?;
    let line: String = line.chars().filter(|c| !c.is_control()).take(300).collect();
    Some(line.trim_end_matches('.').to_owned())
}

/// Whether `ssh` was turned away for good: asking again soon would fail
/// the same way, and a server may block an address that keeps trying.
#[must_use]
pub fn is_refusal(reason: &str) -> bool {
    [
        "Permission denied",
        "Host key verification failed",
        "Too many authentication failures",
    ]
    .iter()
    .any(|text| reason.contains(text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_destination_never_reads_as_an_option_or_a_command() {
        for good in ["box", "root@203.0.113.9", "me@2001:db8::1", "a_b-c.d"] {
            assert_eq!(good.parse::<Destination>().unwrap().to_string(), good);
        }
        for bad in [
            "",
            "@",
            "me@",
            "@box",
            "-oProxyCommand=id",
            "me@-oProxyCommand=id",
            "-l@box",
            "a b",
            "a;id",
            "$(id)",
            "a\nb",
            "a@b@c",
            "box:22",
            "ssh://box",
        ] {
            assert!(bad.parse::<Destination>().is_err(), "{bad:?}");
            assert!(serde_json::from_value::<Destination>(bad.into()).is_err());
        }
        let destination = "me@box".parse().unwrap();
        let tunnel = tunnel(&destination, 5, 6);
        let args: Vec<_> = tunnel.as_std().get_args().collect();
        assert_eq!(args[args.len() - 2..], ["--", "me@box"]);
        assert!(!format!("{args:?}").contains("HostKey"));
    }

    #[test]
    fn the_reason_is_the_last_line_that_is_no_warning() {
        let said = "Welcome\r\nme@box: Permission denied (publickey).\r\n** WARNING: x\n\n";
        let reason = reason(said).unwrap();
        assert_eq!(reason, "me@box: Permission denied (publickey)");
        assert!(is_refusal(&reason));
        assert_eq!(super::reason("\n"), None);
    }
}
