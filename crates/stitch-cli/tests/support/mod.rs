//! Shared by the CLI's tests.

use std::ffi::OsStr;
use std::process::Command;

/// Where a `stitch` that a test spawns reads Google's agy sign-in: a home
/// that is not there. A release build would read the user's, when the test
/// is run without cargo (which sets the same variable).
pub const NO_AGY: (&str, &str) = ("STITCH_AGY_HOME", "/nonexistent/no-agy-sign-in");

/// The `stitch` at `exe`, to run with no agy sign-in.
pub fn stitch(exe: impl AsRef<OsStr>) -> Command {
  let mut cmd = Command::new(exe);
  cmd.env(NO_AGY.0, NO_AGY.1);
  cmd
}
