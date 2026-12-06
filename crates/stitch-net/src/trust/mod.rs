//! Peer identity v2 (design §2.6), phase 1: identities, signed statements
//! and `evaluate`, the one place that decides who has access. Nothing here
//! is on the wire yet: `stitch/node/2`, `stitch/screen/2` and
//! `stitch/pair/2` come after this is reviewed.
//!
//! - `keys`: the stable node ID and the Ed25519 + ML-DSA-65 bundle (both
//!   signatures required).
//! - `statement`: authority entries (the ordered admin set; endorsed when
//!   an admin rotates or removes itself) and the re-issue batches they
//!   name, admissions, revocations, routes, device keys; the fleet pin.
//! - `evaluate`: the roster, as a pure function of the pin and the set of
//!   statements, within bounds (`Limits`), refusing whole what exceeds them.
//! - `ingest`: what a store hands `evaluate`: any amount of raw records
//!   read, junk dropped, each body once with one verified signature.

mod evaluate;
mod ingest;
mod keys;
mod statement;
#[cfg(test)]
mod tests;

pub use evaluate::{Cache, Limits, Member, Overflow, Roster, RouteHint, evaluate, evaluate_with};
pub use ingest::{Ingested, ingest};
pub use keys::{
  DualSignature, FleetId, Hash, KeyBundle, KeyId, ML_DSA_65_PUBLIC, ML_DSA_65_SIGNATURE, NodeId,
  SUITE_1, SecretBundle,
};
pub use statement::{
  Admin, Admission, Authority, Body, DeviceKey, ENDORSEMENT, FleetPin, Kind, MAX_STATEMENT, Reason,
  Reissue, ReissuedBatch, Revocation, Route, Signed, Source, VERSION, hash_of,
};
