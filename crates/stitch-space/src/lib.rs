//! A space: a set of members and the records they publish to each other
//! (design §2.38, docs/spaces.md). This is its first part, pure code with
//! no storage and no network:
//!
//! - `envelope`: the content record. A header whose hash is the record's
//!   ID, the payload under a salted hash, the checkpoint a device signs
//!   over the tip of its log, the kinds by range.
//! - `statement`: the trust statements, signed with both algorithms.
//! - `trust`: `evaluate`, the roster as a pure function of the pinned
//!   genesis and the set of statements.
//! - `view`: `view`, the space as a pure function of the statements, the
//!   logs and the checkpoints: which records stand, how they are marked,
//!   what waits and what is refused.
//! - `write`: what signs a space: statements with their fields and pins
//!   as the rules read them, the next header of a log, its checkpoint.
//!
//! The same bytes in any order give the same space: that is the property
//! the tests are built on (`tests/order.rs`).
//!
//! Where the design left a choice, the reading taken is in `READINGS.md`,
//! beside this crate's manifest.
//!
//! Nothing here can be mistaken for one of the node's own records: the
//! types are this crate's, and the node's store is not reachable from it
//! (`tests/graph.rs`).

pub mod envelope;
mod ids;
pub mod statement;
pub mod trust;
pub mod view;
pub mod write;

pub use envelope::{
  Checkpoint, Header, HeaderError, KindClass, Payload, PayloadRef, kind, record_hash,
};
pub use ids::{LogId, MemberId, RecordHash, SpaceId};
pub use statement::{Kind, Pins, Signed, found};
pub use stitch_sig::{Cache, DualSignature, Hash, KeyBundle, KeyId, SecretBundle};
pub use trust::{Limits, Overflow, SpaceRoster, Status, evaluate, evaluate_with};
pub use view::{ActMark, Content, Marks, Refused, View, Waiting, view, view_with};
pub use write::{LogWriter, Signer, Written};
