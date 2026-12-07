//! Verified ingest (design §2.6, Peer identity v2 §3, step 1): what a
//! node's store hands `evaluate`. The home workspace's trust records are
//! written by anyone who can write records, a sandbox included, so they may
//! hold any junk: garbage bytes, unsigned or badly signed statements, one
//! body under a flood of signatures, oversized blobs, statements validly
//! signed by keys nobody admitted. `ingest` reads it and keeps only what
//! `evaluate` takes, each body once, with one verified signature: junk can
//! then neither change the roster nor make `evaluate` refuse its input
//! (`Overflow`).
//!
//! **Memory is bounded** (`IngestLimits`), before anything is verified: a
//! pass reads at most so many records and bytes, and refuses the whole pass
//! past them (`Overflow`: never truncated, since a dropped revocation would
//! be a grant; the node then grants nothing on `/2` until the flood is gone,
//! a denial, never an access). Within them, a body keeps **one** signature:
//! two passes over the input, the first gathering every bundle named
//! anywhere (a key ID is its bundle's hash, so where a bundle was read does
//! not matter), the second verifying each signature as it is read and
//! keeping only the least one that verifies. A body whose signer's bundle is
//! named nowhere cannot be judged yet: its distinct signatures are kept, at
//! most `pending_variants` of them (more refuses the pass), for when the
//! bundle arrives.
//!
//! A function of the set of raw statements, like `evaluate`: what it sets
//! aside now (an admission whose authority entry is not held yet, a
//! revocation by an admin of an entry not held yet) is `pending`, which a
//! handshake ingests again with what the peer carries (`ingest_signed`), and
//! which the store keeps once the rest arrives, as it ingests its whole set
//! again.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};

use super::evaluate::{Cache, Limits, Overflow, decode_body, evaluate_inner};
use super::keys::{DualSignature, Hash, KeyBundle, KeyId, ML_DSA_65_SIGNATURE};
use super::statement::{
  Admission, Authority, DeviceKey, ENDORSEMENT, FleetPin, Kind, MAX_STATEMENT, ReissuedBatch,
  Revocation, Route, Signed,
};

/// What one ingest pass reads at most. Over any of them the pass is
/// refused whole (`Overflow`), never truncated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IngestLimits {
  /// Raw records read, junk included.
  pub records: usize,
  /// Bytes of the statements read (signatures included), junk included.
  pub bytes: usize,
  /// Distinct signatures kept for one body whose signer cannot be judged
  /// yet (its bundle named nowhere); a body that can be judged keeps one.
  pub pending_variants: usize,
}

impl IngestLimits {
  /// A store's pass over its trust records: four times what a node's own
  /// evaluation takes (`Limits::LOCAL`) in records, as many bytes.
  pub const STORE: IngestLimits = IngestLimits {
    records: 4 * Limits::LOCAL.statements,
    bytes: Limits::LOCAL.bytes,
    pending_variants: 16,
  };
}

/// What `ingest` kept, and how much it dropped.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Ingested {
  /// One per body, in hash order: what `evaluate` takes.
  pub statements: Vec<Signed>,
  /// Well-formed statements `evaluate` does not take yet but could once
  /// more arrives: verified ones waiting on an authority entry (one
  /// signature each), and those whose signer's bundle is named nowhere
  /// yet (every distinct signature, within `pending_variants`). A
  /// handshake ingests them again with what the peer carries, so a
  /// revocation held here is never lost for want of its entry.
  pub pending: Vec<Signed>,
  /// Raw statements dropped, by why.
  pub dropped: BTreeMap<&'static str, usize>,
}

/// A signature, and an authority entry's endorsement.
type Variant = (DualSignature, Option<DualSignature>);

/// A body's decoded form: who must have signed it.
enum Decoded {
  Signed {
    signer: KeyId,
    endorser: Option<KeyId>,
    bundles: Vec<KeyBundle>,
  },
  Batch {
    bundles: Vec<KeyBundle>,
  },
}

fn well_sized(sig: &DualSignature) -> bool {
  sig.ed25519.len() == 64 && sig.ml_dsa_65.len() == ML_DSA_65_SIGNATURE
}

fn decode(pin: &FleetPin, s: &Signed) -> Result<Decoded, &'static str> {
  let mut sink = BTreeMap::new();
  let hash = s.hash();
  if s.size() > MAX_STATEMENT {
    return Err("too large");
  }
  if s.kind == Kind::Batch {
    if !s.sig.ed25519.is_empty() || !s.sig.ml_dsa_65.is_empty() || s.endorsement.is_some() {
      return Err("malformed");
    }
    let b: ReissuedBatch = decode_body(pin, hash, &s.body, &mut sink).ok_or("malformed")?;
    return Ok(Decoded::Batch {
      bundles: b.items.into_iter().map(|i| i.bundle).collect(),
    });
  }
  if !well_sized(&s.sig) {
    return Err("malformed");
  }
  if let Some(e) = &s.endorsement
    && (s.kind != Kind::Authority || !well_sized(e))
  {
    return Err("malformed");
  }
  let bad = "malformed";
  Ok(match s.kind {
    Kind::Authority => {
      let a: Authority = decode_body(pin, hash, &s.body, &mut sink).ok_or(bad)?;
      if a.endorser.is_some() != s.endorsement.is_some() {
        return Err(bad);
      }
      Decoded::Signed {
        signer: a.signer,
        endorser: a.endorser,
        bundles: a.admins.into_iter().map(|ad| ad.bundle).collect(),
      }
    }
    Kind::Admission => {
      let a: Admission = decode_body(pin, hash, &s.body, &mut sink).ok_or(bad)?;
      Decoded::Signed {
        signer: a.signer,
        endorser: None,
        bundles: vec![a.bundle],
      }
    }
    Kind::Revocation => {
      let r: Revocation = decode_body(pin, hash, &s.body, &mut sink).ok_or(bad)?;
      Decoded::Signed {
        signer: r.signer,
        endorser: None,
        bundles: vec![],
      }
    }
    Kind::Route => {
      let r: Route = decode_body(pin, hash, &s.body, &mut sink).ok_or(bad)?;
      Decoded::Signed {
        signer: r.key,
        endorser: None,
        bundles: vec![],
      }
    }
    Kind::Device => {
      let d: DeviceKey = decode_body(pin, hash, &s.body, &mut sink).ok_or(bad)?;
      Decoded::Signed {
        signer: d.key,
        endorser: None,
        bundles: vec![],
      }
    }
    Kind::Batch => unreachable!(),
  })
}

/// What a statement says of who signed it, without verifying anything
/// (the store's incremental reader: `verified`).
#[derive(Clone, Debug)]
pub struct Peek {
  /// `None`: a batch (unsigned).
  pub signer: Option<KeyId>,
  pub endorser: Option<KeyId>,
  /// Bundles it names (an entry's admins, an admission's, a batch's).
  pub bundles: Vec<KeyBundle>,
  /// An authority entry: the batch it names, and whether it has parents.
  pub names_batch: Option<Hash>,
  pub root: bool,
}

/// Decodes `s` far enough to say who must have signed it; `None` when it
/// is malformed, of another fleet, or too large (junk for good).
pub fn peek(pin: &FleetPin, s: &Signed) -> Option<Peek> {
  let (names_batch, root) = if s.kind == Kind::Authority {
    let mut sink = BTreeMap::new();
    let a: Authority = decode_body(pin, s.hash(), &s.body, &mut sink)?;
    (a.reissued, a.parents.is_empty())
  } else {
    (None, false)
  };
  Some(match decode(pin, s).ok()? {
    Decoded::Batch { bundles } => Peek {
      signer: None,
      endorser: None,
      bundles,
      names_batch,
      root,
    },
    Decoded::Signed {
      signer,
      endorser,
      bundles,
    } => Peek {
      signer: Some(signer),
      endorser,
      bundles,
      names_batch,
      root,
    },
  })
}

/// Checks `s`'s signature (and endorsement) against `signer` (and
/// `endorser`), through `cache`.
pub fn check(
  s: &Signed,
  signer: &KeyBundle,
  endorser: Option<&KeyBundle>,
  cache: &mut Cache,
) -> bool {
  cache.verify(signer, s.kind.domain(), &s.body, &s.sig)
    && match (endorser, &s.endorsement) {
      (None, None) => true,
      (Some(e), Some(end)) => cache.verify(e, ENDORSEMENT, &s.body, end),
      _ => false,
    }
}

/// One body as the second pass holds it.
enum Slot {
  /// A batch: unsigned, kept once.
  Batch(Signed),
  /// A body whose signer (and endorser) bundles are known: the least
  /// variant verified so far, if any.
  Judged {
    body: Signed,
    signer: KeyId,
    endorser: Option<KeyId>,
    best: Option<Variant>,
  },
  /// A body whose signer or endorser is named nowhere: every distinct
  /// variant, bounded.
  Pending {
    body: Signed,
    variants: BTreeSet<Variant>,
  },
  /// Refused on its own (malformed): later copies are dropped at once.
  Refused,
}

/// Reads raw statements (a record's bytes each) and keeps what `evaluate`
/// takes (module docs), within `IngestLimits::STORE`. The input is read
/// twice.
pub fn ingest<'s, I>(pin: &FleetPin, raw: I, cache: &mut Cache) -> Result<Ingested, Overflow>
where
  I: IntoIterator<Item = &'s [u8]>,
  I::IntoIter: Clone,
{
  ingest_with(pin, raw, cache, &IngestLimits::STORE)
}

/// `ingest` within `limits`.
pub fn ingest_with<'s, I>(
  pin: &FleetPin,
  raw: I,
  cache: &mut Cache,
  limits: &IngestLimits,
) -> Result<Ingested, Overflow>
where
  I: IntoIterator<Item = &'s [u8]>,
  I::IntoIter: Clone,
{
  let items = raw.into_iter().map(|bytes| {
    if bytes.len() > MAX_STATEMENT {
      return Err("too large");
    }
    Signed::from_bytes(bytes)
      .map(Cow::Owned)
      .map_err(|_| "not a statement")
  });
  run(pin, items, cache, limits)
}

/// `ingest` of statements already parsed (a node's own ingested set, its
/// pending ones, and what a peer carried in a handshake).
pub fn ingest_signed<'s, I>(
  pin: &FleetPin,
  statements: I,
  cache: &mut Cache,
  limits: &IngestLimits,
) -> Result<Ingested, Overflow>
where
  I: IntoIterator<Item = &'s Signed>,
  I::IntoIter: Clone,
{
  run(
    pin,
    statements.into_iter().map(|s| Ok(Cow::Borrowed(s))),
    cache,
    limits,
  )
}

fn run<'s, I>(
  pin: &FleetPin,
  items: I,
  cache: &mut Cache,
  limits: &IngestLimits,
) -> Result<Ingested, Overflow>
where
  I: Iterator<Item = Result<Cow<'s, Signed>, &'static str>> + Clone,
{
  // 1. Every bundle named anywhere, by key ID, and the bounds: nothing
  //    else is kept from this pass.
  let mut bundles: HashMap<KeyId, KeyBundle> = HashMap::new();
  let (mut count, mut bytes) = (0usize, 0usize);
  for item in items.clone() {
    count += 1;
    if count > limits.records {
      return Err(Overflow::Statements(limits.records));
    }
    let Ok(s) = item else { continue };
    bytes += s.size();
    if bytes > limits.bytes {
      return Err(Overflow::Bytes(limits.bytes));
    }
    if let Ok(Decoded::Signed { bundles: b, .. } | Decoded::Batch { bundles: b }) = decode(pin, &s)
    {
      for k in b {
        if k.check().is_ok() {
          bundles.entry(k.key_id()).or_insert(k);
        }
      }
    }
  }

  // 2. Each body once, each signature verified as it is read: only the
  //    least that verifies is kept (a function of the set).
  let mut dropped: BTreeMap<&'static str, usize> = BTreeMap::new();
  let mut drop = |why| *dropped.entry(why).or_default() += 1;
  let mut slots: BTreeMap<Hash, Slot> = BTreeMap::new();
  for item in items {
    let s = match item {
      Ok(s) => s,
      Err(why) => {
        drop(why);
        continue;
      }
    };
    let hash = s.hash();
    let variant = || (s.sig.clone(), s.endorsement.clone());
    let slot = match slots.entry(hash) {
      std::collections::btree_map::Entry::Occupied(o) => o.into_mut(),
      std::collections::btree_map::Entry::Vacant(v) => {
        let slot = match decode(pin, &s) {
          Err(why) => {
            drop(why);
            Slot::Refused
          }
          Ok(Decoded::Batch { .. }) => Slot::Batch(s.clone().into_owned()),
          Ok(Decoded::Signed {
            signer, endorser, ..
          }) => {
            let body = Signed {
              sig: DualSignature {
                ed25519: vec![],
                ml_dsa_65: vec![],
              },
              endorsement: None,
              ..s.clone().into_owned()
            };
            if bundles.contains_key(&signer) && endorser.is_none_or(|e| bundles.contains_key(&e)) {
              Slot::Judged {
                body,
                signer,
                endorser,
                best: None,
              }
            } else {
              Slot::Pending {
                body,
                variants: BTreeSet::new(),
              }
            }
          }
        };
        if matches!(slot, Slot::Refused) {
          v.insert(slot);
          continue;
        }
        v.insert(slot)
      }
    };
    match slot {
      Slot::Refused => drop("malformed"),
      Slot::Batch(_) => {}
      Slot::Pending { variants, .. } => {
        if variants.insert(variant()) && variants.len() > limits.pending_variants {
          return Err(Overflow::Signatures(hash));
        }
      }
      Slot::Judged {
        body,
        signer,
        endorser,
        best,
      } => {
        let v = variant();
        if best.as_ref().is_some_and(|b| *b <= v) {
          continue;
        }
        let domain = body.kind.domain();
        let ok = cache.verify(&bundles[signer], domain, &body.body, &v.0)
          && match (endorser, &v.1) {
            (None, None) => true,
            (Some(e), Some(end)) => cache.verify(&bundles[e], ENDORSEMENT, &body.body, end),
            _ => false,
          };
        if ok {
          *best = Some(v);
        } else {
          drop("bad signature");
        }
      }
    }
  }

  let mut verified: Vec<Signed> = Vec::new();
  let mut pending: Vec<Signed> = Vec::new();
  for slot in slots.into_values() {
    match slot {
      Slot::Refused => {}
      Slot::Batch(s) => verified.push(s),
      Slot::Judged {
        body,
        best: Some((sig, endorsement)),
        ..
      } => verified.push(Signed {
        sig,
        endorsement,
        ..body
      }),
      Slot::Judged { best: None, .. } => {}
      Slot::Pending { body, variants } => {
        drop("signer unknown");
        pending.extend(variants.into_iter().map(|(sig, endorsement)| Signed {
          sig,
          endorsement,
          ..body.clone()
        }));
      }
    }
  }

  // 3. What `evaluate` takes from them: the junk validly signed by keys
  //    nobody admitted, entries off the pinned chain, batches no valid
  //    entry names, go to `pending` (they may be taken once more comes).
  let unbounded = Limits {
    statements: usize::MAX,
    bytes: usize::MAX,
    sigs_per_body: usize::MAX,
    parents: Limits::LOCAL.parents,
  };
  let mut used = BTreeSet::new();
  evaluate_inner(pin, verified.iter().collect(), cache, &unbounded, &mut used);
  let (taken, left): (Vec<Signed>, Vec<Signed>) =
    verified.into_iter().partition(|s| used.contains(&s.hash()));
  if !left.is_empty() {
    *dropped.entry("not taken").or_default() += left.len();
  }
  pending.extend(left);
  pending.sort_by(|a, b| (a.hash(), &a.sig).cmp(&(b.hash(), &b.sig)));
  Ok(Ingested {
    statements: taken,
    pending,
    dropped,
  })
}
