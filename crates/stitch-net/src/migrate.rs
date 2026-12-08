//! `stitch/migrate/2` (design §2.6, Peer identity v2, *Zero-touch
//! migration*): an already-paired v1 fleet moves to v2 in place, with no
//! ticket, no QR code and no prompt, under the trust it already has.
//!
//! - **Seed discovery** probes the inherited v1 roster (including synced
//!   records), checking live proofs before selecting a unique genesis.
//!   A local configuration override can restrict this to a designated seed.
//! - **Inherited trust:** the seed admits only a live connection from an
//!   endpoint on its frozen legacy list (not upgraded, not removed),
//!   under the name it knows that peer by; the joiner accepts only the
//!   designated seed's already-known v1 endpoint, whose admission in the
//!   seed's chain must name that endpoint and whose bundle must be an
//!   admin in `A*`. Both prove live possession of their bundles
//!   (Ed25519 and ML-DSA-65) over the TLS exporter
//!   (`EXPORTER-stitch-migrate-2`), the hybrid key exchange required.
//! - **Two phases, suspend-safe:** *Prepare* signs the joiner's admission
//!   and holds it (on disk, by the joiner's endpoint: a retry gets the
//!   same admission, never a second at another seq), publishing nothing,
//!   cutting nothing. The joiner then pins durably, switches to v2 in its
//!   running process, signs its `device` and `seal-key` keys, syncs with
//!   the seed over a verified `/2` connection and *Commits*: only then
//!   does the seed publish the admission (which spreads it, and with it
//!   the per-peer `/1` cutoff). A joiner suspended in between resumes from
//!   its journal (`identity/migrate.toml`): unpinned, it prepares again
//!   and gets the same admission; pinned, it commits.
//! - **Conflicts pause:** a seed offering another genesis than the one
//!   prepared or pinned, another home workspace, or an admission for
//!   another identity pauses migration on the joiner (said in its log and
//!   its journal) rather than guessing.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use iroh::endpoint::{Connection, RecvStream, SendStream};
use iroh::protocol::{AcceptError, ProtocolHandler};
use iroh::{EndpointAddr, EndpointId};
use serde::{Deserialize, Serialize};

use crate::auth::require_hybrid;
use crate::fleet::{self, Local, Welcome};
use crate::legacy::write_durably;
use crate::link::{Net, PeerSync, refusal};
use crate::node::{AskError, Event, NodeState};
use crate::trust::{
  self, Admission, DualSignature, FleetPin, Hash, KeyBundle, KeyId, NodeId, Signed,
};
use crate::{Error, Peer, Result};

pub const MIGRATE_ALPN: &[u8] = b"stitch/migrate/2";
const VERSION: u32 = 1;
const EXPORTER: &[u8] = b"EXPORTER-stitch-migrate-2";
const DOMAIN: &str = "stitch/migrate/2";
/// The whole exchange's time.
const MIGRATE_TIME: Duration = Duration::from_secs(20);
/// A frame, at most (a welcome carries the fleet's statements).
const MAX_FRAME: usize = 8 << 20;
/// The seed's proof, at most: its chain only.
const MAX_PROOF: usize = 1 << 20;
/// The joiner's frames, at most (public keys, a signature).
const MAX_SMALL: usize = 8 << 10;
/// How long the joiner gives the seed to be reached.
const CONNECT: Duration = Duration::from_secs(10);

/// What this node keeps of `stitch/migrate/2` in memory.
#[derive(Default)]
pub(crate) struct Migration {
  /// This node is its fleet's designated migration seed: it serves
  /// `stitch/migrate/2` (set by the host from trusted configuration).
  pub(crate) seed: AtomicBool,
  /// One prepare or commit at a time on the seed; one migration at a time
  /// on a joiner.
  lock: tokio::sync::Mutex<()>,
  /// Tests: where the joiner stops as if suspended.
  #[cfg(test)]
  pub(crate) crash: std::sync::Mutex<Option<Crash>>,
}

/// Tests: the joiner's suspension points.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Crash {
  /// After the seed held the admission, before `fleet.toml` is written.
  BeforePin,
  /// After `fleet.toml` is written, before the commit.
  AfterPin,
  /// `/2` authenticates with the seed, but the home transfer does not
  /// happen (a report without the home workspace): the joiner's check.
  NoTransfer,
  /// The same, and the joiner commits anyway: the seed's check.
  CommitWithoutTransfer,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum Op {
  Prepare,
  Commit,
  Probe,
}

#[derive(Debug, Serialize, Deserialize)]
enum Msg {
  Hello {
    version: u32,
    op: Op,
    name: String,
    node: NodeId,
    bundle: KeyBundle,
  },
  SeedProof {
    statements: Vec<Signed>,
    seed: NodeId,
    sig: DualSignature,
  },
  JoinerProof {
    sig: DualSignature,
  },
  Prepared {
    welcome: Welcome,
  },
  Committed,
  Refused {
    reason: String,
  },
  /// The seed holds something for this endpoint that contradicts the
  /// request: the joiner pauses.
  Conflict {
    reason: String,
  },
}

async fn send(s: &mut SendStream, m: &Msg) -> Result<()> {
  let bytes = postcard::to_stdvec(m).map_err(|e| Error::Protocol(e.to_string()))?;
  if bytes.len() > MAX_FRAME {
    return Err(Error::Protocol("migration frame too large".into()));
  }
  s.write_all(&(bytes.len() as u32).to_be_bytes())
    .await
    .map_err(Error::net)?;
  s.write_all(&bytes).await.map_err(Error::net)
}

async fn recv(r: &mut RecvStream, max: usize) -> Result<Msg> {
  let mut len = [0u8; 4];
  r.read_exact(&mut len).await.map_err(Error::net)?;
  let len = u32::from_be_bytes(len) as usize;
  if len > max {
    return Err(Error::Protocol(format!("migration frame of {len} bytes")));
  }
  let mut buf = vec![0u8; len];
  r.read_exact(&mut buf).await.map_err(Error::net)?;
  postcard::from_bytes(&buf).map_err(|e| Error::Protocol(e.to_string()))
}

fn exported(conn: &Connection) -> Result<[u8; 64]> {
  let mut e = [0u8; 64];
  conn
    .export_keying_material(&mut e, EXPORTER, MIGRATE_ALPN)
    .map_err(|e| Error::Protocol(format!("exporter: {e:?}")))?;
  Ok(e)
}

/// What both proofs sign (with the role appended): every field
/// length-prefixed, hashed. It binds the ALPN, the version, the operation,
/// the TLS session, the fleet and its genesis, the seed's node and key,
/// the joiner's name, node and key, and both endpoints.
#[allow(clippy::too_many_arguments)]
fn transcript(
  op: Op,
  e: &[u8; 64],
  pin: &FleetPin,
  seed: (&NodeId, &KeyId, &EndpointId),
  joiner: (&str, &NodeId, &KeyId, &EndpointId),
) -> [u8; 32] {
  let mut h = blake3::Hasher::new_derive_key("stitch/migrate/2 transcript");
  let mut put = |b: &[u8]| {
    h.update(&(b.len() as u32).to_be_bytes());
    h.update(b);
  };
  put(DOMAIN.as_bytes());
  put(MIGRATE_ALPN);
  put(&VERSION.to_be_bytes());
  put(match op {
    Op::Prepare => b"prepare",
    Op::Commit => b"commit",
    Op::Probe => b"probe",
  });
  put(e);
  put(&pin.fleet.0);
  put(&pin.genesis.0);
  put(&seed.0.0);
  put(&seed.1.0);
  put(seed.2.as_bytes());
  put(joiner.0.as_bytes());
  put(&joiner.1.0);
  put(&joiner.2.0);
  put(joiner.3.as_bytes());
  *h.finalize().as_bytes()
}

fn role(t: &[u8; 32], role: &[u8]) -> Vec<u8> {
  [&t[..], role].concat()
}

// --- The joiner's journal ------------------------------------------------

/// Where a joiner is (`identity/migrate.toml`), written durably at each
/// step: what it was offered, so a seed offering something else later is
/// a conflict, and whether it pinned and committed.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Journal {
  /// The seed's v1 endpoint.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub seed: Option<String>,
  /// The genesis the seed offered (`Hash`).
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub genesis: Option<String>,
  /// `prepared` (the seed holds an admission), `pinned` (`fleet.toml`
  /// written, not committed yet), `committed`.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub state: Option<String>,
  /// Why migration is paused (a conflict): nothing is retried until the
  /// user looks.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub paused: Option<String>,
  /// The pause the user was told of (once per pause).
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub told: Option<String>,
}

impl Journal {
  pub fn path(identity: &Path) -> PathBuf {
    identity.join("migrate.toml")
  }

  pub fn load(identity: &Path) -> Result<Journal> {
    let path = Journal::path(identity);
    match std::fs::read_to_string(&path) {
      Ok(t) => toml::from_str(&t).map_err(|e| Error::Config(format!("{}: {e}", path.display()))),
      Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Journal::default()),
      Err(source) => Err(Error::Io {
        path: path.display().to_string(),
        source,
      }),
    }
  }

  fn save(&self, identity: &Path) -> Result<()> {
    let text = toml::to_string(self).map_err(|e| Error::Config(e.to_string()))?;
    write_durably(&Journal::path(identity), text.as_bytes())
  }

  fn genesis(&self) -> Option<Hash> {
    self.genesis.as_deref().and_then(|g| g.parse().ok())
  }
}

/// What a migration attempt came to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
  /// Pinned and committed now: this node speaks `/2` with the fleet.
  Migrated { pin: FleetPin, node: NodeId },
  /// Nothing to do: committed before, or pinned another way.
  Done,
  /// The designated seed is this node itself (the host makes the genesis).
  IsSeed,
  /// The seed was not reached, or the exchange failed on the way: this
  /// node stays as it is (on `/1` when unpinned) and tries again later.
  Later(String),
  /// The seed refused (not on its frozen list, not serving yet): tried
  /// again later.
  Refused(String),
  /// A conflict: migration stops here until the user looks.
  Paused(String),
}

/// Clears a pause (`stitch fleet migrate --resume`, the user's): only the
/// pause, never the pin nor the seed and genesis the journal holds, so a
/// conflict still there pauses again at the next pass. Whether it was
/// paused.
pub fn resume(identity: &Path) -> Result<bool> {
  let mut j = Journal::load(identity)?;
  if j.paused.take().is_none() {
    return Ok(false);
  }
  j.told = None;
  j.save(identity)?;
  Ok(true)
}

/// The pause `why` is about to be told to the user: false when it was
/// already (once per pause, across restarts).
pub fn note_pause_told(identity: &Path, why: &str) -> Result<bool> {
  let mut j = Journal::load(identity)?;
  if j.paused.as_deref() != Some(why) || j.told.as_deref() == Some(why) {
    return Ok(false);
  }
  j.told = Some(why.to_owned());
  j.save(identity)?;
  Ok(true)
}

impl Journal {
  /// Where this node's migration stands, as text.
  pub fn describe(&self) -> String {
    let mut out = match self.state.as_deref() {
      None => "not started".to_owned(),
      Some("prepared") => "prepared: the seed holds this node's admission; not pinned yet".into(),
      Some("pinned") => "pinned: the fleet is pinned here; not committed with the seed yet".into(),
      Some("committed") => "committed: this node is on /2".into(),
      Some(s) => s.to_owned(),
    };
    if let Some(s) = &self.seed {
      out.push_str(&format!("; seed endpoint {s}"));
    }
    if let Some(g) = self.genesis() {
      out.push_str(&format!("; genesis {}", g.fingerprint()));
    }
    if let Some(p) = &self.paused {
      out.push_str(&format!(
        "\nPAUSED: {p}\n(nothing is tried until `stitch fleet migrate --resume`)"
      ));
    }
    out
  }
}

/// The designated seed as trusted configuration names it.
enum Resolved {
  One(Peer),
  /// Not a peer of this node: refused, tried again later.
  None(String),
  /// A name with several endpoints in the local list: paused.
  Several(String),
}

/// An endpoint ID: one of this node's v1 peers (`v1`); a name: from the
/// local list (`local`, `peers.toml`) only, exactly one.
fn resolve_seed(seed: &str, v1: &[Peer], local: &[Peer]) -> Resolved {
  if seed.parse::<EndpointId>().is_ok() {
    return match local.iter().chain(v1).find(|p| p.id == seed) {
      Some(p) => Resolved::One(p.clone()),
      None => Resolved::None(format!(
        "the migration seed `{seed}` is not one of this node's peers"
      )),
    };
  }
  let mut ids: Vec<&Peer> = local.iter().filter(|p| p.name == seed).collect();
  ids.dedup_by(|a, b| a.id == b.id);
  match ids[..] {
    [p] => Resolved::One(p.clone()),
    [] => Resolved::None(format!(
      "the migration seed `{seed}` is not in this node's local peer list (peers.toml); \
       a name is never taken from records: name it by its endpoint ID instead"
    )),
    _ => Resolved::Several(format!(
      "the migration seed `{seed}` names {} endpoints in this node's peers.toml: name it by \
       its endpoint ID",
      ids.len()
    )),
  }
}

/// A registration of a node's X25519 key in the seed's home workspace
/// (`device`: a push token, a VoIP token or both; `seal-key`), as the
/// seed's commit judges it.
#[derive(Default)]
struct Registrations {
  device: Option<stitch_store::IndexedRecord>,
  seal: Option<stitch_store::IndexedRecord>,
}

#[derive(Default, Debug, Serialize, Deserialize)]
struct Required {
  push: bool,
  voip: bool,
  seal: bool,
}

impl Registrations {
  fn required(&self) -> Required {
    let has = |k: &str| {
      self
        .device
        .as_ref()
        .is_some_and(|r| r.fields[k].is_string())
    };
    Required {
      push: has("token"),
      voip: has("voip"),
      seal: self.seal.is_some(),
    }
  }
}

/// Whether `statement` signs `key_b64` for `node` with `bundle`, as
/// `device_key_ok` judges it once the admission counts.
fn statement_ok(
  statement: Option<&str>,
  key_b64: Option<&str>,
  fleet: &trust::FleetId,
  node: &NodeId,
  bundle: &KeyBundle,
) -> bool {
  let Some(Ok(Ok(x))) = key_b64.map(|k| {
    data_encoding::BASE64
      .decode(k.trim().as_bytes())
      .map(<[u8; 32]>::try_from)
  }) else {
    return false;
  };
  let Some(s) = statement
    .and_then(|t| data_encoding::BASE64.decode(t.trim().as_bytes()).ok())
    .and_then(|b| Signed::from_bytes(&b).ok())
  else {
    return false;
  };
  let Ok(d) = s.decode::<trust::DeviceKey>() else {
    return false;
  };
  s.kind == trust::Kind::Device
    && d.fleet == *fleet
    && d.node == *node
    && d.key == bundle.key_id()
    && d.x25519 == x
    && s.endorsement.is_none()
    && bundle.verify(s.kind.domain(), &s.body, &s.sig)
}

/// The prepare snapshot is a floor: every capability active then must
/// still be present, and every registration effective now must be signed.
fn unsigned_registrations(
  records: &Registrations,
  required: &Required,
  admission: &Admission,
) -> Vec<&'static str> {
  let signed = |r: &stitch_store::IndexedRecord| {
    statement_ok(
      r.fields["statement"].as_str(),
      r.fields["key"].as_str(),
      &admission.fleet,
      &admission.node,
      &admission.bundle,
    )
  };
  let current = records.required();
  let device_ok = records.device.as_ref().is_some_and(signed);
  let seal_ok = records.seal.as_ref().is_some_and(signed);
  let mut lacking = Vec::new();
  for (what, needed, present, valid) in [
    ("push", required.push, current.push, device_ok),
    ("voip", required.voip, current.voip, device_ok),
    ("seal-key", required.seal, current.seal, seal_ok),
  ] {
    if (needed || present) && !(present && valid) {
      lacking.push(what);
    }
  }
  lacking
}

/// Whether a sync carried the home workspace (`home`): found the same, or
/// synced without an error. Anything else (not held there, failed, cut
/// short, absent) is not a transfer the commit can rest on.
pub(crate) fn home_synced(
  report: &crate::PeerReport,
  home: &stitch_records::RepoId,
) -> std::result::Result<(), String> {
  if report.same.contains(home) {
    return Ok(());
  }
  if report.not_held.contains(home) {
    return Err("the seed does not hold the home workspace".into());
  }
  match report.synced.iter().find(|(r, _)| r == home) {
    Some((_, Ok(_))) => Ok(()),
    Some((_, Err(e))) => Err(format!("the home workspace's session failed: {e}")),
    None => Err("the home workspace was not synced".into()),
  }
}

// --- The seed's side -----------------------------------------------------

/// What the seed keeps of each peer it migrates
/// (`identity/migrate-seed.toml`), for the notifications.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeedProgress {
  /// Peers whose admission was committed, by name.
  #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
  pub committed: BTreeSet<String>,
  /// Upgraded peers that completed a verified `/2` sync with the seed.
  #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
  pub synced_v2: BTreeSet<String>,
  /// The end was told.
  #[serde(default, skip_serializing_if = "std::ops::Not::not")]
  pub complete: bool,
}

impl SeedProgress {
  fn path(identity: &Path) -> PathBuf {
    identity.join("migrate-seed.toml")
  }

  pub fn load(identity: &Path) -> SeedProgress {
    std::fs::read_to_string(SeedProgress::path(identity))
      .ok()
      .and_then(|t| toml::from_str(&t).ok())
      .unwrap_or_default()
  }

  fn save(&self, identity: &Path) -> Result<()> {
    let text = toml::to_string(self).map_err(|e| Error::Config(e.to_string()))?;
    write_durably(&SeedProgress::path(identity), text.as_bytes())
  }
}

/// The admission held for a peer, by its v1 endpoint, until it commits
/// (`identity/migrate-held/<endpoint>`, written durably).
fn held_path(identity: &Path, endpoint: &EndpointId) -> PathBuf {
  identity.join("migrate-held").join(endpoint.to_string())
}

#[derive(Serialize, Deserialize)]
struct Held {
  admission: Signed,
  required: Required,
}

fn load_held(identity: &Path, endpoint: &EndpointId) -> Result<Option<Held>> {
  let path = held_path(identity, endpoint);
  match std::fs::read(&path) {
    Ok(bytes) => postcard::from_bytes(&bytes)
      .map(Some)
      .map_err(|e| Error::Config(format!("invalid held admission: {e}"))),
    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
    Err(source) => Err(Error::Io {
      path: path.display().to_string(),
      source,
    }),
  }
}

impl NodeState {
  /// Makes this node its fleet's migration seed, serving
  /// `stitch/migrate/2` (or stops it): the host's decision, from trusted
  /// configuration only.
  pub fn set_migration_seed(&self, on: bool) {
    self.migration.seed.store(on, Ordering::SeqCst);
  }

  /// Whether this node serves `stitch/migrate/2`.
  pub fn is_migration_seed(&self) -> bool {
    self.migration.seed.load(Ordering::SeqCst)
  }

  /// The migration journal of this node (a joiner's).
  pub fn migration_journal(&self) -> Option<Journal> {
    Journal::load(self.identity_dir()?).ok()
  }

  /// The seed's progress.
  pub fn migration_progress(&self) -> Option<SeedProgress> {
    Some(SeedProgress::load(self.identity_dir()?))
  }

  /// A sync session over a verified `/2` connection ended with `peer` (its
  /// roster name): on the seed, a peer of the frozen legacy list counts
  /// as having synced on `/2`, and the end is told once every frozen peer
  /// is upgraded and has.
  pub(crate) fn note_v2_sync(&self, peer: &str) {
    if !self.is_migration_seed() {
      return;
    }
    let (Some(v2), Some(dir)) = (self.v2(), self.identity_dir()) else {
      return;
    };
    let legacy = v2.legacy();
    if !legacy.peers.iter().any(|p| p.name == peer && !p.removed) {
      return;
    }
    let mut progress = SeedProgress::load(dir);
    if progress.synced_v2.insert(peer.to_owned()) {
      let _ = progress.save(dir);
    }
    self.migration_check_complete(&mut progress);
  }

  /// Tells, once, that every peer of the frozen list is upgraded and
  /// completed a verified `/2` sync. `/1` is never turned off by it.
  fn migration_check_complete(&self, progress: &mut SeedProgress) {
    let (Some(v2), Some(dir)) = (self.v2(), self.identity_dir()) else {
      return;
    };
    if progress.complete {
      return;
    }
    let legacy = v2.legacy();
    let frozen: Vec<_> = legacy.peers.iter().filter(|p| !p.removed).collect();
    if frozen.is_empty()
      || !frozen
        .iter()
        .all(|p| p.upgraded.is_some() && progress.synced_v2.contains(&p.name))
    {
      return;
    }
    progress.complete = true;
    let _ = progress.save(dir);
    let peers: Vec<String> = frozen.iter().map(|p| p.name.clone()).collect();
    eprintln!(
      "migration: every frozen legacy peer moved to /2 ({})",
      peers.join(", ")
    );
    self.emit(Event::MigrationComplete { peers });
  }

  /// `name`'s registrations in the home workspace (`device`, `seal-key`).
  /// Blocking.
  fn key_records(&self, name: &str) -> Result<Registrations> {
    let Some(home) = self.home() else {
      return Ok(Registrations::default());
    };
    let mut index = self.index.lock().expect("index lock");
    index.refresh(&home)?;
    let latest = |kind| -> Result<_> {
      Ok(
        fleet::active_registrations(&index, kind)?
          .into_iter()
          .find(|r| r.node == name),
      )
    };
    Ok(Registrations {
      device: latest(stitch_records::kinds::DEVICE)?,
      seal: latest(fleet::SEAL_KEY_KIND)?,
    })
  }

  /// The seed's prepare: the admission held for `remote` (made now, or
  /// the one made before for the same identity). Blocking.
  fn migration_prepare(
    &self,
    remote: &EndpointId,
    name: &str,
    node: NodeId,
    bundle: &KeyBundle,
  ) -> std::result::Result<Welcome, Msg> {
    let refused = |r: String| Msg::Refused { reason: r };
    let dir = self
      .identity_dir()
      .ok_or_else(|| refused("no identity".into()))?
      .to_owned();
    let fleet = self.identity().map(|i| i.pin.fleet);
    // One held under a fleet this node no longer pins (a new genesis
    // since) is of no use: made again.
    let held = load_held(&dir, remote)
      .map_err(|e| refused(e.to_string()))?
      .filter(|h| {
        h.admission
          .decode::<Admission>()
          .is_ok_and(|a| Some(a.fleet) == fleet)
      });
    let adm = match held {
      Some(h) => {
        let a: Admission = h.admission.decode().map_err(|e| refused(e.to_string()))?;
        if a.node != node || a.bundle.key_id() != bundle.key_id() || a.name != name {
          eprintln!(
            "migration: WARNING {name} ({}) asks admission for another identity than the one held \
             for it: refused, the held one kept",
            remote.fmt_short()
          );
          return Err(Msg::Conflict {
            reason: "the seed holds an admission for another identity of this endpoint".into(),
          });
        }
        h.admission
      }
      None => {
        let a = self
          .sign_migration_admission(name, node, bundle, *remote.as_bytes())
          .map_err(|e| match e {
            Error::Refused(r) => Msg::Conflict { reason: r },
            e => refused(e.to_string()),
          })?;
        let path = held_path(&dir, remote);
        let held = Held {
          admission: a.clone(),
          required: self
            .key_records(name)
            .map_err(|e| refused(e.to_string()))?
            .required(),
        };
        let bytes = postcard::to_stdvec(&held).map_err(|e| refused(e.to_string()))?;
        write_durably(&path, &bytes).map_err(|e| refused(e.to_string()))?;
        eprintln!(
          "migration: prepared an admission for {name} ({}), held until it confirms over /2",
          remote.fmt_short()
        );
        a
      }
    };
    let mut statements = self
      .welcome_statements()
      .map_err(|e| refused(e.to_string()))?;
    if !statements.iter().any(|s| s.hash() == adm.hash()) {
      statements.push(adm.clone());
    }
    Ok(Welcome {
      statements,
      home: self.home().map(|h| h.repo().to_string()),
      admission: adm.hash(),
    })
  }

  /// The seed's commit: the held admission published, once a verified
  /// `/2` connection of that node with that bundle is held here.
  /// Blocking.
  fn migration_commit(
    &self,
    remote: &EndpointId,
    name: &str,
    node: NodeId,
    bundle: &KeyBundle,
  ) -> std::result::Result<(), Msg> {
    let refused = |r: String| Msg::Refused { reason: r };
    let dir = self
      .identity_dir()
      .ok_or_else(|| refused("no identity".into()))?
      .to_owned();
    let key = bundle.key_id();
    // Committed before (the reply lost): the same answer.
    if let Some(t) = self.trust()
      && let Ok(r) = &t.roster
      && r
        .access
        .get(&node)
        .is_some_and(|m| m.key == key && m.legacy_endpoint == Some(*remote.as_bytes()))
    {
      let _ = std::fs::remove_file(held_path(&dir, remote));
      return Ok(());
    }
    let held = load_held(&dir, remote)
      .map_err(|e| refused(e.to_string()))?
      .ok_or_else(|| refused("nothing prepared".into()))?;
    let a: Admission = held
      .admission
      .decode()
      .map_err(|e| refused(e.to_string()))?;
    if a.node != node || a.bundle.key_id() != key || a.name != name {
      return Err(Msg::Conflict {
        reason: "the seed holds an admission for another identity of this endpoint".into(),
      });
    }
    let verified = self
      .pool
      .lock()
      .expect("pool lock")
      .authenticated()
      .iter()
      .any(|(_, n, k, _)| *n == node && *k == key);
    if !verified {
      return Err(refused(
        "no verified /2 connection of this node here yet: sync over /2 first".into(),
      ));
    }
    // Its signed keys first (Gpt's review): the admission, once published,
    // makes every node push and seal only for keys its bundle signed, so
    // each registration it has here must have its signed replacement here.
    let pin = self
      .identity()
      .map(|i| i.pin)
      .ok_or_else(|| refused("no fleet pinned".into()))?;
    let records = self.key_records(name).map_err(|e| refused(e.to_string()))?;
    if a.fleet != pin.fleet {
      return Err(refused("held admission belongs to another fleet".into()));
    }
    let lacking = unsigned_registrations(&records, &held.required, &a);
    if !lacking.is_empty() {
      return Err(refused(format!(
        "its signed {} not here yet: sync over /2 first",
        lacking.join(", ")
      )));
    }
    self
      .publish_migration_admission(&held.admission)
      .map_err(|e| refused(e.to_string()))?;
    let _ = std::fs::remove_file(held_path(&dir, remote));
    // The roster now: the peer upgraded, its `/1` cut.
    self.forget_trusted();
    let _ = self.trust();
    let remaining: Vec<String> = self
      .legacy()
      .map(|l| l.active().map(|p| p.name.clone()).collect())
      .unwrap_or_default();
    let mut progress = SeedProgress::load(&dir);
    progress.committed.insert(name.to_owned());
    let _ = progress.save(&dir);
    eprintln!(
      "migration: {name} ({node}, {}) admitted and published; still on /1: {}",
      key.fingerprint(),
      if remaining.is_empty() {
        "nobody".into()
      } else {
        remaining.join(", ")
      }
    );
    self.emit(Event::Migrated {
      name: name.to_owned(),
      node: node.to_string(),
      fingerprint: key.fingerprint(),
      remaining,
    });
    self.migration_check_complete(&mut progress);
    Ok(())
  }
}

/// `stitch/migrate/2`, served only by the designated seed.
#[derive(Clone)]
pub(crate) struct MigrateHandler {
  pub(crate) state: Arc<NodeState>,
  pub(crate) id: EndpointId,
}

impl std::fmt::Debug for MigrateHandler {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    write!(f, "MigrateHandler({})", self.state.node)
  }
}

impl ProtocolHandler for MigrateHandler {
  async fn accept(&self, conn: Connection) -> std::result::Result<(), AcceptError> {
    let state = &self.state;
    let Some(v2) = state.v2() else {
      conn.close(1u32.into(), b"not a migration seed");
      return Ok(());
    };
    if !state.is_migration_seed() {
      conn.close(1u32.into(), b"not a migration seed");
      return Ok(());
    }
    let remote = conn.remote_id();
    if v2.throttled(&remote) {
      conn.close(1u32.into(), b"too many attempts");
      return Ok(());
    }
    // The global cap on unauthenticated handshakes, shared with `/2` and
    // `pair/2`, before anything costs.
    let Some(_permit) = v2.admit_handshake() else {
      conn.close(1u32.into(), b"busy");
      return Ok(());
    };
    if require_hybrid(&conn).is_err() {
      v2.failed(&remote);
      return Ok(());
    }
    let r = tokio::time::timeout(MIGRATE_TIME, self.serve(&conn))
      .await
      .unwrap_or_else(|_| Err(Error::Net("migration timed out".into())));
    match r {
      Err(e) => {
        v2.failed(&remote);
        eprintln!("stitch/migrate/2 from {}: {e}", remote.fmt_short());
        let _ = tokio::time::timeout(Duration::from_millis(500), conn.closed()).await;
        conn.close(1u32.into(), b"refused");
      }
      Ok(()) => {
        let _ = tokio::time::timeout(Duration::from_secs(5), conn.closed()).await;
      }
    }
    Ok(())
  }
}

impl MigrateHandler {
  async fn serve(&self, conn: &Connection) -> Result<()> {
    let state = &self.state;
    let v2 = state.v2().ok_or_else(crate::auth::no_pin)?;
    let e = exported(conn)?;
    let remote = conn.remote_id();
    let (mut s, mut r) = conn.accept_bi().await.map_err(Error::net)?;
    let (op, name, node, bundle) = match recv(&mut r, MAX_SMALL).await? {
      Msg::Hello {
        version: VERSION,
        op,
        name,
        node,
        bundle,
      } if bundle.check().is_ok() => (op, name, node, bundle),
      _ => return Err(Error::Protocol("expected Hello".into())),
    };
    // Who it is, by the live connection only: a peer of the frozen legacy
    // list not upgraded nor removed, under the name this node knows it
    // by (a `peer` record written since the freeze is nobody); for a
    // commit, also a node this seed already committed (the reply lost).
    let st = state.clone();
    let (frozen, member) = tokio::task::spawn_blocking(move || {
      let _ = st.trust();
      let frozen = st
        .legacy()
        .and_then(|l| l.allows_v1(&remote.to_string()).map(str::to_owned));
      let member = st
        .trust()
        .and_then(|t| t.roster.as_ref().ok().cloned())
        .and_then(|r| {
          r.access
            .values()
            .find(|m| m.legacy_endpoint == Some(*remote.as_bytes()))
            .map(|m| m.name.clone())
        });
      (frozen, member)
    })
    .await
    .map_err(Error::net)?;
    let known = match op {
      Op::Prepare | Op::Probe => frozen,
      Op::Commit => frozen.or(member),
    };
    let reason = match &known {
      None => Some("not a peer of this seed's frozen legacy list".to_owned()),
      Some(n) if *n != name => Some(format!(
        "this endpoint is `{n}` on the seed's frozen legacy list, not `{name}`"
      )),
      Some(_) => None,
    };
    if let Some(reason) = reason {
      send(
        &mut s,
        &Msg::Refused {
          reason: reason.clone(),
        },
      )
      .await?;
      let _ = s.finish();
      return Err(Error::Refused(reason));
    }
    let st = state.clone();
    let chain = tokio::task::spawn_blocking(move || st.inviter_chain())
      .await
      .map_err(Error::net)??;
    let t = transcript(
      op,
      &e,
      &v2.id.pin,
      (&v2.id.node, &v2.id.secret.key_id(), &self.id),
      (&name, &node, &bundle.key_id(), &remote),
    );
    send(
      &mut s,
      &Msg::SeedProof {
        statements: chain,
        seed: v2.id.node,
        sig: v2.id.secret.sign(DOMAIN, &role(&t, b"seed")),
      },
    )
    .await?;
    if op == Op::Probe {
      let _ = s.finish();
      return Ok(()); // A proof only: no admission or registration snapshot.
    }
    let sig = match recv(&mut r, MAX_SMALL).await? {
      Msg::JoinerProof { sig } => sig,
      _ => return Err(Error::Protocol("expected JoinerProof".into())),
    };
    if !bundle.verify(DOMAIN, &role(&t, b"joiner"), &sig) {
      let reason = "the joiner's proof does not verify".to_owned();
      send(
        &mut s,
        &Msg::Refused {
          reason: reason.clone(),
        },
      )
      .await?;
      let _ = s.finish();
      return Err(Error::Refused(reason));
    }
    let _one = state.migration.lock.lock().await;
    let st = state.clone();
    let reply = tokio::task::spawn_blocking(move || match op {
      Op::Probe => unreachable!("probe already answered"),
      Op::Prepare => st
        .migration_prepare(&remote, &name, node, &bundle)
        .map(|welcome| Msg::Prepared { welcome }),
      Op::Commit => st
        .migration_commit(&remote, &name, node, &bundle)
        .map(|()| Msg::Committed),
    })
    .await
    .map_err(Error::net)?
    .unwrap_or_else(|m| m);
    let failed = match &reply {
      Msg::Refused { reason } | Msg::Conflict { reason } => Some(reason.clone()),
      _ => None,
    };
    send(&mut s, &reply).await?;
    let _ = s.finish();
    match failed {
      Some(r) => Err(Error::Refused(r)),
      None => Ok(()),
    }
  }
}

// --- The joiner's side ---------------------------------------------------

/// The seed's bundle and pin, when its chain makes it an admin in `A*`
/// whose admission names `endpoint` (the designated seed's v1 endpoint)
/// as its legacy one.
fn check_seed(
  statements: &[Signed],
  seed: &NodeId,
  endpoint: &EndpointId,
) -> Result<(FleetPin, KeyBundle, Option<String>)> {
  let g = statements
    .iter()
    .find(|s| {
      s.kind == trust::Kind::Authority
        && s
          .decode::<trust::Authority>()
          .is_ok_and(|a| a.parents.is_empty())
    })
    .ok_or_else(|| Error::Refused("the seed's chain has no genesis".into()))?;
  let pin = FleetPin::of(g)?;
  let mut cache = trust::Cache::with_capacity(4096);
  let ingested = trust::ingest_signed(&pin, statements, &mut cache, &trust::IngestLimits::STORE)
    .map_err(|o| Error::Refused(o.to_string()))?;
  let roster = trust::evaluate_with(
    &pin,
    &ingested.statements,
    &mut cache,
    &trust::Limits::LOCAL,
  )
  .map_err(|o| Error::Refused(o.to_string()))?;
  let m = roster
    .access
    .get(seed)
    .ok_or_else(|| Error::Refused("the seed has no access under its genesis".into()))?;
  if !roster.admins.contains_key(&m.key) {
    return Err(Error::Refused("the seed is not an admin".into()));
  }
  if m.legacy_endpoint != Some(*endpoint.as_bytes()) {
    return Err(Error::Refused(
      "the seed's admission names another v1 endpoint than the designated seed's".into(),
    ));
  }
  Ok((pin, m.bundle.clone(), g.decode::<trust::Authority>()?.home))
}

/// Tests: whether the joiner skips the home transfer (`/2` only), and
/// whether it checks the transfer before committing.
#[cfg(test)]
fn transfer_hooks(state: &NodeState) -> (bool, bool) {
  match *state.migration.crash.lock().expect("crash lock") {
    Some(Crash::NoTransfer) => (true, true),
    Some(Crash::CommitWithoutTransfer) => (true, false),
    _ => (false, true),
  }
}

#[cfg(not(test))]
fn transfer_hooks(_: &NodeState) -> (bool, bool) {
  (false, true)
}

/// How an exchange with the seed ended.
enum Reply {
  Offered(Hash),
  Prepared(Box<(Welcome, FleetPin)>),
  Committed,
  Refused(String),
  Conflict(String),
}

impl Net {
  /// Moves this node to the fleet of its designated migration seed
  /// (design §2.6, *Zero-touch migration*), or carries a move on where it
  /// stopped. `seed` is what trusted configuration names (a node name, or
  /// an endpoint ID): it must be one of this node's v1 peers, and only
  /// its already-known endpoint is dialed (`addr` may add addresses, for
  /// that same endpoint only). The host calls it at start and then from
  /// time to time until it is done or paused; a failure on the way leaves
  /// this node as it was, on `/1`.
  pub async fn migrate(&self, seed: &str, addr: Option<EndpointAddr>) -> Result<Outcome> {
    self.migrate_with(Some(seed), addr).await
  }

  /// Default public builds discover the seed among their existing v1 peers.
  pub async fn discover_migration(&self) -> Result<Outcome> {
    self.migrate_with(None, None).await
  }

  async fn migrate_with(&self, seed: Option<&str>, addr: Option<EndpointAddr>) -> Result<Outcome> {
    let state = self.state().clone();
    let Some(dir) = state.identity_dir().map(Path::to_owned) else {
      return Err(Error::Config("no identity directory".into()));
    };
    let _one = state.migration.lock.lock().await;
    let mut journal = Journal::load(&dir)?;
    if let Some(p) = &journal.paused {
      return Ok(Outcome::Paused(p.clone()));
    }
    let me = self.endpoint().id();
    if seed.is_some_and(|s| s == state.node.as_str() || s == me.to_string()) {
      return Ok(Outcome::IsSeed);
    }
    let incomplete = matches!(journal.state.as_deref(), Some("prepared" | "pinned"));
    if seed.is_none() && !incomplete && dir.join("fleet.toml").try_exists().map_err(Error::net)? {
      return Ok(Outcome::Done);
    }
    let st = state.clone();
    let (v1, local) =
      tokio::task::spawn_blocking(move || -> Result<_> { Ok((st.v1_peers()?, st.local_peers()?)) })
        .await
        .map_err(Error::net)??;
    let mut expected = journal.genesis();
    if incomplete && (journal.seed.is_none() || expected.is_none()) {
      return Ok(self.pause(
        &dir,
        &mut journal,
        "incomplete migration journal lacks a valid seed or genesis".into(),
      ));
    }
    let peer = if let Some(seed) = seed.or(journal.seed.as_deref()) {
      match resolve_seed(seed, &v1, &local) {
        Resolved::One(p) => p,
        Resolved::None(why) => return Ok(Outcome::Refused(why)),
        Resolved::Several(why) => return Ok(self.pause(&dir, &mut journal, why)),
      }
    } else {
      use futures_util::{StreamExt, stream};
      let mut seen = BTreeSet::from([me]);
      let candidates: Vec<_> = v1
        .into_iter()
        .filter_map(|p| {
          let addr = p.addr().ok()?;
          seen.insert(addr.id).then_some((p, addr))
        })
        .collect();
      if candidates.is_empty() {
        return Ok(Outcome::Done);
      }
      // Probe with throwaway credentials, never creating a local identity file.
      let ephemeral = Local {
        node: NodeId::generate(),
        secret: trust::SecretBundle::generate(),
        dir: dir.clone(),
      };
      let probe = &ephemeral;
      let mut offers = stream::iter(candidates)
        .map(|(p, addr)| async move {
          match self.exchange(Op::Probe, &addr, &addr.id, probe, None).await {
            Ok(Reply::Offered(genesis)) => Some((p, genesis)),
            _ => None,
          }
        })
        .buffer_unordered(8);
      let mut chosen = None;
      while let Some(offer) = offers.next().await {
        if let Some((peer, genesis)) = offer {
          if expected.is_some_and(|g| g != genesis) {
            return Ok(self.pause(
              &dir,
              &mut journal,
              "paired migration seeds offer different geneses".into(),
            ));
          }
          expected = Some(genesis);
          chosen.get_or_insert(peer);
        }
      }
      let Some(peer) = chosen else {
        return Ok(Outcome::Done);
      };
      peer
    };
    let seed_id = peer.endpoint_id()?;
    if let Some(j) = journal.seed.clone()
      && j != peer.id
    {
      return Ok(self.pause(
        &dir,
        &mut journal,
        format!(
          "the migration seed's endpoint changed ({j} prepared, {} now)",
          peer.id
        ),
      ));
    }
    let mut target = peer.addr()?;
    if let Some(a) = addr {
      if a.id != seed_id {
        return Ok(Outcome::Refused(
          "that address is not the designated seed's endpoint".into(),
        ));
      }
      for ip in a.ip_addrs() {
        target = target.with_ip_addr(*ip);
      }
    }
    if let Some(id) = state.identity() {
      // Pinned: committed already, pinned another way, or to commit.
      return match journal.state.as_deref() {
        Some("committed") | None => Ok(Outcome::Done),
        _ => {
          if journal.genesis() != Some(id.pin.genesis) {
            return Ok(self.pause(
              &dir,
              &mut journal,
              "the journal's genesis is not the one pinned here".into(),
            ));
          }
          self.finish(&dir, &mut journal, &target, &seed_id).await
        }
      };
    }
    // Phase A: the seed holds an admission for this node.
    let local = Local::load_or_create(&dir)?;
    let reply = match self
      .exchange(Op::Prepare, &target, &seed_id, &local, expected)
      .await
    {
      Ok(r) => r,
      Err(e) => return Ok(Outcome::Later(e.to_string())),
    };
    let (welcome, pin) = match reply {
      Reply::Prepared(b) => *b,
      Reply::Refused(r) => return Ok(Outcome::Refused(r)),
      Reply::Conflict(r) => return Ok(self.pause(&dir, &mut journal, r)),
      Reply::Offered(_) | Reply::Committed => return Ok(Outcome::Later("unexpected reply".into())),
    };
    // What the seed offers must be this node, in this home workspace.
    let adm: Admission = welcome
      .statements
      .iter()
      .find(|s| s.hash() == welcome.admission)
      .ok_or_else(|| Error::Refused("the welcome lacks this node's admission".into()))?
      .decode()?;
    let mine = adm.node == local.node
      && adm.name == state.node.as_str()
      && adm.bundle.key_id() == local.secret.key_id()
      && adm.legacy_endpoint == Some(*me.as_bytes())
      && adm.fleet == pin.fleet;
    if !mine {
      return Ok(self.pause(
        &dir,
        &mut journal,
        "the seed offered an admission for another identity".into(),
      ));
    }
    let own_home = state.home().map(|h| h.repo().to_string());
    if own_home.is_some() && welcome.home.is_some() && own_home != welcome.home {
      return Ok(self.pause(
        &dir,
        &mut journal,
        "the seed's fleet has another home workspace than this node's".into(),
      ));
    }
    // Phase B: the pin, durably, the journal first.
    journal.seed = Some(peer.id.clone());
    journal.genesis = Some(pin.genesis.to_string());
    journal.state = Some("prepared".into());
    journal.save(&dir)?;
    #[cfg(test)]
    if *state.migration.crash.lock().expect("crash lock") == Some(Crash::BeforePin) {
      return Err(Error::Net("suspended (test)".into()));
    }
    let st = state.clone();
    let (d, w) = (dir.clone(), welcome.clone());
    let genesis = pin.genesis;
    tokio::task::spawn_blocking(move || {
      let v1 = st.v1_peers()?;
      let local = Local::load_or_create(&d)?;
      fleet::pin_welcome(&d, &local, &w, genesis, &v1)
    })
    .await
    .map_err(Error::net)??;
    journal.state = Some("pinned".into());
    journal.save(&dir)?;
    eprintln!(
      "migration: pinned fleet {} (genesis {}) from the migration seed",
      pin.fleet,
      pin.genesis.fingerprint()
    );
    #[cfg(test)]
    if *state.migration.crash.lock().expect("crash lock") == Some(Crash::AfterPin) {
      return Err(Error::Net("suspended (test)".into()));
    }
    self.finish(&dir, &mut journal, &target, &seed_id).await
  }

  fn pause(&self, dir: &Path, journal: &mut Journal, reason: String) -> Outcome {
    eprintln!("migration: WARNING paused, nothing retried until resolved: {reason}");
    journal.paused = Some(reason.clone());
    if let Err(e) = journal.save(dir) {
      eprintln!("migration: {e}");
    }
    Outcome::Paused(reason)
  }

  /// Phase B on a pinned node: v2 live in this process, its route and
  /// signed device keys published, a verified `/2` sync with the seed,
  /// then the commit.
  async fn finish(
    &self,
    dir: &Path,
    journal: &mut Journal,
    target: &EndpointAddr,
    seed_id: &EndpointId,
  ) -> Result<Outcome> {
    let state = self.state().clone();
    let endpoint = self.endpoint().id();
    let st = state.clone();
    tokio::task::spawn_blocking(move || -> Result<()> {
      st.activate_identity()?;
      st.ensure_route(endpoint)?;
      let n = st.resign_device_keys()?;
      if n > 0 {
        eprintln!("migration: {n} device key(s) signed with this node's bundle");
      }
      Ok(())
    })
    .await
    .map_err(Error::net)??;
    let pin = state
      .identity()
      .map(|i| i.pin)
      .ok_or_else(crate::auth::no_pin)?;
    // A verified `/2` sync with the seed: it then holds this node's signed
    // keys before the admission it publishes can reach anyone.
    let repos: Vec<_> = state.home().map(|h| h.repo().clone()).into_iter().collect();
    let how = PeerSync {
      seal: false,
      connect: CONNECT,
      parallel: 1,
    };
    let (skip, check) = transfer_hooks(&state);
    let report = if skip {
      // Tests: `/2` authenticates, the home workspace does not come.
      self.authenticate_only(target, seed_id).await
    } else {
      self.sync_peer(target, &repos, how).await
    };
    let report = match report {
      Ok(r) => r,
      Err(e) => {
        let why = match e {
          AskError::Unreachable(w) => w,
          AskError::Failed(e) => e.to_string(),
        };
        return Ok(Outcome::Later(format!("the /2 sync with the seed: {why}")));
      }
    };
    // The home workspace must have gone through (Gpt's review): a report
    // can be `Ok` with it not held, its session failed, or left out; then
    // no commit is sent, and the next pass tries again.
    if check
      && let Some(home) = repos.first()
      && let Err(why) = home_synced(&report, home)
    {
      return Ok(Outcome::Later(format!("the /2 sync with the seed: {why}")));
    }
    let local = Local::load_or_create(dir)?;
    let reply = match self
      .exchange(Op::Commit, target, seed_id, &local, Some(pin.genesis))
      .await
    {
      Ok(r) => r,
      Err(e) => return Ok(Outcome::Later(e.to_string())),
    };
    match reply {
      Reply::Committed => {
        journal.state = Some("committed".into());
        journal.save(dir)?;
        eprintln!("migration: committed with the seed; this node is on /2");
        Ok(Outcome::Migrated {
          pin,
          node: local.node,
        })
      }
      Reply::Refused(r) => Ok(Outcome::Refused(r)),
      Reply::Conflict(r) => Ok(self.pause(dir, journal, r)),
      Reply::Offered(_) | Reply::Prepared(_) => Ok(Outcome::Later("unexpected reply".into())),
    }
  }

  /// Tests: a verified `/2` connection with the seed, held, and a report
  /// in which nothing was synced.
  async fn authenticate_only(
    &self,
    target: &EndpointAddr,
    seed_id: &EndpointId,
  ) -> std::result::Result<crate::PeerReport, AskError> {
    let (st, id) = (self.state().clone(), *seed_id);
    let node = tokio::task::spawn_blocking(move || st.node_for_endpoint(&id))
      .await
      .ok()
      .flatten()
      .ok_or_else(|| AskError::Unreachable("the seed is not in the roster".into()))?;
    let (conn, _) = self
      .dial_v2(target, node, crate::NODE_ALPN_2, Some(CONNECT))
      .await?;
    // Kept open past the commit.
    tokio::spawn(async move {
      tokio::time::sleep(Duration::from_secs(30)).await;
      drop(conn);
    });
    Ok(crate::PeerReport::default())
  }

  /// One exchange with the seed on `stitch/migrate/2`.
  async fn exchange(
    &self,
    op: Op,
    target: &EndpointAddr,
    seed_id: &EndpointId,
    local: &Local,
    expect: Option<Hash>,
  ) -> Result<Reply> {
    let ep = self.endpoint().clone();
    let t = target.clone();
    let conn = tokio::time::timeout(CONNECT, async move {
      ep.connect(t, MIGRATE_ALPN).await.map_err(Error::net)
    })
    .await
    .map_err(|_| Error::Net("the migration seed was not reached".into()))??;
    let r = tokio::time::timeout(
      MIGRATE_TIME,
      self.exchange_inner(&conn, op, seed_id, local, expect),
    )
    .await
    .unwrap_or_else(|_| Err(Error::Net("migration timed out".into())))
    .map_err(|e| refusal(&conn, e));
    conn.close(0u32.into(), b"done");
    r
  }

  async fn exchange_inner(
    &self,
    conn: &Connection,
    op: Op,
    seed_id: &EndpointId,
    local: &Local,
    expect: Option<Hash>,
  ) -> Result<Reply> {
    require_hybrid(conn)?;
    // TLS authenticated the endpoint dialed; said again, as what is
    // checked against the seed's admission.
    let remote = conn.remote_id();
    if remote != *seed_id {
      return Err(Error::Refused("not the designated seed".into()));
    }
    let e = exported(conn)?;
    let me = self.endpoint().id();
    let name = self.state().node.to_string();
    let (mut s, mut r) = conn.open_bi().await.map_err(Error::net)?;
    send(
      &mut s,
      &Msg::Hello {
        version: VERSION,
        op,
        name: name.clone(),
        node: local.node,
        bundle: local.secret.public().clone(),
      },
    )
    .await?;
    let (statements, seed, sig) = match recv(&mut r, MAX_PROOF).await? {
      Msg::SeedProof {
        statements,
        seed,
        sig,
      } => (statements, seed, sig),
      Msg::Refused { reason } => return Ok(Reply::Refused(reason)),
      _ => return Err(Error::Protocol("expected SeedProof".into())),
    };
    let (pin, seed_bundle, home) = match check_seed(&statements, &seed, &remote) {
      Ok(x) => x,
      Err(Error::Refused(r)) => return Ok(Reply::Conflict(r)),
      Err(e) => return Err(e),
    };
    let t = transcript(
      op,
      &e,
      &pin,
      (&seed, &seed_bundle.key_id(), &remote),
      (&name, &local.node, &local.secret.key_id(), &me),
    );
    if !seed_bundle.verify(DOMAIN, &role(&t, b"seed"), &sig) {
      return Err(Error::Refused("the seed's proof does not verify".into()));
    }
    if op == Op::Probe {
      if home.is_none() || home != self.state().home().map(|h| h.repo().to_string()) {
        return Err(Error::Refused("different home workspace".into()));
      }
      return Ok(Reply::Offered(pin.genesis));
    }
    // A genesis other than the one prepared or pinned: never guessed.
    if let Some(g) = expect
      && g != pin.genesis
    {
      return Ok(Reply::Conflict(format!(
        "the seed offers genesis {}, not {} prepared or pinned here",
        pin.genesis.fingerprint(),
        g.fingerprint()
      )));
    }
    send(
      &mut s,
      &Msg::JoinerProof {
        sig: local.secret.sign(DOMAIN, &role(&t, b"joiner")),
      },
    )
    .await?;
    let _ = s.finish();
    match recv(&mut r, MAX_FRAME).await? {
      Msg::Prepared { welcome } if op == Op::Prepare => {
        if !welcome.statements.iter().any(|s| s.hash() == pin.genesis) {
          return Ok(Reply::Conflict(
            "the welcome is of another genesis than the seed's chain".into(),
          ));
        }
        Ok(Reply::Prepared(Box::new((welcome, pin))))
      }
      Msg::Committed if op == Op::Commit => Ok(Reply::Committed),
      Msg::Refused { reason } => Ok(Reply::Refused(reason)),
      Msg::Conflict { reason } => Ok(Reply::Conflict(reason)),
      _ => Err(Error::Protocol("unexpected reply".into())),
    }
  }
}

/// Tests: dials `addr` on `stitch/migrate/2` as `local` would, and
/// returns how the seed answered a prepare (its refusal or close reason).
#[cfg(test)]
mod tests;

#[cfg(test)]
pub(crate) async fn probe_prepare(net: &Net, addr: EndpointAddr, local: &Local) -> String {
  let id = addr.id;
  match net.exchange(Op::Prepare, &addr, &id, local, None).await {
    Ok(Reply::Offered(_)) => "offered".into(),
    Ok(Reply::Prepared(_)) => "prepared".into(),
    Ok(Reply::Committed) => "committed".into(),
    Ok(Reply::Refused(r)) => format!("refused: {r}"),
    Ok(Reply::Conflict(r)) => format!("conflict: {r}"),
    Err(e) => format!("error: {e}"),
  }
}
