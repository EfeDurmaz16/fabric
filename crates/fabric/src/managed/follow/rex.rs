//! One terminal record for a local batch. Only fixed state strings and a
//! canonical batch ID can cross this boundary. Never replay the original argv.
use std::fmt::Write as _;
use std::io::{self, Write};
use std::time::{SystemTime, UNIX_EPOCH};

use data_encoding::{BASE64, HEXLOWER};
use fabric_core::id::ChunkId;
use fabric_core::managed::launch::AgentState;
use ring::digest;

use super::Observation;
use crate::contract::Modes;

pub(super) struct Reporter {
    batch: ChunkId,
    token: Option<String>,
    last: Option<&'static str>,
}

impl Reporter {
    pub(super) fn for_batch(modes: Modes, batch: &str) -> Option<Self> {
        Self::configured(modes, batch, |name| std::env::var_os(name))
    }

    fn configured(
        modes: Modes,
        batch: &str,
        env: impl Fn(&str) -> Option<std::ffi::OsString>,
    ) -> Option<Self> {
        if modes.json
            || !modes.interactive
            || !modes.stdout_tty
            || !modes.rich
            || env("FABRIC_REX").is_none_or(|value| value != "1")
        {
            return None;
        }
        let batch = batch.parse().ok()?;
        // A new shell may point to a different authority. Never include a
        // private state path or rely on a transient override surviving.
        let custom_home = env(fabricd::paths::STATE_DIR_ENV).is_some_and(|value| !value.is_empty());
        let token = if custom_home {
            None
        } else {
            env("OSC7577_TOKEN")
                .and_then(|value| value.into_string().ok())
                .filter(|token| valid_token(token))
        };
        Some(Self {
            batch,
            token,
            last: None,
        })
    }

    pub(super) fn update(&mut self, rows: &[Option<Observation>], remaining: usize) {
        let status = summary(
            rows.iter()
                .flatten()
                .map(|row| (row.state, row.activity.as_ref().map(|event| &event.state))),
            remaining,
        );
        self.emit(status, remaining == 0);
    }

    pub(super) fn interrupt(&mut self) {
        if self.last.is_some() {
            self.emit("idle", true);
        }
    }

    fn emit(&mut self, status: &'static str, finished: bool) {
        let time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let frames = self.frames(status, finished, time);
        // Like progress notes, never put these bytes on the answer stream.
        // A lost terminal does not change the outcome of a job.
        let _ = io::stderr().lock().write_all(frames.as_bytes());
    }

    fn frames(&mut self, status: &'static str, finished: bool, time: u64) -> String {
        let previous = self.last.replace(status);
        let mut frames = String::new();
        // No Drop cleanup. Terminal loss, SIGHUP and SIGTERM must preserve
        // the record. Only an explicit interrupt or a completed watch clears it.
        if let Some(token) = &self.token
            && time > 0
            && matches!((previous, finished), (None, false) | (Some(_), true))
        {
            frames = resume(
                token,
                std::process::id(),
                time,
                (!finished).then_some(self.batch),
            );
        }
        if previous != Some(status) {
            let _ = write!(frames, "\x1b]7501;state={status}:app=fabric\x1b\\");
        }
        frames
    }
}

fn valid_token(token: &str) -> bool {
    (22..=64).contains(&token.len())
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

// OSC 7577 specifies SHA-256(body || ":" || token). Keep the secret out
// of the body, error paths and child processes.
fn resume(token: &str, pid: u32, time: u64, batch: Option<ChunkId>) -> String {
    let action = match batch {
        Some(id) => {
            let argv = ["fabric", "ps", &id.to_string(), "--watch"]
                .map(|arg| BASE64.encode(arg.as_bytes()))
                .join(",");
            format!("argv={argv}")
        }
        None => "clear=1".to_owned(),
    };
    let body = format!("pid={pid}:time={time}:{action}");
    let mut hash = digest::Context::new(&digest::SHA256);
    hash.update(body.as_bytes());
    hash.update(b":");
    hash.update(token.as_bytes());
    let mac = HEXLOWER.encode(hash.finish().as_ref());
    format!("\x1b]7577;{body}:mac={mac}\x1b\\")
}

fn summary<'a>(
    rows: impl Iterator<Item = (&'a str, Option<&'a AgentState>)>,
    remaining: usize,
) -> &'static str {
    let mut status = if remaining == 0 { "done" } else { "idle" };
    for (state, activity) in rows {
        match state {
            "failed" if remaining == 0 => return "error",
            "cancelled" if remaining == 0 => status = "idle",
            "failed" | "cancelled" | "succeeded" => {}
            // A previous attempt's last activity cannot block a retry.
            "running" => match activity {
                Some(AgentState::WaitingForPermission) => return "blocked:kind=permission",
                Some(AgentState::WaitingForAuth) => return "blocked:kind=auth",
                Some(AgentState::WaitingForInput) => return "blocked:kind=question",
                Some(AgentState::RequiresAction) => return "blocked",
                Some(AgentState::Idle) => {}
                _ => status = "working",
            },
            _ => status = "working",
        }
    }
    status
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "dummy-token-replace-me";
    const TTY: Modes = Modes {
        json: false,
        interactive: true,
        rich: true,
        stdout_tty: true,
        color: false,
        help_color: false,
        debug: false,
    };

    fn configured(
        modes: Modes,
        batch: &str,
        opt_in: Option<&str>,
        token: Option<&str>,
        home: Option<&str>,
    ) -> Option<Reporter> {
        Reporter::configured(modes, batch, |name| match name {
            "FABRIC_REX" => opt_in.map(Into::into),
            "OSC7577_TOKEN" => token.map(Into::into),
            "FABRIC_HOME" => home.map(Into::into),
            _ => None,
        })
    }

    #[test]
    fn only_opted_in_interactive_batch_views_report() {
        let batch = ChunkId::of(b"private").to_string();
        let report = |modes, id: &str, flag| configured(modes, id, flag, Some(TOKEN), None);
        assert!(report(TTY, &batch, None).is_none());
        assert!(report(TTY, &batch, Some("0")).is_none());
        assert!(report(TTY, "--approve", Some("1")).is_none());
        assert!(report(TTY, &batch.to_uppercase(), Some("1")).is_none());
        for modes in [
            Modes { json: true, ..TTY },
            Modes { rich: false, ..TTY },
            Modes {
                stdout_tty: false,
                ..TTY
            },
            Modes {
                interactive: false,
                ..TTY
            },
        ] {
            assert!(report(modes, &batch, Some("1")).is_none());
        }
    }

    #[test]
    fn invalid_token_or_custom_home_only_reports_status() {
        let batch = ChunkId::of(b"private").to_string();
        for (token, home) in [
            (None, None),
            (Some(""), None),
            (Some("too-short"), None),
            (Some("dummy-token-replace-me."), None),
            (Some("dummy-token-replace-me\n"), None),
            (Some(TOKEN), Some("/private/other-authority")),
        ] {
            let mut reporter = configured(TTY, &batch, Some("1"), token, home).unwrap();
            assert_eq!(
                reporter.frames("working", false, 1),
                "\x1b]7501;state=working:app=fabric\x1b\\"
            );
            assert_eq!(
                reporter.frames("done", true, 2),
                "\x1b]7501;state=done:app=fabric\x1b\\"
            );
        }
        assert!(valid_token(&"_".repeat(64)));
        assert!(!valid_token(&"x".repeat(65)));
    }

    #[test]
    fn matches_the_published_7577_clear_vector() {
        assert_eq!(
            resume(TOKEN, 74877, 1_795_543_200, None),
            "\x1b]7577;pid=74877:time=1795543200:clear=1:mac=c30603369f98fef581a4098be889175b0c74f0641e49f8b25f4326cb38f97c93\x1b\\"
        );
    }

    #[test]
    fn only_reconnects_to_watch_and_clears_on_exit() {
        let batch = ChunkId::of(b"private").to_string();
        let reporter = || configured(TTY, &batch, Some("1"), Some(TOKEN), None).unwrap();
        let mut active = reporter();
        let start = active.frames("working", false, 1);
        assert!(!start.contains(TOKEN));
        let (_, rest) = start.split_once(":argv=").unwrap();
        let (args, _) = rest.split_once(":mac=").unwrap();
        let decoded: Vec<_> = args
            .split(',')
            .map(|arg| String::from_utf8(BASE64.decode(arg.as_bytes()).unwrap()).unwrap())
            .collect();
        assert_eq!(decoded, ["fabric", "ps", &batch, "--watch"]);
        assert!(active.frames("working", false, 2).is_empty());
        assert_eq!(
            active.frames("blocked:kind=auth", false, 3),
            "\x1b]7501;state=blocked:kind=auth:app=fabric\x1b\\"
        );
        let stop = active.frames("idle", true, 4);
        assert!(stop.contains(":time=4:clear=1:mac="));
        assert!(!stop.contains(TOKEN));
        assert!(!reporter().frames("done", true, 1).contains("7577"));
    }

    #[test]
    fn explicit_user_waits_win_over_work_and_stale_attempts_never_block() {
        use AgentState::{
            Generating, RequiresAction, WaitingForAuth, WaitingForDependency, WaitingForInput,
            WaitingForPermission,
        };
        let status = |state| {
            summary(
                [("running", Some(&Generating)), ("running", Some(state))].into_iter(),
                2,
            )
        };
        assert_eq!(status(&WaitingForPermission), "blocked:kind=permission");
        assert_eq!(status(&WaitingForInput), "blocked:kind=question");
        assert_eq!(status(&WaitingForAuth), "blocked:kind=auth");
        assert_eq!(status(&RequiresAction), "blocked");
        assert_eq!(status(&WaitingForDependency), "working");
        let one =
            |state, remaining| summary(std::iter::once((state, Some(&WaitingForAuth))), remaining);
        assert_eq!(one("lost", 1), "working");
        assert_eq!(one("succeeded", 0), "done");
        assert_eq!(one("cancelled", 0), "idle");
        assert_eq!(one("failed", 0), "error");
    }
}
