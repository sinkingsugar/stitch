//! Consolidated integration tests for `stitch-store`.
//!
//! `full_disk` stays standalone because it sets a process-wide `RLIMIT_FSIZE`
//! and ignores `SIGXFSZ`.

mod changes;
mod digests;
mod purge;
mod records_shared;
mod refresh_timing;
mod worked_example;
