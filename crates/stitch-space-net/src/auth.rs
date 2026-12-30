//! Dialer-first, mutual, exporter-bound authentication on `stitch/space/1`
//! (docs/spaces/identity-protocol-memory.md §3.2; review-net.md Findings 3, 6, 7).
//!
//! - Requires `X25519MLKEM768` (`pq::require_hybrid`), no 0-RTT.
//! - Dialer proves first; responder replies with an identical opaque `Refused`
//!   frame after a fixed minimum delay (`REFUSAL_FLOOR`, Finding 6) whether
//!   `space` is unknown or authentication failed (zero space-membership oracle).
//! - Fast path (Finding 7): known devices are checked directly against the
//!   current roster without re-evaluating statements. Unauthenticated roster
//!   evaluation for unknown newcomers is gated by a global concurrency
//!   semaphore, global rate limit, and shared verification cache.
//! - Handshake statements (Finding 3) prioritize the authority chain, the
//!   caller's own admission, and the caller's own device delegation so newcomers
//!   can dial any member even in large spaces.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use iroh::EndpointId;
use iroh::endpoint::{Connection, RecvStream, SendStream};
use stitch_sig::{Cache, DualSignature, Hash, KeyBundle, KeyId};
use stitch_space::statement::{
  Admission, Authority, Delegation, Departure, DeviceRevocation, Kind, Removal,
};
use stitch_space::{Limits, LogId, MemberId, Signed, SpaceId, SpaceRoster, evaluate_with};
use tokio::sync::Semaphore;

use crate::pq::{export_keying_material, require_hybrid};
use crate::wire::{
  MAX_AUTH_FRAME, SPACE_ALPN_1, SpaceAuthInit, SpaceAuthResp, VERSION, read_frame, write_frame,
};
use crate::{Error, Result, SpaceManager};

const EXPORTER: &[u8] = b"EXPORTER-stitch-space-1";
const DOMAIN: &str = "stitch/space-auth/1";
pub const HANDSHAKE_TIME: Duration = Duration::from_secs(10);
pub const MAX_FAILURES_PER_MIN: u32 = 20;
/// Global cap on expensive unauthenticated roster evaluations per minute across
/// all endpoints (Finding 7: endpoint IDs are cheap to generate).
pub const MAX_UNAUTH_EVALS_PER_MIN: u32 = 60;
/// Minimum elapsed time before sending `SpaceAuthResp::Refused` (Finding 2:
/// eliminates timing oracle between unknown space and failed proof).
pub const REFUSAL_FLOOR: Duration = Duration::from_millis(100);
/// Maximum concurrent unauthenticated connections across both ALPNs (Finding 3).
pub const MAX_CONCURRENT_UNAUTH_CONNS: usize = 64;
/// Maximum candidate known-admin statements verified on a failed handshake
/// (keeps worst-case refusal work strictly below `REFUSAL_FLOOR`).
const MAX_FAILED_AUTH_ADMIN_CHECKS: usize = 4;

/// Verified peer identity on an authenticated `stitch/space/1` connection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerAuth {
  pub space: SpaceId,
  pub member: MemberId,
  pub log: LogId,
  pub device_key: KeyId,
  pub endpoint: EndpointId,
}

/// Per-endpoint failure tracker + global unauthenticated evaluation budget
/// and shared signature cache (Finding 7).
pub struct AuthGuard {
  per_ep: Mutex<HashMap<EndpointId, (Instant, u32)>>,
  global_unauth: Mutex<(Instant, u32)>,
  eval_slots: Arc<Semaphore>,
  unauth_conns: Arc<Semaphore>,
  cache: Arc<Mutex<Cache>>,
}

impl Default for AuthGuard {
  fn default() -> Self {
    Self {
      per_ep: Mutex::new(HashMap::new()),
      global_unauth: Mutex::new((Instant::now(), 0)),
      eval_slots: Arc::new(Semaphore::new(2)),
      unauth_conns: Arc::new(Semaphore::new(MAX_CONCURRENT_UNAUTH_CONNS)),
      cache: Arc::new(Mutex::new(Cache::with_capacity(16_384))),
    }
  }
}

impl AuthGuard {
  /// Acquire a bounded unauthenticated connection slot (Finding 3).
  pub fn try_acquire_unauth_conn(&self) -> Option<tokio::sync::OwnedSemaphorePermit> {
    self.unauth_conns.clone().try_acquire_owned().ok()
  }
  pub fn is_blocked(&self, ep: EndpointId) -> bool {
    let mut map = self.per_ep.lock().expect("lock");
    let now = Instant::now();
    if let Some((since, count)) = map.get(&ep) {
      if now.duration_since(*since) < Duration::from_secs(60) {
        return *count >= MAX_FAILURES_PER_MIN;
      }
      map.remove(&ep);
    }
    false
  }

  pub fn record_failure(&self, ep: EndpointId) {
    let mut map = self.per_ep.lock().expect("lock");
    let now = Instant::now();
    let entry = map.entry(ep).or_insert((now, 0));
    if now.duration_since(entry.0) >= Duration::from_secs(60) {
      *entry = (now, 1);
    } else {
      entry.1 = entry.1.saturating_add(1);
    }
  }

  /// Consume one global unauthenticated-evaluation token, or return false if
  /// the global per-minute budget is exhausted.
  pub fn take_unauth_eval_budget(&self) -> bool {
    let mut g = self.global_unauth.lock().expect("lock");
    let now = Instant::now();
    if now.duration_since(g.0) >= Duration::from_secs(60) {
      *g = (now, 1);
      return true;
    }
    if g.1 >= MAX_UNAUTH_EVALS_PER_MIN {
      return false;
    }
    g.1 += 1;
    true
  }

  pub fn scratch_cache(&self) -> Cache {
    Cache::scratch(self.cache.clone(), 4096)
  }

  pub fn absorb_cache(&self, scratch: Cache) {
    self.cache.lock().expect("lock").absorb(scratch);
  }
}

fn init_transcript(
  space: &SpaceId,
  member: &MemberId,
  log: &LogId,
  device_key: &KeyId,
  initiator_ep: &EndpointId,
  responder_ep: &EndpointId,
  exporter: &[u8; 64],
) -> Vec<u8> {
  let mut t = Vec::with_capacity(256);
  let mut put = |b: &[u8]| {
    t.extend_from_slice(&(b.len() as u32).to_be_bytes());
    t.extend_from_slice(b);
  };
  put(DOMAIN.as_bytes());
  put(SPACE_ALPN_1);
  put(&VERSION.to_be_bytes());
  put(b"initiator");
  put(&space.0);
  put(&member.0);
  put(&log.0);
  put(&device_key.0);
  put(initiator_ep.as_bytes());
  put(responder_ep.as_bytes());
  put(exporter);
  t
}

#[allow(clippy::too_many_arguments)]
fn reply_transcript(
  space: &SpaceId,
  init_member: &MemberId,
  init_log: &LogId,
  init_key: &KeyId,
  resp_member: &MemberId,
  resp_log: &LogId,
  resp_key: &KeyId,
  initiator_ep: &EndpointId,
  responder_ep: &EndpointId,
  exporter: &[u8; 64],
  init_proof: &DualSignature,
) -> Vec<u8> {
  let mut t = Vec::with_capacity(4096);
  let mut put = |b: &[u8]| {
    t.extend_from_slice(&(b.len() as u32).to_be_bytes());
    t.extend_from_slice(b);
  };
  put(DOMAIN.as_bytes());
  put(SPACE_ALPN_1);
  put(&VERSION.to_be_bytes());
  put(b"responder");
  put(&space.0);
  put(&init_member.0);
  put(&init_log.0);
  put(&init_key.0);
  put(&resp_member.0);
  put(&resp_log.0);
  put(&resp_key.0);
  put(initiator_ep.as_bytes());
  put(responder_ep.as_bytes());
  put(exporter);
  put(&init_proof.ed25519);
  put(&init_proof.ml_dsa_65);
  t
}

/// Checks whether `(member, log, device_key)` is currently authorized to open
/// or maintain a `stitch/space/1` content-sync connection under `roster`.
/// Enforces `MemberKind::syncs_content`: compute-only and unknown machines are
/// refused content sync at the protocol boundary (docs/spaces.md §6a).
pub fn authorized_device<'a>(
  roster: &'a SpaceRoster,
  member: &MemberId,
  log: &LogId,
  device_key: &KeyId,
) -> Option<&'a KeyBundle> {
  let m = roster.members.get(member)?;
  if !m.active || m.conflict || !m.kind.syncs_content() {
    return None;
  }
  let l = roster.logs.get(&(*member, *log))?;
  if !l.disowns.is_empty() {
    return None;
  }
  l.devices.iter().find(|b| b.key_id() == *device_key)
}

/// Prioritizes statements for the handshake (Finding 3 & Finding 4):
/// 1. Full authority chain (`Authority` and `Batch`),
/// 2. This member's own `Admission`, `Removal`, `Departure`,
/// 3. This device's own `Delegation` and `DeviceRevocation`.
///
/// Other members' removals are intentionally omitted from the unauthenticated
/// `SpaceAuthInit` (Finding 4) and synced after mutual authentication succeeds.
///
/// Bounded by `Limits::HANDSHAKE` (64 statements, 128 KiB).
pub(crate) fn handshake_statements(all: &[Signed], member: MemberId, log: LogId) -> Vec<Signed> {
  let mut tier1 = Vec::new();
  let mut tier2 = Vec::new();
  let mut tier3 = Vec::new();

  for s in all {
    match s.kind() {
      Some(Kind::Authority | Kind::Batch) => tier1.push(s),
      Some(Kind::Admission) => {
        if s.decode::<Admission>().is_ok_and(|a| a.member == member) {
          tier2.push(s);
        }
      }
      Some(Kind::Removal) => {
        if s.decode::<Removal>().is_ok_and(|r| r.member == member) {
          tier2.push(s);
        }
      }
      Some(Kind::Departure) => {
        if s.decode::<Departure>().is_ok_and(|d| d.member == member) {
          tier2.push(s);
        }
      }
      Some(Kind::Delegation) => {
        if s
          .decode::<Delegation>()
          .is_ok_and(|d| d.member == member && d.log == log)
        {
          tier3.push(s);
        }
      }
      Some(Kind::DeviceRevocation)
        if s
          .decode::<DeviceRevocation>()
          .is_ok_and(|d| d.member == member && d.log == log) =>
      {
        tier3.push(s);
      }
      _ => {}
    }
  }

  let mut out = Vec::new();
  let mut seen: HashSet<Hash> = HashSet::new();
  let mut bytes = 0usize;
  for s in tier1.into_iter().chain(tier2).chain(tier3) {
    let h = s.hash();
    if !seen.insert(h) {
      continue;
    }
    let sz = s.size();
    if out.len() >= Limits::HANDSHAKE.statements || bytes + sz > Limits::HANDSHAKE.bytes {
      continue;
    }
    out.push(s.clone());
    bytes += sz;
  }
  out
}

/// On a failed auth for a known space, verify and keep only **unseen**
/// `Authority` or `Removal` statements whose outer `signer` is already an
/// admin in `local_roster` (bounded by `MAX_FAILED_AUTH_ADMIN_CHECKS` so
/// refusal work stays strictly under `REFUSAL_FLOOR`).
fn extract_known_admin_updates(
  local_roster: &SpaceRoster,
  held_hashes: &HashSet<Hash>,
  incoming: &[Signed],
  cache: &mut Cache,
) -> Vec<Signed> {
  let admin_keys: BTreeMap<KeyId, &KeyBundle> = local_roster
    .admins
    .iter()
    .filter_map(|(m, k)| local_roster.members.get(m).map(|mem| (*k, &mem.key)))
    .collect();
  let mut verified = Vec::new();
  let mut checked = 0usize;
  for s in incoming {
    if checked >= MAX_FAILED_AUTH_ADMIN_CHECKS {
      break;
    }
    if held_hashes.contains(&s.hash()) {
      continue;
    }
    if matches!(s.kind(), Some(Kind::Authority | Kind::Removal))
      && let Some(signer) = s.signer
      && let Some(bundle) = admin_keys.get(&signer)
    {
      checked += 1;
      if s.verify(bundle, cache) {
        verified.push(s.clone());
      }
    }
  }
  // With an entry, the batch it names: without it, whoever the entry
  // re-issues would lapse here, and could not bring it.
  let named: HashSet<Hash> = verified
    .iter()
    .filter_map(|s| s.decode::<Authority>().ok()?.reissued)
    .collect();
  verified.extend(
    incoming
      .iter()
      .filter(|s| s.kind() == Some(Kind::Batch) && named.contains(&s.hash()))
      .cloned(),
  );
  verified
}

/// Initiator (dialer) side of `stitch/space/1` mutual authentication.
pub async fn auth_initiator(
  conn: &Connection,
  local_ep: EndpointId,
  manager: &SpaceManager,
  space: SpaceId,
) -> Result<PeerAuth> {
  require_hybrid(conn)?;
  let remote_ep = conn.remote_id();
  let exporter = export_keying_material(conn, EXPORTER, SPACE_ALPN_1)?;

  let (local_member, local_log, local_key_id, local_statements, init_proof) = {
    let entry = manager.space_entry(&space)?;
    let g = entry.lock().expect("lock");
    let key_id = g.device_key.key_id();
    let t = init_transcript(
      &space, &g.member, &g.log, &key_id, &local_ep, &remote_ep, &exporter,
    );
    let proof = g.device_key.sign(DOMAIN, &t);
    let stmts = handshake_statements(&g.store.statements(), g.member, g.log);
    (g.member, g.log, key_id, stmts, proof)
  };

  let (mut send, mut recv) = conn
    .open_bi()
    .await
    .map_err(|e| Error::Net(format!("open auth stream: {e}")))?;

  let init = SpaceAuthInit {
    version: VERSION,
    space,
    member: local_member,
    log: local_log,
    device_key: local_key_id,
    statements: local_statements,
    proof: init_proof.clone(),
  };
  write_frame(&mut send, &init, MAX_AUTH_FRAME).await?;
  let _ = send.finish();

  let resp: SpaceAuthResp = read_frame(&mut recv, MAX_AUTH_FRAME).await?;
  match resp {
    SpaceAuthResp::Refused => Err(Error::Refused("space auth refused".into())),
    SpaceAuthResp::Accept {
      member,
      log,
      device_key,
      statements,
      proof,
    } => {
      Limits::HANDSHAKE
        .check(&statements)
        .map_err(|e| Error::Refused(format!("handshake limits: {e}")))?;

      let entry = manager.space_entry(&space)?;
      let mut g = entry.lock().expect("lock");

      let rt = reply_transcript(
        &space,
        &local_member,
        &local_log,
        &local_key_id,
        &member,
        &log,
        &device_key,
        &local_ep,
        &remote_ep,
        &exporter,
        &init_proof,
      );

      // Fast path: check existing roster first without full re-evaluation.
      let fast_ok = authorized_device(g.store.roster(), &member, &log, &device_key)
        .is_some_and(|b| b.verify(DOMAIN, &rt, &proof));

      if !fast_ok {
        let mut combined = g.store.statements();
        combined.extend(statements.iter().cloned());
        let mut scratch = manager.auth_guard.scratch_cache();
        let roster = evaluate_with(&space, &combined, &mut scratch, &Limits::LOCAL)
          .map_err(|e| Error::Refused(format!("roster overflow: {e}")))?;
        let Some(peer_bundle) = authorized_device(&roster, &member, &log, &device_key) else {
          return Err(Error::Refused("responder not authorized in space".into()));
        };
        if !peer_bundle.verify(DOMAIN, &rt, &proof) {
          return Err(Error::Refused("responder proof invalid".into()));
        }
        manager.auth_guard.absorb_cache(scratch);
      }

      if !statements.is_empty() {
        let _ = g.store.ingest_statements(&statements);
      }
      Ok(PeerAuth {
        space,
        member,
        log,
        device_key,
        endpoint: remote_ep,
      })
    }
  }
}

async fn reject_auth(
  started: Instant,
  conn: &Connection,
  send: &mut SendStream,
  manager: &SpaceManager,
  remote_ep: EndpointId,
) -> Result<PeerAuth> {
  manager.auth_guard.record_failure(remote_ep);
  // Fixed minimum delay eliminates timing side-channel between unknown spaces
  // and failed proofs (Finding 6).
  let elapsed = started.elapsed();
  if elapsed < REFUSAL_FLOOR {
    tokio::time::sleep(REFUSAL_FLOOR - elapsed).await;
  }
  let _ = write_frame(send, &SpaceAuthResp::Refused, MAX_AUTH_FRAME).await;
  let _ = send.finish();
  let _ = tokio::time::timeout(Duration::from_millis(500), conn.closed()).await;
  Err(Error::Refused("space auth refused".into()))
}

/// Responder side of `stitch/space/1` mutual authentication.
pub async fn auth_responder(
  conn: &Connection,
  local_ep: EndpointId,
  manager: &SpaceManager,
  send: &mut SendStream,
  recv: &mut RecvStream,
) -> Result<PeerAuth> {
  let started = Instant::now();
  require_hybrid(conn)?;
  let remote_ep = conn.remote_id();
  if manager.auth_guard.is_blocked(remote_ep) {
    return reject_auth(started, conn, send, manager, remote_ep).await;
  }

  let exporter = export_keying_material(conn, EXPORTER, SPACE_ALPN_1)?;
  let init: SpaceAuthInit = match read_frame(recv, MAX_AUTH_FRAME).await {
    Ok(v) => v,
    Err(_) => return reject_auth(started, conn, send, manager, remote_ep).await,
  };

  if init.version != VERSION || Limits::HANDSHAKE.check(&init.statements).is_err() {
    return reject_auth(started, conn, send, manager, remote_ep).await;
  }

  // Unknown space -> identical opaque `Refused` after `REFUSAL_FLOOR` (Finding 6).
  let Ok(entry) = manager.space_entry(&init.space) else {
    return reject_auth(started, conn, send, manager, remote_ep).await;
  };

  let init_t = init_transcript(
    &init.space,
    &init.member,
    &init.log,
    &init.device_key,
    &remote_ep,
    &local_ep,
    &exporter,
  );

  // Fast path (Finding 1): look up `(member, log, device_key)` in the standing
  // roster without re-evaluating statements or consuming any unauthenticated
  // budget. If `init.statements` carries a removal of this peer, lines 570–580
  // ingest it and reject via `both_ok` before accepting.
  enum FastCheck {
    Verified,
    NeedEval {
      local_statements: Vec<Signed>,
      local_roster: SpaceRoster,
      held_hashes: HashSet<Hash>,
    },
    Reject {
      local_roster: SpaceRoster,
      held_hashes: HashSet<Hash>,
    },
  }

  let fast = {
    let g = entry.lock().expect("lock");
    let roster = g.store.roster();
    if let Some(bundle) = authorized_device(roster, &init.member, &init.log, &init.device_key) {
      if bundle.verify(DOMAIN, &init_t, &init.proof) {
        FastCheck::Verified
      } else {
        let held_hashes = g.store.statements().iter().map(|s| s.hash()).collect();
        FastCheck::Reject {
          local_roster: roster.clone(),
          held_hashes,
        }
      }
    } else if init.statements.is_empty() {
      let held_hashes = g.store.statements().iter().map(|s| s.hash()).collect();
      FastCheck::Reject {
        local_roster: roster.clone(),
        held_hashes,
      }
    } else {
      let local_statements = g.store.statements();
      let held_hashes = local_statements.iter().map(|s| s.hash()).collect();
      FastCheck::NeedEval {
        local_statements,
        local_roster: roster.clone(),
        held_hashes,
      }
    }
  };

  let authenticated = match fast {
    FastCheck::Verified => true,
    FastCheck::Reject {
      local_roster,
      held_hashes,
    } => {
      if !init.statements.is_empty() && manager.auth_guard.take_unauth_eval_budget() {
        let mut scratch = manager.auth_guard.scratch_cache();
        let updates =
          extract_known_admin_updates(&local_roster, &held_hashes, &init.statements, &mut scratch);
        if !updates.is_empty() {
          let mut g = entry.lock().expect("lock");
          let _ = g.store.ingest_statements(&updates);
          manager.auth_guard.absorb_cache(scratch);
        }
      }
      false
    }
    FastCheck::NeedEval {
      mut local_statements,
      local_roster,
      held_hashes,
    } => {
      // Bound unauthenticated roster evaluation globally (Finding 1/7) and run
      // it WITHOUT holding the store mutex.
      if let Ok(_permit) = manager.auth_guard.eval_slots.clone().try_acquire_owned()
        && manager.auth_guard.take_unauth_eval_budget()
      {
        local_statements.extend(init.statements.iter().cloned());
        let mut scratch = manager.auth_guard.scratch_cache();
        let ok = evaluate_with(&init.space, &local_statements, &mut scratch, &Limits::LOCAL)
          .ok()
          .and_then(|roster| {
            let bundle = authorized_device(&roster, &init.member, &init.log, &init.device_key)?;
            bundle.verify(DOMAIN, &init_t, &init.proof).then_some(())
          })
          .is_some();
        if ok {
          manager.auth_guard.absorb_cache(scratch);
          true
        } else {
          let updates = extract_known_admin_updates(
            &local_roster,
            &held_hashes,
            &init.statements,
            &mut scratch,
          );
          if !updates.is_empty() {
            let mut g = entry.lock().expect("lock");
            let _ = g.store.ingest_statements(&updates);
            manager.auth_guard.absorb_cache(scratch);
          }
          false
        }
      } else {
        false
      }
    }
  };

  if !authenticated {
    manager.enforce_cutoffs(&init.space);
    return reject_auth(started, conn, send, manager, remote_ep).await;
  }

  let reply_opt = {
    let mut g = entry.lock().expect("lock");
    if !init.statements.is_empty() {
      let _ = g.store.ingest_statements(&init.statements);
    }
    let local_key_id = g.device_key.key_id();
    // Re-check both peer and local active status after ingesting incoming statements.
    let both_ok = authorized_device(g.store.roster(), &init.member, &init.log, &init.device_key)
      .is_some()
      && authorized_device(g.store.roster(), &g.member, &g.log, &local_key_id).is_some();
    if !both_ok {
      None
    } else {
      let rt = reply_transcript(
        &init.space,
        &init.member,
        &init.log,
        &init.device_key,
        &g.member,
        &g.log,
        &local_key_id,
        &remote_ep,
        &local_ep,
        &exporter,
        &init.proof,
      );
      let proof = g.device_key.sign(DOMAIN, &rt);
      let stmts = handshake_statements(&g.store.statements(), g.member, g.log);
      Some(SpaceAuthResp::Accept {
        member: g.member,
        log: g.log,
        device_key: local_key_id,
        statements: stmts,
        proof,
      })
    }
  };

  match reply_opt {
    Some(reply) => {
      write_frame(send, &reply, MAX_AUTH_FRAME).await?;
      let _ = send.finish();
      Ok(PeerAuth {
        space: init.space,
        member: init.member,
        log: init.log,
        device_key: init.device_key,
        endpoint: remote_ep,
      })
    }
    None => {
      manager.enforce_cutoffs(&init.space);
      reject_auth(started, conn, send, manager, remote_ep).await
    }
  }
}
