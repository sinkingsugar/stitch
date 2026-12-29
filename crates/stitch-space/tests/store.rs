//! The store (docs/spaces/store-authority-airlock.md §1.2, §1.3): stores
//! in one process, exchanging by plain calls as a protocol would carry
//! them, each thing proven before it is kept.

mod common;

use std::path::Path;

use common::{Key, key};
use stitch_space::statement::DeviceReason;
use stitch_space::store::{Error, Plan};
use stitch_space::{
  Allowance, Attachment, Caps, Content, Hash, LogId, MemberId, Payload, Post, Reading, RecordHash,
  Signed, Signer, Status, Store, found, kind,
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
    self.store = Store::open(self.dir.path(), *self.store.caps()).unwrap();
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
  let store = Store::create(dir.path(), &genesis, Caps::default()).unwrap();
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
  let store = Store::join(dir.path(), by.store.space(), caps).unwrap();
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
  bad.sig = key(15).sign("stitch/space-delegation/1", &bad.body);
  let stranger = Signer::new(a.store.space(), key(7), 0);
  let admits = stranger.sign(&stranger.admission(a.head(), key(7).public(), "me", 1, true));
  let r = a
    .store
    .ingest_statements(&[bad.clone(), admits.clone()])
    .unwrap();
  assert_eq!((r.kept, r.rejected.len()), (0, 2));
  assert_eq!(a.store.statements().len(), held);
  let newer = |i: u8| Signed {
    kind: 700,
    body: vec![i; 40],
    sig: key(7).sign("stitch/space-newer/1", &[i]),
    endorsement: None,
  };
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
