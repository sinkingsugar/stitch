//! Out-of-band invitations and joining over `stitch/space-join/1`
//! (docs/spaces/identity-protocol-memory.md §2; docs/spaces.md §6a;
//! review-net.md Findings 2, 4, 5, 8, 9, 11, 12).
//!
//! - Hybrid PQ TLS required (`X25519MLKEM768`), no 0-RTT.
//! - The invite secret never crosses the wire: `JoinFrame::Hello` carries
//!   `hello_tag` (HMAC over the TLS exporter + joiner key + kind/roles) so the
//!   inviter reveals **zero** roster statements and never burns an invite's
//!   attempts until the caller proves they hold a valid secret (Findings 5 & 8).
//! - Every invite is scoped to an intended `MemberKind` (`Person` or `Node`
//!   with storage/compute roles), surfaced explicitly to the approving admin.
//! - Multiple concurrent invitations per space are supported (Finding 9).
//! - `Proof` and `Welcome` stream statements in bounded pages (Finding 4).
//! - Person admissions under the first non-founder roster head copy the exact
//!   same `solo_pins` so solo erasures survive the 3rd+ person (Finding 2);
//!   machine admissions never trigger `solo_pins` or grant `can_act`.
//! - Every pre-approval frame is bounded by `JOIN_STEP_TIME`, and human
//!   approval by `JOIN_APPROVAL_TIME` (Finding 11).
//! - The same 6-byte SAS is exposed to both inviter and joiner (Finding 12).

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hkdf::Hkdf;
use hmac::{Hmac, KeyInit, Mac};
use iroh::EndpointId;
use iroh::endpoint::{Connection, RecvStream, SendStream};
use sha2::Sha256;
use stitch_sig::{Hash, KeyBundle, SecretBundle};
use stitch_space::statement::{Admission, Kind};
use stitch_space::write::{self, Signer};
use stitch_space::{Limits, LogId, MemberId, MemberKind, Pins, Signed, SpaceId, Store, evaluate};
use tokio::time::timeout;

use crate::pq::{export_keying_material, require_hybrid};
use crate::wire::{
  EndpointHint, JoinFrame, MAX_JOIN_FRAME, MAX_JOIN_HELLO, SPACE_JOIN_ALPN_1, SpaceInvite, VERSION,
  paginate_statements, read_frame, write_frame,
};
use crate::{Error, Result, SpaceManager};

const EXPORTER: &[u8] = b"EXPORTER-stitch-space-join-1";
const DOMAIN: &str = "stitch/space-join/1";
const MAX_ATTEMPTS: u32 = 5;
const MAX_ACTIVE_INVITES_PER_SPACE: usize = 64;
const MAX_CLOSED_INVITES_PER_SPACE: usize = 256;
const CLOSED_INVITE_TTL: Duration = Duration::from_secs(24 * 3600);
const MAX_JOIN_STATEMENT_PAGES: usize = 512;
pub const DEFAULT_INVITE_TTL: Duration = Duration::from_secs(24 * 3600);
pub const JOIN_STEP_TIME: Duration = Duration::from_secs(15);
/// A person has to notice, compare the words, and answer.
pub const JOIN_APPROVAL_TIME: Duration = Duration::from_secs(600);

type HmacSha256 = Hmac<Sha256>;

/// Information shown to the human inviter before admitting a newcomer.
#[derive(Clone, Debug)]
pub struct JoinCandidate {
  pub space: SpaceId,
  pub member: MemberId,
  pub name: String,
  /// Person or machine (with storage/compute roles) — the admin approval UI
  /// MUST show clearly when admitting a machine instead of a person.
  pub kind: MemberKind,
  /// Short verification string derived from the TLS exporter and joiner key ID.
  pub sas: String,
  /// True for people and storage nodes (`kind.syncs_content()`): admitting
  /// grants read access to all standing history of the space. False for
  /// compute-only nodes.
  pub reads_existing_history: bool,
  /// True when admitting a second person into a space with only one person so
  /// far (2-person convenience hint; always false for machine admissions).
  pub is_second_member: bool,
}

/// Information shown to the human joiner after the inviter proves membership,
/// carrying the same `sas` as `JoinCandidate::sas` (Finding 12).
#[derive(Clone, Debug)]
pub struct JoinProofInfo {
  pub space: SpaceId,
  pub inviter: MemberId,
  pub inviter_name: String,
  pub kind: MemberKind,
  pub sas: String,
  pub reads_existing_history: bool,
}

/// Decision returned by the human inviter's approval surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JoinDecision {
  /// Admit the candidate. For a machine, `can_act` is ignored (always false).
  Admit {
    can_act: bool,
  },
  Deny,
}

/// Async approval callback invoked on the inviter's node after cryptographic
/// proof of the invite secret succeeds.
pub type JoinApprover =
  Arc<dyn Fn(JoinCandidate) -> Pin<Box<dyn Future<Output = JoinDecision> + Send>> + Send + Sync>;

/// Optional async confirmation callback on the joiner's side showing the
/// inviter's verified identity and SAS before sending `JoinRequest`.
pub type JoinConfirmer =
  Arc<dyn Fn(JoinProofInfo) -> Pin<Box<dyn Future<Output = bool> + Send>> + Send + Sync>;

#[derive(Clone)]
pub(crate) struct ActiveInvite {
  pub space: SpaceId,
  pub kind: MemberKind,
  pub secret: [u8; 32],
  pub expires: Instant,
  pub failures: u32,
  /// Ensures at most ONE approval prompt is ever in flight per invitation.
  pub in_flight: bool,
  pub approver: JoinApprover,
}

/// RAII guard clearing `ActiveInvite::in_flight` if a join aborts before
/// consumption.
struct InviteLease {
  manager: Arc<SpaceManager>,
  space: SpaceId,
  secret: [u8; 32],
}

impl Drop for InviteLease {
  fn drop(&mut self) {
    self.manager.invites.release(&self.space, &self.secret);
  }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClosedReason {
  Used,
  Denied,
  Expired,
}

struct ClosedInvite {
  kind: MemberKind,
  secret: [u8; 32],
  reason: ClosedReason,
  recorded_at: Instant,
}

pub(crate) enum ClaimOutcome {
  Claimed(ActiveInvite),
  InFlight,
  Closed(ClosedReason),
  NoMatch,
}

#[derive(Default)]
struct RegistryState {
  active: HashMap<SpaceId, Vec<ActiveInvite>>,
  closed: HashMap<SpaceId, VecDeque<ClosedInvite>>,
}

impl RegistryState {
  fn record_closed(
    &mut self,
    space: SpaceId,
    kind: MemberKind,
    secret: [u8; 32],
    reason: ClosedReason,
    now: Instant,
  ) {
    let list = self.closed.entry(space).or_default();
    while list
      .front()
      .is_some_and(|c| now.saturating_duration_since(c.recorded_at) >= CLOSED_INVITE_TTL)
    {
      list.pop_front();
    }
    if list.len() >= MAX_CLOSED_INVITES_PER_SPACE {
      list.pop_front();
    }
    list.push_back(ClosedInvite {
      kind,
      secret,
      reason,
      recorded_at: now,
    });
  }

  fn prune(&mut self, space: SpaceId, now: Instant) {
    if let Some(closed) = self.closed.get_mut(&space) {
      while closed
        .front()
        .is_some_and(|c| now.saturating_duration_since(c.recorded_at) >= CLOSED_INVITE_TTL)
      {
        closed.pop_front();
      }
    }
    let mut expired = Vec::new();
    if let Some(active) = self.active.get_mut(&space) {
      active.retain(|i| {
        if i.failures >= MAX_ATTEMPTS {
          return false;
        }
        if !i.in_flight && now >= i.expires {
          expired.push((i.kind, i.secret));
          return false;
        }
        true
      });
    }
    for (kind, secret) in expired {
      self.record_closed(space, kind, secret, ClosedReason::Expired, now);
    }
  }
}

/// Supports multiple concurrent active invitations per space (Finding 9).
#[derive(Default)]
pub struct InviteRegistry {
  inner: Mutex<RegistryState>,
}

impl InviteRegistry {
  pub(crate) fn insert(&self, invite: ActiveInvite) {
    let mut state = self.inner.lock().expect("lock");
    let now = Instant::now();
    state.prune(invite.space, now);
    let list = state.active.entry(invite.space).or_default();
    if list.len() >= MAX_ACTIVE_INVITES_PER_SPACE {
      list.remove(0);
    }
    list.push(invite);
  }

  /// Atomically claim the specific active invitation whose secret and intended
  /// kind match `hello_tag`, marking `in_flight = true` so a single invite can
  /// never raise multiple simultaneous approval prompts.
  ///
  /// Specific refusal outcomes (`InFlight`, `Closed`) are returned **only**
  /// after `verify_tag` proves the caller holds the invite secret, preserving
  /// zero-oracle opacity for callers without a valid secret.
  pub(crate) fn claim_matching(
    &self,
    space: &SpaceId,
    kind: MemberKind,
    hello_input: &[u8],
    hello_tag: &[u8; 32],
  ) -> ClaimOutcome {
    let mut state = self.inner.lock().expect("lock");
    let now = Instant::now();
    state.prune(*space, now);
    if let Some(list) = state.active.get_mut(space) {
      for inv in list.iter_mut() {
        if inv.kind == kind {
          let k = derive_mac_key(&inv.secret);
          if verify_tag(&k, b"hello", hello_input, hello_tag) {
            if inv.in_flight {
              return ClaimOutcome::InFlight;
            }
            inv.in_flight = true;
            return ClaimOutcome::Claimed(inv.clone());
          }
        }
      }
    }
    if let Some(closed) = state.closed.get(space) {
      for inv in closed.iter().rev() {
        if inv.kind == kind {
          let k = derive_mac_key(&inv.secret);
          if verify_tag(&k, b"hello", hello_input, hello_tag) {
            return ClaimOutcome::Closed(inv.reason);
          }
        }
      }
    }
    ClaimOutcome::NoMatch
  }

  pub(crate) fn release(&self, space: &SpaceId, secret: &[u8; 32]) {
    let mut state = self.inner.lock().expect("lock");
    if let Some(list) = state.active.get_mut(space) {
      for inv in list.iter_mut() {
        if inv.secret == *secret {
          inv.in_flight = false;
        }
      }
    }
  }

  pub(crate) fn record_failure(&self, space: &SpaceId, secret: &[u8; 32]) {
    let mut state = self.inner.lock().expect("lock");
    if let Some(list) = state.active.get_mut(space) {
      for inv in list.iter_mut() {
        if inv.secret == *secret {
          inv.failures += 1;
        }
      }
      list.retain(|i| i.failures < MAX_ATTEMPTS);
    }
  }

  pub(crate) fn consume(&self, space: &SpaceId, secret: &[u8; 32], reason: ClosedReason) -> bool {
    let mut state = self.inner.lock().expect("lock");
    let removed = state.active.get_mut(space).and_then(|list| {
      let pos = list.iter().position(|i| i.secret == *secret)?;
      Some(list.remove(pos))
    });
    if let Some(inv) = removed {
      state.record_closed(*space, inv.kind, inv.secret, reason, Instant::now());
      return true;
    }
    false
  }
}

fn derive_mac_key(secret: &[u8; 32]) -> [u8; 32] {
  let hk = Hkdf::<Sha256>::new(None, secret);
  let mut okm = [0u8; 32];
  hk.expand(DOMAIN.as_bytes(), &mut okm)
    .expect("32-byte HKDF output");
  okm
}

fn mac_tag(mac_key: &[u8; 32], role: &[u8], data: &[u8]) -> [u8; 32] {
  let mut mac = <HmacSha256 as KeyInit>::new_from_slice(mac_key).expect("HMAC key");
  mac.update(role);
  mac.update(data);
  mac.finalize().into_bytes().into()
}

fn verify_tag(mac_key: &[u8; 32], role: &[u8], data: &[u8], got: &[u8; 32]) -> bool {
  let mut mac = <HmacSha256 as KeyInit>::new_from_slice(mac_key).expect("HMAC key");
  mac.update(role);
  mac.update(data);
  mac.verify_slice(got).is_ok()
}

#[allow(clippy::too_many_arguments)]
fn hello_mac_input(
  space: &SpaceId,
  exporter: &[u8; 64],
  inviter_ep: &EndpointId,
  joiner_ep: &EndpointId,
  joiner_bundle: &KeyBundle,
  joiner_name: &str,
  kind: u8,
  roles: u32,
) -> Vec<u8> {
  let mut t = Vec::with_capacity(256);
  let mut put = |b: &[u8]| {
    t.extend_from_slice(&(b.len() as u32).to_be_bytes());
    t.extend_from_slice(b);
  };
  put(DOMAIN.as_bytes());
  put(SPACE_JOIN_ALPN_1);
  put(&VERSION.to_be_bytes());
  put(&space.0);
  put(exporter);
  put(inviter_ep.as_bytes());
  put(joiner_ep.as_bytes());
  put(&joiner_bundle.key_id().0);
  put(joiner_name.as_bytes());
  put(&[kind]);
  put(&roles.to_be_bytes());
  t
}

pub fn compute_sas(exporter: &[u8; 64], joiner_bundle: &KeyBundle) -> String {
  let mut h = blake3::Hasher::new_derive_key("stitch-space-sas-1");
  h.update(exporter);
  h.update(&joiner_bundle.key_id().0);
  let out = h.finalize();
  let b = out.as_bytes();
  format!(
    "{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}",
    b[0], b[1], b[2], b[3], b[4], b[5]
  )
}

#[allow(clippy::too_many_arguments)]
fn join_transcript(
  space: &SpaceId,
  exporter: &[u8; 64],
  inviter_ep: &EndpointId,
  joiner_ep: &EndpointId,
  inviter_member: &MemberId,
  inviter_bundle: &KeyBundle,
  joiner_member: &MemberId,
  joiner_bundle: &KeyBundle,
  joiner_name: &str,
  kind: u8,
  roles: u32,
) -> Vec<u8> {
  let mut t = Vec::with_capacity(4096);
  let mut put = |b: &[u8]| {
    t.extend_from_slice(&(b.len() as u32).to_be_bytes());
    t.extend_from_slice(b);
  };
  put(DOMAIN.as_bytes());
  put(SPACE_JOIN_ALPN_1);
  put(&VERSION.to_be_bytes());
  put(&space.0);
  put(exporter);
  put(inviter_ep.as_bytes());
  put(joiner_ep.as_bytes());
  put(&inviter_member.0);
  put(&inviter_bundle.key_id().0);
  put(&joiner_member.0);
  put(&joiner_bundle.key_id().0);
  put(joiner_name.as_bytes());
  put(&[kind]);
  put(&roles.to_be_bytes());
  t
}

/// Only the authority chain + inviter's own admission (never other members'
/// names or endpoints before admission is complete).
fn inviter_proof_statements(all: &[Signed], inviter: MemberId) -> Vec<Signed> {
  all
    .iter()
    .filter(|s| match s.kind() {
      Some(Kind::Authority | Kind::Batch) => true,
      Some(Kind::Admission) => s.decode::<Admission>().is_ok_and(|a| a.member == inviter),
      _ => false,
    })
    .cloned()
    .collect()
}

/// Computes the exact `solo_pins` to attach to a new non-founder **person**
/// admission signed under `head` (Finding 2 / READINGS 20; machines never
/// trigger `solo_pins`, docs/spaces.md §6a):
/// - If no non-founder person has ever been admitted (`roster.solo.is_none()`):
///   use the founder's current standing log pins.
/// - If a non-founder person was already admitted under a **strict ancestor**
///   of `head`: return empty.
/// - If a non-founder person was already admitted under **this same `head`**:
///   copy the exact same `solo_pins` from that existing person admission so
///   adding a 3rd+ person under the first head never un-erases solo erasures.
fn solo_pins_for_person_admission(store: &Store, head: Hash) -> Pins {
  let roster = store.roster();
  let Some(founder) = roster.founder else {
    return Vec::new();
  };
  if roster.solo.is_none() {
    return store.pins(&founder, false).unwrap_or_default();
  }
  let mut same_head_pins: Option<Pins> = None;
  for s in store.statements() {
    if s.kind() == Some(Kind::Admission)
      && let Ok(a) = s.decode::<Admission>()
      && a.member != founder
      && MemberKind::of(a.kind, a.roles).is_person()
    {
      if a.authority == head {
        if same_head_pins.is_none() {
          same_head_pins = Some(a.solo_pins);
        }
      } else if roster.descends(&head, &a.authority) == Some(true) {
        return Vec::new();
      }
    }
  }
  same_head_pins.unwrap_or_else(|| {
    roster
      .solo
      .as_ref()
      .and_then(|sets| sets.first().cloned())
      .unwrap_or_default()
  })
}

async fn send_statement_pages(send: &mut SendStream, statements: Vec<Signed>) -> Result<()> {
  let pages = paginate_statements(statements);
  let last = pages.len().saturating_sub(1);
  for (i, page) in pages.into_iter().enumerate() {
    write_frame(
      send,
      &JoinFrame::StatementsPage {
        statements: page,
        more: i < last,
      },
      MAX_JOIN_FRAME,
    )
    .await?;
  }
  Ok(())
}

async fn read_statement_pages(recv: &mut RecvStream) -> Result<Vec<Signed>> {
  let mut all = Vec::new();
  for _ in 0..MAX_JOIN_STATEMENT_PAGES {
    let frame: JoinFrame = timeout(JOIN_STEP_TIME, read_frame(recv, MAX_JOIN_FRAME))
      .await
      .map_err(|_| Error::Net("join statement page timed out".into()))??;
    match frame {
      JoinFrame::StatementsPage { statements, more } => {
        all.extend(statements);
        if !more {
          return Ok(all);
        }
      }
      JoinFrame::Refused { reason } => return Err(Error::Refused(reason)),
      _ => return Err(Error::Protocol("expected JoinFrame::StatementsPage".into())),
    }
  }
  Err(Error::Protocol("too many join statement pages".into()))
}

/// Output of a successful join on the joiner's side.
pub struct JoinedSpace {
  pub space: SpaceId,
  pub member: MemberId,
  pub kind: MemberKind,
  pub member_key: SecretBundle,
  pub log: LogId,
  pub device_key: SecretBundle,
  pub sas: String,
  pub statements: Vec<Signed>,
  pub backlog_tips: Vec<(MemberId, LogId, u64)>,
}

/// Inviter side: creates an active single-use **person** invitation and returns
/// the `STITCHSPACE1…` ticket carrying only the inviter's **spaces endpoint**.
pub fn create_invite(
  manager: &SpaceManager,
  space: SpaceId,
  space_name: String,
  inviter_name: String,
  endpoints: Vec<EndpointHint>,
  ttl: Duration,
  approver: JoinApprover,
) -> Result<SpaceInvite> {
  create_invite_for_kind(
    manager,
    space,
    space_name,
    inviter_name,
    MemberKind::Person,
    endpoints,
    ttl,
    approver,
  )
}

/// Inviter side: creates an active single-use invitation scoped to `kind`
/// (`MemberKind::Person` or `MemberKind::Node { storage, compute }`).
#[allow(clippy::too_many_arguments)]
pub fn create_invite_for_kind(
  manager: &SpaceManager,
  space: SpaceId,
  space_name: String,
  inviter_name: String,
  kind: MemberKind,
  endpoints: Vec<EndpointHint>,
  ttl: Duration,
  approver: JoinApprover,
) -> Result<SpaceInvite> {
  if matches!(kind, MemberKind::Unknown(_)) {
    return Err(Error::Refused("cannot invite unknown member kind".into()));
  }
  let inviter = {
    let entry = manager.space_entry(&space)?;
    let g = entry.lock().expect("lock");
    if g.member_key.is_none() {
      return Err(Error::Refused(
        "inviting requires this device to hold the admin member key".into(),
      ));
    }
    if !g.store.roster().admins.contains_key(&g.member) {
      return Err(Error::Refused("only an active admin can invite".into()));
    }
    g.member
  };

  let mut secret = [0u8; 32];
  rand::fill(&mut secret);
  let (kind_code, roles) = kind.wire();
  manager.invites.insert(ActiveInvite {
    space,
    kind,
    secret,
    expires: Instant::now() + ttl,
    failures: 0,
    in_flight: false,
    approver,
  });

  Ok(SpaceInvite {
    version: VERSION,
    space,
    space_name,
    inviter,
    inviter_name,
    kind: kind_code,
    roles,
    endpoints,
    secret,
  })
}

async fn refuse_join(conn: &Connection, send: &mut SendStream, reason: &str) -> Result<()> {
  let _ = write_frame(
    send,
    &JoinFrame::Refused {
      reason: reason.into(),
    },
    MAX_JOIN_HELLO,
  )
  .await;
  let _ = send.finish();
  let _ = timeout(Duration::from_millis(500), conn.closed()).await;
  Err(Error::Refused(reason.into()))
}

/// Responder (inviter) handler for an incoming `stitch/space-join/1` connection.
pub async fn handle_join(
  conn: Connection,
  local_ep: EndpointId,
  manager: Arc<SpaceManager>,
) -> Result<()> {
  require_hybrid(&conn)?;
  let joiner_ep = conn.remote_id();
  if manager.auth_guard.is_blocked(joiner_ep) {
    conn.close(1u32.into(), b"rate limited");
    return Err(Error::Refused("rate limited".into()));
  }
  let exporter = export_keying_material(&conn, EXPORTER, SPACE_JOIN_ALPN_1)?;

  let (mut send, mut recv) = timeout(JOIN_STEP_TIME, conn.accept_bi())
    .await
    .map_err(|_| Error::Net("accept join stream timed out".into()))?
    .map_err(|e| Error::Net(format!("accept join stream: {e}")))?;

  let hello: JoinFrame = timeout(JOIN_STEP_TIME, read_frame(&mut recv, MAX_JOIN_HELLO))
    .await
    .map_err(|_| Error::Net("join hello timed out".into()))??;
  let JoinFrame::Hello {
    version,
    space,
    bundle: joiner_bundle,
    name: joiner_name,
    kind: kind_code,
    roles,
    hello_tag,
  } = hello
  else {
    manager.auth_guard.record_failure(joiner_ep);
    return refuse_join(&conn, &mut send, "expected JoinHello").await;
  };
  if version != VERSION || joiner_name.is_empty() || joiner_name.len() > 64 {
    manager.auth_guard.record_failure(joiner_ep);
    return refuse_join(&conn, &mut send, "invalid join hello").await;
  }
  if joiner_bundle.check().is_err() {
    manager.auth_guard.record_failure(joiner_ep);
    return refuse_join(&conn, &mut send, "invalid joiner bundle").await;
  }

  let member_kind = MemberKind::of(kind_code, roles);
  if matches!(member_kind, MemberKind::Unknown(_)) {
    manager.auth_guard.record_failure(joiner_ep);
    return refuse_join(&conn, &mut send, "unsupported member kind").await;
  }

  // Findings 5 & 8: caller MUST prove possession of an active invite secret
  // matching `member_kind` via `hello_tag` BEFORE any roster statements leave.
  let hello_input = hello_mac_input(
    &space,
    &exporter,
    &local_ep,
    &joiner_ep,
    &joiner_bundle,
    &joiner_name,
    kind_code,
    roles,
  );
  let invite = match manager
    .invites
    .claim_matching(&space, member_kind, &hello_input, &hello_tag)
  {
    ClaimOutcome::Claimed(inv) => inv,
    ClaimOutcome::InFlight => {
      return refuse_join(
        &conn,
        &mut send,
        "another join with this invitation is already in progress",
      )
      .await;
    }
    ClaimOutcome::Closed(ClosedReason::Used) => {
      manager.auth_guard.record_failure(joiner_ep);
      return refuse_join(&conn, &mut send, "invitation already used").await;
    }
    ClaimOutcome::Closed(ClosedReason::Denied) => {
      manager.auth_guard.record_failure(joiner_ep);
      return refuse_join(&conn, &mut send, "invitation was declined").await;
    }
    ClaimOutcome::Closed(ClosedReason::Expired) => {
      manager.auth_guard.record_failure(joiner_ep);
      return refuse_join(&conn, &mut send, "invitation expired").await;
    }
    ClaimOutcome::NoMatch => {
      manager.auth_guard.record_failure(joiner_ep);
      return refuse_join(&conn, &mut send, "invalid or expired invitation").await;
    }
  };
  let _lease = InviteLease {
    manager: manager.clone(),
    space,
    secret: invite.secret,
  };
  let Ok(entry) = manager.space_entry(&space) else {
    return refuse_join(&conn, &mut send, "invalid or expired invitation").await;
  };

  let joiner_member = MemberId::derive_as(&space, &joiner_bundle, kind_code);
  let mac_key = derive_mac_key(&invite.secret);

  // Prepare inviter's proof (authority chain + inviter's own admission only).
  let prep: std::result::Result<_, &'static str> = {
    let g = entry.lock().expect("lock");
    let roster = g.store.roster();
    if roster.members.contains_key(&joiner_member) {
      Err("member ID already exists in space")
    } else if !roster.admins.contains_key(&g.member) {
      Err("inviter is not an active admin")
    } else if let Some(ref member_key) = g.member_key {
      let inviter_bundle = member_key.public().clone();
      let t = join_transcript(
        &space,
        &exporter,
        &local_ep,
        &joiner_ep,
        &g.member,
        &inviter_bundle,
        &joiner_member,
        &joiner_bundle,
        &joiner_name,
        kind_code,
        roles,
      );
      let tag_i = mac_tag(&mac_key, b"inviter", &t);
      let sig = member_key.sign(DOMAIN, &t);
      let meta = JoinFrame::ProofMeta {
        inviter: g.member,
        inviter_key: member_key.key_id(),
        tag_i,
        sig,
      };
      let proof_stmts = inviter_proof_statements(&g.store.statements(), g.member);
      let people_count = roster
        .members
        .values()
        .filter(|m| m.kind.is_person())
        .count();
      let is_second = member_kind.is_person() && people_count == 1;
      Ok((t, meta, proof_stmts, is_second))
    } else {
      Err("inviter lacks member key")
    }
  };
  let (transcript, proof_meta, proof_stmts, is_second_member) = match prep {
    Ok(v) => v,
    Err(reason) => return refuse_join(&conn, &mut send, reason).await,
  };

  write_frame(&mut send, &proof_meta, MAX_JOIN_FRAME).await?;
  send_statement_pages(&mut send, proof_stmts).await?;

  // Wait for JoinRequest (bounded by JOIN_STEP_TIME, Finding 11).
  let req: JoinFrame = timeout(JOIN_STEP_TIME, read_frame(&mut recv, MAX_JOIN_FRAME))
    .await
    .map_err(|_| Error::Net("join request timed out".into()))??;
  let JoinFrame::Request {
    tag_j,
    sig,
    delegation,
    route,
  } = req
  else {
    manager.invites.record_failure(&space, &invite.secret);
    return refuse_join(&conn, &mut send, "expected JoinRequest").await;
  };

  if !verify_tag(&mac_key, b"joiner", &transcript, &tag_j)
    || !joiner_bundle.verify(DOMAIN, &transcript, &sig)
  {
    manager.invites.record_failure(&space, &invite.secret);
    return refuse_join(&conn, &mut send, "invalid join proof").await;
  }

  // Human admission gate (mandatory, explicitly showing `kind` and whether
  // this member will read existing history).
  let candidate = JoinCandidate {
    space,
    member: joiner_member,
    name: joiner_name.clone(),
    kind: member_kind,
    sas: compute_sas(&exporter, &joiner_bundle),
    reads_existing_history: member_kind.syncs_content(),
    is_second_member,
  };
  let approver_fut = (invite.approver)(candidate);
  let decision = tokio::select! {
    d = approver_fut => d,
    _ = conn.closed() => {
      return Err(Error::Net("joiner disconnected before approval".into()));
    }
    _ = send.stopped() => {
      return Err(Error::Net("joiner cancelled before approval".into()));
    }
    _ = tokio::time::sleep(JOIN_APPROVAL_TIME) => {
      return refuse_join(&conn, &mut send, "approval timed out").await;
    }
  };
  let JoinDecision::Admit { can_act } = decision else {
    manager
      .invites
      .consume(&space, &invite.secret, ClosedReason::Denied);
    return refuse_join(&conn, &mut send, "admission denied by inviter").await;
  };
  if conn.close_reason().is_some() {
    return Err(Error::Net("joiner disconnected before admission".into()));
  }

  if !manager
    .invites
    .consume(&space, &invite.secret, ClosedReason::Used)
  {
    return refuse_join(&conn, &mut send, "invitation already used").await;
  }

  type WelcomePayload = (Vec<(MemberId, LogId, u64)>, Vec<Signed>);
  let welcome_res: std::result::Result<WelcomePayload, String> = {
    let mut g = entry.lock().expect("lock");
    let head = match g.store.roster().heads.iter().next().copied() {
      Some(h) => h,
      None => return Err(Error::Protocol("space has no roster head".into())),
    };
    let solo_pins = if member_kind.is_person() {
      solo_pins_for_person_admission(&g.store, head)
    } else {
      Vec::new()
    };
    let adm_signed = match g.member_key.as_ref() {
      None => None,
      Some(member_key) => {
        let issued_at = now_secs();
        let signer = Signer::new(space, member_key, issued_at);
        let adm = if member_kind.is_person() {
          let mut a = signer.admission(head, &joiner_bundle, &joiner_name, 1, can_act);
          a.solo_pins = solo_pins;
          a
        } else {
          signer.node_admission(head, &joiner_bundle, &joiner_name, 1, member_kind)
        };
        Some(signer.sign(&adm))
      }
    };
    match adm_signed {
      None => Err("inviter lacks member key".into()),
      Some(adm_signed) => match g
        .store
        .ingest_statements(&[adm_signed, *delegation, *route])
      {
        Err(e) => Err(e.to_string()),
        Ok(_) => {
          let backlog_tips: Vec<(MemberId, LogId, u64)> = if member_kind.syncs_content() {
            g.store
              .checkpoints()
              .into_iter()
              .map(|c| (c.member, c.log, c.seq))
              .collect()
          } else {
            Vec::new()
          };
          Ok((backlog_tips, g.store.statements()))
        }
      },
    }
  };
  let (backlog_tips, welcome_stmts) = match welcome_res {
    Ok(v) => v,
    Err(reason) => return refuse_join(&conn, &mut send, &reason).await,
  };

  write_frame(
    &mut send,
    &JoinFrame::WelcomeMeta { backlog_tips },
    MAX_JOIN_FRAME,
  )
  .await?;
  send_statement_pages(&mut send, welcome_stmts).await?;
  let _ = send.finish();
  let _ = timeout(Duration::from_secs(5), conn.closed()).await;
  Ok(())
}

/// Initiator (joiner) flow on `stitch/space-join/1`.
pub async fn join_space(
  conn: &Connection,
  local_ep: EndpointId,
  invite: &SpaceInvite,
  display_name: String,
) -> Result<JoinedSpace> {
  join_space_with_confirm(conn, local_ep, invite, display_name, None).await
}

/// Initiator (joiner) flow with an optional confirmation callback exposing
/// the verified inviter identity, member kind, and 6-byte SAS (Finding 12).
pub async fn join_space_with_confirm(
  conn: &Connection,
  local_ep: EndpointId,
  invite: &SpaceInvite,
  display_name: String,
  confirmer: Option<JoinConfirmer>,
) -> Result<JoinedSpace> {
  require_hybrid(conn)?;
  let member_kind = invite.member_kind();
  if matches!(member_kind, MemberKind::Unknown(_)) {
    return Err(Error::Refused("unsupported member kind in invite".into()));
  }
  let (kind_code, roles) = member_kind.wire();
  let inviter_ep = conn.remote_id();
  let exporter = export_keying_material(conn, EXPORTER, SPACE_JOIN_ALPN_1)?;

  let member_key = SecretBundle::generate();
  let device_key = SecretBundle::generate();
  let mut log_bytes = [0u8; 16];
  rand::fill(&mut log_bytes);
  let log = LogId(log_bytes);
  let joiner_bundle = member_key.public().clone();
  let joiner_member = MemberId::derive_as(&invite.space, &joiner_bundle, kind_code);
  let mac_key = derive_mac_key(&invite.secret);
  let sas = compute_sas(&exporter, &joiner_bundle);

  let (mut send, mut recv) = timeout(JOIN_STEP_TIME, conn.open_bi())
    .await
    .map_err(|_| Error::Net("open join stream timed out".into()))?
    .map_err(|e| Error::Net(format!("open join stream: {e}")))?;

  let hello_input = hello_mac_input(
    &invite.space,
    &exporter,
    &inviter_ep,
    &local_ep,
    &joiner_bundle,
    &display_name,
    kind_code,
    roles,
  );
  let hello_tag = mac_tag(&mac_key, b"hello", &hello_input);

  write_frame(
    &mut send,
    &JoinFrame::Hello {
      version: VERSION,
      space: invite.space,
      bundle: joiner_bundle.clone(),
      name: display_name.clone(),
      kind: kind_code,
      roles,
      hello_tag,
    },
    MAX_JOIN_HELLO,
  )
  .await?;

  let proof_frame: JoinFrame = timeout(JOIN_STEP_TIME, read_frame(&mut recv, MAX_JOIN_FRAME))
    .await
    .map_err(|_| Error::Net("join proof timed out".into()))??;
  let JoinFrame::ProofMeta {
    inviter,
    inviter_key,
    tag_i,
    sig,
  } = proof_frame
  else {
    return match proof_frame {
      JoinFrame::Refused { reason } => Err(Error::Refused(reason)),
      _ => Err(Error::Protocol("expected JoinFrame::ProofMeta".into())),
    };
  };
  let statements = read_statement_pages(&mut recv).await?;

  if inviter != invite.inviter {
    return Err(Error::Refused("inviter member ID mismatch".into()));
  }
  Limits::LOCAL
    .check(&statements)
    .map_err(|e| Error::Refused(format!("inviter statements overflow: {e}")))?;

  let roster = evaluate(&invite.space, &statements)
    .map_err(|e| Error::Refused(format!("inviter roster evaluation failed: {e}")))?;
  if roster.admins.get(&inviter) != Some(&inviter_key) {
    return Err(Error::Refused(
      "inviter is not an active admin in A*".into(),
    ));
  }
  let inviter_member_obj = roster
    .members
    .get(&inviter)
    .ok_or_else(|| Error::Refused("inviter missing from roster".into()))?;
  let inviter_bundle = &inviter_member_obj.key;

  let t = join_transcript(
    &invite.space,
    &exporter,
    &inviter_ep,
    &local_ep,
    &inviter,
    inviter_bundle,
    &joiner_member,
    &joiner_bundle,
    &display_name,
    kind_code,
    roles,
  );
  if !verify_tag(&mac_key, b"inviter", &t, &tag_i) || !inviter_bundle.verify(DOMAIN, &t, &sig) {
    return Err(Error::Refused("inviter proof invalid".into()));
  }

  // Optional joiner-side SAS confirmation (Finding 12).
  if let Some(cb) = confirmer {
    let ok = cb(JoinProofInfo {
      space: invite.space,
      inviter,
      inviter_name: inviter_member_obj.name.clone(),
      kind: member_kind,
      sas: sas.clone(),
      reads_existing_history: member_kind.syncs_content(),
    })
    .await;
    if !ok {
      return Err(Error::Refused("join cancelled by joiner".into()));
    }
  }

  // Inviter verified: sign our proof, initial DeviceDelegation, and SpaceRoute.
  let tag_j = mac_tag(&mac_key, b"joiner", &t);
  let joiner_sig = member_key.sign(DOMAIN, &t);
  let signer = if member_kind.is_person() {
    Signer::new(invite.space, &member_key, now_secs())
  } else {
    Signer::node(invite.space, &member_key, now_secs())
  };
  let delegation = signer.sign(&signer.delegation(log, device_key.public()));
  let route = write::route(
    invite.space,
    joiner_member,
    log,
    &device_key,
    *local_ep.as_bytes(),
    1,
  );

  write_frame(
    &mut send,
    &JoinFrame::Request {
      tag_j,
      sig: joiner_sig,
      delegation: Box::new(delegation),
      route: Box::new(route),
    },
    MAX_JOIN_FRAME,
  )
  .await?;
  let _ = send.finish();

  let welcome: JoinFrame = timeout(
    JOIN_APPROVAL_TIME + JOIN_STEP_TIME,
    read_frame(&mut recv, MAX_JOIN_FRAME),
  )
  .await
  .map_err(|_| Error::Net("join welcome timed out".into()))??;
  match welcome {
    JoinFrame::WelcomeMeta { backlog_tips } => {
      let welcome_stmts = read_statement_pages(&mut recv).await?;
      let final_roster = evaluate(&invite.space, &welcome_stmts)
        .map_err(|e| Error::Refused(format!("welcome roster evaluation: {e}")))?;
      let Some(me) = final_roster.members.get(&joiner_member) else {
        return Err(Error::Refused("welcome did not admit us".into()));
      };
      if !me.active || me.kind != member_kind {
        return Err(Error::Refused(
          "welcome did not admit us with the expected member kind".into(),
        ));
      }
      Ok(JoinedSpace {
        space: invite.space,
        member: joiner_member,
        kind: member_kind,
        member_key,
        log,
        device_key,
        sas,
        statements: welcome_stmts,
        backlog_tips,
      })
    }
    JoinFrame::Refused { reason } => Err(Error::Refused(reason)),
    _ => Err(Error::Protocol("expected JoinFrame::WelcomeMeta".into())),
  }
}

fn now_secs() -> i64 {
  std::time::SystemTime::now()
    .duration_since(std::time::UNIX_EPOCH)
    .map(|d| d.as_secs() as i64)
    .unwrap_or(0)
}
