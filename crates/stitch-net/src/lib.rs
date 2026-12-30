//! The node protocol over iroh (design §2.6): record sync by range-based
//! reconciliation, file transfer, and blob fetch, between the user's own
//! nodes, on `stitch/node/1`, where each operation is a bidirectional stream
//! whose first frame says what it is (questions the host answers among
//! them); and pairing of new nodes, on
//! `stitch/pair/1`. With Peer identity v2 (`trust`, `auth`), the same
//! protocol and screen streaming on `stitch/node/2` and `stitch/screen/2`,
//! behind one exporter-bound authentication, once a fleet is pinned;
//! enrollment on `stitch/pair/2` (`STITCH2` tickets), the fleet's changes
//! (`fleet`), the frozen legacy list (`legacy`).

mod auth;
mod error;
pub mod fleet;
mod identity;
pub mod legacy;
mod link;
mod migrate;
mod node;
mod pair;
mod pair2;
pub mod pq;
mod proto;
mod screen;
mod seen;
mod svc;
pub mod trust;
mod verified;

pub use auth::{
  AUTH_VERSION, Authed, Identity, MAX_HANDSHAKES, NODE_ALPN_2, REQUIRED_GROUP, SCREEN_ALPN_2,
  TRANSFER_ALPN_2, Trust, negotiated_group,
};
pub use error::Error;
pub use identity::{Peer, Peers, load_or_create_key};
pub use legacy::{migrate_seed_marked, migrate_seed_path, set_migrate_seed_marker};
pub use link::{BlobFetchOutcome, Net, PeerReport, PeerSync, RepoState};
pub use migrate::{
  Journal as MigrateJournal, MIGRATE_ALPN, Outcome as MigrateOutcome, SeedProgress,
  note_pause_told as migrate_note_pause_told, resume as migrate_resume,
};
pub use node::{
  Answerer, AskError, BlobPolicy, Discovery, Event, NodeState, Policy, SessionReport,
  TransferSource, TransferSources, bind, file_identity,
};
pub use pair::{Joined, PAIR_ALPN, Ticket};
pub use pair2::{Enrolled, PAIR_ALPN_2, Ticket2};
pub use proto::{ALPN, TRANSFER_ALPN};
pub use screen::{
  SCREEN_ALPN, SCREEN_VERSION, SCREEN_VERSION_2, ScreenButton, ScreenClientMsg, ScreenCodec,
  ScreenHandler, ScreenInput, ScreenKeyAction, ScreenReceiver, ScreenSender, ScreenServerMsg,
  ScreenStream, ScreenTarget,
};
pub use seen::{PathKind, Seen, SeenPeers, ago, is_local_ip};
pub use svc::{
  SVC_ALPN, SVC_ALPN_2, SVC_VERSION, SVC_VERSION_MIN, SvcError, SvcHandler, SvcIo, SvcOpen,
  SvcRefusal, SvcReply, SvcStream,
};

pub type Result<T, E = Error> = std::result::Result<T, E>;
