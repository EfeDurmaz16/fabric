//! Local diagnostics only. Do not send the model catalog or config to peers.
use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use fabric_client::api::{DoctorReport, Fact, Reply};
use fabric_harness::ModelName;
use serde::Deserialize;

#[derive(Deserialize)]
struct Config {
    model: Option<String>,
    model_provider: Option<String>,
    openai_base_url: Option<String>,
    profile: Option<String>,
    #[serde(default)]
    profiles: BTreeMap<String, Profile>,
}

#[derive(Deserialize)]
struct Profile {
    model: Option<String>,
    model_provider: Option<String>,
    openai_base_url: Option<String>,
}

#[derive(Deserialize)]
struct Cache {
    models: Vec<Entry>,
}

#[derive(Deserialize)]
struct Entry {
    slug: String,
    visibility: String,
}

fn read(path: &Path) -> Option<String> {
    const MAX_BYTES: u64 = 4 * 1024 * 1024;
    let file = File::options()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > MAX_BYTES {
        return None;
    }
    let mut text = String::new();
    let n = file.take(MAX_BYTES + 1).read_to_string(&mut text).ok()?;
    (n as u64 <= MAX_BYTES).then_some(text)
}

pub(crate) fn codex_home(home: &Path) -> PathBuf {
    std::env::var_os("CODEX_HOME")
        .filter(|s| !s.is_empty())
        .map_or_else(|| home.join(".codex"), PathBuf::from)
}

// The planner ignores user config so that it cannot load local tools.
// Pin just the validated model. Never silently route a custom provider's
// objective or file names to the built-in provider.
pub(crate) fn planning_model(
    home: &Path,
    requested: Option<&ModelName>,
) -> Result<Option<ModelName>> {
    ensure!(home.is_absolute(), "expected an absolute Codex home");
    let path = home.join("config.toml");
    if matches!(path.symlink_metadata(), Err(e) if e.kind() == std::io::ErrorKind::NotFound) {
        return Ok(requested.cloned());
    }
    let config: Config = read(&path)
        .and_then(|text| toml::from_str(&text).ok())
        .context("check the local Codex configuration before planning")?;
    let active = config
        .profile
        .as_ref()
        .map(|name| config.profiles.get(name).context("unknown Codex profile"))
        .transpose()?;
    let provider = active
        .and_then(|p| p.model_provider.as_deref())
        .or(config.model_provider.as_deref());
    ensure!(
        provider.is_none_or(|id| id == "openai")
            && config.openai_base_url.is_none()
            && active.is_none_or(|p| p.openai_base_url.is_none()),
        "local planning requires the built-in Codex provider. Use --goal for manual jobs"
    );
    if let Some(name) = requested {
        return Ok(Some(name.clone()));
    }
    active
        .and_then(|p| p.model.as_deref())
        .or(config.model.as_deref())
        .map(|name| {
            ModelName::parse(name)
                .ok()
                .context("invalid Codex model, choose --model NAME")
        })
        .transpose()
}

fn cached(home: &Path, requested: Option<&ModelName>) -> Option<bool> {
    let name = requested
        .cloned()
        .or_else(|| planning_model(home, None).ok().flatten())?;
    let cache: Cache = serde_json::from_str(&read(&home.join("models_cache.json"))?).ok()?;
    let mut visible = cache
        .models
        .iter()
        .filter(|m| m.visibility == "list")
        .peekable();
    visible.peek()?;
    Some(visible.any(|entry| entry.slug == name.as_str()))
}

pub(crate) fn add_hints(reply: &mut Reply, home: &Path, model: Option<&ModelName>) {
    let Reply::Doctor {
        report: DoctorReport::Facts { facts },
    } = reply
    else {
        return;
    };
    let dir = codex_home(home);
    let listing = if dir.is_absolute() {
        cached(&dir, model)
    } else {
        None
    };
    annotate(facts, listing, model.is_some());
}

fn annotate(facts: &mut Vec<Fact>, listing: Option<bool>, explicit: bool) {
    let get = |key: &str| {
        facts
            .iter()
            .find(|f| f.name == key)
            .map(|f| f.value.as_str())
    };
    let login = if get("codex.version").is_none_or(|v| v.trim().is_empty()) {
        Some("Install Codex on the runner PATH, then run fabric init --check.")
    } else if get("codex.login") != Some("yes") {
        Some("Run codex login as the runner user, then run fabric init --check.")
    } else {
        None
    };
    let capacity = match get("authority.estimated_available_slots") {
        Some("0") => Some("No local slots free. Check fabric ps and the runner drain status."),
        Some("1") => {
            Some("One local slot free. Extra jobs may queue unless another runner is eligible.")
        }
        _ => None,
    };
    let (status, hint) = match listing {
        Some(true) => ("listed", None),
        Some(false) => (
            "not_listed",
            Some(
                "Check the Codex model picker. Use fabric run --model NAME for an available model. The local cache may be stale.",
            ),
        ),
        None => (
            "unknown",
            Some(
                "No usable local model selection or cache. Check the Codex model picker before running jobs.",
            ),
        ),
    };
    for (name, value) in [
        (
            "codex.model_source",
            Some(if explicit {
                "requested"
            } else {
                "local_config"
            }),
        ),
        ("codex.model_cache", Some(status)),
        ("codex.model_access", Some("unverified")),
        ("codex.model_hint", hint),
        ("codex.login_hint", login),
        ("authority.slot_hint", capacity),
    ] {
        if let Some(value) = value {
            facts.push(Fact {
                name: name.into(),
                value: value.into(),
            });
        }
    }
    facts.sort_by(|a, b| a.name.cmp(&b.name));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn no_usable_catalog_means_unknown_and_links_are_never_followed() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path();
        let model = ModelName::parse("demo").unwrap();
        let list = path.join("models_cache.json");
        assert_eq!(cached(path, Some(&model)), None);
        for contents in [
            "not json",
            r#"{"models":[]}"#,
            r#"{"models":[{"slug":"demo","visibility":"hide"}]}"#,
        ] {
            std::fs::write(&list, contents).unwrap();
            assert_eq!(cached(path, Some(&model)), None);
        }
        std::fs::write(&list, r#"{"models":[{"slug":"demo","visibility":"list"}]}"#).unwrap();
        std::fs::write(path.join("real"), "model = 'demo'").unwrap();
        symlink("real", path.join("config.toml")).unwrap();
        assert_eq!(cached(path, None), None);
        assert_eq!(cached(path, Some(&model)), Some(true));
    }

    #[test]
    fn config_cannot_redirect_custom_provider_work_to_the_default() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path();
        let config = path.join("config.toml");
        assert!(planning_model(path, None).unwrap().is_none());
        std::fs::write(
            &config,
            "model = 'first'\nprofile = 'other'\n[profiles.other]\nmodel = 'second'",
        )
        .unwrap();
        assert_eq!(
            planning_model(path, None).unwrap().unwrap().as_str(),
            "second"
        );
        let explicit = ModelName::parse("example").unwrap();
        for text in [
            "model = 'do-not-copy'\nmodel_provider = 'other'",
            "profile = 'other'\n[profiles.other]\nmodel_provider = 'other'",
            "openai_base_url = 'https://example.invalid'",
            "profile = 'missing'",
            "model = ",
        ] {
            std::fs::write(&config, text).unwrap();
            assert!(planning_model(path, Some(&explicit)).is_err());
        }
    }

    #[test]
    fn login_and_capacity_hints_do_not_depend_on_cloud_access() {
        let mut facts = vec![
            Fact {
                name: "codex.version".into(),
                value: "1".into(),
            },
            Fact {
                name: "authority.estimated_available_slots".into(),
                value: "0".into(),
            },
        ];
        annotate(&mut facts, None, false);
        assert!(facts.iter().any(|f| f.value.contains("codex login")));
        assert!(facts.iter().any(|f| f.value.contains("fabric ps")));
        assert!(facts.windows(2).all(|pair| pair[0].name < pair[1].name));
    }
}
