//! The store (docs/spaces/store-authority-airlock.md §1.2, §1.3): stores
//! in one process, exchanging by plain calls as a protocol would carry
//! them, each thing proven before it is kept.

mod common;

use std::path::Path;

use common::{Key, key};
use stitch_space::statement::DeviceReason;
use stitch_space::store::{Error, Plan};
use stitch_space::{
  Allowance, Attachment, Caps, Checkpoint, Content, Hash, Header, Local, LogId, MemberId, Payload,
  Post, Reading, RecordHash, Signed, Signer, Status, Store, found, kind, record_hash,
};
use tempfile::TempDir;

/// One member's node: its store, its key, one log and its device.
struct Node {
  dir: TempDir,
  store: Store,
  key: Key,
  me: MemberId,
  log: LogId,
  device: Key,
  salt: u64,
}

impl Node {
  fn signer(&self) -> Signer<'static> {
    Signer::new(self.store.space(), self.key, 0)
  }

  fn head(&self) -> Hash {
    *self
      .store
      .view()
      .roster
      .heads
      .iter()
      .next()
      .expect("a head")
  }

  /// Delegates this node's log to its device.
  fn start_log(&mut self) {
    let s = self.signer();
    let d = s.sign(&s.delegation(self.log, self.device.public()));
    self.store.ingest_statements(&[d]).unwrap();
  }

  fn payload(&mut self, post: &Post) -> Payload {
    self.salt += 1;
    Payload {
      salt: *blake3::hash(&self.salt.to_le_bytes()).as_bytes(),
      bytes: post.encode(),
    }
  }

  fn write(&mut self, post: &Post, blobs: &[&[u8]]) -> RecordHash {
    let p = self.payload(post);
    self
      .store
      .write(self.me, self.log, kind::POST, &p, blobs)
      .unwrap()
  }

  fn post(&mut self, text: &str) -> RecordHash {
    let h = self.write(&Post::text(text), &[]);
    self.seal();
    h
  }

  fn act(&mut self, kind: u16, target: RecordHash) -> RecordHash {
    let h = self
      .store
      .write_act(self.me, self.log, kind, target)
      .unwrap();
    self.seal();
    h
  }

  fn seal(&mut self) {
    self.store.seal(self.me, self.log, self.device).unwrap();
  }

  fn reopen(&mut self) {
    let caps = *self.store.caps();
    self.close();
    self.store = Store::open_with(self.dir.path(), caps, local()).unwrap();
  }

  /// Closes the store (another's is put in its place meanwhile).
  fn close(&mut self) {
    let other = TempDir::new().unwrap();
    let space = self.store.space();
    let placeholder = Store::join(other.path(), space, Caps::default()).unwrap();
    drop(std::mem::replace(&mut self.store, placeholder));
  }
}

/// What is the node's alone: the secret its remembered checks are keyed
/// with.
fn local() -> Local {
  Local {
    secret: Some([0x5e; 32]),
    index: None,
  }
}

fn node(store: Store, dir: TempDir, k: usize) -> Node {
  let me = MemberId::derive(&store.space(), key(k).public());
  Node {
    dir,
    store,
    key: key(k),
    me,
    log: LogId([k as u8 + 1; 16]),
    device: key(8 + k),
    salt: (k as u64) << 32,
  }
}

/// The founder's node, with a log.
fn founder() -> Node {
  let dir = TempDir::new().unwrap();
  let genesis = found(key(0), "ada", [4; 32], 0);
  let store = Store::create_with(dir.path(), &genesis, Caps::default(), local()).unwrap();
  let mut n = node(store, dir, 0);
  n.start_log();
  n
}

/// A member `by` admits, on a node of their own that has joined and
/// taken what `by` holds.
fn admitted(by: &mut Node, k: usize, caps: Caps) -> Node {
  admitted_with(by, k, caps, &plenty())
}

fn admitted_with(by: &mut Node, k: usize, caps: Caps, allowance: &Allowance) -> Node {
  let s = by.signer();
  let mut adm = s.admission(by.head(), key(k).public(), "member", 1, false);
  adm.solo_pins = by.store.view().pins(&by.me);
  by.store.ingest_statements(&[s.sign(&adm)]).unwrap();
  let dir = TempDir::new().unwrap();
  let store = Store::join_with(dir.path(), by.store.space(), caps, local()).unwrap();
  let mut n = node(store, dir, k);
  give(&by.store, &mut n.store, allowance);
  n.start_log();
  n
}

fn plenty() -> Allowance {
  Allowance {
    new_bytes: 32 << 20,
    ..Allowance::default()
  }
}

/// What a sync carries from one store to another: trust statements
/// first, then checkpoints, then headers from each checkpoint back, then
/// the payloads and blobs the receiver's own limits let it fetch.
fn give(from: &Store, to: &mut Store, allowance: &Allowance) -> Plan {
  let mut plan = Plan::default();
  // The caller keeps the account of what it fetched of what is new.
  let mut allowance = allowance.clone();
  // Twice: what the first round brings (a delegation, an erasure) decides
  // what the second may take.
  for _ in 0..2 {
    to.ingest_statements(&from.statements()).unwrap();
    for c in from.checkpoints() {
      match to.ingest_checkpoint(&c) {
        Ok(_) | Err(Error::Refused(_)) | Err(Error::Limit(_)) => {}
        Err(e) => panic!("{e}"),
      }
    }
    loop {
      let mut progress = false;
      for (member, log, hash) in to.wanted_headers() {
        let headers = from.headers_from(member, log, hash, 64);
        if headers.is_empty() {
          continue;
        }
        match to.ingest_headers(member, log, &headers) {
          Ok(n) => progress |= n > 0,
          Err(Error::Limit(_)) => {}
          Err(e) => panic!("{e}"),
        }
      }
      if !progress {
        break;
      }
    }
    let now = to.plan(&allowance);
    for f in &now.payloads {
      match from.payload_for_peer(&f.record).unwrap() {
        Some(p) => {
          to.ingest_payload(f.record, &p).unwrap();
          if !f.backlog {
            let default = allowance.new_bytes;
            *allowance.per_member.entry(f.member).or_insert(default) -= f.len as u64;
          }
        }
        None => to.mark_unavailable(f.record).unwrap(),
      }
    }
    plan.payloads.extend(now.payloads);
    plan.over = now.over;
    plan.full = now.full;
    for (hash, _) in to.wanted_blobs(false).unwrap() {
      if let Some(bytes) = from.blob_for_peer(&hash).unwrap() {
        to.ingest_blob(&bytes, false).unwrap();
      }
    }
  }
  assert!(to.audit().unwrap(), "the index is not what the files make");
  plan
}

fn text_of(store: &Store, record: &RecordHash) -> Option<String> {
  match store.read(record).unwrap()? {
    Reading::Here(p) => Post::decode(&p.bytes).map(|p| p.text),
    _ => None,
  }
}

fn has_file(dir: &Path, sub: &str, name: &[u8]) -> bool {
  dir
    .join(sub)
    .join(data_encoding::HEXLOWER.encode(name))
    .exists()
}

#[test]
fn what_is_published_is_kept_found_and_there_after_the_index_is_gone() {
  let mut a = founder();
  let first = a.post("the allocator double-frees under load");
  let mut reply = Post::text("reproduced on the second machine");
  reply.title = Some("confirmed".into());
  reply.replies_to = Some(first);
  let second = a.write(&reply, &[]);
  let third = a.write(&Post::text("unrelated: lunch"), &[]);
  // Written and not sealed: not records yet.
  assert!(!a.store.view().records.contains_key(&second));
  assert_eq!(a.store.read(&second).unwrap(), None);
  a.seal();
  let v = a.store.view().clone();
  assert_eq!(v.records.len(), 3);
  assert!(v.waiting.is_empty() && v.refused.is_empty());
  assert_eq!(
    text_of(&a.store, &first).as_deref(),
    Some("the allocator double-frees under load")
  );
  assert_eq!(a.store.search("allocator", 10).unwrap(), [first]);
  assert_eq!(a.store.search("confirmed", 10).unwrap(), [second]);
  assert_eq!(a.store.search("second machine", 10).unwrap(), [second]);
  assert!(a.store.search("\"; DROP", 10).unwrap().is_empty());
  assert_eq!(a.store.replies(&first, 10).unwrap(), [second]);
  assert_eq!(
    a.store.by_member(&a.me, 10).unwrap(),
    [first, second, third]
  );
  assert_eq!(a.store.by_kind(kind::POST, 10).unwrap().len(), 3);
  let hide = a.act(kind::WITHDRAW, third);
  assert_eq!(a.store.naming(&third, 10).unwrap(), [hide]);
  assert!(a.store.search("lunch", 10).unwrap().is_empty());
  assert!(matches!(
    a.store.read(&third).unwrap(),
    Some(Reading::Withdrawn { .. })
  ));

  // Opened again; then with the index deleted: derived, the same.
  let v = a.store.view().clone();
  a.reopen();
  assert!(*a.store.view() == v);
  std::fs::remove_file(a.dir.path().join("index.sqlite")).unwrap();
  a.reopen();
  assert!(*a.store.view() == v);
  assert_eq!(a.store.search("allocator", 10).unwrap(), [first]);
  assert_eq!(a.store.replies(&first, 10).unwrap(), [second]);
  // And the log goes on from its tip.
  let fourth = a.post("after reopening");
  assert_eq!(a.store.view().records[&fourth].seq, 4);
}

#[test]
fn a_crash_between_a_header_and_its_checkpoint_does_not_fork_the_log() {
  let mut a = founder();
  let first = a.post("sealed");
  // The header is written; the process dies before the checkpoint.
  let lost = a.write(&Post::text("written, never sealed"), &[]);
  a.reopen();
  assert!(!a.store.view().records.contains_key(&lost));
  // The next entry goes after it, not beside it.
  let next = a.post("after the crash");
  let v = a.store.view();
  assert_eq!(
    (
      v.records[&first].seq,
      v.records[&lost].seq,
      v.records[&next].seq
    ),
    (0, 1, 2)
  );
  assert_eq!(v.records[&next].prev, Some(lost));
  assert!(v.marks.values().all(|m| !m.forked));
  assert!(v.waiting.is_empty() && v.refused.is_empty());
  assert_eq!(
    text_of(&a.store, &lost).as_deref(),
    Some("written, never sealed")
  );
  // A torn last record of the pack is not a header, and is written over.
  let pack = a
    .dir
    .path()
    .join("logs")
    .join(data_encoding::HEXLOWER.encode(&a.me.0))
    .join(data_encoding::HEXLOWER.encode(&a.log.0))
    .join("own.pack");
  let mut bytes = std::fs::read(&pack).unwrap();
  bytes.extend_from_slice(&[200, 0, 0, 0, 1, 2, 3]);
  std::fs::write(&pack, bytes).unwrap();
  a.reopen();
  let last = a.post("after a torn write");
  assert_eq!(a.store.view().records[&last].seq, 3);
  a.reopen();
  assert_eq!(a.store.view().records.len(), 4);
}

#[test]
fn nothing_unauthenticated_is_stored() {
  let mut a = founder();
  let mut b = admitted(&mut a, 1, Caps::default());
  let post = b.post("from b");
  let v = a.store.view().clone();

  // A header nothing held leads to; then the same once its checkpoint is.
  let headers = b.store.headers_from(b.me, b.log, post, 8);
  assert!(matches!(
    a.store.ingest_headers(b.me, b.log, &headers),
    Err(Error::Refused(_))
  ));
  // A checkpoint of a log whose delegation is not held.
  let c = b.store.checkpoints().into_iter().find(|c| c.member == b.me);
  let c = c.expect("b's checkpoint");
  assert!(matches!(
    a.store.ingest_checkpoint(&c),
    Err(Error::Refused(_))
  ));
  assert!(*a.store.view() == v && a.store.wanted_headers().is_empty());
  a.store.ingest_statements(&b.store.statements()).unwrap();
  // Signed by a device the log is not delegated to.
  let mut forged = c.clone();
  forged.sig = key(15).sign(stitch_space::envelope::CHECKPOINT_DOMAIN, b"x");
  assert!(a.store.ingest_checkpoint(&forged).is_err());
  assert!(a.store.ingest_checkpoint(&c).unwrap());
  assert!(!a.store.ingest_checkpoint(&c).unwrap());
  assert_eq!(a.store.wanted_headers(), [(b.me, b.log, post)]);
  assert_eq!(a.store.ingest_headers(b.me, b.log, &headers).unwrap(), 1);
  assert!(a.store.view().records.contains_key(&post));
  assert_eq!(a.store.read(&post).unwrap(), Some(Reading::NotFetched));

  // A payload that is not the one the header names.
  let good = b.store.payload_for_peer(&post).unwrap().unwrap();
  let mut resalted = good.clone();
  resalted.salt = [0; 32];
  assert!(a.store.ingest_payload(post, &resalted).is_err());
  let mut other = good.clone();
  other.bytes = Post::text("something else").encode();
  assert!(a.store.ingest_payload(post, &other).is_err());
  assert!(a.store.ingest_payload(RecordHash([1; 32]), &good).is_err());
  a.store.mark_unavailable(post).unwrap();
  assert_eq!(a.store.read(&post).unwrap(), Some(Reading::Unavailable));
  assert!(a.store.ingest_payload(post, &good).unwrap());
  assert_eq!(text_of(&a.store, &post).as_deref(), Some("from b"));
  // A blob no record names.
  assert!(matches!(
    a.store.ingest_blob(b"some file of the node's", true),
    Err(Error::Refused(_))
  ));
  assert_eq!(
    a.store
      .blob_for_peer(blake3::hash(b"x").as_bytes())
      .unwrap(),
    None
  );

  // Statements: a bad signature and a stranger's word are not kept; what
  // a later build signs is, within a bound.
  let held = a.store.statements().len();
  let s = b.signer();
  let mut bad = s.sign(&s.delegation(LogId([9; 16]), key(9).public()));
  bad.sig = bad
    .sig
    .map(|_| key(15).sign(stitch_space::statement::DOMAIN, &bad.body));
  let stranger = Signer::new(a.store.space(), key(7), 0);
  let admits = stranger.sign(&stranger.admission(a.head(), key(7).public(), "me", 1, true));
  // Of a kind no build knows yet, by nobody of the space: refused too.
  let fake = Signed::sign_raw(key(7), 700, vec![9; 40]);
  let r = a
    .store
    .ingest_statements(&[bad.clone(), admits.clone(), fake])
    .unwrap();
  assert_eq!((r.kept, r.rejected.len()), (0, 3));
  assert_eq!(a.store.statements().len(), held);
  // By a member: carried, within that member's bound.
  let newer = |i: u8| Signed::sign_raw(b.key, 700, vec![i; 40]);
  let many: Vec<Signed> = (0..80).map(newer).collect();
  let r = a.store.ingest_statements(&many).unwrap();
  assert_eq!((r.kept, r.dropped), (64, 16));
  assert_eq!(a.store.view().roster.newer.len(), 64);
  // Kept as they came, and offered on.
  let kept = |s: &Store| {
    let held = s.statements();
    many.iter().filter(|m| held.contains(m)).count()
  };
  assert_eq!(kept(&a.store), 64);
  a.reopen();
  assert_eq!(a.store.view().roster.newer.len(), 64);
  assert_eq!(kept(&a.store), 64);
}

#[test]
fn three_stores_converge_whatever_the_order_of_their_exchanges() {
  for order in 0..4u64 {
    let mut a = founder();
    let mut b = admitted(&mut a, 1, Caps::default());
    let mut c = admitted(&mut a, 2, Caps::default());
    let a0 = a.post("a: the plan");
    let b0 = b.post("b: tried it on linux");
    let mut note = Post::text("c: see the trace");
    let trace = b"frame 0: alloc\nframe 1: free\n".to_vec();
    note.attachments.push(Attachment {
      name: "trace.txt".into(),
      media: "text/plain".into(),
      hash: *blake3::hash(&trace).as_bytes(),
      len: trace.len() as u64,
    });
    let c0 = c.write(&note, &[&trace]);
    c.seal();
    let b1 = b.post("b: and on mac");
    b.act(kind::WITHDRAW, b0);
    // Every pair, in an order that depends on `order`; then until
    // nothing moves.
    let mut pairs = vec![(0, 1), (1, 0), (0, 2), (2, 0), (1, 2), (2, 1)];
    let n = pairs.len();
    pairs.rotate_left(order as usize % n);
    if order % 2 == 1 {
      pairs.reverse();
    }
    for round in 0..3 {
      for (from, to) in &pairs {
        let mut nodes = [&mut a, &mut b, &mut c];
        let (x, y) = if from < to {
          let (l, r) = nodes.split_at_mut(*to);
          (&l[*from].store, &mut r[0].store)
        } else {
          let (l, r) = nodes.split_at_mut(*from);
          (&r[0].store, &mut l[*to].store)
        };
        give(x, y, &plenty());
      }
      if round == 0 {
        // Something new in the middle of it.
        a.act(kind::DESIGNATE, a0);
      }
    }
    let v = a.store.view().clone();
    assert!(*b.store.view() == v, "order {order}");
    assert!(*c.store.view() == v, "order {order}");
    assert_eq!(v.records.len(), 6);
    for n in [&a, &b, &c] {
      assert_eq!(text_of(&n.store, &a0).as_deref(), Some("a: the plan"));
      assert_eq!(text_of(&n.store, &b1).as_deref(), Some("b: and on mac"));
      assert!(matches!(
        n.store.read(&b0).unwrap(),
        Some(Reading::Withdrawn { .. })
      ));
      assert_eq!(n.store.search("trace", 10).unwrap(), [c0]);
      let blob = n.store.blob_for_peer(blake3::hash(&trace).as_bytes());
      assert_eq!(blob.unwrap().as_deref(), Some(trace.as_slice()));
    }
  }
}

#[test]
fn a_removal_made_while_one_was_away_cuts_what_it_was_given_since() {
  let mut a = founder();
  let mut b = admitted(&mut a, 1, Caps::default());
  let mut c = admitted(&mut a, 2, Caps::default());
  let kept = b.post("b: before");
  give(&b.store, &mut a.store, &plenty());
  give(&b.store, &mut c.store, &plenty());
  // A removes B, pinning what A's view has. C is away.
  let s = a.signer();
  let pins = a.store.view().pins(&b.me);
  assert_eq!(pins, [(b.log, kept)]);
  let removal = s.sign(&s.removal(a.head(), b.me, pins));
  a.store.ingest_statements(&[removal]).unwrap();
  // B goes on, and from a device nobody had seen; C takes it all.
  let late = b.post("b: after the pin");
  let mut other = Node {
    log: LogId([77; 16]),
    device: key(14),
    ..node(
      Store::open(b.dir.path(), Caps::default()).unwrap(),
      TempDir::new().unwrap(),
      1,
    )
  };
  other.start_log();
  let unseen = other.post("b: from another device");
  give(&other.store, &mut c.store, &plenty());
  let v = c.store.view();
  assert_eq!(v.roster.members[&b.me].status, Status::Member);
  assert!(v.records.contains_key(&late) && v.records.contains_key(&unseen));
  assert_eq!(c.store.search("another device", 10).unwrap(), [unseen]);
  // C hears of the removal, from A: all of it is undone in C's view.
  give(&a.store, &mut c.store, &plenty());
  let v = c.store.view();
  assert_eq!(v.roster.members[&b.me].status, Status::Removed);
  assert!(v.records.contains_key(&kept));
  assert!(!v.records.contains_key(&late) && !v.records.contains_key(&unseen));
  assert!(c.store.search("another device", 10).unwrap().is_empty());
  assert!(c.store.search("after the pin", 10).unwrap().is_empty());
  assert_eq!(text_of(&c.store, &kept).as_deref(), Some("b: before"));
  assert_eq!(c.store.read(&late).unwrap(), None);
  // And A, given what C holds of B, shows no more than before.
  give(&c.store, &mut a.store, &plenty());
  assert!(!a.store.view().records.contains_key(&late));
  assert_eq!(
    a.store.view().records.keys().collect::<Vec<_>>(),
    c.store.view().records.keys().collect::<Vec<_>>()
  );
  let _ = DeviceReason::Lost;
}

#[test]
fn a_flood_meets_this_node_s_limits_and_nobody_else_s_share() {
  let mut a = founder();
  let mut b = admitted(&mut a, 1, Caps::default());
  let mut c = admitted(&mut a, 2, Caps::default());
  // E keeps little of anyone.
  let small = Caps {
    kept_per_member: 24 << 10,
    ..Caps::default()
  };
  let mut e = admitted(&mut a, 4, small);
  let quiet = a.post("a: one honest post");
  let before = b.post("b: there when c joined");
  give(&a.store, &mut c.store, &plenty());
  give(&b.store, &mut c.store, &plenty());
  // What C's welcome carried: the backlog.
  let v = c.store.view();
  let tips: Vec<_> = [(a.me, a.log), (b.me, b.log)]
    .into_iter()
    .map(|(m, l)| {
      let seq = v
        .records
        .values()
        .filter(|h| (h.member, h.log) == (m, l))
        .map(|h| h.seq)
        .max()
        .unwrap();
      (m, l, seq)
    })
    .collect();
  c.store.set_backlog(&tips).unwrap();
  assert!(c.store.is_backlog(&before) && c.store.is_backlog(&quiet));

  // B floods: 300 posts of 2 KiB.
  let big = "x".repeat(2048);
  let mut flood = Vec::new();
  for i in 0..300 {
    flood.push(b.write(&Post::text(&format!("{i} {big}")), &[]));
  }
  b.seal();
  let later = a.post("a: after the flood began");

  // What is new is within the allowance: 8 KiB of B now.
  let tight = Allowance {
    new_bytes: 8 << 10,
    ..Allowance::default()
  };
  let plan = give(&b.store, &mut c.store, &tight);
  give(&a.store, &mut c.store, &tight);
  assert_eq!(plan.over, [b.me]);
  let fetched = flood
    .iter()
    .filter(|h| matches!(c.store.read(h).unwrap(), Some(Reading::Here(_))))
    .count();
  assert!((1..=4).contains(&fetched), "{fetched}");
  assert_eq!(
    text_of(&c.store, &later).as_deref(),
    Some("a: after the flood began")
  );
  // What E keeps of B stops at E's cap, headers included (they come from
  // the newest back, so none of the flood is a record there yet): E goes
  // on from the same place later, and nobody else's records wait for it.
  give(&b.store, &mut e.store, &plenty());
  give(&a.store, &mut e.store, &plenty());
  assert!(e.store.kept(&b.me) <= small.kept_per_member);
  assert!(e.store.kept(&b.me) > small.kept_per_member / 2);
  let held = flood
    .iter()
    .filter(|h| e.store.view().records.contains_key(h))
    .count();
  assert!(held < 300, "{held}");
  assert!(e.store.wanted_headers().iter().any(|w| w.0 == b.me));
  assert_eq!(
    text_of(&e.store, &later).as_deref(),
    Some("a: after the flood began")
  );
  // (Of B's own log E shows nothing new meanwhile, not even what came
  // before the flood: its headers are proven from the tip back.)
  assert_eq!(e.store.read(&before).unwrap(), None);
  // A node with room takes it all, and no model was asked anything.
  give(&b.store, &mut a.store, &plenty());
  assert!(
    flood
      .iter()
      .all(|h| matches!(a.store.read(h).unwrap(), Some(Reading::Here(_))))
  );
  // The backlog is not under the daily allowance.
  let none = Allowance::default();
  let mut d = admitted_with(&mut a, 3, Caps::default(), &none);
  let plan = d.store.plan(&none);
  assert!(plan.payloads.is_empty() && plan.over.len() == 2);
  let v = d.store.view();
  let tips: Vec<_> = v
    .records
    .values()
    .map(|h| (h.member, h.log, u64::MAX))
    .collect();
  d.store.set_backlog(&tips).unwrap();
  let plan = give(&a.store, &mut d.store, &none);
  assert!(plan.over.is_empty());
  assert!(plan.payloads.iter().all(|f| f.backlog));
  assert_eq!(
    text_of(&d.store, &quiet).as_deref(),
    Some("a: one honest post")
  );
  d.reopen();
  assert!(d.store.is_backlog(&quiet));
}

#[test]
fn what_is_withdrawn_is_not_handed_over_and_what_is_erased_is_gone_from_both() {
  let mut a = founder();
  let mut b = admitted(&mut a, 1, Caps::default());
  let mut c = admitted(&mut a, 2, Caps::default());
  let secret = b"-----BEGIN KEY----- posted by mistake".to_vec();
  let shared = b"a file two posts name".to_vec();
  let attach = |bytes: &[u8]| Attachment {
    name: "f".into(),
    media: "application/octet-stream".into(),
    hash: *blake3::hash(bytes).as_bytes(),
    len: bytes.len() as u64,
  };
  let mut leak = Post::text("here is my config");
  leak.attachments = vec![attach(&secret), attach(&shared)];
  let leaked = b.write(&leak, &[&secret, &shared]);
  let mut fine = Post::text("the shared file again");
  fine.attachments = vec![attach(&shared)];
  let kept = b.write(&fine, &[]);
  let regret = b.post("something b takes back");
  give(&b.store, &mut a.store, &plenty());
  assert_eq!(
    text_of(&a.store, &leaked).as_deref(),
    Some("here is my config")
  );
  assert!(
    a.store
      .blob_for_peer(&attach(&secret).hash)
      .unwrap()
      .is_some()
  );

  // B withdraws one: hidden at once, here and wherever the withdrawal
  // arrives; the bytes stay where they are, and are not handed on.
  b.act(kind::WITHDRAW, regret);
  assert!(has_file(b.dir.path(), "payloads", &regret.0));
  assert_eq!(b.store.payload_for_peer(&regret).unwrap(), None);
  // C had not fetched it yet, and now is not given it.
  give(&b.store, &mut c.store, &plenty());
  assert!(matches!(
    c.store.read(&regret).unwrap(),
    Some(Reading::Withdrawn { .. })
  ));
  assert!(!has_file(c.dir.path(), "payloads", &regret.0));
  assert!(c.store.plan(&plenty()).payloads.is_empty());
  give(&b.store, &mut a.store, &plenty());
  assert!(a.store.search("takes back", 10).unwrap().is_empty());
  assert_eq!(a.store.payload_for_peer(&regret).unwrap(), None);
  assert!(
    has_file(a.dir.path(), "payloads", &regret.0),
    "kept, hidden"
  );

  // The admin erases the leak: the payload, its salt and the blob only
  // it named go, on A at once and on B and C when they hear of it. The
  // header stays, and the blob another record names.
  let wipe = a.act(kind::ERASE, leaked);
  for n in [&mut b, &mut c] {
    give(&a.store, &mut n.store, &plenty());
  }
  for n in [&a, &b, &c] {
    assert_eq!(
      n.store.read(&leaked).unwrap(),
      Some(Reading::Erased {
        by: [wipe].into_iter().collect()
      })
    );
    assert!(n.store.view().records.contains_key(&leaked));
    assert!(!has_file(n.dir.path(), "payloads", &leaked.0));
    assert!(!has_file(n.dir.path(), "blobs", &attach(&secret).hash));
    assert!(has_file(n.dir.path(), "blobs", &attach(&shared).hash));
    assert_eq!(n.store.blob_for_peer(&attach(&secret).hash).unwrap(), None);
    assert!(n.store.search("config", 10).unwrap().is_empty());
    assert_eq!(n.store.search("shared file", 10).unwrap(), [kept]);
  }
  let empty = Payload {
    salt: [0; 32],
    bytes: vec![],
  };
  for n in [&mut a, &mut b, &mut c] {
    assert!(n.store.ingest_payload(leaked, &empty).is_err());
  }
  // Not brought back by a store that still had it when it was offered.
  assert!(matches!(
    a.store.view().marks[&leaked].content,
    Content::Erased { .. }
  ));
  // A restore shows the withdrawn one again, with its bytes.
  a.act(kind::RESTORE, a.store.naming(&regret, 1).unwrap()[0]);
  give(&a.store, &mut b.store, &plenty());
  assert!(b.store.payload_for_peer(&regret).unwrap().is_some());
  give(&b.store, &mut c.store, &plenty());
  assert_eq!(
    text_of(&c.store, &regret).as_deref(),
    Some("something b takes back")
  );
}

#[test]
fn a_checkpoint_is_kept_for_each_device_of_a_log() {
  let mut a = founder();
  let s = a.signer();
  let second = key(13);
  let d = s.sign(&s.delegation(a.log, second.public()));
  a.store.ingest_statements(&[d]).unwrap();
  a.post("one");
  a.write(&Post::text("two"), &[]);
  a.store.seal(a.me, a.log, second).unwrap();
  // One for each device: the newest of the log alone could be the other
  // device's branch.
  let mine = |n: &Node| {
    let mut seqs: Vec<u64> = n
      .store
      .checkpoints()
      .iter()
      .filter(|c| c.log == n.log)
      .map(|c| c.seq)
      .collect();
    seqs.sort();
    seqs
  };
  assert_eq!(mine(&a), [0, 1]);
  // A device's newer checkpoint replaces its own older one, and no other's.
  a.post("three");
  assert_eq!(mine(&a), [1, 2]);
  a.reopen();
  assert_eq!(mine(&a), [1, 2]);
  assert_eq!(a.store.view().records.len(), 3);
}

#[test]
fn every_bound_on_statements_is_its_signer_s() {
  use stitch_space::statement::Kind;
  use stitch_space::trust::Limits;
  let mut a = founder();
  let mut b = admitted(&mut a, 1, Caps::default());
  let c = admitted(&mut a, 2, Caps::default());
  a.store.ingest_statements(&b.store.statements()).unwrap();
  let head = a.head();
  let me = b.signer();
  // A plain member signs more than a plain member may: what is past
  // their bound is not taken, here or later.
  let junk: Vec<Signed> = (0..300u16)
    .map(|i| {
      let mut id = [0xee; 16];
      id[..2].copy_from_slice(&i.to_le_bytes());
      me.sign(&me.revocation(head, LogId(id), None, DeviceReason::Retired))
    })
    .collect();
  let r = a.store.ingest_statements(&junk).unwrap();
  // (Their delegation was the first of the 256.)
  assert_eq!(
    (r.kept, r.dropped),
    (Limits::PLAIN - 1, 300 - (Limits::PLAIN - 1))
  );
  let r = a.store.ingest_statements(&junk).unwrap();
  assert_eq!((r.kept, r.dropped), (0, 300 - (Limits::PLAIN - 1)));
  let held = a.store.statements().len();
  // A second log's delegation finds no room either.
  let second = LogId([0x22; 16]);
  let delegation = me.sign(&me.delegation(second, key(14).public()));
  let r = a
    .store
    .ingest_statements(std::slice::from_ref(&delegation))
    .unwrap();
  assert_eq!((r.kept, r.dropped), (0, 1));
  // Nobody else is touched: the admin goes on admitting, C delegating.
  let s = a.signer();
  let d = s.sign(&s.admission(head, key(5).public(), "dee", 1, false));
  assert_eq!(a.store.ingest_statements(&[d]).unwrap().kept, 1);
  let other = c.signer();
  let more = other.sign(&other.delegation(LogId([0x33; 16]), key(13).public()));
  assert_eq!(a.store.ingest_statements(&[more]).unwrap().kept, 1);
  // Someone else's body under one's own name is not theirs, and is not
  // kept in the way of the real one.
  let removal = s.sign(&s.removal(head, b.me, vec![(second, RecordHash([1; 32]))]));
  let forged: Vec<Signed> = (0..6)
    .map(|_| Signed::sign_raw(c.key, Kind::Removal.code(), removal.body.clone()))
    .collect();
  let r = a.store.ingest_statements(&forged).unwrap();
  assert_eq!((r.kept, r.rejected.len()), (0, 1));
  assert_eq!(a.store.view().roster.members[&b.me].status, Status::Member);
  // The removal is taken, whatever its member filled; and so, now, is
  // the delegation of the log it pins, another of theirs giving way.
  assert_eq!(a.store.ingest_statements(&[removal]).unwrap().kept, 1);
  assert_eq!(a.store.view().roster.members[&b.me].status, Status::Removed);
  assert!(!a.store.view().roster.logs.contains_key(&(b.me, second)));
  let r = a.store.ingest_statements(&[delegation]).unwrap();
  assert_eq!((r.kept, r.dropped), (1, 0));
  assert!(a.store.view().roster.logs.contains_key(&(b.me, second)));
  // Their departure too.
  let leaving = me.sign(&me.departure(head, vec![]));
  assert_eq!(a.store.ingest_statements(&[leaving]).unwrap().kept, 1);
  assert_eq!(a.store.statements().len(), held + 3);
  // Of a log's routes only the newest is kept.
  let space = a.store.space();
  let route = |seq| stitch_space::write::route(space, c.me, c.log, c.device, [seq as u8; 32], seq);
  a.store.ingest_statements(&c.store.statements()).unwrap();
  let before = a.store.statements().len();
  a.store.ingest_statements(&[route(2), route(1)]).unwrap();
  a.store.ingest_statements(&[route(5), route(3)]).unwrap();
  assert_eq!(a.store.statements().len(), before + 1);
  let kept = a.store.view().roster.logs[&(c.me, c.log)].route.clone();
  assert_eq!(kept.map(|r| r.seq), Some(5));
  let _ = &mut b;
}

#[test]
fn when_the_space_is_full_the_heaviest_are_stopped_first() {
  let mut a = founder();
  let mut b = admitted(&mut a, 1, Caps::default());
  let small = Caps {
    space_total: 64 << 10,
    ..Caps::default()
  };
  let mut c = admitted(&mut a, 2, small);
  let big = "y".repeat(2048);
  let flood: Vec<RecordHash> = (0..40).map(|i| b.post(&format!("{i} {big}"))).collect();
  let plan = give(&b.store, &mut c.store, &plenty());
  assert!(plan.full);
  let fetched = |n: &Node, hs: &[RecordHash]| {
    let here = |h: &&RecordHash| matches!(n.store.read(h).unwrap(), Some(Reading::Here(_)));
    hs.iter().filter(here).count()
  };
  let of_b = fetched(&c, &flood);
  assert!((20..40).contains(&of_b), "{of_b}");
  // The space is full, and B holds far more than a third of it: nothing
  // more of B's; A, below an equal share, is still heard.
  let more = b.post(&format!("more {big}"));
  let quiet: Vec<RecordHash> = (0..3).map(|i| a.post(&format!("a{i} {big}"))).collect();
  give(&b.store, &mut c.store, &plenty());
  give(&a.store, &mut c.store, &plenty());
  assert_eq!(fetched(&c, &quiet), 3);
  assert_eq!(fetched(&c, &[more]), 0);
  assert_eq!(fetched(&c, &flood), of_b);
  assert!(c.store.total() > small.space_total && c.store.total() < 2 * small.space_total);
}

#[test]
fn what_a_removal_cuts_off_is_not_offered_and_goes_after_thirty_days() {
  let mut a = founder();
  let mut b = admitted(&mut a, 1, Caps::default());
  let mut c = admitted(&mut a, 2, Caps::default());
  let kept = b.post("b: within the pins");
  give(&b.store, &mut a.store, &plenty());
  let s = a.signer();
  let removal = s.sign(&s.removal(a.head(), b.me, a.store.view().pins(&b.me)));
  a.store.ingest_statements(&[removal]).unwrap();
  // B goes on, on that log and on one the removal does not name.
  let late = b.post("b: past the pin");
  let second = LogId([0x44; 16]);
  let me = b.signer();
  let d = me.sign(&me.delegation(second, key(14).public()));
  b.store.ingest_statements(&[d]).unwrap();
  let p = b.payload(&Post::text("b: from a log nobody named"));
  let unseen = b.store.write(b.me, second, kind::POST, &p, &[]).unwrap();
  b.store.seal(b.me, second, key(14)).unwrap();
  give(&b.store, &mut c.store, &plenty());
  assert_eq!(text_of(&c.store, &late).as_deref(), Some("b: past the pin"));
  give(&a.store, &mut c.store, &plenty());
  let v = c.store.view();
  assert!(v.records.contains_key(&kept) && !v.records.contains_key(&late));
  // Not offered: the log of which nothing stays, at all; of the other,
  // the headers above the pin only as the proof of what is within it,
  // and no payload.
  let offered = c.store.checkpoints();
  assert!(offered.iter().all(|k| k.log != second));
  assert!(offered.iter().any(|k| k.log == b.log && k.head == late));
  assert!(c.store.headers_from(b.me, second, unseen, 8).is_empty());
  assert_eq!(c.store.headers_from(b.me, b.log, late, 8).len(), 2);
  assert_eq!(c.store.payload_for_peer(&late).unwrap(), None);
  // A newcomer given that still gets what is within the pins, proven.
  let mut d = admitted(&mut a, 3, Caps::default());
  give(&c.store, &mut d.store, &plenty());
  assert_eq!(
    text_of(&d.store, &kept).as_deref(),
    Some("b: within the pins")
  );
  assert_eq!(d.store.read(&late).unwrap(), None);

  // Kept thirty days from when it was first found cut off, then dropped.
  let day = 24 * 3600;
  assert!(has_file(c.dir.path(), "payloads", &late.0));
  let first = c.store.purge(1_000).unwrap();
  assert_eq!((first.marked, first.payloads, first.headers), (2, 0, 0));
  let early = c.store.purge(1_000 + 30 * day - 1).unwrap();
  assert_eq!(early, stitch_space::store::Purged::default());
  let done = c.store.purge(1_000 + 30 * day).unwrap();
  assert_eq!((done.marked, done.payloads, done.headers), (0, 2, 1));
  assert!(!has_file(c.dir.path(), "payloads", &late.0));
  assert!(!has_file(c.dir.path(), "payloads", &unseen.0));
  assert!(has_file(c.dir.path(), "payloads", &kept.0));
  let v = c.store.view().clone();
  assert!(v.records.contains_key(&kept));
  assert!(!v.refused.contains_key(&unseen) && v.refused.contains_key(&late));
  c.reopen();
  assert!(*c.store.view() == v);
  // And it is not fetched again.
  let again = b.store.checkpoints().into_iter().find(|k| k.log == second);
  assert!(matches!(
    c.store.ingest_checkpoint(&again.unwrap()),
    Err(Error::Refused(_))
  ));
  assert!(c.store.plan(&plenty()).payloads.is_empty());
}

#[test]
fn an_act_is_drafted_shown_and_then_published_as_it_was_drafted() {
  let mut a = founder();
  let post = a.post("to be withdrawn");
  // What an approval is asked for: the exact header, whose hash covers
  // the kind and the target.
  let drafted = a
    .store
    .draft_act(a.me, a.log, kind::WITHDRAW, post)
    .unwrap();
  assert_eq!(drafted.header.target, Some(post));
  assert_eq!(drafted.header.kind, kind::WITHDRAW);
  assert_eq!(stitch_space::record_hash(&drafted.bytes), drafted.hash);
  assert!(a.store.view().marks[&post].content == Content::Shown);
  // Not what was drafted: another target under the same approval.
  let mut other = drafted.clone();
  other.header.target = Some(RecordHash([9; 32]));
  assert!(matches!(
    a.store.publish(&other, None, &[]),
    Err(Error::Refused(_))
  ));
  let hash = a.store.publish(&drafted, None, &[]).unwrap();
  assert_eq!(hash, drafted.hash);
  a.seal();
  assert!(matches!(
    a.store.view().marks[&post].content,
    Content::Withdrawn { .. }
  ));
  // The log moved: an old draft is not written.
  let stale = a
    .store
    .draft_act(a.me, a.log, kind::DESIGNATE, post)
    .unwrap();
  a.post("meanwhile");
  assert!(matches!(
    a.store.publish(&stale, None, &[]),
    Err(Error::Refused(_))
  ));
  // A contribution: the draft names its payload, and only that is written.
  let p = a.payload(&Post::text("drafted"));
  let d = a.store.draft(a.me, a.log, kind::POST, &p).unwrap();
  let wrong = a.payload(&Post::text("something else"));
  assert!(a.store.publish(&d, Some(&wrong), &[]).is_err());
  assert!(a.store.publish(&d, None, &[]).is_err());
  assert_eq!(a.store.publish(&d, Some(&p), &[]).unwrap(), d.hash);
  a.seal();
  assert_eq!(text_of(&a.store, &d.hash).as_deref(), Some("drafted"));
}

/// A copy of a store's index as it is on disk now (the store closed).
fn index_files(dir: &Path) -> Vec<(std::path::PathBuf, Vec<u8>)> {
  ["index.sqlite", "index.sqlite-wal", "index.sqlite-shm"]
    .iter()
    .map(|n| dir.join(n))
    .filter(|p| p.exists())
    .map(|p| (p.clone(), std::fs::read(&p).unwrap()))
    .collect()
}

fn put_back(dir: &Path, files: &[(std::path::PathBuf, Vec<u8>)]) {
  for n in ["index.sqlite", "index.sqlite-wal", "index.sqlite-shm"] {
    let _ = std::fs::remove_file(dir.join(n));
  }
  for (p, bytes) in files {
    std::fs::write(p, bytes).unwrap();
  }
}

#[test]
fn the_index_is_kept_and_an_opening_makes_nothing_again() {
  let mut a = founder();
  let mut b = admitted(&mut a, 1, Caps::default());
  let first = b.post("kept in the index");
  let hide = b.post("to be hidden");
  b.act(kind::WITHDRAW, hide);
  give(&b.store, &mut a.store, &plenty());
  let v = a.store.view().clone();
  let work = a.store.work();
  assert!(work.entries > 0);
  // Opened again: nothing rebuilt, nothing judged, no signature verified.
  a.reopen();
  let o = a.store.opened();
  assert_eq!((o.rebuilt, o.repaired, o.verified), (false, 0, 0));
  assert_eq!(a.store.work(), stitch_space::engine::Work::default());
  assert!(*a.store.view() == v && a.store.audit().unwrap());
  assert_eq!(a.store.search("kept index", 5).unwrap(), [first]);
  assert!(a.store.search("hidden", 5).unwrap().is_empty());
  // And it goes on from there, one entry at a time.
  let next = b.post("after the opening");
  give(&b.store, &mut a.store, &plenty());
  let work = a.store.work();
  assert!(work.logs_whole == 0 && work.entries <= 4, "{work:?}");
  assert_eq!(a.store.search("opening", 5).unwrap(), [next]);
  // Without its index, or with one of another format: made again, the same.
  let v = a.store.view().clone();
  a.close();
  std::fs::remove_file(a.dir.path().join("index.sqlite")).unwrap();
  a.reopen();
  assert!(a.store.opened().rebuilt);
  assert!(*a.store.view() == v && a.store.audit().unwrap());
  assert_eq!(a.store.search("opening", 5).unwrap(), [next]);
  assert_eq!(a.store.search("kept index", 5).unwrap(), [first]);
  assert!(matches!(
    a.store.read(&hide).unwrap(),
    Some(Reading::Withdrawn { .. })
  ));
  a.reopen();
  assert!(!a.store.opened().rebuilt);
}

#[test]
fn a_crash_between_the_files_and_the_index_is_found_and_repaired() {
  let mut a = founder();
  let mut b = admitted(&mut a, 1, Caps::default());
  b.post("before");
  give(&b.store, &mut a.store, &plenty());
  let dir = a.dir.path().to_owned();
  // The index as it was; then a sync, whose files are written; then the
  // process dies before the index is committed.
  a.close();
  let before = index_files(&dir);
  a.reopen();
  let late = b.post("written, and the index not committed");
  let c = admitted(&mut b, 2, Caps::default());
  let _ = &c;
  b.act(kind::WITHDRAW, late);
  let again = b.post("and one more");
  give(&b.store, &mut a.store, &plenty());
  let mine = a.post("the founder's own, too");
  let v = a.store.view().clone();
  a.close();
  put_back(&dir, &before);
  // (A process that died left the marker of content files written.)
  std::fs::write(dir.join("dirty"), b"").unwrap();
  a.reopen();
  let o = a.store.opened();
  assert!(!o.rebuilt && o.repaired >= 8, "{o:?}");
  assert!(*a.store.view() == v, "what the files hold is what is shown");
  assert!(a.store.audit().unwrap());
  // Review H3a: the payloads written before the index committed are found.
  assert_eq!(text_of(&a.store, &again).as_deref(), Some("and one more"));
  assert_eq!(a.store.search("one more", 5).unwrap(), [again]);
  assert_eq!(
    text_of(&a.store, &mine).as_deref(),
    Some("the founder's own, too")
  );
  assert!(matches!(
    a.store.read(&late).unwrap(),
    Some(Reading::Withdrawn { .. })
  ));
  // The log published here goes on from its tip.
  let next = a.post("after the crash");
  assert_eq!(a.store.record(&next).unwrap().unwrap().0.prev, Some(mine));
  assert!(a.store.audit().unwrap());
  // An index that knows more than the files hold is made again.
  a.close();
  let log = dir
    .join("logs")
    .join(data_encoding::HEXLOWER.encode(&b.me.0))
    .join(data_encoding::HEXLOWER.encode(&b.log.0));
  let pack = std::fs::read(log.join("headers.pack")).unwrap();
  std::fs::write(log.join("headers.pack"), &pack[..pack.len() - 10]).unwrap();
  a.reopen();
  assert!(a.store.opened().rebuilt);
  assert!(a.store.audit().unwrap());
  assert!(a.store.record(&again).unwrap().is_none());
  assert!(a.store.record(&next).unwrap().is_some());
}

#[test]
fn a_sync_is_one_batch_and_says_what_changed() {
  let mut a = founder();
  let mut b = admitted(&mut a, 1, Caps::default());
  let posts: Vec<RecordHash> = (0..30)
    .map(|i| b.post(&format!("post number {i}")))
    .collect();
  let gone = b.act(kind::WITHDRAW, posts[3]);
  let _ = gone;
  let from = &b.store;
  let before = a.store.work();
  // Everything a sync brings, as one batch.
  let ((), changes) = a
    .store
    .batch(|t| {
      t.ingest_statements(&from.statements())?;
      for c in from.checkpoints() {
        t.ingest_checkpoint(&c)?;
      }
      loop {
        let wanted = t.wanted_headers();
        if wanted.is_empty() {
          break;
        }
        for (member, log, hash) in wanted {
          let headers = from.headers_from(member, log, hash, 7);
          t.ingest_headers(member, log, &headers)?;
        }
      }
      for f in t.store()?.plan(&plenty()).payloads {
        if let Some(p) = from.payload_for_peer(&f.record)? {
          t.ingest_payload(f.record, &p)?;
        }
      }
      Ok(())
    })
    .unwrap();
  assert!(a.store.audit().unwrap());
  let after = a.store.work();
  // The headers came in five rounds, newest first, and were judged once.
  assert_eq!(
    after.logs_from_seq + after.logs_whole - before.logs_from_seq - before.logs_whole,
    1
  );
  assert_eq!(after.entries - before.entries, 31);
  // What changed, without comparing views.
  assert!(changes.roster);
  let mut appeared = changes.appeared.clone();
  appeared.sort();
  let mut shown: Vec<RecordHash> = posts.iter().copied().filter(|p| *p != posts[3]).collect();
  shown.sort();
  assert_eq!(appeared, shown);
  assert_eq!(changes.hidden, [posts[3]]);
  assert_eq!(changes.acts.len(), 1);
  assert!(changes.erased.is_empty() && changes.fell.is_empty());
  assert_eq!(a.store.search("number", 100).unwrap().len(), 29);
  assert!(a.store.take_changes().is_empty());
  // A call outside a batch is a batch of its own; its changes wait.
  let s = a.signer();
  let wipe = a.act(kind::ERASE, posts[5]);
  let _ = (s, wipe);
  let changes = a.store.take_changes();
  assert_eq!(changes.erased, [posts[5]]);
  assert!(!has_file(a.dir.path(), "payloads", &posts[5].0));
  // The cheap questions.
  let tips = a.store.tips().unwrap();
  assert_eq!(tips.len(), 2);
  let tip = tips.iter().find(|t| t.member == b.me).unwrap();
  assert_eq!((tip.seq, tip.record), (30, gone));
  assert_eq!(
    a.store.pins(&b.me, false).unwrap(),
    a.store.view().pins(&b.me)
  );
  assert_eq!(
    a.store.pins(&b.me, true).unwrap(),
    a.store.view().own_pins(&b.me)
  );
  let (stand, wait, refused) = a.store.counts().unwrap();
  assert_eq!((stand, wait, refused), (32, 0, 0));
  let (h, marks) = a.store.record(&posts[3]).unwrap().unwrap();
  assert_eq!(h.seq, 3);
  assert!(matches!(marks.content, Content::Withdrawn { .. }));
}

#[test]
fn a_blob_is_streamed_in_and_out() {
  let mut a = founder();
  let mut b = admitted(&mut a, 1, Caps::default());
  let big: Vec<u8> = (0..300_000u32).flat_map(|i| i.to_le_bytes()).collect();
  let (hash, len) = b.store.add_blob_from(&mut big.as_slice()).unwrap();
  assert_eq!(
    (hash, len),
    (*blake3::hash(&big).as_bytes(), big.len() as u64)
  );
  // Not served until a record names it.
  assert!(b.store.open_blob(&hash).unwrap().is_none());
  let mut post = Post::text("with a file");
  post.attachments.push(Attachment {
    name: "big.bin".into(),
    media: "application/octet-stream".into(),
    hash,
    len,
  });
  b.write(&post, &[]);
  b.seal();
  give(&b.store, &mut a.store, &plenty());
  // Over the unasked size: asked for, and streamed from one store's file
  // to the other's.
  assert!(a.store.blob_for_peer(&hash).unwrap().is_none());
  assert_eq!(a.store.wanted_blobs(true).unwrap(), [(hash, len)]);
  let (mut file, n) = b.store.open_blob(&hash).unwrap().unwrap();
  assert_eq!(n, len);
  // Not the blob asked for; a stream cut short; then the blob.
  let wrong = vec![7u8; big.len()];
  assert!(
    a.store
      .ingest_blob_from(&hash, &mut wrong.as_slice(), true)
      .is_err()
  );
  assert!(
    a.store
      .ingest_blob_from(&hash, &mut &big[..1000], true)
      .is_err()
  );
  assert!(a.store.ingest_blob_from(&hash, &mut file, true).unwrap());
  assert!(
    !a.store
      .ingest_blob_from(&hash, &mut big.as_slice(), true)
      .unwrap()
  );
  assert_eq!(a.store.blob_for_peer(&hash).unwrap().unwrap(), big);
  assert_eq!(
    std::fs::read_dir(a.dir.path().join("blobs"))
      .unwrap()
      .count(),
    1
  );
}

#[test]
fn an_entry_appended_and_not_sealed_is_found_by_its_payload() {
  let mut ada = founder();
  let p = ada.payload(&Post::text("appended, then the node stopped"));
  let reference = p.reference();
  assert_eq!(
    ada.store.own_entry(ada.me, ada.log, &reference).unwrap(),
    None
  );
  let h = ada
    .store
    .write(ada.me, ada.log, kind::POST, &p, &[])
    .unwrap();
  ada.reopen();
  assert!(!ada.store.view().records.contains_key(&h));
  assert_eq!(
    ada.store.own_entry(ada.me, ada.log, &reference).unwrap(),
    Some(h)
  );
  ada.seal();
  assert!(ada.store.view().records.contains_key(&h));
  assert_eq!(
    ada.store.own_entry(ada.me, ada.log, &reference).unwrap(),
    Some(h)
  );
}

// ---- review, group 1 ------------------------------------------------------

fn header_of(store: &Store, n: &Node, hash: RecordHash) -> Header {
  let bytes = store.headers_from(n.me, n.log, hash, 1);
  Header::decode(&bytes[0]).unwrap()
}

/// Review H2: `prev` may name an entry of another log. A checkpoint over
/// an entry that leads back to this log through one covers nothing past
/// it, so the checkpoint of what is past it is not let go.
#[test]
fn a_checkpoint_supersedes_only_within_its_log() {
  let mut a = founder();
  // The log is of two devices: the second's checkpoint is how the
  // headers below come to be held before the first's arrives.
  let s = a.signer();
  let second = key(12);
  let d = s.sign(&s.delegation(a.log, second.public()));
  a.store.ingest_statements(&[d]).unwrap();
  let p = a.post("the first entry");
  let at = header_of(&a.store, &a, p);
  // Q, of another log, whose `prev` is P; N, of this log, whose `prev` is Q.
  let mut q = at.clone();
  q.log = LogId([0x77; 16]);
  q.seq = 1;
  q.prev = Some(p);
  let q_bytes = q.encode();
  let mut n = at.clone();
  n.seq = 2;
  n.prev = Some(record_hash(&q_bytes));
  let n_bytes = n.encode();
  let n_hash = record_hash(&n_bytes);
  let by_second = Checkpoint::sign(second, n_hash, &n);
  let by_first = Checkpoint::sign(a.device, n_hash, &n);
  assert!(a.store.ingest_checkpoint(&by_second).unwrap());
  let taken = a
    .store
    .ingest_headers(a.me, a.log, &[n_bytes, q_bytes])
    .unwrap();
  assert_eq!(taken, 2);
  assert!(a.store.ingest_checkpoint(&by_first).unwrap());
  assert!(a.store.record(&p).unwrap().is_some());
  assert!(
    a.store.audit().unwrap(),
    "a checkpoint still needed was let go"
  );
  a.reopen();
  assert!(a.store.record(&p).unwrap().is_some());
  assert!(a.store.audit().unwrap());
}

/// Review H2: a device's checkpoint that is not its head's (another seq)
/// proves nothing; it neither keeps the head's true checkpoint out nor
/// one of an entry below it.
#[test]
fn a_checkpoint_that_is_not_its_head_s_supersedes_nothing() {
  let mut a = founder();
  let p0 = a.post("zero");
  let c0 = a.store.checkpoints().remove(0);
  let p1 = a.post("one");
  let c1 = a.store.checkpoints().remove(0);
  assert_eq!((c0.head, c1.head), (p0, p1));
  let lie = |c: &Checkpoint| {
    let mut body = c.body();
    body.seq += 7;
    Checkpoint::sign_body(a.device, &body)
  };
  let headers = a.store.headers_from(a.me, a.log, p1, 8);
  // The same head: the lie first, then the truth.
  let mut b = admitted(&mut a, 1, Caps::default());
  // (`admitted` gave it everything: a store of its own, from nothing.)
  let dir = TempDir::new().unwrap();
  let mut m = Store::join(dir.path(), a.store.space(), Caps::default()).unwrap();
  m.ingest_statements(&a.store.statements()).unwrap();
  assert!(m.ingest_checkpoint(&lie(&c1)).unwrap());
  assert_eq!(m.ingest_headers(a.me, a.log, &headers).unwrap(), 2);
  assert!(m.record(&p1).unwrap().is_none());
  assert!(m.ingest_checkpoint(&c1).unwrap(), "kept out by a lie");
  assert!(m.record(&p1).unwrap().is_some() && m.record(&p0).unwrap().is_some());
  assert!(m.audit().unwrap());
  // A lie over the head, then the truth over the entry below it.
  let dir = TempDir::new().unwrap();
  let mut m = Store::join(dir.path(), a.store.space(), Caps::default()).unwrap();
  m.ingest_statements(&a.store.statements()).unwrap();
  assert!(m.ingest_checkpoint(&lie(&c1)).unwrap());
  assert_eq!(m.ingest_headers(a.me, a.log, &headers).unwrap(), 2);
  assert!(
    m.ingest_checkpoint(&c0).unwrap(),
    "kept out by a lie above it"
  );
  assert!(m.record(&p0).unwrap().is_some());
  assert!(m.record(&p1).unwrap().is_none());
  assert!(m.audit().unwrap());
  let v = m.view().clone();
  drop(m);
  let m = Store::open(dir.path(), Caps::default()).unwrap();
  assert!(*m.view() == v);
  let _ = &mut b;
}

/// Review L3: a space's act with both a target and a payload (a
/// designation that says why) is drafted, published and fetched.
#[test]
fn an_act_with_a_target_and_a_payload_is_drafted_and_carried() {
  let mut a = founder();
  let post = a.post("what is designated");
  let why = a.payload(&Post::text("the decision of the week"));
  let d = a
    .store
    .draft_act_with(a.me, a.log, kind::DESIGNATE, post, &why)
    .unwrap();
  assert_eq!(d.header.target, Some(post));
  assert_eq!(d.header.payload, why.reference());
  assert!(a.store.publish(&d, None, &[]).is_err());
  let act = a.store.publish(&d, Some(&why), &[]).unwrap();
  a.seal();
  assert_eq!(a.store.payload_of(&act).unwrap(), Some(why.clone()));
  // The three acts that carry no payload take none.
  assert!(
    a.store
      .draft_act_with(a.me, a.log, kind::WITHDRAW, post, &why)
      .is_err()
  );
  let b = admitted(&mut a, 1, Caps::default());
  assert_eq!(b.store.payload_of(&act).unwrap(), Some(why));
  assert!(b.store.audit().unwrap());
}

// ---- review, group 2 ------------------------------------------------------

fn pack_of(n: &Node, of: &Node, name: &str) -> std::path::PathBuf {
  n.dir
    .path()
    .join("logs")
    .join(data_encoding::HEXLOWER.encode(&of.me.0))
    .join(data_encoding::HEXLOWER.encode(&of.log.0))
    .join(name)
}

/// Review H3d: a pack whose tail a power failure filled with zeros. The
/// zeros are no headers: the tail is cut off.
#[test]
fn a_zero_filled_tail_of_a_pack_is_cut_off() {
  let mut a = founder();
  let mut b = admitted(&mut a, 1, Caps::default());
  b.post("from a peer");
  give(&b.store, &mut a.store, &plenty());
  a.post("my own");
  let counts = a.store.counts().unwrap();
  a.close();
  let packs = [pack_of(&a, &b, "headers.pack"), pack_of(&a, &a, "own.pack")];
  let lens: Vec<u64> = packs
    .iter()
    .map(|p| std::fs::metadata(p).unwrap().len())
    .collect();
  for p in &packs {
    let mut bytes = std::fs::read(p).unwrap();
    bytes.extend_from_slice(&[0u8; 64]);
    std::fs::write(p, bytes).unwrap();
  }
  a.reopen();
  let o = a.store.opened();
  assert_eq!((o.rebuilt, o.repaired), (false, 0), "zeros read as headers");
  assert_eq!(a.store.counts().unwrap(), counts);
  assert!(a.store.audit().unwrap());
  for (p, len) in packs.iter().zip(lens) {
    assert_eq!(std::fs::metadata(p).unwrap().len(), len, "not cut off");
  }
  // And the log published here goes on.
  a.post("after");
  assert!(a.store.audit().unwrap());
}

/// The statements, checkpoints and headers of `from`, as one batch.
fn sync(from: &Store) -> impl Fn(&mut stitch_space::Batch<'_>) -> Result<(), Error> + '_ {
  move |t| {
    t.ingest_statements(&from.statements())?;
    for k in from.checkpoints() {
      let _ = t.ingest_checkpoint(&k);
    }
    for (member, log, hash) in t.wanted_headers() {
      let headers = from.headers_from(member, log, hash, 64);
      t.ingest_headers(member, log, &headers)?;
    }
    Ok(())
  }
}

/// Review H3b: a batch whose commit fails. No file the index knows is
/// gone, what is in memory is what the disk holds, and the store goes on.
#[test]
fn a_batch_that_cannot_commit_leaves_the_store_as_the_disk_is() {
  let mut a = founder();
  let mut b = admitted(&mut a, 1, Caps::default());
  let mut c = admitted(&mut a, 2, Caps::default());
  let post = b.post("to be erased");
  let stays = b.post("stays");
  give(&b.store, &mut a.store, &plenty());
  give(&a.store, &mut c.store, &plenty());
  assert!(has_file(c.dir.path(), "payloads", &post.0));
  let before = c.store.view().clone();
  // An erasure, and a removal: both reach C in a batch that fails, and
  // so does the opening that follows it.
  a.act(kind::ERASE, post);
  let s = a.signer();
  let removal = s.sign(&s.removal(a.head(), b.me, a.store.view().pins(&b.me)));
  a.store.ingest_statements(&[removal]).unwrap();
  c.store.fail_commits(1);
  assert!(c.store.batch(sync(&a.store)).is_err());
  // Nothing was deleted before the commit that did not happen.
  assert!(
    has_file(c.dir.path(), "payloads", &post.0),
    "deleted, and the index rolled back"
  );
  assert!(*c.store.view() == before, "memory ahead of the index");
  assert_eq!(c.store.roster().members[&b.me].status, Status::Member);
  assert!(c.store.audit().is_ok());
  // It goes on: the same batch again is taken, and says what it changed.
  let (_, changes) = c.store.batch(sync(&a.store)).unwrap();
  assert_eq!(changes.erased, vec![post]);
  assert_eq!(c.store.roster().members[&b.me].status, Status::Removed);
  assert!(matches!(
    c.store.read(&post).unwrap(),
    Some(Reading::Erased { .. })
  ));
  assert!(!has_file(c.dir.path(), "payloads", &post.0));
  assert!(c.store.record(&stays).unwrap().is_some());
  assert!(c.store.audit().unwrap());
  let next = a.post("after the removal");
  c.store.fail_commits(1);
  assert!(c.store.batch(sync(&a.store)).is_err());
  assert!(c.store.record(&next).unwrap().is_none());
  c.store.batch(sync(&a.store)).unwrap();
  assert!(c.store.record(&next).unwrap().is_some());
  assert!(c.store.audit().unwrap());
  let v = c.store.view().clone();
  c.reopen();
  assert!(*c.store.view() == v);
}

/// Review H3b: a panic inside a batch leaves no open transaction and
/// nothing half taken.
#[test]
fn a_panic_inside_a_batch_is_rolled_back() {
  let mut a = founder();
  let mut b = admitted(&mut a, 1, Caps::default());
  let post = b.post("given, and then a panic");
  let from = &b.store;
  let died = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
    a.store
      .batch(|t| -> Result<(), Error> {
        t.ingest_statements(&from.statements())?;
        for k in from.checkpoints() {
          let _ = t.ingest_checkpoint(&k);
        }
        panic!("the caller's own bug");
      })
      .map(drop)
  }));
  assert!(died.is_err());
  assert!(a.store.audit().unwrap());
  give(&b.store, &mut a.store, &plenty());
  assert_eq!(
    text_of(&a.store, &post).as_deref(),
    Some("given, and then a panic")
  );
}

/// Review H3c: a lock another connection holds is an error after the
/// timeout, never a reason to delete the index; an index that is no
/// database is made again.
#[test]
fn a_busy_index_is_an_error_and_a_corrupt_one_is_made_again() {
  let mut a = founder();
  let post = a.post("kept");
  a.close();
  let path = a.dir.path().join("index.sqlite");
  let before = std::fs::read(&path).unwrap();
  {
    let other = rusqlite::Connection::open(&path).unwrap();
    other
      .execute_batch("PRAGMA locking_mode = EXCLUSIVE; BEGIN EXCLUSIVE;")
      .unwrap();
    let opened = Store::open_with(a.dir.path(), Caps::default(), local());
    assert!(matches!(opened, Err(Error::Index(_))), "not said");
    other.execute_batch("ROLLBACK").unwrap();
  }
  assert_eq!(
    std::fs::read(&path).unwrap(),
    before,
    "the index was deleted"
  );
  a.reopen();
  assert!(!a.store.opened().rebuilt);
  a.close();
  std::fs::write(
    &path,
    b"this is no database, and is long enough to be read as one",
  )
  .unwrap();
  for suffix in ["-wal", "-shm"] {
    let _ = std::fs::remove_file(a.dir.path().join(format!("index.sqlite{suffix}")));
  }
  a.reopen();
  assert!(a.store.opened().rebuilt);
  assert_eq!(text_of(&a.store, &post).as_deref(), Some("kept"));
}

/// Review C2: what the store remembers of signatures verified is keyed
/// with the node's secret. Whoever writes the directory without it makes
/// nothing count as signed.
#[test]
fn a_forged_check_in_the_directory_makes_nothing_count() {
  use stitch_space::statement::{DOMAIN, signed_bytes};
  let mut a = founder();
  a.post("something");
  // With the secret: nothing is verified twice. Without, or with
  // another: everything is, and the store is the same.
  let v = a.store.view().clone();
  a.reopen();
  assert_eq!(a.store.opened().verified, 0);
  a.close();
  let plain = Store::open(a.dir.path(), Caps::default()).unwrap();
  assert!(plain.opened().verified > 0 && *plain.view() == v);
  drop(plain);
  let other = Local {
    secret: Some([1; 32]),
    index: None,
  };
  let wrong = Store::open_with(a.dir.path(), Caps::default(), other.clone()).unwrap();
  assert!(wrong.opened().verified > 0 && *wrong.view() == v);
  drop(wrong);
  // The forger: an admission of their own key "by the founder", signed
  // by nobody who may, in a file of the statements; and rows in the
  // index that say its signature was verified.
  let forger = key(5);
  let s = a.signer();
  let head = *v.roster.heads.iter().next().unwrap();
  let body = s.admission(head, forger.public(), "mallory", 1, true);
  let mut forged = Signed::sign(forger, &body);
  forged.signer = Some(a.key.key_id());
  let sig = forged.sig.clone().unwrap();
  let check = stitch_space::Cache::key_of(
    a.key.public(),
    DOMAIN,
    &signed_bytes(forged.kind, &a.key.key_id(), &forged.body),
    &sig,
  );
  let name = data_encoding::HEXLOWER.encode(&forged.hash().0);
  let file = postcard_vec(&[forged.clone()]);
  std::fs::write(a.dir.path().join("statements").join(&name), file).unwrap();
  let db = rusqlite::Connection::open(a.dir.path().join("index.sqlite")).unwrap();
  // As this build keeps them, with the word of a secret that is not the
  // node's; and as the build before kept them.
  let _ = other;
  db.execute(
    "INSERT OR REPLACE INTO verified (key, mac) VALUES (?1, ?2)",
    rusqlite::params![check, [0u8; 32]],
  )
  .unwrap();
  drop(db);
  let me = MemberId::derive(&a.store.space(), forger.public());
  for l in [local(), Local::default()] {
    let opened = Store::open_with(a.dir.path(), Caps::default(), l).unwrap();
    assert!(
      !opened.roster().members.contains_key(&me),
      "a forged admission counts"
    );
    assert!(opened.view().records == v.records);
    assert_eq!(opened.roster().members, v.roster.members);
  }
  // The index kept elsewhere: the directory holds no index at all.
  let aside = TempDir::new().unwrap();
  let l = Local {
    secret: Some([0x5e; 32]),
    index: Some(aside.path().to_owned()),
  };
  let opened = Store::open_with(a.dir.path(), Caps::default(), l.clone()).unwrap();
  assert!(opened.opened().rebuilt && opened.view().records == v.records);
  drop(opened);
  std::fs::remove_file(a.dir.path().join("index.sqlite")).unwrap();
  let opened = Store::open_with(a.dir.path(), Caps::default(), l).unwrap();
  assert!(!opened.opened().rebuilt && opened.view().records == v.records);
  assert!(!opened.roster().members.contains_key(&me));
  assert!(aside.path().join("index.sqlite").exists());
  assert!(!a.dir.path().join("index.sqlite").exists());
}

/// What a statements file holds: the signatures seen of one statement.
fn postcard_vec(variants: &[Signed]) -> Vec<u8> {
  // (The crate's own encoding: a sequence of `Signed`.)
  let mut out = vec![variants.len() as u8];
  for v in variants {
    out.extend_from_slice(&v.to_bytes());
  }
  out
}

/// Review M1, M2: a batch whose closure fails after taking something
/// still says what that changed; a payload that comes after its header
/// is said.
#[test]
fn what_a_failed_closure_took_and_a_late_payload_are_said() {
  let mut a = founder();
  let mut b = admitted(&mut a, 1, Caps::default());
  let post = b.post("header first");
  let from = &b.store;
  let out = a.store.batch(|t| -> Result<(), Error> {
    t.ingest_statements(&from.statements())?;
    for k in from.checkpoints() {
      let _ = t.ingest_checkpoint(&k);
    }
    for (member, log, hash) in t.wanted_headers() {
      let headers = from.headers_from(member, log, hash, 64);
      t.ingest_headers(member, log, &headers)?;
    }
    Err(Error::Refused("the peer went away".into()))
  });
  assert!(out.is_err());
  assert!(
    a.store.record(&post).unwrap().is_some(),
    "kept all the same"
  );
  let changes = a.store.take_changes();
  assert_eq!(changes.appeared, vec![post], "and what it changed is lost");
  assert!(a.store.take_changes().is_empty());
  // The payload, later.
  let p = from.payload_for_peer(&post).unwrap().unwrap();
  let (_, changes) = a.store.batch(|t| t.ingest_payload(post, &p)).unwrap();
  assert_eq!(changes.arrived, vec![post]);
  assert!(changes.appeared.is_empty());
  a.store.take_changes();
  let again = b.post("one more");
  give(&b.store, &mut a.store, &plenty());
  let _ = again;
}

/// Review M5: a log no longer cut off (the pins were widened) loses its
/// mark, so that what is cut off later is kept its thirty days.
#[test]
fn a_purge_forgets_the_time_of_a_log_no_longer_cut_off() {
  let mut a = founder();
  let mut b = admitted(&mut a, 1, Caps::default());
  b.post("within the pins");
  give(&b.store, &mut a.store, &plenty());
  let s = a.signer();
  let head = a.head();
  let removal = s.sign(&s.removal(head, b.me, a.store.view().pins(&b.me)));
  a.store.ingest_statements(&[removal]).unwrap();
  let late = b.post("past the pin");
  give(&b.store, &mut a.store, &plenty());
  assert!(a.store.record(&late).unwrap().is_none());
  let mark = pack_of(&a, &b, "cut-since");
  assert_eq!(a.store.purge(1_000).unwrap().marked, 1);
  assert!(mark.exists());
  // A later roster entry states the pins anew, wider.
  let mut entry = s.authority(&[head], vec![s.admin()]);
  entry.pin_resolutions = vec![(b.me, vec![(b.log, late)])];
  a.store.ingest_statements(&[s.sign(&entry)]).unwrap();
  assert!(a.store.record(&late).unwrap().is_some());
  let done = a.store.purge(2_000).unwrap();
  assert_eq!((done.marked, done.cleared), (0, 1));
  assert!(!mark.exists(), "the mark stays");
  assert!(a.store.audit().unwrap());
}

// ---- review, group 3 ------------------------------------------------------

/// Review H4a: a route grants nothing. The newest of a log is kept with
/// nothing evaluated or judged again, a log's route changes only so many
/// times until the caller says more may, and nobody who was removed has
/// one taken.
#[test]
fn a_route_costs_a_signature_and_no_more() {
  use stitch_space::statement::Kind;
  use stitch_space::write::route;
  let mut a = founder();
  let mut b = admitted(&mut a, 1, Caps::default());
  b.post("something");
  give(&b.store, &mut a.store, &plenty());
  let space = a.store.space();
  let at = |seq: u64| route(space, b.me, b.log, b.device, [seq as u8; 32], seq);
  let routes = |s: &Store| {
    let all = s.statements();
    all
      .into_iter()
      .filter(|x| x.kind() == Some(Kind::Route))
      .count()
  };
  let work = a.store.work();
  let took = a.store.ingest_statements(&[at(1)]).unwrap();
  assert_eq!((took.kept, took.dropped), (1, 0));
  assert_eq!(
    a.store.roster().logs[&(b.me, b.log)]
      .route
      .as_ref()
      .unwrap()
      .seq,
    1
  );
  assert_eq!(a.store.work(), work, "the engine was applied for a route");
  assert!(a.store.take_changes().roster);
  // A batch of them: the newest alone is looked at. Then one at a time:
  // so many, and no more.
  let batch: Vec<Signed> = (2..40).map(at).collect();
  let took = a.store.ingest_statements(&batch).unwrap();
  assert_eq!((took.kept, took.dropped), (1, 37));
  let mut kept = 2;
  for seq in 40..60 {
    kept += a.store.ingest_statements(&[at(seq)]).unwrap().kept;
  }
  assert_eq!(
    kept,
    Store::ROUTE_CHANGES as usize,
    "every newer one was taken"
  );
  assert_eq!(routes(&a.store), 1, "the old ones are kept");
  // Not one signed by another's device, nor an older one.
  a.store.refill_routes();
  let forged = route(space, b.me, b.log, key(13), [9; 32], 1_000);
  let took = a.store.ingest_statements(&[forged, at(3)]).unwrap();
  assert_eq!((took.kept, took.rejected.len()), (0, 1));
  assert!(a.store.audit().unwrap());
  let roster = a.store.roster().clone();
  a.reopen();
  assert!(*a.store.roster() == roster);
  // Removed: no route is taken, and the one held goes.
  let s = a.signer();
  let removal = s.sign(&s.removal(a.head(), b.me, a.store.view().pins(&b.me)));
  a.store.ingest_statements(&[removal]).unwrap();
  assert_eq!(routes(&a.store), 0);
  let took = a.store.ingest_statements(&[at(2_000)]).unwrap();
  assert_eq!((took.kept, took.rejected.len()), (0, 1));
  assert_eq!(routes(&a.store), 0);
  assert!(a.store.roster().logs[&(b.me, b.log)].route.is_none());
  assert!(a.store.audit().unwrap());
}

/// Review M3, M4, M6: a plan of some is the head of the plan of all;
/// statements are paged; a post names so many files and no more.
#[test]
fn what_is_asked_for_in_part_is_part_of_the_whole() {
  let mut a = founder();
  let mut b = admitted(&mut a, 1, Caps::default());
  let mut c = admitted(&mut a, 2, Caps::default());
  for i in 0..9 {
    b.post(&format!("b {i}"));
    c.post(&format!("c {i}"));
  }
  // A takes their headers, and no payload yet.
  for from in [&b.store, &c.store] {
    a.store.batch(sync(from)).unwrap();
  }
  a.store.set_backlog(&[(b.me, b.log, 4)]).unwrap();
  let all = a.store.plan(&plenty());
  assert_eq!(all.payloads.len(), 18);
  for most in [0, 1, 2, 5, 17, 18, 40] {
    let some = a.store.plan_some(&plenty(), most);
    assert_eq!(some.payloads, all.payloads[..most.min(18)], "{most}");
  }
  // Statements, page by page.
  let mut paged = Vec::new();
  let mut after = None;
  loop {
    let (page, last) = a.store.statements_after(after, 2);
    paged.extend(page);
    if last.is_none() {
      break;
    }
    after = last;
  }
  assert_eq!(paged, a.store.statements());
  let hashes = a.store.statement_hashes();
  assert_eq!(a.store.statements_of(&hashes), a.store.statements());
  assert_eq!(a.store.statements_of(&hashes[..1]).len(), 1);
  // Blobs wanted, a page at a time.
  let mut post = Post::text("with files");
  let files: Vec<Vec<u8>> = (0..5u8).map(|i| vec![i; 100]).collect();
  for f in &files {
    post.attachments.push(Attachment {
      name: "f".into(),
      media: "application/octet-stream".into(),
      hash: *blake3::hash(f).as_bytes(),
      len: f.len() as u64,
    });
  }
  let refs: Vec<&[u8]> = files.iter().map(|f| &f[..]).collect();
  let with = b.write(&post, &refs);
  b.seal();
  a.store.batch(sync(&b.store)).unwrap();
  let p = b.store.payload_for_peer(&with).unwrap().unwrap();
  a.store.ingest_payload(with, &p).unwrap();
  let wanted = a.store.wanted_blobs(false).unwrap();
  assert_eq!(wanted.len(), 5);
  let first = a.store.wanted_blobs_some(false, None, 2).unwrap();
  assert_eq!(first, wanted[..2]);
  let next = a
    .store
    .wanted_blobs_some(false, Some(first[1].0), 10)
    .unwrap();
  assert_eq!(next, wanted[2..]);
  // More files than a post may name: not a post.
  let mut many = Post::text("too many");
  many.attachments = vec![Attachment::default(); stitch_space::content::MAX_ATTACHMENTS + 1];
  assert_eq!(Post::decode(&many.encode()), None);
  many.attachments.pop();
  assert!(Post::decode(&many.encode()).is_some());
  assert_eq!(
    a.store.counts().unwrap().0,
    a.store.view().records.len() as u64
  );
}
