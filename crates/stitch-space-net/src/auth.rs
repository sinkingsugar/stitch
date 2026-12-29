//! Dialer-first, mutual, exporter-bound authentication on `stitch/space/1`
//! (docs/spaces/identity-protocol-memory.md §3.2).
//!
//! - Requires `X25519MLKEM768` (`pq::require_hybrid`), no 0-RTT.
//! - Dialer proves first; responder replies with an identical opaque `Refused`
//!   frame whether `space` is unknown or authentication failed (zero
//!   space-membership oracle).
//! - On failed auth for a known space, `SpaceAuthority` and `MemberRemoval`
//!   statements signed by an admin already in the responder's local chain are
//!   verified and ingested (bounded by `Limits::HANDSHAKE` and `MAX_FAILURES`),
//!   so a removed peer cannot hide its own removal.

use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use iroh::EndpointId;
use iroh::endpoint::{Connection, RecvStream, SendStream};
use stitch_sig::{Cache, DualSignature, KeyBundle, KeyId};
use stitch_space::statement::Kind;
use stitch_space::{Limits, LogId, MemberId, Signed, SpaceId, SpaceRoster, evaluate};

use crate::pq::{export_keying_material, require_hybrid};
use crate::wire::{
  MAX_AUTH_FRAME, SPACE_ALPN_1, SpaceAuthInit, SpaceAuthResp, VERSION, read_frame, write_frame,
};
use crate::{Error, Result, SpaceManager};

const EXPORTER: &[u8] = b"EXPORTER-stitch-space-1";
const DOMAIN: &str = "stitch/space-auth/1";
pub const HANDSHAKE_TIME: Duration = Duration::from_secs(10);
pub const MAX_FAILURES_PER_MIN: u32 = 20;

/// Verified peer identity on an authenticated `stitch/space/1` connection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerAuth {
  pub space: SpaceId,
  pub member: MemberId,
  pub log: LogId,
  pub device_key: KeyId,
  pub endpoint: EndpointId,
}

/// Per-endpoint failure rate limiter (`MAX_FAILURES_PER_MIN`).
#[derive(Default)]
pub struct FailureTracker {
  inner: Mutex<HashMap<EndpointId, (Instant, u32)>>,
}

impl FailureTracker {
  pub fn is_blocked(&self, ep: EndpointId) -> bool {
    let mut map = self.inner.lock().expect("lock");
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
    let mut map = self.inner.lock().expect("lock");
    let now = Instant::now();
    let entry = map.entry(ep).or_insert((now, 0));
    if now.duration_since(entry.0) >= Duration::from_secs(60) {
      *entry = (now, 1);
    } else {
      entry.1 = entry.1.saturating_add(1);
    }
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
/// or maintain a `stitch/space/1` connection under `roster`.
pub fn authorized_device<'a>(
  roster: &'a SpaceRoster,
  member: &MemberId,
  log: &LogId,
  device_key: &KeyId,
) -> Option<&'a KeyBundle> {
  let m = roster.members.get(member)?;
  if !m.active || m.conflict {
    return None;
  }
  let l = roster.logs.get(&(*member, *log))?;
  // A device revocation ends that log's active wire access.
  if !l.disowns.is_empty() {
    return None;
  }
  l.devices.iter().find(|b| b.key_id() == *device_key)
}

/// Picks a compact handshake subset of statements (within `Limits::HANDSHAKE`)
/// covering the authority chain and this device's admission + delegation.
fn handshake_statements(all: &[Signed]) -> Vec<Signed> {
  let mut out = Vec::new();
  let mut bytes = 0usize;
  for s in all {
    let sz = s.size();
    if out.len() >= Limits::HANDSHAKE.statements || bytes + sz > Limits::HANDSHAKE.bytes {
      break;
    }
    out.push(s.clone());
    bytes += sz;
  }
  out
}

/// On a failed auth for a known space, verify and keep only `Authority` or
/// `Removal` statements whose outer `signer` is already an admin in
/// `local_roster` (Reading 39: no body decoding before signature check).
fn extract_known_admin_updates(local_roster: &SpaceRoster, incoming: &[Signed]) -> Vec<Signed> {
  let admin_keys: BTreeMap<KeyId, &KeyBundle> = local_roster
    .admins
    .iter()
    .filter_map(|(m, k)| local_roster.members.get(m).map(|mem| (*k, &mem.key)))
    .collect();
  let mut cache = Cache::default();
  let mut verified = Vec::new();
  for s in incoming {
    if matches!(s.kind(), Some(Kind::Authority | Kind::Removal))
      && let Some(signer) = s.signer
      && let Some(bundle) = admin_keys.get(&signer)
      && s.verify(bundle, &mut cache)
    {
      verified.push(s.clone());
    }
  }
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
    let stmts = handshake_statements(&g.store.statements());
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
      let mut combined = g.store.statements();
      combined.extend(statements.iter().cloned());
      let roster =
        evaluate(&space, &combined).map_err(|e| Error::Refused(format!("roster overflow: {e}")))?;

      let Some(peer_bundle) = authorized_device(&roster, &member, &log, &device_key) else {
        return Err(Error::Refused("responder not authorized in space".into()));
      };
      let t = reply_transcript(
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
      if !peer_bundle.verify(DOMAIN, &t, &proof) {
        return Err(Error::Refused("responder proof invalid".into()));
      }
      // Responder authenticated: persist any new trust statements learned.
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
  conn: &Connection,
  send: &mut SendStream,
  manager: &SpaceManager,
  remote_ep: EndpointId,
) -> Result<PeerAuth> {
  manager.failures.record_failure(remote_ep);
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
  require_hybrid(conn)?;
  let remote_ep = conn.remote_id();
  if manager.failures.is_blocked(remote_ep) {
    let _ = write_frame(send, &SpaceAuthResp::Refused, MAX_AUTH_FRAME).await;
    let _ = send.finish();
    return Err(Error::Refused("rate limited".into()));
  }

  let exporter = export_keying_material(conn, EXPORTER, SPACE_ALPN_1)?;
  let init: SpaceAuthInit = match read_frame(recv, MAX_AUTH_FRAME).await {
    Ok(v) => v,
    Err(e) => {
      manager.failures.record_failure(remote_ep);
      let _ = write_frame(send, &SpaceAuthResp::Refused, MAX_AUTH_FRAME).await;
      let _ = send.finish();
      return Err(e);
    }
  };

  if init.version != VERSION || Limits::HANDSHAKE.check(&init.statements).is_err() {
    return reject_auth(conn, send, manager, remote_ep).await;
  }

  // Unknown space -> identical opaque `Refused` (no membership oracle).
  let Ok(entry) = manager.space_entry(&init.space) else {
    return reject_auth(conn, send, manager, remote_ep).await;
  };

  let auth_outcome = {
    let mut g = entry.lock().expect("lock");
    let mut combined = g.store.statements();
    combined.extend(init.statements.iter().cloned());
    let eval_res = evaluate(&init.space, &combined);

    let verified = eval_res.ok().and_then(|roster| {
      let peer_bundle = authorized_device(&roster, &init.member, &init.log, &init.device_key)?;
      let t = init_transcript(
        &init.space,
        &init.member,
        &init.log,
        &init.device_key,
        &remote_ep,
        &local_ep,
        &exporter,
      );
      if !peer_bundle.verify(DOMAIN, &t, &init.proof) {
        return None;
      }
      Some(roster)
    });

    match verified {
      Some(_) => {
        if !init.statements.is_empty() {
          let _ = g.store.ingest_statements(&init.statements);
        }
        // Re-check our own active status after ingesting any incoming removals.
        let local_key_id = g.device_key.key_id();
        if authorized_device(&g.store.view().roster, &g.member, &g.log, &local_key_id).is_none() {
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
          let stmts = handshake_statements(&g.store.statements());
          Some(SpaceAuthResp::Accept {
            member: g.member,
            log: g.log,
            device_key: local_key_id,
            statements: stmts,
            proof,
          })
        }
      }
      None => {
        // Correction 7: even on failed auth, verify & ingest Authority/Removal
        // statements signed by admins already in our local authority chain.
        let known_updates = extract_known_admin_updates(&g.store.view().roster, &init.statements);
        if !known_updates.is_empty() {
          let _ = g.store.ingest_statements(&known_updates);
        }
        None
      }
    }
  };

  match auth_outcome {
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
      // Enforce immediate cutoffs if known-admin removal was just ingested.
      manager.enforce_cutoffs(&init.space);
      reject_auth(conn, send, manager, remote_ep).await
    }
  }
}
