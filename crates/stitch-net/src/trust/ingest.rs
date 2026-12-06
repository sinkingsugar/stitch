//! Verified ingest (design §2.6, Peer identity v2 §3, step 1): what a
//! node's store hands `evaluate`. The home workspace's trust records are
//! written by anyone who can write records, a sandbox included, so they may
//! hold any junk: garbage bytes, unsigned or badly signed statements, one
//! body under a flood of signatures, oversized blobs, statements validly
//! signed by keys nobody admitted. `ingest` reads any amount of it and
//! keeps only what `evaluate` takes, each body once, with one verified
//! signature: junk can then neither change the roster nor make `evaluate`
//! refuse its input (`Overflow`).
//!
//! A function of the set of raw statements, like `evaluate`: what it drops
//! now (an admission whose authority entry is not held yet) it keeps once
//! the rest arrives, since the store ingests its whole set again.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use super::evaluate::{Cache, Limits, decode_body, evaluate_inner};
use super::keys::{DualSignature, Hash, KeyBundle, KeyId, ML_DSA_65_SIGNATURE};
use super::statement::{
  Admission, Authority, DeviceKey, ENDORSEMENT, FleetPin, Kind, MAX_STATEMENT, ReissuedBatch,
  Revocation, Route, Signed,
};

/// What `ingest` kept, and how much it dropped.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Ingested {
  /// One per body, in hash order: what `evaluate` takes.
  pub statements: Vec<Signed>,
  /// Raw statements dropped, by why.
  pub dropped: BTreeMap<&'static str, usize>,
}

/// A signature, and an authority entry's endorsement.
type Variant = (DualSignature, Option<DualSignature>);

/// A body read: its decoded form, the statement, every signature seen.
type Read = (Decoded, Signed, BTreeSet<Variant>);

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

/// Reads raw statements (a record's bytes each) and keeps what `evaluate`
/// takes (module docs). Any amount of junk is read, never refused.
pub fn ingest<'s>(
  pin: &FleetPin,
  raw: impl IntoIterator<Item = &'s [u8]>,
  cache: &mut Cache,
) -> Ingested {
  let mut dropped: BTreeMap<&'static str, usize> = BTreeMap::new();
  let mut drop = |why| *dropped.entry(why).or_default() += 1;

  // 1. Each record alone: its size, its shape, its body.
  let mut bodies: BTreeMap<Hash, Read> = BTreeMap::new();
  for bytes in raw {
    if bytes.len() > MAX_STATEMENT {
      drop("too large");
      continue;
    }
    let Ok(s) = Signed::from_bytes(bytes) else {
      drop("not a statement");
      continue;
    };
    let hash = s.hash();
    let variant = (s.sig.clone(), s.endorsement.clone());
    if let Some((_, _, variants)) = bodies.get_mut(&hash) {
      if !variants.insert(variant) {
        drop("duplicate");
      }
      continue;
    }
    match decode(pin, &s) {
      Ok(d) => {
        bodies.insert(hash, (d, s, BTreeSet::from([variant])));
      }
      Err(why) => drop(why),
    }
  }

  // 2. Every bundle named anywhere, by key ID: an ID is the hash of its
  //    bundle, so where it was read does not matter for checking a
  //    signature with it.
  let mut bundles: HashMap<KeyId, KeyBundle> = HashMap::new();
  for (d, _, _) in bodies.values() {
    let (Decoded::Signed { bundles: b, .. } | Decoded::Batch { bundles: b }) = d;
    for k in b {
      if k.check().is_ok() {
        bundles.entry(k.key_id()).or_insert_with(|| k.clone());
      }
    }
  }

  // 3. One verified signature per body (the least such variant: a
  //    function of the set); bodies without one are dropped.
  let mut verified: Vec<Signed> = Vec::new();
  for (d, s, variants) in bodies.into_values() {
    let Decoded::Signed {
      signer, endorser, ..
    } = d
    else {
      verified.push(s);
      continue;
    };
    let Some(by) = bundles.get(&signer) else {
      drop("signer unknown");
      continue;
    };
    let endorsing = endorser.map(|e| bundles.get(&e));
    if endorsing == Some(None) {
      drop("signer unknown");
      continue;
    }
    let domain = s.kind.domain();
    let good = variants.into_iter().find(|(sig, end)| {
      cache.verify(by, domain, &s.body, sig)
        && match (endorsing.flatten(), end) {
          (None, None) => true,
          (Some(e), Some(end)) => cache.verify(e, ENDORSEMENT, &s.body, end),
          _ => false,
        }
    });
    match good {
      Some((sig, endorsement)) => verified.push(Signed {
        sig,
        endorsement,
        ..s
      }),
      None => drop("bad signature"),
    }
  }

  // 4. What `evaluate` takes from them: the junk validly signed by keys
  //    nobody admitted, entries off the pinned chain, batches no valid
  //    entry names, go.
  let unbounded = Limits {
    statements: usize::MAX,
    bytes: usize::MAX,
    sigs_per_body: usize::MAX,
    parents: Limits::LOCAL.parents,
  };
  let mut used = BTreeSet::new();
  evaluate_inner(pin, verified.iter().collect(), cache, &unbounded, &mut used);
  let before = verified.len();
  verified.retain(|s| used.contains(&s.hash()));
  if before > verified.len() {
    *dropped.entry("not taken").or_default() += before - verified.len();
  }
  Ingested {
    statements: verified,
    dropped,
  }
}
