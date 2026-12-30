//! Verified on ingest (design §2.6, Peer identity v2 §3, step 1, revised
//! 2026-12-07 after review): a pinned node keeps the statements it
//! verified, `<data>/identity/verified/<hash>`, and evaluates from them
//! only. The home workspace's trust records (which a sandbox can flood) are
//! read **incrementally**, row by row from where the last pass stopped (a
//! full pass now and then, and whenever the verified set grew), and a
//! record is kept only when its statement is signed by a bundle the
//! verified set already names (an admin's, an admitted node's), its
//! signature verified then. Junk is never held in memory nor counted, so no
//! number of junk records can overflow anything: the old raw-count bound
//! (65,536 records, then nobody admitted on `/2`) is gone.
//!
//! - **Unknown signer:** skipped, not remembered; a later full pass reads
//!   it again once its signer is known (an entry, an admission arrived).
//! - **Known signer, bad signature:** remembered as rejected by the hash
//!   of the raw value (bounded), so it is not verified again.
//! - **Malformed, another fleet:** rejected likewise.
//! - Signatures are checked through a scratch cache over the node's own:
//!   only checks that succeeded join it, so junk never evicts its entries.
//! - What is kept is what `ingest` takes, plus what it holds pending that a
//!   known bundle signed (a revocation by an admin under an entry not held
//!   yet): only statements of the fleet's own keys. A flood of those needs
//!   a fleet key, the deny-only kill switch §3 accepts.
//! - The files are a cache, not a root of trust: each pass ingests them
//!   again (every signature checked, `ingest`'s rules), and a file a
//!   sandbox writes there is junk like any record.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use stitch_records::kinds;

use crate::Result;
use crate::node::NodeState;
use crate::trust::{
  self, Cache, FleetPin, Hash, IngestLimits, Ingested, KeyBundle, KeyId, MAX_STATEMENT, Signed,
};

/// The record kinds and fields that carry statements, base64; entries
/// first, so a batch is read after the entry naming it.
pub(crate) const FIELDS: &[(&str, &str)] = &[
  (kinds::AUTHORITY, "authority"),
  (kinds::AUTHORITY, "batch"),
  (kinds::PEER, "admission"),
  (kinds::REVOKE, "revocation"),
  (kinds::ROUTE, "route"),
  (kinds::DEVICE, "statement"),
  ("seal-key", "statement"),
];

/// How often everything is read again (an index rebuilt numbers its rows
/// anew).
const FULL_EVERY: Duration = Duration::from_secs(60);
/// Raw values remembered as rejected, at most (then forgotten at once).
const MAX_REJECTED: usize = 1 << 16;
/// Files read from the verified directory and `statements/`, at most.
const MAX_FILES: usize = 1 << 16;
/// Passes in one refresh while the verified set grows (a chain read out of
/// order).
const MAX_ROUNDS: usize = 32;
/// The scratch cache of one pass.
const SCRATCH: usize = 4096;

/// The incremental reader's state, kept by the node.
pub(crate) struct Store {
  dir: PathBuf,
  statements_dir: PathBuf,
  loaded: bool,
  /// What is kept, by hash.
  set: BTreeMap<Hash, Signed>,
  /// Rows read, per field.
  cursors: Vec<i64>,
  full_at: Option<Instant>,
  rejected: HashSet<[u8; 32]>,
  /// The last ingest of `set`.
  pub(crate) ingested: Ingested,
}

impl Store {
  pub(crate) fn new(identity: &Path) -> Store {
    Store {
      dir: identity.join("verified"),
      statements_dir: identity.join("statements"),
      loaded: false,
      set: BTreeMap::new(),
      cursors: vec![0; FIELDS.len()],
      full_at: None,
      rejected: HashSet::new(),
      ingested: Ingested::default(),
    }
  }

  /// How many statements are kept.
  pub(crate) fn len(&self) -> usize {
    self.set.len()
  }

  fn reject(&mut self, raw: [u8; 32]) {
    if self.rejected.len() >= MAX_REJECTED {
      self.rejected.clear();
    }
    self.rejected.insert(raw);
  }

  /// Saves `s` (a pairing's welcome, a statement this node signed): it is
  /// ingested with the rest at the next refresh.
  pub(crate) fn keep_file(identity: &Path, s: &Signed) -> Result<()> {
    let dir = identity.join("verified");
    std::fs::create_dir_all(&dir).map_err(|e| io(&dir, e))?;
    let path = dir.join(s.hash().to_string());
    std::fs::write(&path, s.to_bytes()).map_err(|e| io(&path, e))
  }
}

fn io(path: &Path, source: std::io::Error) -> crate::Error {
  crate::Error::Io {
    path: path.display().to_string(),
    source,
  }
}

/// The bundles `statements` name, by key ID.
pub(crate) fn bundles(pin: &FleetPin, statements: &[Signed]) -> HashMap<KeyId, KeyBundle> {
  let mut out = HashMap::new();
  for s in statements {
    if let Some(p) = trust::peek(pin, s) {
      for b in p.bundles {
        if b.check().is_ok() {
          out.entry(b.key_id()).or_insert(b);
        }
      }
    }
  }
  out
}

/// Reads the statement files of a directory (small files only, at most
/// `MAX_FILES`, in name order).
fn read_dir(dir: &Path) -> Vec<Signed> {
  let Ok(entries) = std::fs::read_dir(dir) else {
    return Vec::new();
  };
  let mut paths: Vec<PathBuf> = entries
    .flatten()
    .filter(|e| {
      e.metadata()
        .is_ok_and(|m| m.is_file() && m.len() as usize <= MAX_STATEMENT)
    })
    .map(|e| e.path())
    .collect();
  paths.sort();
  paths.truncate(MAX_FILES);
  paths
    .iter()
    .filter_map(|p| std::fs::read(p).ok())
    .filter_map(|b| Signed::from_bytes(&b).ok())
    .collect()
}

/// What one refresh decided: the ingested set (and whether it overflowed:
/// only statements of the fleet's own keys can make it).
pub(crate) fn refresh(
  state: &NodeState,
  pin: &FleetPin,
  store: &mut Store,
  shared: &Arc<Mutex<Cache>>,
  limits: &IngestLimits,
) -> Result<std::result::Result<Ingested, trust::Overflow>> {
  let mut scratch = Cache::scratch(shared.clone(), SCRATCH);
  if !store.loaded {
    store.loaded = true;
    let mut all = read_dir(&store.dir);
    all.extend(read_dir(&store.statements_dir));
    let mut by_hash: BTreeMap<Hash, Signed> = BTreeMap::new();
    for s in all {
      by_hash.entry(s.hash()).or_insert(s);
    }
    // Ingested as any input (signatures checked again); only what the
    // fleet's own keys signed stays.
    match settle(pin, by_hash.values(), &mut scratch, limits) {
      Ok((set, ingested)) => {
        store.set = set;
        store.ingested = ingested;
      }
      Err(o) => return Ok(Err(o)),
    }
  }
  let mut rounds = 0;
  loop {
    let full = store.full_at.is_none_or(|t| t.elapsed() >= FULL_EVERY);
    if full {
      store.cursors.iter_mut().for_each(|c| *c = 0);
      store.full_at = Some(Instant::now());
    }
    let candidates = scan(state, pin, store, &mut scratch, full)?;
    if candidates.is_empty() {
      break;
    }
    let before: BTreeSet<Hash> = store.set.keys().copied().collect();
    let (set, ingested) = match settle(
      pin,
      store.set.values().chain(candidates.values()),
      &mut scratch,
      limits,
    ) {
      Ok(x) => x,
      Err(o) => return Ok(Err(o)),
    };
    let grew = set.keys().any(|h| !before.contains(h));
    // Persisted: what is new is written, what is no longer kept goes.
    let _ = std::fs::create_dir_all(&store.dir);
    for (h, s) in &set {
      if !before.contains(h) {
        let _ = std::fs::write(store.dir.join(h.to_string()), s.to_bytes());
      }
    }
    for h in before.iter().filter(|h| !set.contains_key(h)) {
      let _ = std::fs::remove_file(store.dir.join(h.to_string()));
    }
    store.set = set;
    store.ingested = ingested;
    rounds += 1;
    if grew {
      // New bundles may make rows read before verifiable: all again (at
      // the next refresh, past `MAX_ROUNDS`).
      store.full_at = None;
    }
    if !grew || rounds >= MAX_ROUNDS {
      break;
    }
  }
  shared.lock().expect("cache lock").absorb(scratch);
  Ok(Ok(store.ingested.clone()))
}

/// `ingest` of `input`, and the set to keep: what it took, and what it
/// holds pending that a bundle of what it took signed.
#[allow(clippy::type_complexity)]
fn settle<'s>(
  pin: &FleetPin,
  input: impl Iterator<Item = &'s Signed> + Clone,
  cache: &mut Cache,
  limits: &IngestLimits,
) -> std::result::Result<(BTreeMap<Hash, Signed>, Ingested), trust::Overflow> {
  let mut ingested = trust::ingest_signed(pin, input, cache, limits)?;
  let known = bundles(pin, &ingested.statements);
  ingested.pending.retain(|s| {
    trust::peek(pin, s).is_some_and(|p| {
      p.signer.is_some_and(|k| known.contains_key(&k))
        && p.endorser.is_none_or(|k| known.contains_key(&k))
    })
  });
  let set = ingested
    .statements
    .iter()
    .chain(&ingested.pending)
    .map(|s| (s.hash(), s.clone()))
    .collect();
  Ok((set, ingested))
}

/// Reads the trust rows not read yet (all of them when `full`, and the
/// `statements/` files then): the statements signed by a bundle the kept
/// set names, verified. Nothing else is kept.
fn scan(
  state: &NodeState,
  pin: &FleetPin,
  store: &mut Store,
  cache: &mut Cache,
  full: bool,
) -> Result<BTreeMap<Hash, Signed>> {
  let mut known = bundles(pin, &store.ingested.statements);
  let mut named: HashSet<Hash> = store
    .set
    .values()
    .filter_map(|s| trust::peek(pin, s).and_then(|p| p.names_batch))
    .collect();
  let mut out: BTreeMap<Hash, Signed> = BTreeMap::new();
  let mut consider = |store: &mut Store,
                      out: &mut BTreeMap<Hash, Signed>,
                      named: &mut HashSet<Hash>,
                      raw: [u8; 32],
                      s: Signed| {
    if store.rejected.contains(&raw) {
      return;
    }
    let h = s.hash();
    if store.set.contains_key(&h) || out.contains_key(&h) {
      return;
    }
    let Some(p) = trust::peek(pin, &s) else {
      store.reject(raw);
      return;
    };
    let Some(signer) = p.signer else {
      // A batch: only one an entry held (or read in this pass) names.
      if named.contains(&h) {
        out.insert(h, s);
      }
      return;
    };
    let own = |k: &KeyId| {
      p.bundles
        .iter()
        .find(|b| b.key_id() == *k && b.check().is_ok())
        .cloned()
    };
    // The genesis is signed by the seed it lists; an endorser is an admin
    // its entry lists. Any other signer must be known already.
    let signer_bundle = known
      .get(&signer)
      .cloned()
      .or_else(|| (p.root && h == pin.genesis).then(|| own(&signer)).flatten());
    let endorser_bundle = match p.endorser {
      None => None,
      Some(e) => match known.get(&e).cloned().or_else(|| own(&e)) {
        Some(b) => Some(b),
        None => return,
      },
    };
    let Some(signer_bundle) = signer_bundle else {
      return;
    };
    if trust::check(&s, &signer_bundle, endorser_bundle.as_ref(), cache) {
      if let Some(b) = p.names_batch {
        named.insert(b);
      }
      // What it names can sign what comes after it in this pass (still
      // verified, and `ingest` judges it all).
      for b in p.bundles {
        if b.check().is_ok() {
          known.entry(b.key_id()).or_insert(b);
        }
      }
      out.insert(h, s);
    } else {
      store.reject(raw);
    }
  };
  let max_b64 = MAX_STATEMENT.div_ceil(3) * 4;
  if let Some(home) = state.home() {
    state.refresh_root(&home, false, None)?;
    let index = state.index.lock().expect("index lock");
    if !full && index.last_record_row()? < store.cursors.iter().copied().max().unwrap_or(0) {
      // The index was rebuilt: its rows are numbered anew.
      store.cursors.iter_mut().for_each(|c| *c = 0);
    }
    for (i, (kind, field)) in FIELDS.iter().enumerate() {
      let after = store.cursors[i];
      let last =
        index.each_text_field_after(home.repo(), kind, field, max_b64, after, |_, _, v| {
          let Some(v) = v else { return true };
          let raw = *blake3::hash(v.as_bytes()).as_bytes();
          let Some(s) = data_encoding::BASE64
            .decode(v.as_bytes())
            .ok()
            .and_then(|b| Signed::from_bytes(&b).ok())
          else {
            store.reject(raw);
            return true;
          };
          consider(store, &mut out, &mut named, raw, s);
          true
        })?;
      store.cursors[i] = last;
    }
  }
  if full {
    for s in read_dir(&store.statements_dir) {
      let raw = *blake3::hash(&s.to_bytes()).as_bytes();
      consider(store, &mut out, &mut named, raw, s);
    }
  }
  Ok(out)
}

/// The revocations of the store signed by one of `signers` (bundles a
/// handshake's peer carried entries for, which this node does not hold):
/// so a revocation by an admin of an entry only the peer carries still
/// counts there. Reads the `revoke` rows; verifies only those signers'.
pub(crate) fn revocations_by(
  state: &NodeState,
  pin: &FleetPin,
  signers: &HashMap<KeyId, KeyBundle>,
  cache: &mut Cache,
) -> Result<Vec<Signed>> {
  let mut out = Vec::new();
  let Some(home) = state.home() else {
    return Ok(out);
  };
  let max_b64 = MAX_STATEMENT.div_ceil(3) * 4;
  let index = state.index.lock().expect("index lock");
  index.each_text_field_after(
    home.repo(),
    kinds::REVOKE,
    "revocation",
    max_b64,
    0,
    |_, _, v| {
      let Some(s) = v
        .and_then(|v| data_encoding::BASE64.decode(v.as_bytes()).ok())
        .and_then(|b| Signed::from_bytes(&b).ok())
      else {
        return true;
      };
      if let Some(p) = trust::peek(pin, &s)
        && let Some(b) = p.signer.and_then(|k| signers.get(&k))
        && trust::check(&s, b, None, cache)
      {
        out.push(s);
      }
      true
    },
  )?;
  Ok(out)
}
