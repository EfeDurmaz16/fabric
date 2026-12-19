// The daemon still gets a process to supervise for each lease. Only the
// ACP protocol handler persists. One connection holds exactly one session.
use std::env;
use std::io::{self, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::thread;

fn main() -> io::Result<()> {
    let invalid = || io::Error::from(io::ErrorKind::InvalidInput);
    let mut args = env::args_os().skip(1);
    if let Some(arg) = args.next() {
        if arg == "--version" && args.next().is_none() {
            println!("fabric-lease 1.0.0");
            return Ok(());
        }
        return Err(invalid());
    }

    let home = PathBuf::from(env::var_os("HOME").ok_or_else(invalid)?);
    let cwd = env::current_dir()?;
    let path = cwd.to_str().ok_or_else(invalid)?;
    if !home.is_absolute() || !cwd.is_absolute() || path.contains(['\n', '\r']) {
        return Err(invalid());
    }
    let mut output = UnixStream::connect(home.join("resident.sock"))?;
    writeln!(output, "{path}")?;
    let mut input = output.try_clone()?;
    // Relay in both directions so cancellation can interrupt a pending turn.
    thread::spawn(move || {
        let _ = io::copy(&mut io::stdin().lock(), &mut input);
        let _ = input.shutdown(Shutdown::Write);
    });
    io::copy(&mut output, &mut io::stdout().lock())?;
    Ok(())
}
