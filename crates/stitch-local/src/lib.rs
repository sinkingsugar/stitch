//! Local chat models (design §2.36): one engine (llama.cpp's server core,
//! `stitch_llama::engine`) behind an engine-neutral, versioned protocol
//! ([`protocol`]); a worker process runs it on Linux and macOS
//! ([`worker::worker_main`], `stitch internal local-worker`), a thread of
//! the app on iOS and visionOS ([`client::Conn::in_process`]); the node's
//! [`manager::Manager`] starts it when a request needs it and ends it when
//! idle; [`manifest`] describes a model, [`gguf`] reads a model's header
//! without loading it.

pub mod client;
pub mod engines;
pub mod gguf;
pub mod manager;
pub mod manifest;
pub mod memory;
pub mod protocol;
pub mod worker;

pub use client::Conn;
pub use manager::{Answer, LocalError, Manager, Priority, Spec, Update};
pub use manifest::{Manifest, Platform};
