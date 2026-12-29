//! TRIAL ONLY: argument helpers shared by the relay and the measuring node.

use std::error::Error;

/// Any failure, printed by `main`.
pub type AnyError = Box<dyn Error + Send + Sync>;

/// The value after `--name`, if given.
#[must_use]
pub fn arg(name: &str) -> Option<String> {
    let flag = format!("--{name}");
    let mut args = std::env::args();
    args.find(|a| *a == flag).and_then(|_| args.next())
}

/// The value after `--name`, or an error that names it.
pub fn need(name: &str) -> Result<String, AnyError> {
    arg(name).ok_or_else(|| format!("--{name} is missing").into())
}
