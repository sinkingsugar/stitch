//! Consolidated integration tests for `stitch-node`.
//!
//! Folding independent test modules into a single integration test binary
//! avoids linking `stitch-node` and its dependency graph dozens of times on
//! every `cargo test` run. Tests that need their own process or custom harness
//! stay as standalone targets beside this directory (`mcp`, `remote_tools`,
//! `secrets`, `ssh`, `embedded`, `client_ws_flood`).

mod support;

mod actions;
mod app_services;
mod app_threads;
mod apps;
mod artefacts;
mod browser;
mod browser_upload_chrome;
mod calls;
mod client_blob;
mod client_ws;
mod compaction;
mod context;
mod delete;
mod desktop_skill;
mod detached;
mod digests;
mod embedded_stdio;
mod events;
mod extension;
mod fleet_migrate;
mod folders;
mod fork_history;
mod forks;
mod gemini;
mod gmail;
mod hazard;
mod images;
mod issues;
mod lifecycle;
#[cfg(target_os = "linux")]
mod list_profile;
mod live_vendors;
mod loose_ends;
mod mcp_live;
mod memory;
mod models;
mod node;
mod otter;
mod places;
mod remote_web;
mod rewind;
mod rooms;
mod root;
mod schedules;
mod scopes;
mod share;
mod toolsets;
mod transcript;
mod transfer;
mod weave;
#[cfg(not(any(target_os = "ios", target_os = "visionos")))]
mod web_relay;
