//! A stand-in for `ssh` in the tests of `fabric add` (ADR 0035). The other
//! machine is another home directory here: a command runs under it with
//! the short `PATH` a real one gives, and `-L` forwards TCP on loopback.
//! It connects to no host and opens no port outside loopback.
//!
//! `FAKE_SSH` names its directory:
//! - `home`: the home of the other machine.
//! - `log`: each run's arguments, as one line of JSON.
//! - `refuse`: if it exists, every run ends as a refused login does, with
//!   its text.
//! - `refuse-tunnel`: the same, for a run with `-L`.
//! - `slow-tunnel`: if it exists, a run with `-L` forwards after a second.

use std::io::Write;
use std::net::{TcpListener, TcpStream};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, ExitCode};

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(error) => {
            let _ = writeln!(std::io::stderr(), "fake ssh: {error}");
            ExitCode::from(255)
        }
    }
}

fn run() -> Result<ExitCode, Box<dyn std::error::Error>> {
    let root = PathBuf::from(std::env::var_os("FAKE_SSH").ok_or("FAKE_SSH is not set")?);
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(root.join("log"))?;
    writeln!(log, "{}", serde_json::to_string(&args)?)?;
    let forward = args
        .iter()
        .position(|arg| arg == "-L")
        .and_then(|at| args.get(at + 1));
    let refuse = ["refuse", "refuse-tunnel"];
    for name in &refuse[..if forward.is_some() { 2 } else { 1 }] {
        if let Ok(why) = std::fs::read_to_string(root.join(name)) {
            writeln!(std::io::stderr(), "{why}")?;
            return Ok(ExitCode::from(255));
        }
    }
    if let Some(forward) = forward {
        let ports: Vec<&str> = forward.split(':').collect();
        let [host, port, to, to_port] = ports[..] else {
            return Err("a forward has four parts".into());
        };
        if root.join("slow-tunnel").exists() {
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
        let listener = TcpListener::bind((host, port.parse()?))?;
        let to = (to.to_owned(), to_port.parse::<u16>()?);
        for client in listener.incoming() {
            let (client, to) = (client?, to.clone());
            std::thread::spawn(move || {
                if let Ok(server) = TcpStream::connect(to) {
                    join(&client, &server);
                }
            });
        }
        return Ok(ExitCode::SUCCESS);
    }
    let after = args.iter().position(|arg| arg == "--").ok_or("no --")?;
    let command = args.get(after + 2..).unwrap_or_default().join(" ");
    let home = root.join("home");
    let error = Command::new("/bin/sh")
        .args(["-c", &command])
        .env_clear()
        .env("HOME", &home)
        .env("PATH", "/usr/bin:/bin")
        .env("FAKE_SSH", &root)
        .current_dir(&home)
        .exec();
    Err(error.into())
}

/// Copies both ways until both ends are done.
fn join(client: &TcpStream, server: &TcpStream) {
    std::thread::scope(|scope| {
        for (from, to) in [(client, server), (server, client)] {
            scope.spawn(move || {
                let (mut from, mut into) = (from, to);
                let _ = std::io::copy(&mut from, &mut into);
                let _ = to.shutdown(std::net::Shutdown::Write);
            });
        }
    });
}
