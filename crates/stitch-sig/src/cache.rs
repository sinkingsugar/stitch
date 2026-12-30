use std::collections::{HashMap, VecDeque};

use crate::keys::{DualSignature, KeyBundle};

/// Signature checks already made, by what was checked: `evaluate` runs
/// again whenever a statement arrives, and an ML-DSA verification is the
/// costly part. Only a memo: the roster is the same with or without it.
/// Bounded: past its capacity, the oldest checks are forgotten.
pub struct Cache {
  seen: HashMap<[u8; 32], bool>,
  order: VecDeque<[u8; 32]>,
  capacity: usize,
  /// Successful checks made since `take_fresh`, for whoever keeps them.
  /// At most `capacity` of them: not everyone takes them.
  fresh: Vec<[u8; 32]>,
  /// A scratch cache's base: read through (only what it verified), never
  /// written; what the scratch verified joins it only through `absorb`
  /// (design §2.6, §4: an unauthenticated handshake's checks must not
  /// evict a node's own).
  base: Option<std::sync::Arc<std::sync::Mutex<Cache>>>,
}

impl Default for Cache {
  fn default() -> Self {
    Cache::with_capacity(Cache::CAPACITY)
  }
}

impl Cache {
  /// The default capacity: ~2.5 MB of memo.
  pub const CAPACITY: usize = 1 << 16;

  pub fn with_capacity(capacity: usize) -> Self {
    Cache {
      seen: HashMap::new(),
      order: VecDeque::new(),
      capacity,
      fresh: Vec::new(),
      base: None,
    }
  }

  /// A scratch cache over `base`: it reads `base`'s successful checks but
  /// writes only itself (at most `capacity`), so whatever it is made to
  /// verify (junk, a stranger's handshake) never evicts `base`'s entries.
  /// `absorb` hands its successes to `base` once they are known to be
  /// worth keeping.
  pub fn scratch(base: std::sync::Arc<std::sync::Mutex<Cache>>, capacity: usize) -> Self {
    Cache {
      base: Some(base),
      ..Cache::with_capacity(capacity)
    }
  }

  /// Takes `other`'s successful checks (a scratch cache's, after the
  /// handshake it served succeeded). Failed checks are never taken.
  pub fn absorb(&mut self, other: Cache) {
    for key in other.order {
      if other.seen.get(&key) == Some(&true) && !self.seen.contains_key(&key) {
        self.insert(key, true);
      }
    }
  }

  /// How many successful checks were made since `take_fresh`.
  pub fn fresh(&self) -> usize {
    self.fresh.len()
  }

  /// The successful checks made (not remembered from elsewhere) since
  /// this was last called: what a store adds to the set it keeps, so
  /// that a signature verified once is not verified at every start.
  pub fn take_fresh(&mut self) -> Vec<[u8; 32]> {
    std::mem::take(&mut self.fresh)
  }

  /// Takes a check as made and successful: one `take_fresh` gave, kept
  /// where only this node writes. Whoever can write there can make any
  /// signature pass.
  pub fn remember(&mut self, key: [u8; 32]) {
    if !self.seen.contains_key(&key) {
      self.insert(key, true);
    }
  }

  /// The checks remembered, oldest first.
  pub fn keys(&self) -> impl Iterator<Item = &[u8; 32]> {
    self.order.iter()
  }

  fn insert(&mut self, key: [u8; 32], v: bool) {
    if self.capacity == 0 {
      return;
    }
    while self.seen.len() >= self.capacity {
      let Some(old) = self.order.pop_front() else {
        break;
      };
      self.seen.remove(&old);
    }
    self.seen.insert(key, v);
    self.order.push_back(key);
  }

  /// Checks remembered.
  pub fn len(&self) -> usize {
    self.seen.len()
  }

  pub fn is_empty(&self) -> bool {
    self.seen.is_empty()
  }

  /// What a check is remembered by: the key `take_fresh` gives and
  /// `remember` takes. A plain hash, with no secret in it: whoever keeps
  /// these where others can write must authenticate them (a store keys
  /// each with a secret of the node's).
  pub fn key_of(bundle: &KeyBundle, domain: &str, body: &[u8], sig: &DualSignature) -> [u8; 32] {
    let mut h = blake3::Hasher::new_derive_key("stitch trust verification cache 1");
    h.update(domain.as_bytes());
    h.update(&[0]);
    h.update(&bundle.key_id().0);
    h.update(blake3::hash(body).as_bytes());
    h.update(&(sig.ed25519.len() as u64).to_le_bytes());
    h.update(&sig.ed25519);
    h.update(&sig.ml_dsa_65);
    *h.finalize().as_bytes()
  }

  /// Whether both signatures of `sig` verify, remembered.
  pub fn verify(
    &mut self,
    bundle: &KeyBundle,
    domain: &str,
    body: &[u8],
    sig: &DualSignature,
  ) -> bool {
    let key = Cache::key_of(bundle, domain, body, sig);
    if let Some(v) = self.seen.get(&key) {
      return *v;
    }
    if let Some(base) = &self.base
      && base.lock().expect("cache lock").seen.get(&key) == Some(&true)
    {
      return true;
    }
    let v = bundle.verify(domain, body, sig);
    self.insert(key, v);
    // Bounded as the memo is: a holder that never takes them (a node's
    // authentication cache) must not grow by a key per check for ever.
    // One left out is only verified again at the next opening.
    if v && self.fresh.len() < self.capacity {
      self.fresh.push(key);
    }
    v
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::keys::SecretBundle;

  /// A cache nobody takes the fresh checks of (a node's authentication
  /// cache) keeps no more of them than its capacity.
  #[test]
  fn fresh_checks_nobody_takes_stay_within_the_capacity() {
    let key = SecretBundle::generate();
    let public = key.public();
    let mut cache = Cache::with_capacity(3);
    for i in 0..8u8 {
      let body = [i];
      let sig = key.sign("stitch/test/1", &body);
      assert!(cache.verify(public, "stitch/test/1", &body, &sig));
    }
    assert_eq!(cache.fresh(), 3);
    // Taken, there is room again.
    assert_eq!(cache.take_fresh().len(), 3);
    let sig = key.sign("stitch/test/1", b"more");
    assert!(cache.verify(public, "stitch/test/1", b"more", &sig));
    assert_eq!(cache.fresh(), 1);
    // A cache that remembers nothing collects nothing.
    let mut none = Cache::with_capacity(0);
    let sig = key.sign("stitch/test/1", b"x");
    assert!(none.verify(public, "stitch/test/1", b"x", &sig));
    assert_eq!(none.fresh(), 0);
  }
}
