//! Wire framing, ALPNs, tickets, and message types for `stitch/space/1` and
//! `stitch/space-join/1` (docs/spaces/identity-protocol-memory.md §2–§3).

use std::fmt;
use std::net::SocketAddr;
use std::str::FromStr;

use data_encoding::BASE32_NOPAD;
use iroh::endpoint::{RecvStream, SendStream};
use iroh::{EndpointAddr, EndpointId, PublicKey};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use stitch_sig::{DualSignature, Hash, KeyBundle, KeyId};
use stitch_space::{Checkpoint, LogId, MemberId, Payload, RecordHash, Signed, SpaceId};

use crate::{Error, Result};

/// Space sync protocol ALPN, registered exclusively on the spaces endpoint.
pub const SPACE_ALPN_1: &[u8] = b"stitch/space/1";
/// Space join/invitation ALPN, registered exclusively on the spaces endpoint.
pub const SPACE_JOIN_ALPN_1: &[u8] = b"stitch/space-join/1";
/// Protocol version for both ALPNs.
pub const VERSION: u16 = 1;

/// Ticket prefix for out-of-band space invitations (`STITCHSPACE1…`).
pub const INVITE_PREFIX: &str = "STITCHSPACE1";

/// Maximum frame sizes per phase.
pub const MAX_JOIN_HELLO: usize = 8 << 10;
pub const MAX_JOIN_FRAME: usize = 1 << 20;
pub const MAX_AUTH_FRAME: usize = 192 << 10;
pub const MAX_SYNC_FRAME: usize = 4 << 20;
/// Maximum raw blob chunk carried in a single `SpaceBlob` frame.
pub const BLOB_CHUNK: usize = 256 << 10;
/// Maximum headers returned per `GetHeaders` batch.
pub const MAX_HEADERS_BATCH: u32 = 128;
/// Maximum payloads requested in one `GetPayloads` batch.
pub const MAX_PAYLOADS_BATCH: usize = 32;
/// Maximum trust statements and bytes per paged frame (well below 4 MiB).
pub const MAX_STATEMENTS_PER_PAGE: usize = 64;
pub const MAX_STATEMENT_PAGE_BYTES: usize = 512 << 10;
/// Maximum statement hashes per hash-list page, and max pages per sync.
pub const MAX_HASHES_PER_PAGE: usize = 16_384;
pub const MAX_HASH_PAGES: usize = 4;
/// Maximum statement pages accepted in one sync pass (up to 16,384 statements).
pub const MAX_STATEMENT_PAGES: usize = 256;
/// Maximum checkpoints per `LogSummaryPage` / `MemberTipsPage`, and max pages.
pub const MAX_CHECKPOINTS_PER_PAGE: usize = 128;
pub const MAX_CHECKPOINT_PAGES: usize = 64;
pub const MAX_TIPS_PAGES: usize = 8;

/// One reachable spaces-endpoint address hint inside an invite ticket.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EndpointHint {
  pub endpoint: [u8; 32],
  pub addrs: Vec<SocketAddr>,
}

impl EndpointHint {
  pub fn from_addr(addr: &EndpointAddr) -> Self {
    Self {
      endpoint: *addr.id.as_bytes(),
      addrs: addr.ip_addrs().copied().collect(),
    }
  }

  pub fn endpoint_id(&self) -> Result<EndpointId> {
    PublicKey::from_bytes(&self.endpoint)
      .map_err(|e| Error::Protocol(format!("bad endpoint ID: {e}")))
  }

  pub fn to_addr(&self) -> Result<EndpointAddr> {
    let mut addr = EndpointAddr::new(self.endpoint_id()?);
    for a in &self.addrs {
      addr = addr.with_ip_addr(*a);
    }
    Ok(addr)
  }
}

/// Out-of-band invitation ticket (`STITCHSPACE1…`). Carries only the inviter's
/// **spaces endpoint** (never `node.key`), no `NodeId`, and no `FleetId`.
/// Scoped to an intended `MemberKind` (`kind`, `roles` as `MemberKind::wire()`)
/// so a person-invite cannot enroll a machine or vice versa.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpaceInvite {
  pub version: u16,
  pub space: SpaceId,
  pub space_name: String,
  pub inviter: MemberId,
  pub inviter_name: String,
  pub kind: u8,
  pub roles: u32,
  pub endpoints: Vec<EndpointHint>,
  pub secret: [u8; 32],
}

impl SpaceInvite {
  pub fn member_kind(&self) -> stitch_space::MemberKind {
    stitch_space::MemberKind::of(self.kind, self.roles)
  }
}

impl fmt::Display for SpaceInvite {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    let bytes = postcard::to_stdvec(self).expect("SpaceInvite serializes");
    write!(f, "{INVITE_PREFIX}{}", BASE32_NOPAD.encode(&bytes))
  }
}

impl FromStr for SpaceInvite {
  type Err = Error;

  fn from_str(s: &str) -> Result<Self> {
    let s = s.trim().to_ascii_uppercase();
    let body = s
      .strip_prefix(INVITE_PREFIX)
      .ok_or_else(|| Error::Protocol("not a STITCHSPACE1 invite ticket".into()))?;
    let bytes = BASE32_NOPAD
      .decode(body.as_bytes())
      .map_err(|e| Error::Protocol(format!("invite base32: {e}")))?;
    let invite: SpaceInvite =
      postcard::from_bytes(&bytes).map_err(|e| Error::Protocol(format!("invite postcard: {e}")))?;
    if invite.version != VERSION {
      return Err(Error::Protocol(format!(
        "unsupported invite version {}",
        invite.version
      )));
    }
    if invite.space_name.len() > 128 || invite.inviter_name.len() > 64 {
      return Err(Error::Protocol("invite display name too long".into()));
    }
    if invite.endpoints.is_empty() {
      return Err(Error::Protocol("invite carries no endpoints".into()));
    }
    Ok(invite)
  }
}

// ---- `stitch/space-join/1` messages ---------------------------------------

#[derive(Debug, Serialize, Deserialize)]
pub enum JoinFrame {
  /// Step 1 (joiner -> inviter): proves possession of the invite secret via
  /// `hello_tag` bound to the TLS exporter BEFORE the inviter reveals any
  /// roster statements (fixes review Findings 5 & 8). Carries `kind` and
  /// `roles` (`MemberKind::wire()`) so the inviter checks it against the invite.
  Hello {
    version: u16,
    space: SpaceId,
    bundle: KeyBundle,
    name: String,
    kind: u8,
    roles: u32,
    hello_tag: [u8; 32],
  },
  /// Step 2 (inviter -> joiner): inviter proves membership in `A*` and secret
  /// possession. Followed by 1+ `StatementsPage` frames carrying the authority
  /// chain and inviter's admission (never the full member list before join).
  ProofMeta {
    inviter: MemberId,
    inviter_key: KeyId,
    tag_i: [u8; 32],
    sig: DualSignature,
  },
  /// Paged trust statements (used after `ProofMeta` and `WelcomeMeta`,
  /// fixes review Finding 4 on large spaces).
  StatementsPage { statements: Vec<Signed>, more: bool },
  /// Step 3 (joiner -> inviter): joiner proves secret & bundle possession,
  /// sends first delegation & route.
  Request {
    tag_j: [u8; 32],
    sig: DualSignature,
    delegation: Box<Signed>,
    route: Box<Signed>,
  },
  /// Step 4 (inviter -> joiner): human approved admission; followed by
  /// `StatementsPage` frames carrying all standing trust statements.
  WelcomeMeta {
    backlog_tips: Vec<(MemberId, LogId, u64)>,
  },
  /// Refusal with a short reason (inviter denied, expired, or invalid).
  Refused { reason: String },
}

// ---- `stitch/space/1` auth messages (dialer-first, opaque refusal) --------

#[derive(Debug, Serialize, Deserialize)]
pub struct SpaceAuthInit {
  pub version: u16,
  pub space: SpaceId,
  pub member: MemberId,
  pub log: LogId,
  pub device_key: KeyId,
  pub statements: Vec<Signed>,
  pub proof: DualSignature,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum SpaceAuthResp {
  /// Responder accepted initiator and replies with its own identity, statements, and proof.
  Accept {
    member: MemberId,
    log: LogId,
    device_key: KeyId,
    statements: Vec<Signed>,
    proof: DualSignature,
  },
  /// Opaque refusal: identical whether the space is unknown or authentication failed.
  /// Never carries a reason string (eliminates space-membership oracle).
  Refused,
}

// ---- `stitch/space/1` sync frames -----------------------------------------

#[derive(Debug, Serialize, Deserialize)]
pub enum SyncFrame {
  /// 1. Trust plane: XOR fingerprint + count over all held statement hashes.
  TrustSummary {
    fp: [u8; 32],
    count: u32,
  },
  /// Trust sets match; skip straight to log tips.
  TrustMatch,
  /// Paged list of held statement hashes (sent when `TrustSummary` differs).
  TrustHashesPage {
    hashes: Vec<Hash>,
    more: bool,
  },
  /// Paged missing statement hashes this side wants from the peer.
  TrustWantPage {
    hashes: Vec<Hash>,
    more: bool,
  },
  /// Paged trust statements (ordered: Authority/Batch -> Removal/Departure ->
  /// Admission -> Delegation/DeviceRevocation -> Route/unknown; fixes Finding 4).
  TrustStatementsPage {
    statements: Vec<Signed>,
    more: bool,
  },

  /// 2. Log tips: paged checkpoints for all standing logs held.
  LogSummaryPage {
    checkpoints: Vec<Checkpoint>,
    more: bool,
  },

  /// 3. Reverse headers from `from` along `prev` (newest-to-oldest).
  GetHeaders {
    member: MemberId,
    log: LogId,
    from: RecordHash,
    limit: u32,
  },
  Headers(Vec<Vec<u8>>),

  /// 4. Payloads for standing, shown contributions.
  GetPayloads(Vec<RecordHash>),
  Payloads(Vec<(RecordHash, Option<Payload>)>),

  /// 5. Space-scoped blob fetch, resumable by byte offset.
  GetSpaceBlobAt {
    hash: [u8; 32],
    offset: u64,
  },
  SpaceBlob {
    hash: [u8; 32],
    /// `None` if this space's blob store does not hold `hash`.
    total: Option<u64>,
    chunk: Vec<u8>,
  },

  /// Pre-removal tip sweep: return verified checkpoints held for `member`
  /// in bounded pages (Finding 12: flood of checkpoints cannot break removal).
  Tips {
    member: MemberId,
  },
  MemberTipsPage {
    checkpoints: Vec<Checkpoint>,
    more: bool,
  },

  /// Flip roles on the same stream so the responder now pulls from the
  /// initiator (fixes review Finding 1: two-way sync over one connection).
  Flip,

  /// Clean end of a sync stream.
  Done,
}

/// Write a length-prefixed postcard frame.
pub async fn write_frame<T: Serialize>(
  send: &mut SendStream,
  msg: &T,
  max_len: usize,
) -> Result<()> {
  let bytes = postcard::to_stdvec(msg).map_err(|e| Error::Protocol(format!("encode: {e}")))?;
  if bytes.len() > max_len {
    return Err(Error::Protocol(format!(
      "frame too large: {} > {max_len}",
      bytes.len()
    )));
  }
  let len = u32::try_from(bytes.len())
    .map_err(|_| Error::Protocol("frame length overflow".into()))?
    .to_be_bytes();
  send
    .write_all(&len)
    .await
    .map_err(|e| Error::Net(format!("write len: {e}")))?;
  send
    .write_all(&bytes)
    .await
    .map_err(|e| Error::Net(format!("write body: {e}")))?;
  Ok(())
}

/// Read a length-prefixed postcard frame, bounded by `max_len`.
pub async fn read_frame<T: DeserializeOwned>(recv: &mut RecvStream, max_len: usize) -> Result<T> {
  let mut len_buf = [0u8; 4];
  recv
    .read_exact(&mut len_buf)
    .await
    .map_err(|e| Error::Net(format!("read len: {e}")))?;
  let len = u32::from_be_bytes(len_buf) as usize;
  if len > max_len {
    return Err(Error::Protocol(format!(
      "frame over limit: {len} > {max_len}"
    )));
  }
  let mut buf = vec![0u8; len];
  recv
    .read_exact(&mut buf)
    .await
    .map_err(|e| Error::Net(format!("read body: {e}")))?;
  postcard::from_bytes(&buf).map_err(|e| Error::Protocol(format!("decode: {e}")))
}

/// Order-independent XOR fingerprint of statement hashes.
pub fn statements_fingerprint(hashes: &[Hash]) -> [u8; 32] {
  let mut fp = [0u8; 32];
  for h in hashes {
    for (a, b) in fp.iter_mut().zip(h.0.iter()) {
      *a ^= *b;
    }
  }
  fp
}

/// Split `statements` into bounded pages (at most `MAX_STATEMENTS_PER_PAGE`
/// and `MAX_STATEMENT_PAGE_BYTES`), preserving caller ordering. Always yields
/// at least one page (possibly empty) so the peer knows transmission ended.
pub fn paginate_statements(statements: Vec<Signed>) -> Vec<Vec<Signed>> {
  let mut pages = Vec::new();
  let mut cur = Vec::new();
  let mut cur_bytes = 0usize;
  for s in statements {
    let sz = s.size();
    if !cur.is_empty()
      && (cur.len() >= MAX_STATEMENTS_PER_PAGE || cur_bytes + sz > MAX_STATEMENT_PAGE_BYTES)
    {
      pages.push(std::mem::take(&mut cur));
      cur_bytes = 0;
    }
    cur_bytes += sz;
    cur.push(s);
  }
  pages.push(cur);
  pages
}
