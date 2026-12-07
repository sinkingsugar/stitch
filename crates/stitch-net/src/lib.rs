//! The node protocol over iroh (design §2.6): record sync by range-based
//! reconciliation, file transfer, and blob fetch, between the user's own
//! nodes, on `stitch/node/1`, where each operation is a bidirectional stream
//! whose first frame says what it is (questions the host answers among
//! them); and pairing of new nodes, on
//! `stitch/pair/1`. With Peer identity v2 (`trust`, `auth`), the same
//! protocol and screen streaming on `stitch/node/2` and `stitch/screen/2`,
//! behind one exporter-bound authentication, once a fleet is pinned.

mod auth;
mod error;
mod identity;
mod link;
mod node;
mod pair;
pub mod pq;
mod proto;
mod screen;
mod seen;
pub mod trust;

pub use auth::{
  AUTH_VERSION, Authed, Identity, NODE_ALPN_2, REQUIRED_GROUP, SCREEN_ALPN_2, Trust,
  negotiated_group,
};
pub use error::Error;
pub use identity::{Peer, Peers, load_or_create_key};
pub use link::{Net, PeerReport, PeerSync, RepoState};
pub use node::{
  Answerer, AskError, BlobPolicy, Discovery, Event, NodeState, Policy, SessionReport, bind,
};
pub use pair::{Joined, PAIR_ALPN, Ticket};
pub use proto::ALPN;
pub use screen::{
  SCREEN_ALPN, SCREEN_VERSION, SCREEN_VERSION_2, ScreenButton, ScreenClientMsg, ScreenCodec,
  ScreenHandler, ScreenInput, ScreenKeyAction, ScreenReceiver, ScreenSender, ScreenServerMsg,
  ScreenStream, ScreenTarget,
};
pub use seen::{PathKind, Seen, SeenPeers, ago, is_local_ip};

pub type Result<T, E = Error> = std::result::Result<T, E>;
