//! Out-of-band invitations and joining over `stitch/space-join/1`
//! (docs/spaces/identity-protocol-memory.md §2).
//!
//! - Hybrid PQ TLS required (`X25519MLKEM768`), no 0-RTT.
//! - The invite secret never crosses the wire: it keys HMAC-SHA-256 tags bound
//!   to the TLS exporter (`EXPORTER-stitch-space-join-1`) and full transcript.
//! - Inviter proves membership in `A*` first; joiner verifies before sending
//!   its request.
//! - Possession of the invite secret never auto-admits: the inviter's
//!   `JoinApprover` callback must explicitly approve (showing joiner name,
//!   derived `MemberId`, 6-hex-word SAS, and full-history disclosure).
//! - `JoinWelcome` carries all standing trust statements plus `backlog_tips`
//!   so newcomers fetch existing history without hitting daily rate limits.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hkdf::Hkdf;
use hmac::{Hmac, KeyInit, Mac};
use iroh::EndpointId;
use iroh::endpoint::Connection;
use sha2::Sha256;
use stitch_sig::{KeyBundle, SecretBundle};
use stitch_space::write::{self, Signer};
use stitch_space::{Limits, LogId, MemberId, Signed, SpaceId, evaluate};

use crate::pq::{export_keying_material, require_hybrid};
use crate::wire::{
  EndpointHint, JoinFrame, MAX_JOIN_FRAME, MAX_JOIN_HELLO, SPACE_JOIN_ALPN_1, SpaceInvite, VERSION,
  read_frame, write_frame,
};
use crate::{Error, Result, SpaceManager};

const EXPORTER: &[u8] = b"EXPORTER-stitch-space-join-1";
const DOMAIN: &str = "stitch/space-join/1";
const MAX_ATTEMPTS: u32 = 5;
pub const DEFAULT_INVITE_TTL: Duration = Duration::from_secs(24 * 3600);

type HmacSha256 = Hmac<Sha256>;

/// Information shown to the human inviter before admitting a newcomer.
#[derive(Clone, Debug)]
pub struct JoinCandidate {
  pub space: SpaceId,
  pub member: MemberId,
  pub name: String,
  /// Short verification string derived from the TLS exporter and joiner key ID.
  pub sas: String,
  /// Always true in v1: admitting grants read access to all standing history.
  pub reads_existing_history: bool,
  /// True when the founder is currently alone (2-person space convenience hint).
  pub is_second_member: bool,
}

/// Decision returned by the human inviter's approval surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JoinDecision {
  Admit { can_act: bool },
  Deny,
}

/// Async approval callback invoked on the inviter's node after cryptographic
/// proof of the invite secret succeeds.
pub type JoinApprover =
  Arc<dyn Fn(JoinCandidate) -> Pin<Box<dyn Future<Output = JoinDecision> + Send>> + Send + Sync>;

#[derive(Clone)]
pub(crate) struct ActiveInvite {
  pub space: SpaceId,
  pub secret: [u8; 32],
  pub expires: Instant,
  pub failures: u32,
  pub approver: JoinApprover,
}

#[derive(Default)]
pub struct InviteRegistry {
  inner: Mutex<HashMap<SpaceId, ActiveInvite>>,
}

impl InviteRegistry {
  pub(crate) fn insert(&self, invite: ActiveInvite) {
    self
      .inner
      .lock()
      .expect("lock")
      .insert(invite.space, invite);
  }

  pub(crate) fn get(&self, space: &SpaceId) -> Option<ActiveInvite> {
    let mut map = self.inner.lock().expect("lock");
    let now = Instant::now();
    if let Some(inv) = map.get(space) {
      if now >= inv.expires || inv.failures >= MAX_ATTEMPTS {
        map.remove(space);
        return None;
      }
      return Some(inv.clone());
    }
    None
  }

  pub fn record_failure(&self, space: &SpaceId) {
    let mut map = self.inner.lock().expect("lock");
    if let Some(inv) = map.get_mut(space) {
      inv.failures += 1;
      if inv.failures >= MAX_ATTEMPTS {
        map.remove(space);
      }
    }
  }

  pub fn consume(&self, space: &SpaceId, secret: &[u8; 32]) -> bool {
    let mut map = self.inner.lock().expect("lock");
    if let Some(inv) = map.get(space)
      && inv.secret == *secret
    {
      map.remove(space);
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

fn mac_tag(mac_key: &[u8; 32], role: &[u8], transcript: &[u8]) -> [u8; 32] {
  let mut mac = <HmacSha256 as KeyInit>::new_from_slice(mac_key).expect("HMAC key");
  mac.update(role);
  mac.update(transcript);
  mac.finalize().into_bytes().into()
}

fn verify_tag(mac_key: &[u8; 32], role: &[u8], transcript: &[u8], got: &[u8; 32]) -> bool {
  let mut mac = <HmacSha256 as KeyInit>::new_from_slice(mac_key).expect("HMAC key");
  mac.update(role);
  mac.update(transcript);
  mac.verify_slice(got).is_ok()
}

fn compute_sas(exporter: &[u8; 64], joiner_bundle: &KeyBundle) -> String {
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
  t
}

/// Output of a successful join on the joiner's side.
pub struct JoinedSpace {
  pub space: SpaceId,
  pub member: MemberId,
  pub member_key: SecretBundle,
  pub log: LogId,
  pub device_key: SecretBundle,
  pub statements: Vec<Signed>,
  pub backlog_tips: Vec<(MemberId, LogId, u64)>,
}

/// Inviter side: creates an active single-use invitation and returns the
/// `STITCHSPACE1…` ticket carrying only the inviter's **spaces endpoint**.
pub fn create_invite(
  manager: &SpaceManager,
  space: SpaceId,
  space_name: String,
  inviter_name: String,
  endpoints: Vec<EndpointHint>,
  ttl: Duration,
  approver: JoinApprover,
) -> Result<SpaceInvite> {
  let inviter = {
    let entry = manager.space_entry(&space)?;
    let g = entry.lock().expect("lock");
    if g.member_key.is_none() {
      return Err(Error::Refused(
        "inviting requires this device to hold the admin member key".into(),
      ));
    }
    if !g.store.view().roster.admins.contains_key(&g.member) {
      return Err(Error::Refused("only an active admin can invite".into()));
    }
    g.member
  };

  let mut secret = [0u8; 32];
  rand::fill(&mut secret);
  manager.invites.insert(ActiveInvite {
    space,
    secret,
    expires: Instant::now() + ttl,
    failures: 0,
    approver,
  });

  Ok(SpaceInvite {
    version: VERSION,
    space,
    space_name,
    inviter,
    inviter_name,
    endpoints,
    secret,
  })
}

async fn refuse_join(
  conn: &Connection,
  send: &mut iroh::endpoint::SendStream,
  reason: &str,
) -> Result<()> {
  let _ = write_frame(
    send,
    &JoinFrame::Refused {
      reason: reason.into(),
    },
    MAX_JOIN_HELLO,
  )
  .await;
  let _ = send.finish();
  let _ = tokio::time::timeout(Duration::from_millis(500), conn.closed()).await;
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
  let exporter = export_keying_material(&conn, EXPORTER, SPACE_JOIN_ALPN_1)?;

  let (mut send, mut recv) = conn
    .accept_bi()
    .await
    .map_err(|e| Error::Net(format!("accept join stream: {e}")))?;

  let hello: JoinFrame = read_frame(&mut recv, MAX_JOIN_HELLO).await?;
  let JoinFrame::Hello {
    version,
    space,
    bundle: joiner_bundle,
    name: joiner_name,
  } = hello
  else {
    return refuse_join(&conn, &mut send, "expected JoinHello").await;
  };
  if version != VERSION || joiner_name.is_empty() || joiner_name.len() > 64 {
    return refuse_join(&conn, &mut send, "invalid join hello").await;
  }
  if joiner_bundle.check().is_err() {
    return refuse_join(&conn, &mut send, "invalid joiner bundle").await;
  }

  let Some(invite) = manager.invites.get(&space) else {
    return refuse_join(&conn, &mut send, "no active invitation").await;
  };
  let Ok(entry) = manager.space_entry(&space) else {
    return refuse_join(&conn, &mut send, "space not found").await;
  };

  let joiner_member = MemberId::derive(&space, &joiner_bundle);
  let mac_key = derive_mac_key(&invite.secret);

  // Prepare inviter's proof & check joiner MemberId is unused (B1).
  let prep: std::result::Result<_, &'static str> = {
    let g = entry.lock().expect("lock");
    let roster = &g.store.view().roster;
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
      );
      let tag_i = mac_tag(&mac_key, b"inviter", &t);
      let sig = member_key.sign(DOMAIN, &t);
      let frame = JoinFrame::Proof {
        statements: g.store.statements(),
        inviter: g.member,
        inviter_key: member_key.key_id(),
        tag_i,
        sig,
      };
      let is_second = roster.members.len() == 1;
      Ok((t, frame, is_second))
    } else {
      Err("inviter lacks member key")
    }
  };
  let (transcript, proof_frame, is_second_member) = match prep {
    Ok(v) => v,
    Err(reason) => return refuse_join(&conn, &mut send, reason).await,
  };

  write_frame(&mut send, &proof_frame, MAX_JOIN_FRAME).await?;

  // Wait for JoinRequest.
  let req: JoinFrame = read_frame(&mut recv, MAX_JOIN_FRAME).await?;
  let JoinFrame::Request {
    tag_j,
    sig,
    delegation,
    route,
  } = req
  else {
    manager.invites.record_failure(&space);
    return refuse_join(&conn, &mut send, "expected JoinRequest").await;
  };

  if !verify_tag(&mac_key, b"joiner", &transcript, &tag_j)
    || !joiner_bundle.verify(DOMAIN, &transcript, &sig)
  {
    manager.invites.record_failure(&space);
    return refuse_join(&conn, &mut send, "invalid join proof").await;
  }

  // Human admission gate (mandatory — never auto-admitted by secret alone).
  let candidate = JoinCandidate {
    space,
    member: joiner_member,
    name: joiner_name.clone(),
    sas: compute_sas(&exporter, &joiner_bundle),
    reads_existing_history: true,
    is_second_member,
  };
  let decision = (invite.approver)(candidate).await;
  let JoinDecision::Admit { can_act } = decision else {
    manager.invites.consume(&space, &invite.secret);
    return refuse_join(&conn, &mut send, "admission denied by inviter").await;
  };

  if !manager.invites.consume(&space, &invite.secret) {
    return refuse_join(&conn, &mut send, "invitation already used").await;
  }

  // Sign MemberAdmission (with solo_pins if founder is currently alone) and welcome.
  let welcome_res: std::result::Result<JoinFrame, String> = {
    let mut g = entry.lock().expect("lock");
    let head = match g.store.view().roster.heads.iter().next().copied() {
      Some(h) => h,
      None => return Err(Error::Protocol("space has no roster head".into())),
    };
    let adm_signed = match g.member_key.as_ref() {
      None => None,
      Some(member_key) => {
        let issued_at = now_secs();
        let signer = Signer::new(space, member_key, issued_at);
        let mut adm = signer.admission(head, &joiner_bundle, &joiner_name, 1, can_act);
        if g.store.view().roster.members.len() == 1 {
          adm.solo_pins = g.store.view().pins(&g.member);
        }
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
          let backlog_tips: Vec<(MemberId, LogId, u64)> = g
            .store
            .checkpoints()
            .into_iter()
            .map(|c| (c.member, c.log, c.seq))
            .collect();

          Ok(JoinFrame::Welcome {
            statements: g.store.statements(),
            backlog_tips,
          })
        }
      },
    }
  };
  let welcome = match welcome_res {
    Ok(w) => w,
    Err(reason) => return refuse_join(&conn, &mut send, &reason).await,
  };

  write_frame(&mut send, &welcome, MAX_JOIN_FRAME).await?;
  let _ = send.finish();
  // Let the joiner finish reading Welcome and close the connection cleanly
  // before `ProtocolHandler::accept` drops `conn`.
  let _ = tokio::time::timeout(Duration::from_secs(5), conn.closed()).await;
  Ok(())
}

/// Initiator (joiner) flow on `stitch/space-join/1`.
pub async fn join_space(
  conn: &Connection,
  local_ep: EndpointId,
  invite: &SpaceInvite,
  display_name: String,
) -> Result<JoinedSpace> {
  require_hybrid(conn)?;
  let inviter_ep = conn.remote_id();
  let exporter = export_keying_material(conn, EXPORTER, SPACE_JOIN_ALPN_1)?;

  let member_key = SecretBundle::generate();
  let device_key = SecretBundle::generate();
  let mut log_bytes = [0u8; 16];
  rand::fill(&mut log_bytes);
  let log = LogId(log_bytes);
  let joiner_bundle = member_key.public().clone();
  let joiner_member = MemberId::derive(&invite.space, &joiner_bundle);

  let (mut send, mut recv) = conn
    .open_bi()
    .await
    .map_err(|e| Error::Net(format!("open join stream: {e}")))?;

  write_frame(
    &mut send,
    &JoinFrame::Hello {
      version: VERSION,
      space: invite.space,
      bundle: joiner_bundle.clone(),
      name: display_name.clone(),
    },
    MAX_JOIN_HELLO,
  )
  .await?;

  let proof_frame: JoinFrame = read_frame(&mut recv, MAX_JOIN_FRAME).await?;
  let JoinFrame::Proof {
    statements,
    inviter,
    inviter_key,
    tag_i,
    sig,
  } = proof_frame
  else {
    return match proof_frame {
      JoinFrame::Refused { reason } => Err(Error::Refused(reason)),
      _ => Err(Error::Protocol("expected JoinProof".into())),
    };
  };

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
  let inviter_bundle = &roster
    .members
    .get(&inviter)
    .ok_or_else(|| Error::Refused("inviter missing from roster".into()))?
    .key;

  let mac_key = derive_mac_key(&invite.secret);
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
  );
  if !verify_tag(&mac_key, b"inviter", &t, &tag_i) || !inviter_bundle.verify(DOMAIN, &t, &sig) {
    return Err(Error::Refused("inviter proof invalid".into()));
  }

  // Inviter verified: sign our proof, initial DeviceDelegation, and SpaceRoute.
  let tag_j = mac_tag(&mac_key, b"joiner", &t);
  let joiner_sig = member_key.sign(DOMAIN, &t);
  let signer = Signer::new(invite.space, &member_key, now_secs());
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

  let welcome: JoinFrame = read_frame(&mut recv, MAX_JOIN_FRAME).await?;
  match welcome {
    JoinFrame::Welcome {
      statements,
      backlog_tips,
    } => {
      let final_roster = evaluate(&invite.space, &statements)
        .map_err(|e| Error::Refused(format!("welcome roster evaluation: {e}")))?;
      if !final_roster
        .members
        .get(&joiner_member)
        .is_some_and(|m| m.active)
      {
        return Err(Error::Refused("welcome did not admit us".into()));
      }
      Ok(JoinedSpace {
        space: invite.space,
        member: joiner_member,
        member_key,
        log,
        device_key,
        statements,
        backlog_tips,
      })
    }
    JoinFrame::Refused { reason } => Err(Error::Refused(reason)),
    _ => Err(Error::Protocol("expected JoinWelcome".into())),
  }
}

fn now_secs() -> i64 {
  std::time::SystemTime::now()
    .duration_since(std::time::UNIX_EPOCH)
    .map(|d| d.as_secs() as i64)
    .unwrap_or(0)
}
