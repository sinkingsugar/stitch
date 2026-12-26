//! Consolidated integration tests for `stitch-cli`.
//!
//! `shell_helper` stays standalone because it installs a process-wide
//! `pthread_atfork` handler on macOS.

mod browser;
mod fleet_migrate;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod guard_asks;
mod guest;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod land;
mod restart;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod sandbox;
mod self_update;
#[cfg(target_os = "linux")]
mod service;
mod vault_migration;
