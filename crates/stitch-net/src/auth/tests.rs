//! Peer identity v2 on the wire (design §2.6, §4 and §10): two and three
//! scratch nodes over real iroh connections on localhost, without relays.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use iroh::{EndpointAddr, SecretKey};
use stitch_records::{Author, Draft, NodeName, RepoId, kinds};
use stitch_store::{BlobStore, Index, RecordRoot, Role};

use super::*;
use crate::link::{Net, PeerKey};
use crate::node::{BlobPolicy, Discovery, Policy, bind_with};
use crate::trust::{
  Admin, Admission, Authority, DeviceKey, KeyBundle, Reason, Revocation, Route, VERSION,
};
use crate::{Peer, Peers};

const POLICY: Policy = Policy {
  blobs: BlobPolicy::Lazy,
};

fn home_repo() -> RepoId {
  "home".parse().unwrap()
}

/// A fleet: its seed (the only admin), the genesis, the pin.
struct Fleet {
  seed: SecretBundle,
  seed_node: NodeId,
  genesis: Signed,
  pin: FleetPin,
}

impl Fleet {
  fn new() -> Fleet {
    let seed = SecretBundle::generate();
    let seed_node = NodeId::generate();
    let fleet = FleetId::generate();
    let genesis = Signed::sign(
      &seed,
      &Authority {
        version: VERSION,
        fleet,
        parents: vec![],
        admins: vec![Admin {
          node: seed_node,
          bundle: seed.public().clone(),
        }],
        home: Some(home_repo().to_string()),
        reissued: None,
        endorser: None,
        issued_at: 0,
        signer: seed.key_id(),
      },
    );
    let pin = FleetPin::of(&genesis).unwrap();
    Fleet {
      seed,
      seed_node,
      genesis,
      pin,
    }
  }

  /// An entry by the seed after `parent`, listing the seed and `others`.
  fn entry(&self, parent: Hash, others: &[&KeyBundle], at: i64) -> Signed {
    let mut admins = vec![Admin {
      node: self.seed_node,
      bundle: self.seed.public().clone(),
    }];
    admins.extend(others.iter().map(|b| Admin {
      node: NodeId::generate(),
      bundle: (*b).clone(),
    }));
    Signed::sign(
      &self.seed,
      &Authority {
        version: VERSION,
        fleet: self.pin.fleet,
        parents: vec![parent],
        admins,
        home: None,
        reissued: None,
        endorser: None,
        issued_at: at,
        signer: self.seed.key_id(),
      },
    )
  }

  fn admit(&self, who: &Who, seq: u64, authority: Hash) -> Signed {
    Signed::sign(
      &self.seed,
      &Admission {
        version: VERSION,
        fleet: self.pin.fleet,
        node: who.node,
        name: who.name.into(),
        bundle: who.secret.public().clone(),
        seq,
        authority,
        issued_at: 0,
        legacy_endpoint: Some(*who.key.public().as_bytes()),
        signer: self.seed.key_id(),
      },
    )
  }

  fn revoke(&self, who: &Who, through_seq: u64, authority: Hash) -> Signed {
    Signed::sign(
      &self.seed,
      &Revocation {
        version: VERSION,
        fleet: self.pin.fleet,
        node: who.node,
        through_seq,
        authority,
        reason: Reason::Lost,
        issued_at: 0,
        signer: self.seed.key_id(),
      },
    )
  }
}

/// A node's identities: its iroh key, node ID and bundle.
struct Who {
  name: &'static str,
  key: SecretKey,
  node: NodeId,
  secret: SecretBundle,
}

impl Who {
  fn new(name: &'static str) -> Who {
    Who {
      name,
      key: SecretKey::generate(),
      node: NodeId::generate(),
      secret: SecretBundle::generate(),
    }
  }

  /// The same node ID and iroh key, another bundle (a copy of `node.key`
  /// and a claim to the node, without its bundle).
  fn impostor(&self) -> Who {
    Who {
      name: self.name,
      key: self.key.clone(),
      node: self.node,
      secret: SecretBundle::generate(),
    }
  }
}

struct T {
  net: Net,
  key: SecretKey,
}

impl T {
  fn state(&self) -> &Arc<NodeState> {
    self.net.state()
  }

  fn home(&self) -> RecordRoot {
    self.state().home().unwrap()
  }

  fn addr(&self) -> EndpointAddr {
    let port = self
      .net
      .endpoint()
      .bound_sockets()
      .into_iter()
      .find(|a| a.is_ipv4())
      .unwrap()
      .port();
    EndpointAddr::new(self.key.public()).with_ip_addr(([127, 0, 0, 1], port).into())
  }

  fn pooled(&self, key: &PeerKey) -> bool {
    self.state().pool.lock().unwrap().has(key)
  }
}

/// How a test node is made.
#[derive(Default)]
struct Opts<'a> {
  /// The fleet it pinned (none: unpinned, as before v2).
  fleet: Option<&'a Fleet>,
  /// Statements kept in its identity directory.
  statements: Vec<&'a Signed>,
  /// Its local list of v1 peers.
  peers: Vec<&'a Who>,
  /// Only X25519 offered in its TLS.
  classical: bool,
  /// A build before `/2`: it serves only `/1`.
  v1_only: bool,
}

fn write_identity(dir: &Path, who: &Who, fleet: &Fleet, statements: &[&Signed]) {
  let id = dir.join("identity");
  fleet.pin.save(&id.join("fleet.toml")).unwrap();
  std::fs::write(id.join("node-id"), format!("{}\n", who.node)).unwrap();
  std::fs::write(id.join("bundle.key"), who.secret.to_seeds()).unwrap();
  let st = id.join("statements");
  std::fs::create_dir_all(&st).unwrap();
  std::fs::write(
    st.join(fleet.genesis.hash().to_string()),
    fleet.genesis.to_bytes(),
  )
  .unwrap();
  for s in statements {
    std::fs::write(st.join(s.hash().to_string()), s.to_bytes()).unwrap();
  }
}

async fn spawn(d: &Path, who: &Who, o: Opts<'_>) -> T {
  let dir = d.join(who.name);
  let root = RecordRoot::init(&dir.join("home"), home_repo(), Role::Home).unwrap();
  let mut allow = Peers::default();
  for p in &o.peers {
    allow
      .add(Peer {
        name: p.name.into(),
        id: p.key.public().to_string(),
        addrs: vec![],
      })
      .unwrap();
  }
  if let Some(f) = o.fleet {
    write_identity(&dir, who, f, &o.statements);
  }
  let mut state = NodeState::new(
    who.name.parse().unwrap(),
    BTreeMap::from([(root.repo().clone(), root)]),
    Index::open_in_memory().unwrap(),
    BlobStore::open(&dir.join("blobs")).unwrap(),
    allow,
    None,
    POLICY,
  )
  .with_identity(&dir.join("identity"))
  .unwrap();
  state.serves_v2 = !o.v1_only;
  let crypto = if o.classical {
    let mut p = rustls::crypto::ring::default_provider();
    p.kx_groups = vec![rustls::crypto::ring::kx_group::X25519];
    Arc::new(p)
  } else {
    crate::pq::shared_crypto_provider()
  };
  let endpoint = bind_with(who.key.clone(), Discovery::Local, None, crypto)
    .await
    .unwrap();
  T {
    net: Net::spawn(endpoint, Arc::new(state)),
    key: who.key.clone(),
  }
}

fn note(t: &T, text: &str) {
  let name: NodeName = t.state().node.clone();
  t.home()
    .publish(
      &name,
      Draft::new("task", Author::user(name.clone()))
        .unwrap()
        .body(text),
    )
    .unwrap();
}

fn b64(s: &Signed) -> String {
  data_encoding::BASE64.encode(&s.to_bytes())
}

/// Writes a trust record into a node's home workspace.
fn record(t: &T, kind: &str, field: &str, s: &Signed) {
  let name: NodeName = t.state().node.clone();
  t.home()
    .publish(
      &name,
      Draft::new(kind, Author::node(name.clone()))
        .unwrap()
        .field(field, b64(s).as_str())
        .unwrap(),
    )
    .unwrap();
  t.state().forget_trusted();
}

async fn trust_of(t: &T) -> Arc<Trust> {
  let st = t.state().clone();
  tokio::task::spawn_blocking(move || st.trust())
    .await
    .unwrap()
    .unwrap()
}

/// Dials `node` at `to` on `alpn` and authenticates, as `Net` does.
async fn auth_to(from: &T, to: &T, node: NodeId, alpn: &[u8]) -> Result<Authed> {
  let v1 = if alpn == NODE_ALPN_2 {
    crate::ALPN
  } else {
    crate::SCREEN_ALPN
  };
  match from
    .net
    .dial_v2(&to.addr(), node, alpn, v1, Some(Duration::from_secs(10)))
    .await
  {
    Ok(crate::link::Dialed::V2(_, a)) => Ok(a),
    Ok(crate::link::Dialed::V1(_)) => Err(Error::Net("/2 not served".into())),
    Err(AskError::Unreachable(why)) => Err(Error::Net(why)),
    Err(AskError::Failed(e)) => Err(e),
  }
}

use crate::node::AskError;

// --- Fable's condition 1: no pin, no change -----------------------------

/// Two nodes of this build that pinned no fleet: `/1` exactly as before
/// (trust by `peers.toml`, the pool by endpoint), nothing of v2 read or
/// made on disk, and `/2` refused ("no fleet pinned").
#[tokio::test(flavor = "multi_thread")]
async fn unpinned_nodes_speak_v1_exactly_as_before() {
  let dir = tempfile::tempdir().unwrap();
  let d = dir.path();
  let (a, b) = (Who::new("a"), Who::new("b"));
  let ta = spawn(
    d,
    &a,
    Opts {
      peers: vec![&b],
      ..Opts::default()
    },
  )
  .await;
  let tb = spawn(
    d,
    &b,
    Opts {
      peers: vec![&a],
      ..Opts::default()
    },
  )
  .await;
  assert!(ta.state().node_id().is_none() && ta.state().trust().is_none());
  assert!(!d.join("a/identity").exists(), "nothing of v2 is made");
  note(&ta, "from a");
  let r = ta.net.sync_with(tb.addr(), &home_repo()).await.unwrap();
  assert_eq!((r.version, r.sent), (3, 1));
  assert!(ta.pooled(&PeerKey::Endpoint(b.key.public())));
  // b, unpinned, refuses `/2`; a's dial does not even try it (no pin).
  let conn = ta
    .net
    .endpoint()
    .connect(tb.addr(), NODE_ALPN_2)
    .await
    .unwrap();
  let closed = conn.closed().await;
  assert!(
    format!("{closed:?}").contains("no fleet pinned"),
    "{closed:?}"
  );
  // And back, on the connection kept or a new one: still `/1`.
  note(&tb, "from b");
  let r = tb.net.sync_with(ta.addr(), &home_repo()).await.unwrap();
  assert_eq!(r.version, 3);
}

/// A pinned node of this build and a peer of the build before `/2` (it
/// serves `/1` only, as during a rolling update), the peer even admitted
/// in the fleet: they sync both ways on `/1`. So with a node of this
/// build that pinned nothing: it refuses `/2`, and `/1` is used.
#[tokio::test(flavor = "multi_thread")]
async fn a_pinned_node_syncs_with_a_v1_only_peer_and_an_unpinned_one() {
  let dir = tempfile::tempdir().unwrap();
  let d = dir.path();
  let f = Fleet::new();
  let (a, old, unpinned) = (Who::new("a"), Who::new("old"), Who::new("unpinned"));
  let adm_a = f.admit(&a, 1, f.pin.genesis);
  let adm_old = f.admit(&old, 1, f.pin.genesis);
  let adm_un = f.admit(&unpinned, 1, f.pin.genesis);
  let ta = spawn(
    d,
    &a,
    Opts {
      fleet: Some(&f),
      statements: vec![&adm_a, &adm_old, &adm_un],
      peers: vec![&old, &unpinned],
      ..Opts::default()
    },
  )
  .await;
  let told = spawn(
    d,
    &old,
    Opts {
      peers: vec![&a],
      v1_only: true,
      ..Opts::default()
    },
  )
  .await;
  let tun = spawn(
    d,
    &unpinned,
    Opts {
      peers: vec![&a],
      ..Opts::default()
    },
  )
  .await;
  // a knows both as nodes of its fleet, so it tries `/2` first.
  assert_eq!(
    ta.net.peer_key(&old.key.public()).await,
    PeerKey::Node(old.node)
  );
  for (t, who) in [(&told, &old), (&tun, &unpinned)] {
    note(&ta, who.name);
    let r = ta.net.sync_with(t.addr(), &home_repo()).await.unwrap();
    assert_eq!((r.version, r.sent > 0), (3, true), "{}", who.name);
    assert!(ta.pooled(&PeerKey::Endpoint(who.key.public())));
    assert!(!ta.pooled(&PeerKey::Node(who.node)));
    note(t, "back");
    let r = t.net.sync_with(ta.addr(), &home_repo()).await.unwrap();
    assert!(r.sent > 0, "{}", who.name);
  }
}

// --- Fable's condition 3: the shared helper, the pool, the roster -------

/// Two admitted nodes: sync, questions and screen run on `/2` (neither is
/// in the other's `peers.toml`, so `/1` would refuse), the pool keyed by
/// node ID, the group negotiated the hybrid; nodes that share the history
/// carry only their admissions.
#[tokio::test(flavor = "multi_thread")]
async fn admitted_nodes_authenticate_on_node_2_and_screen_2() {
  let dir = tempfile::tempdir().unwrap();
  let d = dir.path();
  let f = Fleet::new();
  let (a, b) = (Who::new("a"), Who::new("b"));
  let h1 = f.entry(f.pin.genesis, &[], 1);
  let adm_a = f.admit(&a, 1, h1.hash());
  let adm_b = f.admit(&b, 1, h1.hash());
  let all = vec![&h1, &adm_a, &adm_b];
  let ta = spawn(
    d,
    &a,
    Opts {
      fleet: Some(&f),
      statements: all.clone(),
      ..Opts::default()
    },
  )
  .await;
  let tb = spawn(
    d,
    &b,
    Opts {
      fleet: Some(&f),
      statements: all.clone(),
      ..Opts::default()
    },
  )
  .await;
  tb.state().set_answerer(Box::new(|peer, q| {
    Box::pin(async move { format!("{peer}:{}", String::from_utf8_lossy(&q)).into_bytes() })
  }));
  tb.state().set_screen_handler(Box::new(|peer, mut s| {
    Box::pin(async move {
      let _ = s.recv_client().await;
      s.send_server(&crate::ScreenServerMsg::Notice { message: peer })
        .await
        .unwrap();
      s.finish().await;
    })
  }));

  note(&ta, "over /2");
  let r = ta.net.sync_with(tb.addr(), &home_repo()).await.unwrap();
  assert_eq!((r.version, r.sent), (3, 1));
  assert!(ta.pooled(&PeerKey::Node(b.node)));
  assert!(!ta.pooled(&PeerKey::Endpoint(b.key.public())));
  for _ in 0..50 {
    if tb.pooled(&PeerKey::Node(a.node)) {
      break;
    }
    tokio::time::sleep(Duration::from_millis(20)).await;
  }
  assert!(tb.pooled(&PeerKey::Node(a.node)));
  let answer = ta.net.ask(tb.addr(), b"hi".to_vec()).await.unwrap();
  assert_eq!(answer, b"a:hi");

  let mut s = ta.net.open_screen(tb.addr()).await.unwrap();
  assert_eq!(s.version(), crate::SCREEN_VERSION_2);
  s.send_client(&crate::ScreenClientMsg::Bye).await.unwrap();
  match s.recv_server().await.unwrap() {
    crate::ScreenServerMsg::Notice { message } => assert_eq!(message, "a"),
    m => panic!("{m:?}"),
  }

  // The group, read off the connection.
  let conn = ta
    .net
    .endpoint()
    .connect(tb.addr(), NODE_ALPN_2)
    .await
    .unwrap();
  assert_eq!(negotiated_group(&conn), Some(REQUIRED_GROUP));
  conn.close(0u32.into(), b"");

  // Head delta: b holds every entry a does, so a carries only its
  // admission, and b likewise.
  let authed = auth_to(&ta, &tb, b.node, NODE_ALPN_2).await.unwrap();
  assert_eq!((authed.carried, authed.pages), (1, 1));
  assert_eq!(authed.name, "b");
}

/// Fable's KEX condition: a dialer offering only X25519 (admitted, with
/// its bundle) is refused on `/2`, node and screen, by the responder's
/// check of the negotiated group; a hybrid dialer reaching a classical
/// responder refuses it itself, before sending anything.
#[tokio::test(flavor = "multi_thread")]
async fn a_classical_dialer_is_refused_on_v2() {
  let dir = tempfile::tempdir().unwrap();
  let d = dir.path();
  let f = Fleet::new();
  let (a, c) = (Who::new("a"), Who::new("c"));
  let adm_a = f.admit(&a, 1, f.pin.genesis);
  let adm_c = f.admit(&c, 1, f.pin.genesis);
  let all = vec![&adm_a, &adm_c];
  let ta = spawn(
    d,
    &a,
    Opts {
      fleet: Some(&f),
      statements: all.clone(),
      ..Opts::default()
    },
  )
  .await;
  let tc = spawn(
    d,
    &c,
    Opts {
      fleet: Some(&f),
      statements: all.clone(),
      classical: true,
      ..Opts::default()
    },
  )
  .await;
  ta.state().set_screen_handler(Box::new(|_, s| {
    Box::pin(async move {
      drop(s);
      panic!("a screen stream reached the handler");
    })
  }));

  // The classical dialer: X25519 negotiated, and the connection closed.
  let conn = tc
    .net
    .endpoint()
    .connect(ta.addr(), NODE_ALPN_2)
    .await
    .unwrap();
  assert_eq!(negotiated_group(&conn), Some(rustls::NamedGroup::X25519));
  let closed = conn.closed().await;
  assert!(
    format!("{closed:?}").contains("hybrid key exchange required"),
    "{closed:?}"
  );
  for alpn in [NODE_ALPN_2, SCREEN_ALPN_2] {
    let err = auth_to(&tc, &ta, a.node, alpn).await.unwrap_err();
    assert!(
      err.to_string().contains("hybrid key exchange required"),
      "{err}"
    );
  }
  let err = tc.net.sync_with(ta.addr(), &home_repo()).await.unwrap_err();
  assert!(
    err.to_string().contains("hybrid key exchange required"),
    "{err}"
  );
  assert!(tc.net.open_screen(ta.addr()).await.is_err());

  // The other way: a hybrid dialer, a classical responder.
  let err = auth_to(&ta, &tc, c.node, NODE_ALPN_2).await.unwrap_err();
  assert!(
    err.to_string().contains("hybrid key exchange required"),
    "{err}"
  );
  assert!(!ta.pooled(&PeerKey::Node(c.node)));
}

/// A copy of an admitted node's `node.key` (its endpoint ID), even
/// claiming its node ID, opens neither node nor screen on `/2`; nor does
/// an unsigned `peer` record written for an attacker, nor a node of
/// another fleet.
#[tokio::test(flavor = "multi_thread")]
async fn copied_endpoints_and_unsigned_peer_records_open_nothing_on_v2() {
  let dir = tempfile::tempdir().unwrap();
  let d = dir.path();
  let f = Fleet::new();
  let (a, b, x) = (Who::new("a"), Who::new("b"), Who::new("x"));
  let adm_a = f.admit(&a, 1, f.pin.genesis);
  let adm_b = f.admit(&b, 1, f.pin.genesis);
  let tb = spawn(
    d,
    &b,
    Opts {
      fleet: Some(&f),
      statements: vec![&adm_a, &adm_b],
      ..Opts::default()
    },
  )
  .await;
  tb.state().set_answerer(Box::new(|_, _| {
    Box::pin(async move { panic!("a question was answered") })
  }));
  tb.state().set_screen_handler(Box::new(|_, _| {
    Box::pin(async move { panic!("a screen stream reached the handler") })
  }));
  // An unsigned v1 `peer` record for the attacker in b's home workspace.
  let name: NodeName = "b".parse().unwrap();
  tb.home()
    .publish(
      &name,
      Draft::new(kinds::PEER, Author::node(name.clone()))
        .unwrap()
        .field("name", "x")
        .unwrap()
        .field("endpoint", x.key.public().to_string().as_str())
        .unwrap()
        .field("node", x.node.to_string().as_str())
        .unwrap(),
    )
    .unwrap();
  tb.state().forget_trusted();

  // The impostor: a's iroh key and node ID, another bundle, carrying a's
  // real admission (which binds a's bundle, not its own).
  let ti = spawn(
    d,
    &Who {
      name: "imp",
      ..a.impostor()
    },
    Opts {
      fleet: Some(&f),
      statements: vec![&adm_a, &adm_b],
      ..Opts::default()
    },
  )
  .await;
  let tx = spawn(
    d,
    &x,
    Opts {
      fleet: Some(&f),
      statements: vec![&adm_b],
      ..Opts::default()
    },
  )
  .await;
  let other = Fleet::new();
  let y = Who::new("y");
  let adm_y = other.admit(&y, 1, other.pin.genesis);
  let ty = spawn(
    d,
    &y,
    Opts {
      fleet: Some(&other),
      statements: vec![&adm_y],
      ..Opts::default()
    },
  )
  .await;
  for t in [&ti, &tx, &ty] {
    for alpn in [NODE_ALPN_2, SCREEN_ALPN_2] {
      let err = auth_to(t, &tb, b.node, alpn).await.unwrap_err();
      assert!(err.to_string().contains("not admitted"), "{err}");
    }
    assert!(t.net.ask(tb.addr(), b"q".to_vec()).await.is_err());
    assert!(t.net.sync_with(tb.addr(), &home_repo()).await.is_err());
  }
  assert!(!tb.pooled(&PeerKey::Node(a.node)));
  assert!(!tb.pooled(&PeerKey::Node(x.node)));
}

/// Revoked while connected: a revocation record arriving closes the
/// revoked node's kept `/2` connections.
#[tokio::test(flavor = "multi_thread")]
async fn a_revocation_closes_kept_v2_connections() {
  let dir = tempfile::tempdir().unwrap();
  let d = dir.path();
  let f = Fleet::new();
  let (a, b) = (Who::new("a"), Who::new("b"));
  let adm_a = f.admit(&a, 1, f.pin.genesis);
  let adm_b = f.admit(&b, 1, f.pin.genesis);
  let ta = spawn(
    d,
    &a,
    Opts {
      fleet: Some(&f),
      statements: vec![&adm_a, &adm_b],
      ..Opts::default()
    },
  )
  .await;
  let tb = spawn(
    d,
    &b,
    Opts {
      fleet: Some(&f),
      statements: vec![&adm_a, &adm_b],
      ..Opts::default()
    },
  )
  .await;
  ta.net.sync_with(tb.addr(), &home_repo()).await.unwrap();
  for _ in 0..50 {
    if tb.pooled(&PeerKey::Node(a.node)) {
      break;
    }
    tokio::time::sleep(Duration::from_millis(20)).await;
  }
  assert!(tb.pooled(&PeerKey::Node(a.node)));
  record(
    &tb,
    kinds::REVOKE,
    "revocation",
    &f.revoke(&a, 1, f.pin.genesis),
  );
  let st = tb.state().clone();
  tokio::task::spawn_blocking(move || st.recheck_trust())
    .await
    .unwrap();
  assert!(!tb.pooled(&PeerKey::Node(a.node)));
  ta.net.forget_connections();
  assert!(ta.net.sync_with(tb.addr(), &home_repo()).await.is_err());
}

// --- Gpt's and Fable's condition 4: head delta and catch-up --------------

/// A fresh device holding only the genesis and its own admission (under
/// the genesis), against a chain of 20 admin changes (over 128 KiB):
/// it catches up inside the authentication, in several pages, both as
/// dialer and as responder, on `/2` only, and keeps nothing it learned.
/// A device it holds a revocation of (signed under the latest entry, which
/// the fresh device does not hold: pending) stays out, though it carries
/// the whole chain; and so does it at the up-to-date node.
#[tokio::test(flavor = "multi_thread")]
async fn a_fresh_device_catches_up_past_128_kib_and_a_revoked_one_stays_out() {
  let dir = tempfile::tempdir().unwrap();
  let d = dir.path();
  let f = Fleet::new();
  let (fresh, b, r) = (Who::new("fresh"), Who::new("b"), Who::new("r"));
  let extra: Vec<SecretBundle> = (0..3).map(|_| SecretBundle::generate()).collect();
  let extra: Vec<&KeyBundle> = extra.iter().map(SecretBundle::public).collect();
  let mut chain: Vec<Signed> = Vec::new();
  let mut head = f.pin.genesis;
  for i in 0..20 {
    let e = f.entry(head, &extra[..(i % 3) + 1], i as i64 + 1);
    head = e.hash();
    chain.push(e);
  }
  let chain_bytes: usize = chain.iter().map(Signed::size).sum();
  assert!(chain_bytes > 128 << 10, "{chain_bytes}");
  let adm_fresh = f.admit(&fresh, 1, f.pin.genesis);
  let adm_b = f.admit(&b, 1, head);
  let adm_r = f.admit(&r, 1, head);
  let rev_r = f.revoke(&r, 1, head);

  let mut full: Vec<&Signed> = chain.iter().collect();
  full.extend([&adm_fresh, &adm_b, &adm_r, &rev_r]);
  let tb = spawn(
    d,
    &b,
    Opts {
      fleet: Some(&f),
      statements: full,
      ..Opts::default()
    },
  )
  .await;
  let tf = spawn(
    d,
    &fresh,
    Opts {
      fleet: Some(&f),
      statements: vec![&adm_fresh, &rev_r],
      ..Opts::default()
    },
  )
  .await;
  let mut rs: Vec<&Signed> = chain.iter().collect();
  rs.push(&adm_r);
  let tr = spawn(
    d,
    &r,
    Opts {
      fleet: Some(&f),
      statements: rs,
      ..Opts::default()
    },
  )
  .await;

  // The fresh device knows only the genesis: the revocation is pending.
  let t = trust_of(&tf).await;
  assert_eq!(
    t.roster.as_ref().unwrap().heads,
    [f.pin.genesis].into_iter().collect()
  );
  assert!(t.ingested.pending.iter().any(|s| s.hash() == rev_r.hash()));

  // The fresh device dials b: b carries 20 entries and its admission, in
  // more than one page.
  let authed = auth_to(&tf, &tb, b.node, NODE_ALPN_2).await.unwrap();
  assert_eq!(authed.name, "b");
  assert_eq!(authed.carried, 21);
  assert!(authed.pages > 1, "{} pages", authed.pages);
  // b dials the fresh device: it catches up as responder, and they sync
  // on `/2` (neither is in the other's `peers.toml`).
  note(&tb, "to the fresh device");
  let rep = tb.net.sync_with(tf.addr(), &home_repo()).await.unwrap();
  assert_eq!(rep.sent, 1);
  assert!(tb.pooled(&PeerKey::Node(fresh.node)));
  // Screen too.
  tf.state().set_screen_handler(Box::new(|peer, mut s| {
    Box::pin(async move {
      s.send_server(&crate::ScreenServerMsg::Notice { message: peer })
        .await
        .unwrap();
      s.finish().await;
    })
  }));
  let mut s = tb.net.open_screen(tf.addr()).await.unwrap();
  // A stream is seen by the peer once something is sent on it.
  s.send_client(&crate::ScreenClientMsg::Bye).await.unwrap();
  assert!(matches!(
    s.recv_server().await.unwrap(),
    crate::ScreenServerMsg::Notice { message } if message == "b"
  ));

  // The revoked device carries the whole chain to the fresh device, which
  // now can judge its own pending revocation: refused, as at b.
  for alpn in [NODE_ALPN_2, SCREEN_ALPN_2] {
    let err = auth_to(&tr, &tf, fresh.node, alpn).await.unwrap_err();
    assert!(err.to_string().contains("not admitted"), "{err}");
    let err = auth_to(&tr, &tb, b.node, alpn).await.unwrap_err();
    assert!(err.to_string().contains("not admitted"), "{err}");
  }
  // And it does not let the revoked device's responder side in either.
  let err = auth_to(&tf, &tr, r.node, NODE_ALPN_2).await.unwrap_err();
  assert!(err.to_string().contains("not admitted"), "{err}");

  // Nothing learned in a handshake is kept.
  tf.state().forget_trusted();
  let t = trust_of(&tf).await;
  assert_eq!(t.roster.as_ref().unwrap().heads.len(), 1);
  assert!(t.roster.as_ref().unwrap().heads.contains(&f.pin.genesis));
}

// --- Fable's condition 2: the store path through `ingest` ---------------

/// Trust records in the home workspace (`authority`, `peer`, `revoke`,
/// `route`, `device`) reach the roster only through `ingest`: v1 records,
/// garbage, oversized values and statements by outsiders change nothing;
/// a signed `device` key counts only by the node's current bundle; and a
/// pass over its bounds is refused whole (nobody let in), never truncated.
#[tokio::test(flavor = "multi_thread")]
async fn home_trust_records_reach_the_roster_only_through_ingest() {
  let dir = tempfile::tempdir().unwrap();
  let d = dir.path();
  let f = Fleet::new();
  let (a, b, out) = (Who::new("a"), Who::new("b"), Who::new("out"));
  let ta = spawn(
    d,
    &a,
    Opts {
      fleet: Some(&f),
      ..Opts::default()
    },
  )
  .await;
  let h1 = f.entry(f.pin.genesis, &[], 1);
  record(&ta, kinds::AUTHORITY, "authority", &h1);
  record(&ta, kinds::PEER, "admission", &f.admit(&a, 1, h1.hash()));
  record(&ta, kinds::PEER, "admission", &f.admit(&b, 1, h1.hash()));
  let route = |who: &Who, by: &SecretBundle| {
    Signed::sign(
      by,
      &Route {
        version: VERSION,
        fleet: f.pin.fleet,
        node: who.node,
        key: by.key_id(),
        endpoint: [7; 32],
        seq: 1,
      },
    )
  };
  record(&ta, kinds::ROUTE, "route", &route(&b, &b.secret));
  let device = |who: &Who, by: &SecretBundle, x: u8| {
    Signed::sign(
      by,
      &DeviceKey {
        version: VERSION,
        fleet: f.pin.fleet,
        node: who.node,
        key: by.key_id(),
        x25519: [x; 32],
        seq: 1,
      },
    )
  };
  record(&ta, kinds::DEVICE, "statement", &device(&b, &b.secret, 1));
  let clean = trust_of(&ta).await;
  let roster = clean.roster.clone().unwrap();
  assert!(roster.access.contains_key(&a.node) && roster.access.contains_key(&b.node));
  assert_eq!(roster.routes[&b.node].endpoint, [7; 32]);
  assert_eq!(roster.devices[&b.node], [1; 32]);

  // Junk: a v1 record, garbage, an outsider's own admission, its device
  // key for b, a forged route, an oversized value.
  let name: NodeName = "a".parse().unwrap();
  ta.home()
    .publish(
      &name,
      Draft::new(kinds::PEER, Author::node(name.clone()))
        .unwrap()
        .field("name", "evil")
        .unwrap()
        .field("endpoint", out.key.public().to_string().as_str())
        .unwrap(),
    )
    .unwrap();
  for (kind, field, value) in [
    (kinds::PEER, "admission", "not base64 at all".to_owned()),
    (
      kinds::REVOKE,
      "revocation",
      data_encoding::BASE64.encode(&[0xff; 64]),
    ),
    (
      kinds::PEER,
      "admission",
      "A".repeat(MAX_STATEMENT.div_ceil(3) * 4 + 8),
    ),
  ] {
    ta.home()
      .publish(
        &name,
        Draft::new(kind, Author::node(name.clone()))
          .unwrap()
          .field(field, value.as_str())
          .unwrap(),
      )
      .unwrap();
  }
  let rogue = Signed::sign(
    &out.secret,
    &Admission {
      version: VERSION,
      fleet: f.pin.fleet,
      node: out.node,
      name: "out".into(),
      bundle: out.secret.public().clone(),
      seq: 1,
      authority: f.pin.genesis,
      issued_at: 0,
      legacy_endpoint: None,
      signer: out.secret.key_id(),
    },
  );
  record(&ta, kinds::PEER, "admission", &rogue);
  record(&ta, kinds::DEVICE, "statement", &device(&b, &out.secret, 9));
  record(&ta, kinds::ROUTE, "route", &route(&b, &out.secret));
  let t = trust_of(&ta).await;
  let r = t.roster.clone().unwrap();
  assert_eq!(r.access, roster.access);
  assert_eq!(r.routes, roster.routes);
  assert_eq!(
    r.devices, roster.devices,
    "a device key b's bundle did not sign"
  );
  assert!(
    t.ingested.dropped.values().sum::<usize>() >= 3,
    "{:?}",
    t.ingested.dropped
  );

  // A revocation record takes b out.
  record(
    &ta,
    kinds::REVOKE,
    "revocation",
    &f.revoke(&b, 1, h1.hash()),
  );
  let r = trust_of(&ta).await.roster.clone().unwrap();
  assert!(r.access.contains_key(&a.node) && !r.access.contains_key(&b.node));
}

/// The read pass's bounds, before anything is verified: past the records
/// or bytes it may read, the whole pass is refused (`Overflow`) and nobody
/// is let in on `/2`; never a truncated read that could drop a revocation.
#[tokio::test(flavor = "multi_thread")]
async fn a_flood_of_trust_records_is_refused_whole() {
  let dir = tempfile::tempdir().unwrap();
  let d = dir.path();
  let f = Fleet::new();
  let a = Who::new("a");
  let b = Who::new("b");
  let dir_a = d.join("a");
  let root = RecordRoot::init(&dir_a.join("home"), home_repo(), Role::Home).unwrap();
  let adm_a = f.admit(&a, 1, f.pin.genesis);
  let adm_b = f.admit(&b, 1, f.pin.genesis);
  write_identity(&dir_a, &a, &f, &[&adm_a, &adm_b]);
  let mut state = NodeState::new(
    "a".parse().unwrap(),
    BTreeMap::from([(root.repo().clone(), root.clone())]),
    Index::open_in_memory().unwrap(),
    BlobStore::open(&dir_a.join("blobs")).unwrap(),
    Peers::default(),
    None,
    POLICY,
  )
  .with_identity(&dir_a.join("identity"))
  .unwrap();
  state.v2.as_mut().unwrap().limits = IngestLimits {
    records: 40,
    bytes: 1 << 20,
    pending_variants: 4,
  };
  let state = Arc::new(state);
  let roster = state.trust().unwrap().roster.clone().unwrap();
  assert!(roster.access.contains_key(&b.node));

  let name: NodeName = "a".parse().unwrap();
  let flood = |n: usize| {
    for i in 0..n {
      let mut junk = adm_b.clone();
      junk.sig.ml_dsa_65[i % 64] ^= 1 + (i / 64) as u8;
      root
        .publish(
          &name,
          Draft::new(kinds::PEER, Author::node(name.clone()))
            .unwrap()
            .field("admission", b64(&junk).as_str())
            .unwrap(),
        )
        .unwrap();
    }
  };
  // Within the bounds: junk variants of b's admission change nothing
  // (each verified as read, one kept).
  flood(30);
  state.forget_trusted();
  let t = state.trust().unwrap();
  assert_eq!(t.roster.clone().unwrap().access, roster.access);
  // Past them: refused whole, nobody admitted.
  flood(20);
  state.forget_trusted();
  let t = state.trust().unwrap();
  assert!(
    matches!(t.roster, Err(Overflow::Statements(40))),
    "{:?}",
    t.roster
  );
}
