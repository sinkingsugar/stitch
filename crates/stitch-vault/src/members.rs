//! Keys and membership (v4): the recovery kit, per-epoch content roots, history links,
//! and the hash-chained membership log that admits, revokes and rotates, with the
//! rotation state machine (`rotation_due`). See docs/vault-protocol.md ("Keys",
//! "Epochs and rotation", "Membership").
use crate::keys::{self, kit_eseed, open_link, seal_envelope, seal_link};
use crate::*;
use std::collections::{BTreeMap, BTreeSet};

const KIT_SALT: &[u8] = b"stitch vault kit v4";

/// The recovery kit: one 32-byte seed, separate from every content root. It derives the
/// vault's **anchor** (a dual Ed25519 + ML-DSA-65 key that may sign membership
/// statements) and an X-Wing sealing key that opens the kit's envelopes. Ordinary
/// devices never hold it. The vault ID is `SHA256("stitch vault id v4\n" ‖ anchor
/// public key)` of the first kit, so knowing the vault ID is enough to recognise the
/// true genesis. Text: `sv4:{vault}:{seed}:{checksum}`. Deliberately neither Debug nor
/// Serialize.
pub struct Kit {
  vault: String,
  keys: Identity,
}
impl Kit {
  fn from_seed(vault: Option<&str>, seed: [u8; 32]) -> Result<Self> {
    let keys = Identity::derive(KIT_SALT, seed)?;
    let vault = match vault {
      Some(v) => v.to_string(),
      None => vault_id(&keys.sign.public()),
    };
    Ok(Self { vault, keys })
  }
  pub fn generate() -> Result<Self> {
    Self::from_seed(None, random()?)
  }
  /// A replacement kit for an existing vault (installed by `Membership::replace_kit`).
  pub fn replacement(vault: &str) -> Result<Self> {
    if !is_hex(vault, 32) {
      return Err(Error::Invalid("vault id"));
    }
    Self::from_seed(Some(vault), random()?)
  }
  pub fn vault(&self) -> &str {
    &self.vault
  }
  /// Whether this kit started its vault (its anchor is the one the vault ID names).
  pub fn is_genesis(&self) -> bool {
    vault_id(&self.keys.sign.public()) == self.vault
  }
  pub fn text(&self) -> Zeroizing<String> {
    let body = Zeroizing::new(format!(
      "sv4:{}:{}",
      self.vault,
      hex::encode(self.keys.seed())
    ));
    keys::checksummed(&body)
  }
  pub fn parse(text: &str) -> Result<Self> {
    let text = text.trim();
    if text.len() != 150 {
      return Err(Error::Invalid("recovery kit"));
    }
    let body = keys::check_sum(text).map_err(|_| Error::Invalid("kit checksum"))?;
    let parts: Vec<_> = body.split(':').collect();
    if parts.len() != 3 || parts[0] != "sv4" || !is_hex(parts[1], 32) || !is_hex(parts[2], 32) {
      return Err(Error::Invalid("recovery kit"));
    }
    let mut seed = [0u8; 32];
    hex::decode_to_slice(parts[2], &mut seed).map_err(|_| Error::Invalid("kit"))?;
    let kit = Self::from_seed(Some(parts[1]), seed);
    seed.iter_mut().for_each(|b| *b = 0);
    kit
  }
  /// The anchor's key ID.
  pub fn anchor_id(&self) -> String {
    self.keys.sign.id()
  }
  /// The anchor's dual public key, base64url.
  pub fn anchor_public(&self) -> String {
    b64(&self.keys.sign.public())
  }
  /// The kit's X-Wing sealing key, base64url.
  pub fn seal_public(&self) -> String {
    b64(&self.keys.seal.public())
  }
  pub(crate) fn sign_keys(&self) -> &SignKeys {
    &self.keys.sign
  }
  /// Its signing keys again (for a request signer that outlives a borrow).
  pub(crate) fn sign_keys_copy(&self) -> Result<SignKeys> {
    Ok(Identity::derive(KIT_SALT, *self.keys.seed())?.sign)
  }
}
/// Destructive membership actions (deleting the vault, shortening retention, adding or
/// revoking an admin, replacing the kit) take effect this long after they are signed,
/// unless the vault requires two admins and two distinct admins (or one and the kit)
/// co-sign; an admin added by the kit is admitted at once.
pub const DELAY_MS: u64 = 7 * 86_400_000;
/// How far a statement's time may be from the service's clock (and ahead of a
/// verifier's).
pub const SKEW_MS: u64 = 5 * 60_000;
/// The commitment to an epoch's root, carried by the statement that creates the epoch:
/// holders check every root they open against it.
pub fn root_commitment(vault: &str, epoch: u32, root: &[u8; 32]) -> String {
  sha256(
    &[
      format!("stitch vault root v4\n{vault}\n{epoch}\n").as_bytes(),
      root,
    ]
    .concat(),
  )
}
static CLOCK_OFFSET: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
/// Milliseconds since the Unix epoch, plus the test offset (`set_clock_offset`).
pub fn now_ms() -> u64 {
  let real = std::time::SystemTime::now()
    .duration_since(std::time::UNIX_EPOCH)
    .map_or(0, |d| d.as_millis() as i64);
  (real + CLOCK_OFFSET.load(std::sync::atomic::Ordering::Relaxed)).max(0) as u64
}
/// Accelerated-clock tests only: shift what `now_ms` returns.
pub fn set_clock_offset(ms: i64) {
  CLOCK_OFFSET.store(ms, std::sync::atomic::Ordering::Relaxed);
}

/// The vault ID a genesis anchor (its dual public key, base64url) commits to.
pub fn vault_of(anchor_public: &str) -> Result<String> {
  Ok(vault_id(&keys::unb64(anchor_public, SIGN_PUBLIC)?))
}
/// Content subkeys of an epoch root: HKDF salt = vault ID, info `stitch vault v4 {purpose}`.
pub(crate) fn derive(vault: &str, ikm: &[u8], purpose: &str) -> Result<Zeroizing<[u8; 32]>> {
  if !is_hex(vault, 32) {
    return Err(Error::Invalid("vault id"));
  }
  let salt = hex::decode(vault).map_err(|_| Error::Invalid("vault id"))?;
  let mut key = Zeroizing::new([0; 32]);
  keys::hkdf_into(
    &salt,
    ikm,
    format!("stitch vault v4 {purpose}").as_bytes(),
    key.as_mut(),
  )?;
  Ok(key)
}

/// Every content root a holder can open, by epoch, and the anchor it trusts.
pub struct Keyring {
  vault: String,
  anchor: String,
  keys: BTreeMap<u32, VaultKey>,
}
impl Keyring {
  pub fn vault(&self) -> &str {
    &self.vault
  }
  pub fn anchor(&self) -> &str {
    &self.anchor
  }
  pub fn epochs(&self) -> Vec<u32> {
    self.keys.keys().copied().collect()
  }
  /// The newest epoch's key: what new content is sealed with (once the verified
  /// membership says it is the current epoch: `Client::write_view`).
  pub fn current(&self) -> Result<&VaultKey> {
    self.keys.values().last().ok_or(Error::Invalid("no key"))
  }
  pub fn get(&self, epoch: u32) -> Result<&VaultKey> {
    self
      .keys
      .get(&epoch)
      .ok_or(Error::Invalid("no key for epoch"))
  }
}

/// Who signs a statement: the kit's anchor or an admin device.
pub enum Signer<'a> {
  Kit(&'a Kit),
  Device(&'a Device),
}
impl Signer<'_> {
  fn keys(&self) -> &SignKeys {
    match self {
      Signer::Kit(k) => k.sign_keys(),
      Signer::Device(d) => d.sign_keys(),
    }
  }
  pub fn id(&self) -> String {
    self.keys().id()
  }
  pub(crate) fn sign(&self, text: &[u8]) -> Result<String> {
    self.keys().sign(text)
  }
}
/// Whose envelopes to open: the kit, or an enrolled device of `vault` (the vault ID
/// commits to the genesis anchor, so a service cannot substitute a whole log).
pub enum Credential<'a> {
  Kit(&'a Kit),
  Device { device: &'a Device, vault: &'a str },
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Action {
  /// Statement 1: the anchor, the kit's sealing key, epoch 1's root sealed to the kit.
  Genesis,
  /// Admit a device with a role and its keys; seals it the current root.
  Add,
  /// End a device's access; `through` is its last valid commit sequence. At once (with
  /// a rotation payload when the device holds the current epoch), or delayed for an
  /// admin.
  Revoke,
  /// Rotate: a new root, sealed to the kit and exactly the current devices.
  Epoch,
  /// Replace the kit (new anchor and sealing key). Delayed, or at once with a rotation.
  Anchor,
  /// Vault settings: `through` = retention days (1..=3650), `role` = `approvals1` or
  /// `approvals2`. Delayed when it shortens retention.
  Settings,
  /// Delete the whole vault (account closure). Delayed.
  Delete,
  /// Cancel the pending action of statement `target`.
  Cancel,
  /// Suspend a device at once (reversible): no access, no signing; with a rotation
  /// payload, or `rotation_due` when it holds the current epoch.
  Freeze,
  /// Lift a freeze, sealing the device the current root. A freeze by the kit can only
  /// be lifted by the kit.
  Unfreeze,
}
impl Action {
  pub fn as_str(self) -> &'static str {
    match self {
      Self::Genesis => "genesis",
      Self::Add => "add",
      Self::Revoke => "revoke",
      Self::Epoch => "epoch",
      Self::Anchor => "anchor",
      Self::Settings => "settings",
      Self::Delete => "delete",
      Self::Cancel => "cancel",
      Self::Freeze => "freeze",
      Self::Unfreeze => "unfreeze",
    }
  }
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Envelope {
  /// A device's key ID, `kit` or `nextkit`.
  pub to: String,
  pub sealed: String,
}
/// One membership statement. Unused fields are empty/0 so the signed text is one shape.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Statement {
  pub version: u32,
  pub vault: String,
  pub seq: u64,
  pub previous: String,
  pub action: Action,
  /// Key IDs (hex) of the signer, the device acted on, the anchor introduced, and the
  /// optional co-signer.
  pub signer: String,
  pub device: String,
  pub role: String,
  pub through: u64,
  /// The current epoch, or the new one when the statement carries a rotation payload.
  pub epoch: u32,
  pub anchor: String,
  /// When it was signed (ms); the service refuses times more than 5 minutes off and
  /// times before the previous statement's. Delayed actions apply at `at + DELAY_MS`.
  pub at: u64,
  /// The statement a `cancel` cancels (0 otherwise).
  pub target: u64,
  pub cosigner: String,
  /// A new epoch's root commitment (`genesis` and rotation payloads), else empty.
  pub commitment: String,
  /// A rotation payload's history link (the previous root under the new one), else empty.
  pub link: String,
  /// The dual signing public key (base64url) of the identity introduced (`genesis`,
  /// `add`, `anchor`), else empty.
  pub public: String,
  /// Its X-Wing sealing key (base64url), else empty.
  pub seal: String,
  pub envelopes: Vec<Envelope>,
  pub signature: String,
  pub cosignature: String,
}
fn word(s: &str) -> bool {
  s.len() <= 128 && s.bytes().all(|c| c.is_ascii_alphanumeric())
}
/// Base64url text of exactly `bytes` bytes (charset and length; canonical form is
/// checked when decoded).
fn is_b64(s: &str, bytes: usize) -> bool {
  s.len() == b64_len(bytes)
    && s
      .bytes()
      .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
}
fn id_or_empty(s: &str) -> bool {
  s.is_empty() || is_hex(s, 32)
}
impl Statement {
  pub fn signing_bytes(&self) -> Result<Vec<u8>> {
    if self.version != VERSION
      || !is_hex(&self.vault, 32)
      || self.seq == 0
      || !is_hex(&self.previous, 32)
      || !is_hex(&self.signer, 32)
      || ![&self.device, &self.anchor, &self.cosigner, &self.commitment]
        .iter()
        .all(|s| id_or_empty(s))
      || !word(&self.role)
      || !(self.link.is_empty() || is_b64(&self.link, LINK))
      || !(self.public.is_empty() || is_b64(&self.public, SIGN_PUBLIC))
      || !(self.seal.is_empty() || is_b64(&self.seal, SEAL_PUBLIC))
      || self.envelopes.len() > MAX_MEMBERS + 2
      || (self.cosigner.is_empty() && !self.cosignature.is_empty())
    {
      return Err(Error::Invalid("membership statement"));
    }
    let mut text = format!(
      "stitch vault member v4\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n",
      self.vault,
      self.seq,
      self.previous,
      self.action.as_str(),
      self.signer,
      self.device,
      self.role,
      self.through,
      self.epoch,
      self.anchor,
      self.at,
      self.target,
      self.cosigner,
      self.commitment,
      self.link,
      self.public,
      self.seal,
    );
    let mut last = "";
    for e in &self.envelopes {
      if !(e.to == "kit" || e.to == "nextkit" || is_hex(&e.to, 32))
        || e.to.as_str() <= last
        || !is_b64(&e.sealed, ENVELOPE)
      {
        return Err(Error::Invalid("membership envelopes"));
      }
      last = &e.to;
      text.push_str(&format!("{}\t{}\n", e.to, e.sealed));
    }
    Ok(text.into_bytes())
  }
  /// The statement's identity: SHA256 of its signing text (never of its signatures,
  /// which are hedged).
  pub fn hash(&self) -> Result<String> {
    Ok(sha256(&self.signing_bytes()?))
  }
  /// Whether it carries a rotation payload (a new epoch).
  pub fn rotates(&self) -> bool {
    self.action != Action::Genesis && !self.commitment.is_empty()
  }
}

/// A device's standing in the verified log.
#[derive(Clone, Debug)]
pub struct MemberState {
  pub role: String,
  /// Its X-Wing sealing key (base64url).
  pub seal: String,
  /// Set when revoked: its last valid commit sequence.
  pub through: Option<u64>,
  /// Set while frozen: who froze it (`kit` or `admin`).
  pub frozen: Option<String>,
  /// While frozen: its last valid commit sequence.
  pub frozen_through: u64,
  /// The newest epoch whose root was sealed to it: it holds the current epoch when
  /// this is the current epoch.
  pub sealed: u32,
}
impl MemberState {
  pub fn writes(&self) -> bool {
    self.role == "admin" || self.role == "writer"
  }
  /// Neither revoked nor frozen.
  pub fn current(&self) -> bool {
    self.through.is_none() && self.frozen.is_none()
  }
}
/// A destructive action waiting for its time. Applied at `effective` only if not
/// cancelled and its signer is then still the anchor or a current admin.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct Pending {
  pub seq: u64,
  pub action: Action,
  pub signer: String,
  pub device: String,
  pub role: String,
  pub seal: String,
  pub through: u64,
  pub anchor: String,
  pub at: u64,
  pub effective: u64,
}
/// The state right after one statement: what a commit made against it is judged by.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
  pub epoch: u32,
  pub rotation_due: bool,
  pub head: String,
}
/// What only grows with the log (kept out of the state copied per statement): every
/// signing key introduced, the state after each statement, and each device's writer
/// standing over the log.
#[derive(Clone, Debug, Default)]
pub struct Ledger {
  /// Key ID → dual public key (base64url): devices, anchors (and pending anchors).
  keys: BTreeMap<String, String>,
  /// `history[seq - 1]`: the state after statement `seq`.
  history: Vec<Snapshot>,
  /// Device → (seq, whether it was a current writer from then on), on each change.
  standing: BTreeMap<String, Vec<(u64, bool)>>,
}
/// The state a verified membership log describes at a time, and the next statement's
/// position.
#[derive(Clone, Debug, Default)]
pub struct Membership {
  pub vault: String,
  /// The anchor's key ID.
  pub anchor: String,
  pub kit_seal: String,
  pub epoch: u32,
  pub devices: BTreeMap<String, MemberState>,
  pub seq: u64,
  pub head: String,
  /// Rolling history kept by GC, in days (30 until a settings statement says otherwise).
  pub retention_days: u64,
  /// 2: destructive actions co-signed by two admins apply at once (else after the delay).
  pub approvals: u8,
  /// Destructive actions not yet in effect, visible to every device.
  pub pending: Vec<Pending>,
  /// The vault was deleted (a delete took effect).
  pub deleted: bool,
  /// The newest statement's time.
  pub last_at: u64,
  /// Epoch → its root's commitment.
  pub commitments: BTreeMap<u32, String>,
  /// Epoch → its history link (epochs 2 and later).
  pub links: BTreeMap<u32, String>,
  /// A holder of the current epoch lost its access without a rotation (a freeze, a
  /// delayed revocation or kit replacement taking effect): nothing may be sealed or
  /// written until a rotation (`Client::write_view` refuses, the service answers 423).
  pub rotation_due: bool,
  /// The envelope recipients of the last statement applied: `to` → its sealing key.
  pub recipients: BTreeMap<String, String>,
  ledger: Ledger,
}
impl Membership {
  /// Verify a log as of now (`now_ms`).
  pub fn verify(vault: &str, log: &[Statement]) -> (Self, Option<String>) {
    Self::verify_at(vault, log, now_ms())
  }
  /// Verify a log from the start and apply the pending actions due by `now`; returns the
  /// state of its longest valid prefix and the reason the next statement (if any) was
  /// refused. The genesis must name the anchor the vault ID commits to.
  pub fn verify_at(vault: &str, log: &[Statement], now: u64) -> (Self, Option<String>) {
    let mut state = Self::empty(vault);
    for s in log {
      // A statement dated past the verifier's clock (beyond the service's skew) is
      // refused: it would otherwise apply pending actions early (`due(s.at)`).
      let early = s.action != Action::Genesis && s.at > now.saturating_add(SKEW_MS);
      let result = if early {
        Err(Error::Invalid("time in the future"))
      } else {
        state.apply(s)
      };
      if let Err(e) = result {
        state.due(now);
        return (
          state,
          Some(format!("membership statement {} invalid: {e}", s.seq)),
        );
      }
    }
    state.due(now);
    (state, None)
  }
  fn empty(vault: &str) -> Self {
    Self {
      vault: vault.into(),
      head: ZERO.into(),
      ..Self::default()
    }
  }
  /// The kit replacement waiting for its time, if any.
  pub fn pending_anchor(&self) -> Option<&Pending> {
    self.pending.iter().find(|p| p.action == Action::Anchor)
  }
  /// The anchor, or a current admin device.
  pub fn admin_ok(&self, key: &str) -> bool {
    key == self.anchor
      || self
        .devices
        .get(key)
        .is_some_and(|m| m.role == "admin" && m.current())
  }
  /// A signer's dual public key (base64url), by key ID.
  pub fn public(&self, key: &str) -> Option<&str> {
    self.ledger.keys.get(key).map(String::as_str)
  }
  /// The state right after statement `seq` (1-based) of the verified log.
  pub fn snapshot(&self, seq: u64) -> Option<&Snapshot> {
    seq
      .checked_sub(1)
      .and_then(|i| self.ledger.history.get(i as usize))
  }
  /// Whether `device` was a current writer (or admin) right after statement `seq`.
  pub fn writer_at(&self, device: &str, seq: u64) -> bool {
    self
      .ledger
      .standing
      .get(device)
      .and_then(|changes| changes.iter().rev().find(|(at, _)| *at <= seq))
      .is_some_and(|(_, w)| *w)
  }
  /// Whether `device` holds the current epoch's root.
  fn holds(&self, device: &str) -> bool {
    self
      .devices
      .get(device)
      .is_some_and(|m| m.sealed == self.epoch)
  }
  /// Apply pending actions whose time has come (in statement order).
  fn due(&mut self, t: u64) {
    if self.deleted {
      return;
    }
    let (now, later): (Vec<_>, Vec<_>) = std::mem::take(&mut self.pending)
      .into_iter()
      .partition(|p| p.effective <= t);
    self.pending = later;
    for p in now {
      if self.admin_ok(&p.signer) {
        self.effect(&p);
      }
    }
  }
  /// An action taking effect. Ending a current-epoch holder's access without a
  /// rotation sets `rotation_due` (an immediate revocation or kit replacement carries
  /// its rotation in the same statement, which clears it right after).
  fn effect(&mut self, p: &Pending) {
    match p.action {
      Action::Delete => self.deleted = true,
      Action::Settings => self.retention_days = p.through,
      Action::Revoke => {
        let holds = self.holds(&p.device);
        if let Some(m) = self.devices.get_mut(&p.device) {
          m.through = Some(p.through);
          if holds {
            self.rotation_due = true;
          }
        }
      }
      Action::Anchor => {
        self.anchor = p.anchor.clone();
        self.kit_seal = p.seal.clone();
        // The old kit holds every root, the current one included.
        self.rotation_due = true;
      }
      // The promotion of a delayed admin: only if it is still current (a freeze or a
      // revocation meanwhile leaves it a writer, or revoked).
      Action::Add => {
        if let Some(m) = self.devices.get_mut(&p.device).filter(|m| m.current()) {
          m.role = "admin".into();
        }
      }
      _ => {}
    }
  }
  /// Check one statement against this state and apply it. A refused statement leaves
  /// the state as it was (applied on a copy; the ledger is set aside meanwhile, so the
  /// copy stays small).
  pub fn apply(&mut self, s: &Statement) -> Result<()> {
    let ledger = std::mem::take(&mut self.ledger);
    let mut next = self.clone();
    let result = next.apply_in_place(s, &ledger);
    self.ledger = ledger;
    let introduced = result?;
    next.ledger = std::mem::take(&mut self.ledger);
    if let Some((id, public)) = introduced {
      next.ledger.keys.insert(id, public);
    }
    next.ledger.history.push(Snapshot {
      epoch: next.epoch,
      rotation_due: next.rotation_due,
      head: next.head.clone(),
    });
    let seq = next.seq;
    for (id, m) in &next.devices {
      let writer = m.writes() && m.current();
      let changes = next.ledger.standing.entry(id.clone()).or_default();
      if changes.last().map(|(_, w)| *w) != Some(writer) {
        changes.push((seq, writer));
      }
    }
    *self = next;
    Ok(())
  }
  fn verify_signatures(&self, s: &Statement, ledger: &Ledger) -> Result<()> {
    let text = s.signing_bytes()?;
    let key = |id: &str| -> Result<Vec<u8>> {
      let public = if s.action == Action::Genesis && id == s.anchor {
        s.public.as_str()
      } else {
        ledger
          .keys
          .get(id)
          .map(String::as_str)
          .ok_or(Error::Invalid("unknown signer"))?
      };
      unb64(public, SIGN_PUBLIC)
    };
    verify_dual(&key(&s.signer)?, &text, &s.signature)?;
    if !s.cosigner.is_empty() {
      if s.cosigner == s.signer {
        return Err(Error::Invalid("cosigner must differ"));
      }
      verify_dual(&key(&s.cosigner)?, &text, &s.cosignature)?;
    }
    Ok(())
  }
  /// The recipients a rotation payload must seal to, after the statement's own action:
  /// the kit, the next kit while a replacement waits, and exactly the current devices.
  fn holders(&self) -> BTreeMap<String, String> {
    let mut out: BTreeMap<String, String> = self
      .devices
      .iter()
      .filter(|(_, m)| m.current())
      .map(|(d, m)| (d.clone(), m.seal.clone()))
      .collect();
    out.insert("kit".into(), self.kit_seal.clone());
    if let Some(next) = self.pending_anchor() {
      out.insert("nextkit".into(), next.seal.clone());
    }
    out
  }
  /// Apply a statement's rotation payload: epoch + 1, sealed to exactly the holders.
  fn rotate_in(&mut self, s: &Statement) -> Result<()> {
    let holders = self.holders();
    let to: BTreeSet<&str> = s.envelopes.iter().map(|e| e.to.as_str()).collect();
    if s.epoch != self.epoch + 1
      || !is_hex(&s.commitment, 32)
      || s.link.is_empty()
      || to != holders.keys().map(String::as_str).collect()
    {
      return Err(Error::Invalid(
        "rotation: a new epoch sealed to exactly the kit and every current device",
      ));
    }
    self.epoch = s.epoch;
    self.commitments.insert(s.epoch, s.commitment.clone());
    self.links.insert(s.epoch, s.link.clone());
    for m in self.devices.values_mut().filter(|m| m.current()) {
      m.sealed = s.epoch;
    }
    self.rotation_due = false;
    self.recipients = holders;
    Ok(())
  }
  /// Returns the signing key the statement introduces, if any (added to the ledger).
  fn apply_in_place(&mut self, s: &Statement, ledger: &Ledger) -> Result<Option<(String, String)>> {
    if s.vault != self.vault || s.seq != self.seq + 1 || s.previous != self.head {
      return Err(Error::Invalid("chain"));
    }
    self.verify_signatures(s, ledger)?;
    if self.deleted {
      return Err(Error::Invalid("vault deleted"));
    }
    if s.action != Action::Genesis {
      if s.at < self.last_at {
        return Err(Error::Invalid("time before the previous statement"));
      }
      self.due(s.at);
      if self.deleted {
        return Err(Error::Invalid("vault deleted"));
      }
      if !self.admin_ok(&s.signer) {
        return Err(Error::Invalid("signer is not the anchor or an admin"));
      }
    }
    if !s.cosigner.is_empty() && !self.admin_ok(&s.cosigner) {
      return Err(Error::Invalid("cosigner is not the anchor or an admin"));
    }
    let immediate = self.approvals >= 2 && !s.cosigner.is_empty();
    let pending = Pending {
      seq: s.seq,
      action: s.action,
      signer: s.signer.clone(),
      device: s.device.clone(),
      role: s.role.clone(),
      seal: s.seal.clone(),
      through: s.through,
      anchor: s.anchor.clone(),
      at: s.at,
      effective: s.at.saturating_add(DELAY_MS),
    };
    let to: Vec<&str> = s.envelopes.iter().map(|e| e.to.as_str()).collect();
    let empty = |v: &[&str]| v.iter().all(|f| f.is_empty());
    let rotates = s.rotates();
    if (s.target != 0 && s.action != Action::Cancel)
      || (!rotates && s.action != Action::Genesis && (s.epoch != self.epoch || !s.link.is_empty()))
    {
      return Err(Error::Invalid("statement fields"));
    }
    // The key a statement introduces must be new to the vault.
    let introduce = |id: &str, public: &str| -> Result<(String, String)> {
      let bytes = unb64(public, SIGN_PUBLIC)?;
      if key_id(&bytes) != id || ledger.keys.contains_key(id) {
        return Err(Error::Invalid("introduced key"));
      }
      Ok((id.to_string(), public.to_string()))
    };
    let sealing = |seal: &str| -> Result<()> { check_seal_public(&unb64(seal, SEAL_PUBLIC)?) };
    self.recipients.clear();
    let mut introduced = None;
    match s.action {
      Action::Genesis => {
        if s.seq != 1
          || s.signer != s.anchor
          || vault_of(&s.public)? != self.vault
          || s.epoch != 1
          || !is_hex(&s.commitment, 32)
          || !s.link.is_empty()
          || !empty(&[&s.device, &s.role, &s.cosigner])
          || s.through != 0
          || to != ["kit"]
        {
          return Err(Error::Invalid("genesis"));
        }
        sealing(&s.seal)?;
        introduced = Some(introduce(&s.anchor, &s.public)?);
        self.anchor = s.anchor.clone();
        self.kit_seal = s.seal.clone();
        self.epoch = 1;
        self.commitments.insert(1, s.commitment.clone());
        self.retention_days = 30;
        self.approvals = 1;
        self.recipients.insert("kit".into(), s.seal.clone());
      }
      Action::Add => {
        if !["admin", "writer", "reader"].contains(&s.role.as_str())
          || !s.anchor.is_empty()
          || s.through != 0
          || rotates
          || to != [s.device.as_str()]
          || self.devices.contains_key(&s.device)
          || self
            .devices
            .values()
            .filter(|m| m.through.is_none())
            .count()
            >= MAX_MEMBERS
        {
          return Err(Error::Invalid("add"));
        }
        sealing(&s.seal)?;
        introduced = Some(introduce(&s.device, &s.public)?);
        // A new admin is admitted at once as a writer and promoted at its time, unless
        // the kit signs or co-signs (bootstrap, recovery: the kit can already freeze
        // and unfreeze anyone at once) or two admins co-sign under the two-admin
        // setting. A stolen admin device so cannot mint admins the kit must race.
        let kit = s.signer == self.anchor || s.cosigner == self.anchor;
        let delayed = s.role == "admin" && !immediate && !kit;
        self.devices.insert(
          s.device.clone(),
          MemberState {
            role: if delayed {
              "writer".into()
            } else {
              s.role.clone()
            },
            seal: s.seal.clone(),
            through: None,
            frozen: None,
            frozen_through: 0,
            sealed: self.epoch,
          },
        );
        self.recipients.insert(s.device.clone(), s.seal.clone());
        if delayed {
          self.pending.push(pending);
        }
      }
      Action::Revoke => {
        let target = self.devices.get(&s.device).filter(|m| m.through.is_none());
        if target.is_none() || !empty(&[&s.role, &s.seal, &s.anchor, &s.public]) {
          return Err(Error::Invalid("revoke"));
        }
        let at_once = target.is_some_and(|m| m.role != "admin") || immediate;
        if at_once {
          // Removal and the new root in one transition: no state in which the removed
          // device's epoch stays current.
          if self.holds(&s.device) && !rotates {
            return Err(Error::Invalid(
              "revoke: a device holding the current epoch is revoked with a rotation",
            ));
          }
          self.effect(&pending);
          if rotates {
            self.rotate_in(s)?;
          } else if !to.is_empty() {
            return Err(Error::Invalid("revoke"));
          }
        } else {
          // Delayed: the holders may change before it takes effect, so it carries no
          // rotation; taking effect sets `rotation_due` if the device still holds the
          // current epoch.
          if rotates || !to.is_empty() {
            return Err(Error::Invalid("revoke: a delayed revocation cannot rotate"));
          }
          self.pending.push(pending);
        }
      }
      Action::Epoch => {
        if !empty(&[&s.device, &s.role, &s.seal, &s.anchor, &s.public]) || s.through != 0 {
          return Err(Error::Invalid("epoch"));
        }
        if !rotates {
          return Err(Error::Invalid("epoch: no rotation payload"));
        }
        self.rotate_in(s)?;
      }
      Action::Anchor => {
        if !empty(&[&s.device, &s.role]) || s.through != 0 || self.pending_anchor().is_some() {
          return Err(Error::Invalid("anchor (one replacement at a time)"));
        }
        sealing(&s.seal)?;
        introduced = Some(introduce(&s.anchor, &s.public)?);
        if immediate {
          // The old kit holds every root: replaced and rotated in one transition.
          if !rotates {
            return Err(Error::Invalid("anchor: an immediate replacement rotates"));
          }
          self.effect(&pending);
          self.rotate_in(s)?;
        } else {
          if rotates || to != ["kit"] {
            return Err(Error::Invalid("anchor: the new kit gets the current root"));
          }
          self.pending.push(pending);
          self.recipients.insert("kit".into(), s.seal.clone());
        }
      }
      Action::Settings => {
        if !(1..=3650).contains(&s.through)
          || !["approvals1", "approvals2"].contains(&s.role.as_str())
          || !empty(&[&s.device, &s.seal, &s.anchor, &s.public])
          || rotates
          || !to.is_empty()
        {
          return Err(Error::Invalid("settings"));
        }
        // The approvals setting applies at once (it never removes data); only a
        // shorter retention waits.
        self.approvals = if s.role == "approvals2" { 2 } else { 1 };
        if s.through < self.retention_days && !immediate {
          self.pending.push(pending);
        } else {
          self.retention_days = s.through;
        }
      }
      Action::Delete => {
        if !empty(&[&s.device, &s.role, &s.seal, &s.anchor, &s.public])
          || s.through != 0
          || rotates
          || !to.is_empty()
        {
          return Err(Error::Invalid("delete"));
        }
        if immediate {
          self.effect(&pending);
        } else {
          self.pending.push(pending);
        }
      }
      Action::Cancel => {
        if !empty(&[&s.device, &s.role, &s.seal, &s.anchor, &s.public])
          || rotates
          || !to.is_empty()
          || !self.pending.iter().any(|p| p.seq == s.target)
        {
          return Err(Error::Invalid("cancel: no such pending action"));
        }
        self.pending.retain(|p| p.seq != s.target);
      }
      Action::Freeze => {
        let by = if s.signer == self.anchor {
          "kit"
        } else {
          "admin"
        };
        let holds = self.holds(&s.device);
        match self.devices.get_mut(&s.device) {
          Some(m)
            if m.current()
              && s.role.is_empty()
              && s.seal.is_empty()
              && s.anchor.is_empty()
              && s.public.is_empty() =>
          {
            m.frozen = Some(by.into());
            m.frozen_through = s.through;
          }
          _ => return Err(Error::Invalid("freeze")),
        }
        if rotates {
          self.rotate_in(s)?;
        } else if !to.is_empty() {
          return Err(Error::Invalid("freeze"));
        } else if holds {
          // An emergency freeze kept small: writes stop until a rotation lands.
          self.rotation_due = true;
        }
      }
      Action::Unfreeze => {
        let kit = s.signer == self.anchor;
        let epoch = self.epoch;
        match self.devices.get_mut(&s.device) {
          Some(m)
            if m.through.is_none()
              && m.frozen.as_deref().is_some_and(|f| kit || f == "admin")
              && to == [s.device.as_str()]
              && !rotates
              && empty(&[&s.role, &s.seal, &s.anchor, &s.public])
              && s.through == 0 =>
          {
            m.frozen = None;
            m.frozen_through = 0;
            m.sealed = epoch;
            self.recipients.insert(s.device.clone(), m.seal.clone());
          }
          _ => return Err(Error::Invalid("unfreeze")),
        }
      }
    }
    self.seq = s.seq;
    self.head = s.hash()?;
    self.last_at = s.at;
    Ok(introduced)
  }

  /// Build, seal and sign the next statement.
  fn next(
    &self,
    signer: &Signer,
    action: Action,
    fill: impl FnOnce(&mut Statement) -> Result<()>,
  ) -> Result<Statement> {
    self.next_cosigned(signer, None, action, fill)
  }
  fn next_cosigned(
    &self,
    signer: &Signer,
    cosigner: Option<&Signer>,
    action: Action,
    fill: impl FnOnce(&mut Statement) -> Result<()>,
  ) -> Result<Statement> {
    let mut s = Statement {
      version: VERSION,
      vault: self.vault.clone(),
      seq: self.seq + 1,
      previous: self.head.clone(),
      action,
      signer: signer.id(),
      device: String::new(),
      role: String::new(),
      through: 0,
      epoch: self.epoch,
      anchor: String::new(),
      at: now_ms().max(self.last_at),
      target: 0,
      cosigner: match cosigner {
        Some(c) => c.id(),
        None => String::new(),
      },
      commitment: String::new(),
      link: String::new(),
      public: String::new(),
      seal: String::new(),
      envelopes: vec![],
      signature: String::new(),
      cosignature: String::new(),
    };
    fill(&mut s)?;
    s.envelopes.sort_by(|a, b| a.to.cmp(&b.to));
    let text = s.signing_bytes()?;
    s.signature = signer.sign(&text)?;
    if let Some(c) = cosigner {
      s.cosignature = c.sign(&text)?;
    }
    Ok(s)
  }
  /// A rotation payload into `s`: a fresh root for the next epoch, its commitment and
  /// history link, sealed to `holders` (the kit's envelopes deterministic). `keyring`
  /// gains the new epoch (discard it if the statement is not accepted).
  fn payload(
    &self,
    s: &mut Statement,
    keyring: &mut Keyring,
    holders: &BTreeMap<String, String>,
  ) -> Result<()> {
    let epoch = self.epoch + 1;
    let previous = keyring.get(self.epoch)?.root_bytes();
    let root = Zeroizing::new(random::<32>()?);
    s.epoch = epoch;
    s.commitment = root_commitment(&self.vault, epoch, &root);
    s.link = seal_link(&self.vault, epoch, &root, &previous)?;
    s.envelopes = holders
      .iter()
      .map(|(to, seal)| {
        Ok(Envelope {
          to: to.clone(),
          sealed: seal_root(&self.vault, to, s.seq, seal, epoch, &root)?,
        })
      })
      .collect::<Result<_>>()?;
    keyring
      .keys
      .insert(epoch, VaultKey::new(&self.vault, epoch, *root));
    Ok(())
  }
  /// Statement 1 of a new vault: returns it and the keyring with epoch 1's fresh root.
  pub fn genesis(kit: &Kit) -> Result<(Statement, Keyring)> {
    if !kit.is_genesis() {
      return Err(Error::Invalid("a replacement kit cannot start a vault"));
    }
    let state = Self::empty(&kit.vault);
    let root = Zeroizing::new(random::<32>()?);
    let keyring = Keyring {
      vault: kit.vault.clone(),
      anchor: kit.anchor_id(),
      keys: BTreeMap::from([(1, VaultKey::new(&kit.vault, 1, *root))]),
    };
    let s = state.next(&Signer::Kit(kit), Action::Genesis, |s| {
      s.anchor = kit.anchor_id();
      s.public = kit.anchor_public();
      s.seal = kit.seal_public();
      s.epoch = 1;
      s.commitment = root_commitment(&kit.vault, 1, &root);
      s.envelopes = vec![Envelope {
        to: "kit".into(),
        sealed: seal_root(&kit.vault, "kit", 1, &s.seal, 1, &root)?,
      }];
      Ok(())
    })?;
    Ok((s, keyring))
  }
  pub fn add(
    &self,
    signer: &Signer,
    keyring: &Keyring,
    public: &str,
    seal: &str,
    role: Role,
  ) -> Result<Statement> {
    self.add_cosigned(signer, None, keyring, public, seal, role)
  }
  /// Admit a device by its dual public key and sealing key (base64url). Writers and
  /// readers at once; an admin is admitted as a writer and promoted after the delay,
  /// unless the kit signs or co-signs, or two admins co-sign under the two-admin
  /// setting.
  pub fn add_cosigned(
    &self,
    signer: &Signer,
    cosigner: Option<&Signer>,
    keyring: &Keyring,
    public: &str,
    seal: &str,
    role: Role,
  ) -> Result<Statement> {
    let device = key_id(&unb64(public, SIGN_PUBLIC)?);
    let root = keyring.get(self.epoch)?.root_bytes();
    self.next_cosigned(signer, cosigner, Action::Add, |s| {
      s.device = device.clone();
      s.role = role.as_str().into();
      s.public = public.into();
      s.seal = seal.into();
      s.envelopes = vec![Envelope {
        sealed: seal_root(&self.vault, &device, s.seq, seal, self.epoch, &root)?,
        to: device,
      }];
      Ok(())
    })
  }
  /// Whether a revocation of `device` signed now applies at once.
  pub fn revokes_at_once(&self, device: &str, cosigned: bool) -> bool {
    self.devices.get(device).is_some_and(|m| m.role != "admin") || (self.approvals >= 2 && cosigned)
  }
  /// Revoke a device. One that applies at once (a writer or reader; an admin with a
  /// co-signature under the two-admin setting) carries the rotation when the device
  /// holds the current epoch, and `keyring` gains the new epoch; an admin's otherwise
  /// waits for its time (freeze it first: `Client::revoke`).
  pub fn revoke(
    &self,
    signer: &Signer,
    cosigner: Option<&Signer>,
    keyring: &mut Keyring,
    device: &str,
    through: u64,
  ) -> Result<Statement> {
    let rotate = self.revokes_at_once(device, cosigner.is_some()) && self.holds(device);
    let mut holders = self.holders();
    holders.remove(device);
    self.next_cosigned(signer, cosigner, Action::Revoke, |s| {
      s.device = device.into();
      s.through = through;
      if rotate {
        self.payload(s, keyring, &holders)?;
      }
      Ok(())
    })
  }
  /// Rotate (a suspected exposure, or clearing `rotation_due`): a fresh root for the
  /// next epoch, sealed to every current device and the kit. `keyring` gains it.
  pub fn rotate(&self, signer: &Signer, keyring: &mut Keyring) -> Result<Statement> {
    let holders = self.holders();
    self.next(signer, Action::Epoch, |s| {
      self.payload(s, keyring, &holders)
    })
  }
  /// Retention (days) and whether destructive operations need two admins.
  pub fn settings(
    &self,
    signer: &Signer,
    cosigner: Option<&Signer>,
    retention_days: u64,
    two_admins: bool,
  ) -> Result<Statement> {
    self.next_cosigned(signer, cosigner, Action::Settings, |s| {
      s.through = retention_days;
      s.role = if two_admins {
        "approvals2"
      } else {
        "approvals1"
      }
      .into();
      Ok(())
    })
  }
  /// Delete the whole vault (after the delay, or at once with two admins' approval).
  pub fn delete(&self, signer: &Signer, cosigner: Option<&Signer>) -> Result<Statement> {
    self.next_cosigned(signer, cosigner, Action::Delete, |_| Ok(()))
  }
  /// Cancel pending statement `seq` (any admin or the kit).
  pub fn cancel(&self, signer: &Signer, seq: u64) -> Result<Statement> {
    self.next(signer, Action::Cancel, |s| {
      s.target = seq;
      Ok(())
    })
  }
  /// Freeze a device at once, small (an emergency): `rotation_due` follows when it
  /// holds the current epoch; `through` = its last valid commit sequence.
  pub fn freeze(&self, signer: &Signer, device: &str, through: u64) -> Result<Statement> {
    self.next(signer, Action::Freeze, |s| {
      s.device = device.into();
      s.through = through;
      Ok(())
    })
  }
  /// Freeze a device and rotate in the same statement (no `rotation_due`).
  pub fn freeze_rotating(
    &self,
    signer: &Signer,
    keyring: &mut Keyring,
    device: &str,
    through: u64,
  ) -> Result<Statement> {
    let mut holders = self.holders();
    holders.remove(device);
    self.next(signer, Action::Freeze, |s| {
      s.device = device.into();
      s.through = through;
      self.payload(s, keyring, &holders)
    })
  }
  /// Lift a freeze and seal the device the current root (links give it the rest).
  pub fn unfreeze(&self, signer: &Signer, keyring: &Keyring, device: &str) -> Result<Statement> {
    let seal = self
      .devices
      .get(device)
      .ok_or(Error::Invalid("unknown device"))?
      .seal
      .clone();
    let root = keyring.get(self.epoch)?.root_bytes();
    self.next(signer, Action::Unfreeze, |s| {
      s.device = device.into();
      s.envelopes = vec![Envelope {
        to: device.into(),
        sealed: seal_root(&self.vault, device, s.seq, &seal, self.epoch, &root)?,
      }];
      Ok(())
    })
  }
  /// Replace the kit (lost or exposed). With a co-signature under the two-admin setting
  /// it applies at once and rotates in the same statement (`keyring` gains the new
  /// epoch); otherwise it waits for its time, the new kit getting the current root
  /// now, and `rotation_due` follows when it takes effect.
  pub fn replace_kit(
    &self,
    signer: &Signer,
    cosigner: Option<&Signer>,
    keyring: &mut Keyring,
    new: &Kit,
  ) -> Result<Statement> {
    if new.vault != self.vault {
      return Err(Error::Invalid("the kit is another vault's"));
    }
    let at_once = self.approvals >= 2 && cosigner.is_some();
    let mut holders = self.holders();
    holders.insert("kit".into(), new.seal_public());
    let root = keyring.get(self.epoch)?.root_bytes();
    self.next_cosigned(signer, cosigner, Action::Anchor, |s| {
      s.anchor = new.anchor_id();
      s.public = new.anchor_public();
      s.seal = new.seal_public();
      if at_once {
        self.payload(s, keyring, &holders)
      } else {
        s.envelopes = vec![Envelope {
          to: "kit".into(),
          sealed: seal_root(&self.vault, "kit", s.seq, &s.seal, self.epoch, &root)?,
        }];
        Ok(())
      }
    })
  }
}
/// Seal a root as envelope (`to`, `seq`): random encapsulation for devices,
/// deterministic (from the root) for `kit` and `nextkit`.
pub(crate) fn seal_root(
  vault: &str,
  to: &str,
  seq: u64,
  seal: &str,
  epoch: u32,
  root: &[u8; 32],
) -> Result<String> {
  let public = unb64(seal, SEAL_PUBLIC)?;
  let eseed = if to == "kit" || to == "nextkit" {
    kit_eseed(vault, root, to, seq, epoch)?
  } else {
    Zeroizing::new(random::<64>()?)
  };
  seal_envelope(vault, to, seq, &public, epoch, root, &eseed)
}
/// The keyring a credential can open from a verified log: the roots of the envelopes
/// addressed to it (each checked against its epoch's commitment), and every earlier
/// epoch through the history links.
pub fn keyring(
  log: &[Statement],
  credential: &Credential,
) -> Result<(Keyring, Membership, Option<String>)> {
  let vault = match credential {
    Credential::Kit(kit) => kit.vault.clone(),
    Credential::Device { vault, .. } => vault.to_string(),
  };
  let (membership, refused) = Membership::verify(&vault, log);
  // A kit opens what was sealed to it as the kit, or as the next kit while its
  // replacement of another kit was pending.
  let (names, secret) = match credential {
    Credential::Kit(kit) => (vec!["kit".to_string(), "nextkit".into()], &kit.keys.seal),
    Credential::Device { device, .. } => (vec![device.id()], device.seal_key()),
  };
  let honest = |epoch: u32, root: &[u8; 32]| {
    membership.commitments.get(&epoch) == Some(&root_commitment(&vault, epoch, root))
  };
  let mut roots: BTreeMap<u32, Zeroizing<[u8; 32]>> = BTreeMap::new();
  for s in log.iter().take(membership.seq as usize) {
    for e in s.envelopes.iter().filter(|e| names.contains(&e.to)) {
      // Envelopes sealed to another kit (a replacement) do not open: skipped.
      let Ok((epoch, root)) = secret.open(&vault, &e.to, s.seq, &e.sealed) else {
        continue;
      };
      if epoch == s.epoch && honest(epoch, &root) {
        roots.insert(epoch, root);
      }
    }
  }
  // Walk the links down from every root held to the epochs before it.
  let mut epoch = roots.keys().last().copied().unwrap_or(0);
  while epoch > 1 {
    if !roots.contains_key(&(epoch - 1))
      && let (Some(root), Some(link)) = (roots.get(&epoch), membership.links.get(&epoch))
      && let Ok(previous) = open_link(&vault, epoch, root, link)
      && honest(epoch - 1, &previous)
    {
      roots.insert(epoch - 1, previous);
    }
    epoch -= 1;
  }
  if roots.is_empty() {
    return Err(Error::Invalid("no envelope for this credential"));
  }
  Ok((
    Keyring {
      vault: vault.clone(),
      anchor: membership.anchor.clone(),
      keys: roots
        .into_iter()
        .map(|(e, r)| (e, VaultKey::new(&vault, e, *r)))
        .collect(),
    },
    membership,
    refused,
  ))
}

/// Statements whose deterministic parts do not check out for the roots `keyring`
/// holds: a kit or next-kit envelope that is not what the kit should have been sealed
/// (recomputed: the kit could not recover that epoch), or a history link that does not
/// give the previous root. A device runs this so that a signer's garbling is noticed
/// while devices still hold the roots. Statements it cannot check (roots missing) are
/// skipped.
pub fn key_problems(log: &[Statement], keyring: &Keyring) -> Vec<u64> {
  let mut state = Membership::empty(&keyring.vault);
  let mut bad = vec![];
  for s in log {
    if state.apply(s).is_err() {
      break;
    }
    let root = |e: u32| keyring.keys.get(&e).map(|k| k.root_bytes());
    let mut ok = true;
    for e in s
      .envelopes
      .iter()
      .filter(|e| e.to == "kit" || e.to == "nextkit")
    {
      let (Some(public), Some(r)) = (state.recipients.get(&e.to), root(s.epoch)) else {
        continue;
      };
      let again = seal_root(&keyring.vault, &e.to, s.seq, public, s.epoch, &r);
      ok &= again.ok().as_deref() == Some(e.sealed.as_str());
    }
    if s.rotates()
      && let (Some(r), Some(previous)) = (root(s.epoch), root(s.epoch - 1))
    {
      ok &= open_link(&keyring.vault, s.epoch, &r, &s.link).is_ok_and(|p| *p == previous);
    }
    if !ok {
      bad.push(s.seq);
    }
  }
  bad
}

#[cfg(test)]
mod tests;
