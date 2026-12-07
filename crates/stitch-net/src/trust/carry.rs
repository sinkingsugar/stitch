//! What a node carries in a connection's authentication (design §2.6, Peer
//! identity v2 §4): the authority entries the peer lacks on the way to its
//! own admission's authority, that admission (or the one batch re-issuing
//! it), and its latest route. The peer says which entries it holds, so two
//! nodes that share the history exchange only an admission; a node that
//! holds only the genesis gets the whole chain, in pages (`pages`), each
//! within `Limits::HANDSHAKE`.

use std::collections::{BTreeMap, BTreeSet};

use super::evaluate::{Limits, Roster};
use super::keys::{Hash, NodeId};
use super::statement::{Admission, Authority, Kind, Route, Signed};

/// The authority entries among `statements` (a node's ingested set: valid
/// entries only), by hash: what a node says it holds.
pub fn entries_held(statements: &[Signed]) -> BTreeSet<Hash> {
  statements
    .iter()
    .filter(|s| s.kind == Kind::Authority)
    .map(Signed::hash)
    .collect()
}

/// What `me` carries to a peer that holds the entries `peer_holds` (module
/// docs), from its own ingested statements and its roster. Nothing when
/// `me` has no access in its own roster.
pub fn carry(
  own: &[Signed],
  roster: &Roster,
  me: &NodeId,
  peer_holds: &BTreeSet<Hash>,
) -> Vec<Signed> {
  let Some(member) = roster.access.get(me) else {
    return Vec::new();
  };
  let entries: BTreeMap<Hash, (&Signed, Authority)> = own
    .iter()
    .filter(|s| s.kind == Kind::Authority)
    .filter_map(|s| Some((s.hash(), (s, s.decode::<Authority>().ok()?))))
    .collect();
  // What the peer holds, with every ancestor of it this node knows.
  let mut held: BTreeSet<Hash> = BTreeSet::new();
  let mut todo: Vec<Hash> = peer_holds.iter().copied().collect();
  while let Some(h) = todo.pop() {
    if held.insert(h)
      && let Some((_, a)) = entries.get(&h)
    {
      todo.extend(a.parents.iter().copied());
    }
  }
  // The path to the admission's authority, less what the peer holds.
  let mut path: BTreeSet<Hash> = BTreeSet::new();
  let mut todo = vec![member.authority];
  while let Some(h) = todo.pop() {
    if held.contains(&h) || !path.insert(h) {
      continue;
    }
    if let Some((_, a)) = entries.get(&h) {
      todo.extend(a.parents.iter().copied());
    }
  }
  let mut out: Vec<Signed> = path
    .iter()
    .filter_map(|h| entries.get(h).map(|(s, _)| (*s).clone()))
    .collect();
  // Genesis first, then by depth: not needed (a set), only tidy.
  out.sort_by_key(|s| {
    let a = s.decode::<Authority>().ok();
    (a.map_or(0, |a| a.parents.len().min(1)), s.hash())
  });
  // The admission itself, else the batch that re-issued it.
  let own_admission = own.iter().find(|s| {
    s.kind == Kind::Admission
      && s.decode::<Admission>().is_ok_and(|a| {
        a.node == *me
          && a.authority == member.authority
          && a.seq == member.seq
          && a.bundle.key_id() == member.key
      })
  });
  match own_admission {
    Some(a) => out.push(a.clone()),
    None => {
      if let Some(batch) = entries
        .get(&member.authority)
        .and_then(|(_, a)| a.reissued)
        .and_then(|b| own.iter().find(|s| s.kind == Kind::Batch && s.hash() == b))
      {
        out.push(batch.clone());
      }
    }
  }
  // Its latest route, by its current bundle.
  if let Some(route) = own
    .iter()
    .filter(|s| s.kind == Kind::Route)
    .filter_map(|s| Some((s, s.decode::<Route>().ok()?)))
    .filter(|(_, r)| r.node == *me && r.key == member.key)
    .max_by_key(|(s, r)| (r.seq, s.hash()))
  {
    out.push(route.0.clone());
  }
  out
}

/// `statements` cut into pages, each within `limits` (in order); `None`
/// when one statement alone is over them.
pub fn pages(statements: Vec<Signed>, limits: &Limits) -> Option<Vec<Vec<Signed>>> {
  let mut out: Vec<Vec<Signed>> = Vec::new();
  let mut page: Vec<Signed> = Vec::new();
  let mut bytes = 0;
  for s in statements {
    if s.size() > limits.bytes {
      return None;
    }
    if !page.is_empty() && (page.len() + 1 > limits.statements || bytes + s.size() > limits.bytes) {
      out.push(std::mem::take(&mut page));
      bytes = 0;
    }
    bytes += s.size();
    page.push(s);
  }
  if !page.is_empty() {
    out.push(page);
  }
  Some(out)
}
