//! `fabric uninstall`: remove what the installer put on this machine.
//!
//! Invariant: a file goes only when the installer recorded it and it has
//! not changed since, a startup file loses only the line the installer
//! added, and the Fabric home, which holds this machine's private key and
//! the job history, goes only under `--delete-state`. The workspaces of
//! jobs in `~/fabric/jobs` are the user's work and always stay.
use std::fs;
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result};
use fabric_client::Client;
use fabric_client::api::RefusalKind;
use fabricd::paths::StateDir;
use serde_json::json;

use crate::install::{self, Installed, Origin, PROGRAMS};
use crate::{Notes, Refused, contract, login, skills, update};

#[derive(Debug, clap::Args)]
pub(crate) struct Args {
    /// Also delete the Fabric home: this machine's identity key, its paired machines and the job history.
    #[arg(long)]
    delete_state: bool,
    /// Leave the line the installer added to your shell's startup file.
    #[arg(long)]
    keep_path: bool,
    /// Remove without asking.
    #[arg(long)]
    yes: bool,
}

/// What one uninstall removes.
struct Plan {
    programs: Vec<PathBuf>,
    startup: Vec<PathBuf>,
    /// Startup files with the line that are links by now: whoever manages
    /// them has to change them.
    linked: Vec<PathBuf>,
    /// The file that starts the node at login.
    login: Option<PathBuf>,
    /// What `fabric skills add` wrote.
    skills: Vec<PathBuf>,
    state: Option<PathBuf>,
}

fn refused(reason: &str, message: String) -> anyhow::Error {
    Refused::local(RefusalKind::Failed, reason, message).into()
}

/// Refuses while a node or an agent of this Fabric home is at work.
async fn refuse_at_work(client: &Client, state: &StateDir) -> Result<()> {
    if install::node_runs(client).await? {
        return Err(refused(
            "node_running",
            "This machine's Fabric node still runs, and stopping it interrupts its jobs. Nothing was removed. When they are done, run fabric stop, then fabric uninstall again.".into(),
        ));
    }
    let agents = fabricd::agents_at_work(state)
        .await
        .context("Cannot tell whether an agent still works here. Nothing was removed")?;
    if agents.is_empty() {
        return Ok(());
    }
    let pids: Vec<_> = agents.iter().map(ToString::to_string).collect();
    Err(refused(
        "jobs_running",
        format!(
            "No node runs, but an agent it started still works. Nothing was removed. Wait until it ends, or stop it with kill {}, then run fabric uninstall again.",
            pids.join(" ")
        ),
    ))
}

/// Holds the lock a node holds for its whole life, so none starts while its
/// files go.
fn hold(state: &StateDir) -> Result<Option<fs::File>> {
    let file = match fs::File::open(state.lock()) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("open {}", state.lock().display())),
    };
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(fs::TryLockError::WouldBlock) => Err(refused(
            "node_running",
            "A Fabric node is starting or stopping here. Nothing was removed. Run fabric uninstall again in a moment.".into(),
        )),
        Err(fs::TryLockError::Error(e)) => Err(e.into()),
    }
}

/// The Fabric home, when it is certain that it is one. `FABRIC_HOME` can
/// name any directory, and this one is deleted whole.
fn deletable(home: &Path, state: &StateDir) -> Result<Option<PathBuf>> {
    let root = state.root();
    let meta = match fs::symlink_metadata(root) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("read {}", root.display())),
    };
    let real = root.canonicalize()?;
    if !meta.is_dir()
        || meta.uid() != rustix::process::geteuid().as_raw()
        || home.starts_with(&real)
        || !state.node_key().is_file()
    {
        return Err(refused(
            "not_a_fabric_home",
            format!(
                "{} is not a directory that holds only a Fabric home, so Fabric does not delete it. Nothing was removed. To keep it, leave out --delete-state.",
                root.display()
            ),
        ));
    }
    // A job whose own directory was not usable here works in the Fabric
    // home, and copies of a workspace are set aside there. Nothing deletes
    // those files for the user.
    for job in fs::read_dir(state.jobs()).into_iter().flatten().flatten() {
        for name in ["work", "departed", "orphan"] {
            let files = job.path().join(name);
            if fs::symlink_metadata(&files).is_ok() {
                return Err(refused(
                    "workspace_in_state",
                    format!(
                        "{} holds files a job worked on. Nothing was removed. Move what you need out of it and delete it, or leave out --delete-state.",
                        files.display()
                    ),
                ));
            }
        }
    }
    Ok(Some(root.to_owned()))
}

impl Plan {
    fn lines(&self, home: &Path, state: &StateDir, installed: &Installed) -> Vec<String> {
        let mut lines = vec!["This removes:".to_owned()];
        lines.extend(
            self.programs
                .iter()
                .map(|path| format!("  {}", path.display())),
        );
        for file in &self.startup {
            lines.push(format!("  the PATH line in {}", file.display()));
        }
        if let Some(entry) = &self.login {
            lines.push(format!(
                "  {}, which starts the node when you log in",
                entry.display()
            ));
        }
        for skill in &self.skills {
            lines.push(format!(
                "  {}, which tells coding agents about Fabric",
                skill.display()
            ));
        }
        if let Some(root) = &self.state {
            lines.push(format!(
                "  {}, with this machine's identity key, its paired machines, its job history and saved results. This cannot be undone.",
                root.display()
            ));
            match fabricd::unfinished_jobs(state) {
                Ok(0) => {}
                Ok(jobs) => lines.push(format!("    Unfinished jobs in it: {jobs}")),
                Err(_) => lines.push("    Whether it has unfinished jobs cannot be read.".into()),
            }
        }
        let mut kept: Vec<String> = self
            .linked
            .iter()
            .map(|file| {
                format!(
                    "  the PATH line in {}, which is a symlink. Remove the line yourself.",
                    file.display()
                )
            })
            .collect();
        for name in PROGRAMS {
            let path = installed.bin.join(name);
            if fs::symlink_metadata(&path).is_ok() && !self.programs.contains(&path) {
                kept.push(format!(
                    "  {}, which the installer did not put there or which changed since",
                    path.display()
                ));
            }
        }
        if self.state.is_none() && state.root().exists() {
            kept.push(format!(
                "  {}, with this machine's identity key and its job history. --delete-state deletes it.",
                state.root().display()
            ));
        }
        let jobs = home.join("fabric/jobs");
        if jobs.exists() {
            kept.push(format!("  {}, the files your jobs work on", jobs.display()));
        }
        let machines = fabricd::ssh_machines(state);
        if !machines.is_empty() {
            kept.push(format!(
                "  Fabric on {}, which you added over SSH. To remove it, run on that machine: fabric stop, then fabric uninstall",
                machines.join(", ")
            ));
        }
        if !kept.is_empty() {
            lines.push("It keeps:".to_owned());
            lines.extend(kept);
        }
        let others = if self.startup.is_empty() {
            Vec::new()
        } else {
            other_programs(&installed.bin)
        };
        if !others.is_empty() {
            lines.push(format!(
                "A new terminal may no longer find what else is in {}: {}. To keep the PATH line, use --keep-path.",
                installed.bin.display(),
                others.join(", ")
            ));
        }
        lines
    }
}

/// What else the PATH line makes a shell find.
fn other_programs(bin: &Path) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(bin)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| !name.starts_with('.') && !PROGRAMS.contains(&name.as_str()))
        .collect();
    names.sort();
    names
}

/// Asks on the terminal. Anything but one of `words` is a no.
pub(crate) fn confirm(question: &str, words: &[&str]) -> Result<bool> {
    let mut stderr = std::io::stderr();
    write!(stderr, "{question} ")?;
    stderr.flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    Ok(words.contains(&answer.trim()))
}

fn remove(path: &Path) -> Result<()> {
    fs::remove_file(path).with_context(|| format!("remove {}", path.display()))
}

pub(crate) async fn run(args: &Args, run: &contract::Run) -> Result<ExitCode> {
    let home = crate::home()?;
    let state = crate::state_dir(&home)?;
    let installed = match install::origin(&home)? {
        Origin::Installer(installed) => installed,
        Origin::Other(other) => return Err(other.uninstall_refusal()),
    };
    refuse_at_work(&crate::client(&state), &state).await?;
    let _install = installed.lock()?;
    let _node = hold(&state)?;
    let mut programs = Vec::new();
    for name in PROGRAMS {
        if installed.owns(name)? {
            programs.push(installed.bin.join(name));
        }
    }
    let (startup, linked) = if args.keep_path {
        (Vec::new(), Vec::new())
    } else {
        install::startup_files(&home)
            .into_iter()
            .partition(|file| fs::symlink_metadata(file).is_ok_and(|meta| meta.is_file()))
    };
    let plan = Plan {
        programs,
        startup,
        linked,
        login: login::entry(state.root()),
        skills: skills::written(&home),
        state: if args.delete_state {
            deletable(&home, &state)?
        } else {
            None
        },
    };
    let lines = plan.lines(&home, &state, &installed);
    run.notes().print(&lines)?;
    if !args.yes {
        if !run.modes.interactive {
            let mut refusal = Refused::local(
                RefusalKind::NeedsForce,
                "confirmation_required",
                "Nothing was removed. fabric uninstall needs a yes to remove these files.".into(),
            );
            refusal.data = Some(json!({ "plan": lines }));
            return Err(refusal.into());
        }
        let agreed = confirm(
            "Remove these files? [y/N]",
            &["y", "Y", "yes", "Yes", "YES"],
        )? && (plan.state.is_none()
            || confirm(
                "To delete the identity key and the job history, type delete:",
                &["delete"],
            )?);
        if !agreed {
            Notes::Stderr.print(&["Nothing was removed."])?;
            return Ok(ExitCode::from(1));
        }
    }

    // A node that was killed can have left one running.
    fabricd::end_left_ssh(&state).await;

    // `fabric` goes last of all, so that a removal cut short can be run again.
    for file in &plan.startup {
        install::remove_path_line(file)?;
    }
    // Before the state, which says where the file is.
    if plan.login.is_some() {
        login::turn(&home, &state, login::Toggle::Off)?;
    }
    for skill in &plan.skills {
        skills::remove_file(skill)?;
    }
    if let Some(root) = &plan.state {
        fs::remove_dir_all(root).with_context(|| format!("delete {}", root.display()))?;
    }
    update::clear_leftovers(&installed.bin)?;
    for program in &plan.programs {
        remove(program)?;
    }
    remove(&installed.receipt)?;
    // Only when nothing else is in it.
    let _ = installed.receipt.parent().map(fs::remove_dir);

    if run.modes.json {
        contract::print_document(
            run.modes,
            &json!({
                "outcome": "removed",
                "programs": plan.programs,
                "startup_files": plan.startup,
                "login_entry": plan.login,
                "skills": plan.skills,
                "state_deleted": plan.state.is_some(),
                "left_startup_files": plan.linked,
            }),
        )?;
    } else {
        Notes::Stdout.print(&["Removed Fabric."])?;
    }
    Ok(ExitCode::SUCCESS)
}
