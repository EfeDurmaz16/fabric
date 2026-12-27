//! Whether an installed agent can run a turn here: is somebody signed in,
//! and has its account quota left.
//!
//! Invariant: only a clear answer makes a node refuse work. A sign-in check
//! that fails to answer, and a failure that is not surely a usage limit,
//! change nothing. A "yes" is kept for `SIGNED_IN_TTL` and dropped when a
//! turn fails here; a "no" is never kept for a later question, so signing
//! in is seen by the next placement. A limit lives in this process alone:
//! it ends at its time, at a turn that succeeds, or with the daemon. No
//! account name or token is read, kept or logged.

use std::path::{Path, PathBuf};
use std::sync::Mutex as StdMutex;
use std::time::{Duration, Instant};

use fabric_core::harness::HarnessKind;
use fabric_core::managed::readiness::Unready;
use tokio::sync::Mutex;

use super::versions::Versions;
use crate::clock::now_ms;
use crate::facts::{Tool, signed_in};
use crate::node::lock;
use crate::tool_env::ToolEnv;

/// How long a sign-in may be reused: long enough that a batch of
/// placements asks the agent once.
const SIGNED_IN_TTL: Duration = Duration::from_secs(30);

/// How long one advert waits for the sign-in check, the wait for another
/// advert's check included. It is inside the probe bound of 5 s, so a
/// command that hangs costs the check and not the advert.
const SIGN_IN_BOUND: Duration = Duration::from_secs(3);

/// How long a limit without a usable reset time keeps the node from
/// offering the agent.
const COOL_DOWN_MS: u64 = 15 * 60 * 1000;

/// The names under which a job brings its own account to an agent. This
/// node's sign-in and limits say nothing about such a job.
const OWN_ACCOUNT: [&str; 6] = [
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "CODEX_ACCESS_TOKEN",
    "CODEX_API_KEY",
    "OPENAI_API_KEY",
];

/// Whether a job with the secrets `names` runs on an account of its own.
pub(crate) fn own_account<'a>(mut names: impl Iterator<Item = &'a str>) -> bool {
    names.any(|name| OWN_ACCOUNT.contains(&name))
}

struct SignIn {
    started: Instant,
    env: ToolEnv,
    answer: Option<bool>,
}

impl SignIn {
    /// Whether this answer serves a question asked at `asked`: a "yes"
    /// while it is fresh, and any answer measured after the question, so
    /// adverts that wait for one check share it.
    fn serves(&self, env: &ToolEnv, asked: Instant) -> bool {
        self.env == *env
            && (self.started >= asked
                || (self.answer == Some(true) && self.started.elapsed() < SIGNED_IN_TTL))
    }
}

#[derive(Default)]
struct Agent {
    sign_in: Mutex<Option<SignIn>>,
    limited_until_ms: StdMutex<Option<u64>>,
}

/// What this node knows of the two agents it can judge.
#[derive(Default)]
pub(crate) struct Readiness {
    /// Version hints for the local initial placement probe only.
    pub(super) versions: Versions,
    claude: Agent,
    codex: Agent,
}

impl Readiness {
    fn agent(&self, kind: &HarnessKind) -> Option<(&Agent, Tool)> {
        match kind {
            HarnessKind::ClaudeCode => Some((&self.claude, Tool::ClaudeLogin)),
            HarnessKind::Codex => Some((&self.codex, Tool::CodexLogin)),
            _ => None,
        }
    }

    /// Why `kind`, installed here, cannot run a turn now; `None` when it
    /// can or when nothing clear says otherwise.
    pub(super) async fn unready(
        &self,
        kind: &HarnessKind,
        home: &Path,
        env: &ToolEnv,
    ) -> Option<Unready> {
        let (agent, login) = self.agent(kind)?;
        let asked = Instant::now();
        let check = async {
            let mut kept = agent.sign_in.lock().await;
            if let Some(kept) = kept.as_ref().filter(|kept| kept.serves(env, asked)) {
                return kept.answer;
            }
            let started = Instant::now();
            *kept = None;
            let answer = signed_in(home, env, login, SIGN_IN_BOUND)
                .await
                .filter(|yes| {
                    *yes || *kind != HarnessKind::Codex || needs_login(&codex_home(home))
                });
            *kept = Some(SignIn {
                started,
                env: env.clone(),
                answer,
            });
            answer
        };
        if let Ok(Some(false)) = tokio::time::timeout(SIGN_IN_BOUND, check).await {
            return Some(Unready::SignedOut);
        }
        let mut limit = lock(&agent.limited_until_ms);
        if limit.is_some_and(|until| until <= now_ms()) {
            *limit = None;
        }
        limit.map(|until_ms| Unready::Limited { until_ms })
    }

    /// `kind` met a usage limit here that resets at `resets_ms`, if it said.
    pub(crate) fn limited(&self, kind: &HarnessKind, resets_ms: Option<u64>) {
        if let Some((agent, _)) = self.agent(kind) {
            let until = resets_ms.unwrap_or_else(|| now_ms().saturating_add(COOL_DOWN_MS));
            *lock(&agent.limited_until_ms) = Some(until);
        }
    }

    /// A turn of `kind` on this node's account ended. One that worked ends
    /// a limit; one that did not may have lost its sign-in, so the next
    /// placement asks again.
    pub(crate) async fn turn_ended(&self, kind: &HarnessKind, worked: bool) {
        let Some((agent, _)) = self.agent(kind) else {
            return;
        };
        if worked {
            *lock(&agent.limited_until_ms) = None;
        } else {
            *agent.sign_in.lock().await = None;
        }
    }
}

/// Where Codex on this node reads its configuration.
fn codex_home(home: &Path) -> PathBuf {
    std::env::var_os("CODEX_HOME")
        .filter(|dir| !dir.is_empty())
        .map_or_else(|| home.join(".codex"), PathBuf::from)
}

/// Whether the Codex configured in `dir` needs its own sign-in. One set to
/// another provider or base URL runs without it, and `codex login status`
/// still answers no.
fn needs_login(dir: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(dir.join("config.toml")) else {
        return true;
    };
    let Ok(config) = text.parse::<toml::Table>() else {
        return true;
    };
    let profile = config
        .get("profile")
        .and_then(toml::Value::as_str)
        .and_then(|name| config.get("profiles")?.get(name)?.as_table());
    let set = |key: &str| {
        profile
            .and_then(|profile| profile.get(key))
            .or_else(|| config.get(key))
            .and_then(toml::Value::as_str)
    };
    set("openai_base_url").is_none() && set("model_provider").is_none_or(|id| id == "openai")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake_tool;

    /// A home whose stand-in `codex` counts its runs in `runs`, and answers
    /// `login status` with the code in `code`, or hangs when it is `hang`.
    struct Fake {
        dir: tempfile::TempDir,
        env: ToolEnv,
        readiness: Readiness,
    }

    impl Fake {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let bin = dir.path().join("bin");
            std::fs::create_dir(&bin).unwrap();
            let root = dir.path().display();
            fake_tool::write(
                &bin.join("codex"),
                &format!(
                    "#!/bin/sh\n{}echo run >> '{root}/runs'\nread -r code < '{root}/code'\n\
                     [ \"$code\" != hang ] || exec sleep 60\nexit \"$code\"\n",
                    fake_tool::WARM_GUARD
                ),
            );
            let path = std::env::join_paths([bin, "/bin".into(), "/usr/bin".into()]).unwrap();
            let env = ToolEnv::from_vars(|name| (name == "PATH").then(|| path.clone()));
            let fake = Self {
                dir,
                env,
                readiness: Readiness::default(),
            };
            fake.answers("0");
            fake
        }

        fn answers(&self, code: &str) {
            std::fs::write(self.dir.path().join("code"), format!("{code}\n")).unwrap();
        }

        async fn unready(&self) -> Option<Unready> {
            self.readiness
                .unready(&HarnessKind::Codex, self.dir.path(), &self.env)
                .await
        }

        fn runs(&self) -> usize {
            std::fs::read_to_string(self.dir.path().join("runs")).map_or(0, |t| t.lines().count())
        }
    }

    #[tokio::test]
    async fn only_a_clear_no_is_signed_out_and_only_a_yes_is_kept() {
        let fake = Fake::new();
        // Any code but 0 and 1 says nothing.
        fake.answers("2");
        assert_eq!(fake.unready().await, None);
        fake.answers("1");
        assert_eq!(fake.unready().await, Some(Unready::SignedOut));
        assert_eq!(fake.unready().await, Some(Unready::SignedOut));
        assert_eq!(fake.runs(), 3, "neither answer is kept");
        // Signing in is seen at once, and then not asked again.
        fake.answers("0");
        assert_eq!(fake.unready().await, None);
        fake.answers("1");
        assert_eq!(fake.unready().await, None);
        assert_eq!(fake.runs(), 4);
        // Until it is old, or a turn fails.
        let mut kept = fake.readiness.codex.sign_in.lock().await;
        kept.as_mut().unwrap().started -= SIGNED_IN_TTL;
        drop(kept);
        assert_eq!(fake.unready().await, Some(Unready::SignedOut));
        fake.answers("0");
        assert_eq!(fake.unready().await, None);
        fake.answers("1");
        fake.readiness.turn_ended(&HarnessKind::Codex, false).await;
        assert_eq!(fake.unready().await, Some(Unready::SignedOut));
    }

    #[tokio::test]
    async fn a_command_that_hangs_says_nothing_within_the_bound() {
        let fake = Fake::new();
        fake.answers("hang");
        let asked = Instant::now();
        let (a, b, c) = tokio::join!(fake.unready(), fake.unready(), fake.unready());
        assert_eq!((a, b, c), (None, None, None));
        assert!(asked.elapsed() < Duration::from_millis(super::super::PROBE_BOUND_MS.into()));
    }

    #[tokio::test]
    async fn adverts_that_ask_together_share_a_check() {
        let fake = Fake::new();
        fake.answers("1");
        let (a, b, c, d) = tokio::join!(
            fake.unready(),
            fake.unready(),
            fake.unready(),
            fake.unready()
        );
        let answers = [a, b, c, d];
        assert!(answers.iter().all(|a| *a == Some(Unready::SignedOut)));
        assert!(fake.runs() <= 2, "{} checks", fake.runs());
    }

    #[test]
    fn another_provider_needs_no_sign_in() {
        let dir = tempfile::tempdir().unwrap();
        assert!(needs_login(dir.path()), "no configuration");
        for (config, needed) in [
            ("model_provider = 'gateway'", false),
            ("openai_base_url = 'https://example.invalid'", false),
            (
                "profile = 'p'\n[profiles.p]\nmodel_provider = 'gateway'",
                false,
            ),
            ("model_provider = 'openai'", true),
            ("model = 'any'", true),
            ("not toml", true),
        ] {
            std::fs::write(dir.path().join("config.toml"), config).unwrap();
            assert_eq!(needs_login(dir.path()), needed, "{config}");
        }
    }

    #[tokio::test]
    async fn a_limit_ends_at_its_time_or_at_a_turn_that_works() {
        let fake = Fake::new();
        let codex = HarnessKind::Codex;
        let until_ms = now_ms() + 60_000;
        fake.readiness.limited(&codex, Some(until_ms));
        assert_eq!(fake.unready().await, Some(Unready::Limited { until_ms }));
        fake.readiness.turn_ended(&codex, false).await;
        assert_eq!(fake.unready().await, Some(Unready::Limited { until_ms }));
        fake.readiness.turn_ended(&codex, true).await;
        assert_eq!(fake.unready().await, None);
        fake.readiness.limited(&codex, Some(now_ms()));
        assert_eq!(fake.unready().await, None);
        let before = now_ms();
        fake.readiness.limited(&codex, None);
        let Some(Unready::Limited { until_ms }) = fake.unready().await else {
            panic!("no cool-down");
        };
        assert!((before + COOL_DOWN_MS..=now_ms() + COOL_DOWN_MS).contains(&until_ms));
    }
}
