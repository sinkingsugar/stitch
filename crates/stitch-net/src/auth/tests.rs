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
use crate::trust::MAX_STATEMENT;
use crate::trust::{
  Admin, Admission, Authority, DeviceKey, KeyBundle, Reason, Revocation, Route, VERSION,
};
use crate::{Peer, Peers};

pub(crate) const POLICY: Policy = Policy {
  blobs: BlobPolicy::Lazy,
};

pub(crate) fn home_repo() -> RepoId {
  "home".parse().unwrap()
}

/// A fleet: its seed (the only admin), the genesis, the pin.
pub(crate) struct Fleet {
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
pub(crate) struct Who {
  pub(crate) name: &'static str,
  pub(crate) key: SecretKey,
  pub(crate) node: NodeId,
  pub(crate) secret: SecretBundle,
}

impl Who {
  pub(crate) fn new(name: &'static str) -> Who {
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

pub(crate) struct T {
  pub(crate) net: Net,
  pub(crate) key: SecretKey,
}

impl T {
  pub(crate) fn state(&self) -> &Arc<NodeState> {
    self.net.state()
  }

  pub(crate) fn home(&self) -> RecordRoot {
    self.state().home().unwrap()
  }

  pub(crate) fn addr(&self) -> EndpointAddr {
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

  pub(crate) fn pooled(&self, key: &PeerKey) -> bool {
    self.state().pool.lock().unwrap().has(key)
  }
}

/// How a test node is made.
#[derive(Default)]
pub(crate) struct Opts<'a> {
  /// The fleet it pinned (none: unpinned, as before v2).
  pub(crate) fleet: Option<&'a Fleet>,
  /// Statements kept in its identity directory.
  pub(crate) statements: Vec<&'a Signed>,
  /// Its local list of v1 peers.
  pub(crate) peers: Vec<&'a Who>,
  /// Only X25519 offered in its TLS.
  pub(crate) classical: bool,
  /// A build before `/2`: it serves only `/1`.
  pub(crate) v1_only: bool,
  /// The global cap on unauthenticated handshakes (default
  /// `MAX_HANDSHAKES`).
  pub(crate) handshakes: Option<usize>,
  /// Where the node's migration events are written (`Event::Migrated`,
  /// `Event::MigrationComplete`), one line each.
  pub(crate) events: Option<Arc<std::sync::Mutex<Vec<String>>>>,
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

pub(crate) async fn spawn(d: &Path, who: &Who, o: Opts<'_>) -> T {
  let dir = d.join(who.name);
  // Opened again when it exists (a node restarted).
  let root = RecordRoot::open(&dir.join("home"))
    .or_else(|_| RecordRoot::init(&dir.join("home"), home_repo(), Role::Home))
    .unwrap();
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
    // Frozen as the genesis or the pin does, once.
    let path = crate::legacy::Legacy::path(&dir.join("identity"));
    if !path.exists() {
      crate::legacy::Legacy::freeze(&allow.peers)
        .save(&path)
        .unwrap();
    }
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
  if let Some(events) = o.events.clone() {
    state.observer = Some(Box::new(move |e| {
      let line = match e {
        crate::node::Event::Migrated {
          name,
          fingerprint,
          remaining,
          ..
        } => format!(
          "migrated {name} {fingerprint} remaining [{}]",
          remaining.join(",")
        ),
        crate::node::Event::MigrationComplete { peers } => {
          format!("complete [{}]", peers.join(","))
        }
        _ => return,
      };
      events.lock().unwrap().push(line);
    }));
  }
  if let (Some(cap), Some(v2)) = (o.handshakes, state.v2_cell.get_mut()) {
    v2.handshakes = Arc::new(tokio::sync::Semaphore::new(cap));
  }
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

pub(crate) fn note(t: &T, text: &str) {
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
pub(crate) fn record(t: &T, kind: &str, field: &str, s: &Signed) {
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

pub(crate) async fn trust_of(t: &T) -> Arc<Trust> {
  let st = t.state().clone();
  tokio::task::spawn_blocking(move || st.trust())
    .await
    .unwrap()
    .unwrap()
}

/// Dials `node` at `to` on `alpn` and authenticates, as `Net` does.
pub(crate) async fn auth_to(from: &T, to: &T, node: NodeId, alpn: &[u8]) -> Result<Authed> {
  match from
    .net
    .dial_v2(&to.addr(), node, alpn, Some(Duration::from_secs(10)))
    .await
  {
    Ok((_, a)) => Ok(a),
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

/// A pinned node and the peers of its frozen legacy list that are not
/// upgraded (one of the build before `/2`, one of this build that pinned
/// nothing): they sync both ways on `/1`, which the pinned node dials
/// without trying `/2`.
#[tokio::test(flavor = "multi_thread")]
async fn a_pinned_node_syncs_on_v1_with_its_legacy_peers() {
  let dir = tempfile::tempdir().unwrap();
  let d = dir.path();
  let f = Fleet::new();
  let (a, old, unpinned) = (Who::new("a"), Who::new("old"), Who::new("unpinned"));
  let adm_a = f.admit(&a, 1, f.pin.genesis);
  let ta = spawn(
    d,
    &a,
    Opts {
      fleet: Some(&f),
      statements: vec![&adm_a],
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
  let legacy = ta.state().legacy().unwrap();
  assert_eq!(
    legacy.active().count(),
    2,
    "frozen when the fleet was pinned"
  );
  assert!(d.join("a/identity/legacy.toml").exists());
  for (t, who) in [(&told, &old), (&tun, &unpinned)] {
    assert_eq!(
      ta.net.peer_key(&who.key.public()).await,
      PeerKey::Endpoint(who.key.public())
    );
    note(&ta, who.name);
    let r = ta.net.sync_with(t.addr(), &home_repo()).await.unwrap();
    assert_eq!((r.version, r.sent > 0), (3, true), "{}", who.name);
    assert!(ta.pooled(&PeerKey::Endpoint(who.key.public())));
    note(t, "back");
    let r = t.net.sync_with(ta.addr(), &home_repo()).await.unwrap();
    assert!(r.sent > 0, "{}", who.name);
  }
}

/// Fable's review, item 1: a peer this node holds a v2 admission of is
/// upgraded; it is dialed on `/2` alone, never offered `/1`, and nothing
/// it answers (serving only `/1`, closing with "no fleet pinned") makes
/// this node fall back to `/1`.
#[tokio::test(flavor = "multi_thread")]
async fn an_upgraded_peer_is_never_dialed_on_v1() {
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
  // Both are admitted: upgraded, persisted, off the legacy list.
  assert_eq!(
    ta.net.peer_key(&old.key.public()).await,
    PeerKey::Node(old.node)
  );
  let legacy = crate::legacy::Legacy::load(&d.join("a/identity/legacy.toml"))
    .unwrap()
    .unwrap();
  assert_eq!(legacy.active().count(), 0);
  assert!(legacy.peers.iter().all(|p| p.upgraded.is_some()));
  for (t, who) in [(&told, &old), (&tun, &unpinned)] {
    note(&ta, who.name);
    let err = ta
      .net
      .sync_within(t.addr(), &home_repo(), Duration::from_secs(3))
      .await
      .unwrap_err();
    let err = format!("{err:?}");
    assert!(!err.contains("version 3"), "{err}");
    assert!(
      !ta.pooled(&PeerKey::Endpoint(who.key.public())),
      "{}",
      who.name
    );
    assert!(!ta.pooled(&PeerKey::Node(who.node)));
    // And this node refuses their `/1`.
    note(t, "back");
    assert!(t.net.sync_with(ta.addr(), &home_repo()).await.is_err());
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
  let kept = ta.state().verified_len();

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
  // Verified on ingest: none of it is kept, nor even held in memory.
  assert_eq!(ta.state().verified_len(), kept);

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

/// Fable's review, item 2: verified on ingest. More junk trust records
/// than the old read bound (65,536) in the home workspace (garbage,
/// statements by unknown keys, bad signatures under known keys, a v1
/// record) change nothing and lock nobody out: the store keeps only what
/// it verified, so `/2` keeps working both ways.
#[tokio::test(flavor = "multi_thread")]
async fn more_junk_trust_records_than_the_old_bound_lock_nobody_out() {
  let dir = tempfile::tempdir().unwrap();
  let d = dir.path();
  let f = Fleet::new();
  let (a, b) = (Who::new("a"), Who::new("b"));
  let adm_a = f.admit(&a, 1, f.pin.genesis);
  let adm_b = f.admit(&b, 1, f.pin.genesis);
  let all = vec![&adm_a, &adm_b];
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
  let before = trust_of(&ta).await.roster.clone().unwrap();
  let kept = ta.state().verified_len();

  // 65,537 junk records, written as a sandbox would (files in the store),
  // indexed once.
  const JUNK: usize = 65_537;
  let name: NodeName = "a".parse().unwrap();
  let home = ta.home();
  let outsider = SecretBundle::generate();
  let mut rng = 0x9e37_79b9_7f4a_7c15u64;
  let mut next = || {
    rng ^= rng << 13;
    rng ^= rng >> 7;
    rng ^= rng << 17;
    rng
  };
  for i in 0..JUNK {
    let value = match i % 4 {
      // Garbage.
      0 => format!("junk {i} {}", next()),
      // An admission by a key nobody admitted, a new body each time.
      1 | 2 => {
        let mut s = adm_b.clone();
        s.body = postcard::to_stdvec(&Admission {
          version: VERSION,
          fleet: f.pin.fleet,
          node: NodeId(next().to_le_bytes().repeat(2).try_into().unwrap()),
          name: format!("x{i}"),
          bundle: outsider.public().clone(),
          seq: next(),
          authority: f.pin.genesis,
          issued_at: i as i64,
          legacy_endpoint: None,
          signer: KeyId([(i % 251) as u8; 32]),
        })
        .unwrap();
        b64(&s)
      }
      // b's admission under a flipped signature (the seed is known: each
      // is verified once, fails, and is remembered as rejected).
      _ if i < 1024 => {
        let mut s = adm_b.clone();
        s.sig.ml_dsa_65[i % 3000] ^= 1;
        s.sig.ed25519[i % 64] ^= 1;
        b64(&s)
      }
      _ => format!("AAAA{}", next()),
    };
    // Written as `publish` writes a record, without its fsync per file
    // (the same files; the test's time is the index's, not the disk's).
    let draft = Draft::new(kinds::PEER, Author::node(name.clone()))
      .unwrap()
      .field("admission", value.as_str())
      .unwrap();
    let at = stitch_records::millis(jiff::Timestamp::now());
    let id = stitch_records::RecordId::generate(at, &name, &mut rand::rng());
    let path = home
      .dir()
      .join(stitch_store::ItemPath::Record(id.clone()).to_string());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, draft.into_record(id, at).to_text()).unwrap();
  }
  ta.state().forget_trusted();
  let t = trust_of(&ta).await;
  let r = t.roster.clone().expect("no overflow, whatever the junk");
  assert_eq!(r.access, before.access);
  assert_eq!(ta.state().verified_len(), kept, "nothing of the junk kept");
  // A question (what carries a remote shell) over it.
  ta.state().set_answerer(Box::new(|peer, _| {
    Box::pin(async move { peer.into_bytes() })
  }));
  assert_eq!(tb.net.ask(ta.addr(), b"q".to_vec()).await.unwrap(), b"b");
  // `/2` both ways.
  let authed = auth_to(&tb, &ta, a.node, NODE_ALPN_2).await.unwrap();
  assert_eq!(authed.name, "a");
  let authed = auth_to(&ta, &tb, b.node, NODE_ALPN_2).await.unwrap();
  assert_eq!(authed.name, "b");

  // And across a restart of a's trust (a full pass again): the same.
  ta.state().forget_trusted();
  let t = trust_of(&ta).await;
  assert_eq!(t.roster.clone().unwrap().access, before.access);
}

/// A raw `/2` attempt from a fresh endpoint: `Hello` as `from` with key
/// `key`, then `statements` as its chain; what the responder answered.
async fn raw_attempt(
  to: &T,
  to_node: NodeId,
  from: NodeId,
  key: KeyId,
  statements: Vec<Signed>,
) -> String {
  let ep = bind_with(
    SecretKey::generate(),
    Discovery::Local,
    None,
    crate::pq::shared_crypto_provider(),
  )
  .await
  .unwrap();
  let conn = ep.connect(to.addr(), NODE_ALPN_2).await.unwrap();
  let out = async {
    let (mut s, mut r) = conn.open_bi().await.map_err(Error::net)?;
    send(
      &mut s,
      &AuthMsg::Hello {
        version: AUTH_VERSION,
        fleet: to.state().identity().unwrap().pin.fleet,
        genesis: to.state().identity().unwrap().pin.genesis,
        from,
        to: to_node,
        key,
        holds: vec![],
      },
    )
    .await?;
    let _ = recv(&mut r).await?;
    send(
      &mut s,
      &AuthMsg::Chain {
        statements,
        more: false,
      },
    )
    .await?;
    Ok::<_, Error>(format!("{:?}", recv(&mut r).await?.0))
  }
  .await;
  conn.close(0u32.into(), b"");
  ep.close().await;
  match out {
    Ok(s) => s,
    Err(e) => format!("{e}"),
  }
}

/// Fable's review, item 3: a global cap on unauthenticated handshakes in
/// progress (endpoint IDs are free to mint, so one per endpoint bounds
/// nothing): connections that never finish fill it and the next attempt
/// is refused ("busy") whoever makes it; once they go, it works again.
#[tokio::test(flavor = "multi_thread")]
async fn unauthenticated_handshakes_have_a_global_cap() {
  let dir = tempfile::tempdir().unwrap();
  let d = dir.path();
  let f = Fleet::new();
  let (a, b) = (Who::new("a"), Who::new("b"));
  let all = [f.admit(&a, 1, f.pin.genesis), f.admit(&b, 1, f.pin.genesis)];
  let ta = spawn(
    d,
    &a,
    Opts {
      fleet: Some(&f),
      statements: all.iter().collect(),
      handshakes: Some(2),
      ..Opts::default()
    },
  )
  .await;
  let tb = spawn(
    d,
    &b,
    Opts {
      fleet: Some(&f),
      statements: all.iter().collect(),
      ..Opts::default()
    },
  )
  .await;
  // Two stalled handshakes, each from its own fresh endpoint.
  let mut stalled = Vec::new();
  for _ in 0..2 {
    let ep = bind_with(
      SecretKey::generate(),
      Discovery::Local,
      None,
      crate::pq::shared_crypto_provider(),
    )
    .await
    .unwrap();
    let conn = ep.connect(ta.addr(), NODE_ALPN_2).await.unwrap();
    stalled.push((ep, conn));
  }
  tokio::time::sleep(Duration::from_millis(300)).await;
  let err = auth_to(&tb, &ta, a.node, NODE_ALPN_2).await.unwrap_err();
  assert!(err.to_string().contains("busy"), "{err}");
  for (ep, conn) in stalled {
    conn.close(0u32.into(), b"");
    ep.close().await;
  }
  let mut ok = false;
  for _ in 0..50 {
    tokio::time::sleep(Duration::from_millis(100)).await;
    if auth_to(&tb, &ta, a.node, NODE_ALPN_2).await.is_ok() {
      ok = true;
      break;
    }
  }
  assert!(ok, "the cap frees once the stalled handshakes end");
}

/// Fable's review, item 3: what an unauthenticated handshake makes the
/// node verify (statements validly signed by a stranger's own key, junk)
/// goes to a scratch cache, never the node's own: spam evicts nothing and
/// adds nothing there. A handshake that succeeds adds its checks.
#[tokio::test(flavor = "multi_thread")]
async fn junk_handshakes_leave_the_shared_cache_alone() {
  let dir = tempfile::tempdir().unwrap();
  let d = dir.path();
  let f = Fleet::new();
  let (a, b) = (Who::new("a"), Who::new("b"));
  let all = [f.admit(&a, 1, f.pin.genesis), f.admit(&b, 1, f.pin.genesis)];
  let ta = spawn(
    d,
    &a,
    Opts {
      fleet: Some(&f),
      statements: all.iter().collect(),
      ..Opts::default()
    },
  )
  .await;
  let tb = spawn(
    d,
    &b,
    Opts {
      fleet: Some(&f),
      statements: all.iter().collect(),
      ..Opts::default()
    },
  )
  .await;
  auth_to(&tb, &ta, a.node, NODE_ALPN_2).await.unwrap();
  let keys = || -> Vec<[u8; 32]> {
    let v2 = ta.state().v2().unwrap();
    v2.cache.lock().unwrap().keys().copied().collect()
  };
  let before = keys();
  assert!(!before.is_empty());
  for i in 0..12 {
    // A stranger's own bundle signing its own admission and an entry:
    // every signature valid, every statement useless.
    let x = SecretBundle::generate();
    let xn = NodeId::generate();
    let own = Signed::sign(
      &x,
      &Admission {
        version: VERSION,
        fleet: f.pin.fleet,
        node: xn,
        name: format!("x{i}"),
        bundle: x.public().clone(),
        seq: 1,
        authority: f.pin.genesis,
        issued_at: 0,
        legacy_endpoint: None,
        signer: x.key_id(),
      },
    );
    let entry = Signed::sign(
      &x,
      &Authority {
        version: VERSION,
        fleet: f.pin.fleet,
        parents: vec![f.pin.genesis],
        admins: vec![Admin {
          node: xn,
          bundle: x.public().clone(),
        }],
        home: None,
        reissued: None,
        endorser: None,
        issued_at: 0,
        signer: x.key_id(),
      },
    );
    let mut bad = all[1].clone();
    bad.sig.ed25519[0] ^= 1;
    let answer = raw_attempt(&ta, a.node, xn, x.key_id(), vec![own, entry, bad]).await;
    assert!(answer.contains("not admitted"), "{answer}");
  }
  assert_eq!(keys(), before, "the shared cache is untouched by junk");
}

/// Handlers that count what reaches them (a question is what carries a
/// remote shell).
pub(crate) fn counting_handlers(t: &T) -> Arc<std::sync::atomic::AtomicUsize> {
  use std::sync::atomic::{AtomicUsize, Ordering};
  let n = Arc::new(AtomicUsize::new(0));
  let (q, s) = (n.clone(), n.clone());
  t.state().set_answerer(Box::new(move |_, _| {
    q.fetch_add(1, Ordering::SeqCst);
    Box::pin(async move { b"ran".to_vec() })
  }));
  t.state().set_screen_handler(Box::new(move |_, st| {
    s.fetch_add(1, Ordering::SeqCst);
    Box::pin(async move { drop(st) })
  }));
  n
}

/// What a copy of `who`'s `node.key` (its endpoint ID), unpinned, gets
/// from `to` on `/1`: shell (a question), sync and screen, each refused.
pub(crate) async fn v1_refused_everything(d: &Path, who: &Who, to: &T, tag: &'static str) {
  let copy = spawn(
    d,
    &Who {
      name: tag,
      key: who.key.clone(),
      node: NodeId::generate(),
      secret: SecretBundle::generate(),
    },
    Opts {
      peers: vec![],
      ..Opts::default()
    },
  )
  .await;
  copy
    .state()
    .remember([Peer {
      name: "target".into(),
      id: to.key.public().to_string(),
      addrs: vec![],
    }])
    .unwrap();
  assert!(copy.net.ask(to.addr(), b"rm -rf".to_vec()).await.is_err());
  note(&copy, "pushed");
  assert!(copy.net.sync_with(to.addr(), &home_repo()).await.is_err());
  let screen = copy.net.open_screen(to.addr()).await;
  if let Ok(mut s) = screen {
    // The connection opens; the handler is never reached, and it closes.
    let _ = s.send_client(&crate::ScreenClientMsg::ListTargets).await;
    assert!(s.recv_server().await.is_err(), "screen/1 served a copy");
  }
  copy.net.shutdown().await.unwrap();
}

/// Fable's review, item 4 (and test 2, test 6): once a peer is upgraded
/// (this node holds its v2 admission), `stitch/node/1` and
/// `stitch/screen/1` refuse its endpoint for good: a copied `EndpointId`
/// opens no shell, sync or screen on `/1`, nor (without the bundle) on
/// `/2`; still so after a restart, and after the admission is gone from
/// the node's set. A frozen peer not upgraded syncs on `/1` until a v1
/// `revoke` removes it, which holds across a restart too; `pair/1` is
/// refused by a pinned node.
#[tokio::test(flavor = "multi_thread")]
async fn the_cutoff_is_one_way_and_survives_a_restart() {
  let dir = tempfile::tempdir().unwrap();
  let d = dir.path();
  let f = Fleet::new();
  let (a, b, c) = (Who::new("a"), Who::new("b"), Who::new("c"));
  let adm_a = f.admit(&a, 1, f.pin.genesis);
  let adm_b = f.admit(&b, 1, f.pin.genesis);
  let tb = spawn(
    d,
    &b,
    Opts {
      fleet: Some(&f),
      statements: vec![&adm_a, &adm_b],
      peers: vec![&a, &c],
      ..Opts::default()
    },
  )
  .await;
  let reached = counting_handlers(&tb);
  let tc = spawn(
    d,
    &c,
    Opts {
      peers: vec![&b],
      v1_only: true,
      ..Opts::default()
    },
  )
  .await;
  let _ = trust_of(&tb).await;
  let legacy = tb.state().legacy().unwrap();
  assert_eq!(legacy.allows_v1(&a.key.public().to_string()), None);
  assert_eq!(legacy.allows_v1(&c.key.public().to_string()), Some("c"));

  // a's copied key, on `/1`: nothing. On `/2`, claiming a's node with
  // another bundle: nothing.
  v1_refused_everything(d, &a, &tb, "copy1").await;
  let imp = spawn(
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
  for alpn in [NODE_ALPN_2, SCREEN_ALPN_2] {
    let err = auth_to(&imp, &tb, b.node, alpn).await.unwrap_err();
    assert!(err.to_string().contains("not admitted"), "{err}");
  }
  imp.net.shutdown().await.unwrap();
  // c, on the frozen list and not upgraded, syncs on `/1`.
  note(&tc, "legacy");
  assert_eq!(
    tc.net
      .sync_with(tb.addr(), &home_repo())
      .await
      .unwrap()
      .sent,
    1
  );
  // `pair/1` is refused.
  let ticket = crate::Ticket {
    id: *b.key.public().as_bytes(),
    secret: [0; 16],
    addrs: tb.addr().ip_addrs().copied().collect(),
  };
  let err = tc.net.join(&ticket).await.unwrap_err();
  assert!(err.to_string().contains("pair/1 refused"), "{err}");

  // Restart b without a's admission (its verified set gone): a stays
  // upgraded, by `legacy.toml`.
  tb.net.shutdown().await.unwrap();
  let _ = std::fs::remove_dir_all(d.join("b/identity/verified"));
  std::fs::remove_dir_all(d.join("b/identity/statements")).unwrap();
  let tb = spawn(
    d,
    &b,
    Opts {
      fleet: Some(&f),
      statements: vec![&adm_b],
      peers: vec![&a, &c],
      ..Opts::default()
    },
  )
  .await;
  let reached2 = counting_handlers(&tb);
  assert!(
    !trust_of(&tb)
      .await
      .roster
      .clone()
      .unwrap()
      .access
      .contains_key(&a.node),
    "a's admission is gone"
  );
  v1_refused_everything(d, &a, &tb, "copy2").await;
  use std::sync::atomic::Ordering;
  assert_eq!(
    reached.load(Ordering::SeqCst),
    0,
    "no shell or screen reached"
  );
  assert_eq!(reached2.load(Ordering::SeqCst), 0, "nor after the restart");
  note(&tc, "legacy again");
  assert_eq!(
    tc.net
      .sync_with(tb.addr(), &home_repo())
      .await
      .unwrap()
      .sent,
    1
  );

  // A v1 `revoke` (here: c gone from the v1 peers) removes c for good.
  tb.state()
    .peers
    .lock()
    .unwrap()
    .peers
    .retain(|p| p.name != "c");
  tb.state().forget_trusted();
  let _ = trust_of(&tb).await;
  tb.net.shutdown().await.unwrap();
  let tb = spawn(
    d,
    &b,
    Opts {
      fleet: Some(&f),
      statements: vec![&adm_b],
      peers: vec![&a, &c],
      ..Opts::default()
    },
  )
  .await;
  assert_eq!(
    tb.state()
      .legacy()
      .unwrap()
      .allows_v1(&c.key.public().to_string()),
    None
  );
  // No legacy peer left: `/1` is not even served any more.
  note(&tc, "removed");
  assert!(
    tc.net
      .sync_within(tb.addr(), &home_repo(), Duration::from_secs(3))
      .await
      .is_err()
  );
}

// --- Slice 2: stitch/pair/2, genesis, migration ------------------------

pub(crate) fn id_dir(d: &Path, who: &Who) -> std::path::PathBuf {
  d.join(who.name).join("identity")
}

pub(crate) fn local_addrs(t: &T) -> Vec<std::net::SocketAddr> {
  t.addr().ip_addrs().copied().collect()
}

/// `stitch fleet genesis` on a running unpinned node `t`; the node then
/// restarts pinned (as the CLI does).
async fn genesis_on(d: &Path, t: T, who: &Who, peers: Vec<&Who>) -> T {
  let st = t.state().clone();
  let (dir, ep) = (id_dir(d, who), t.key.public());
  tokio::task::spawn_blocking(move || crate::fleet::genesis(&st, &dir, ep, false))
    .await
    .unwrap()
    .unwrap();
  t.net.shutdown().await.unwrap();
  spawn(
    d,
    who,
    Opts {
      peers,
      ..Opts::default()
    },
  )
  .await
}

/// Enrolls `who` (running unpinned as `t`) through a ticket of
/// `inviter`; restarts it pinned.
async fn enroll(d: &Path, inviter: &T, t: T, who: &Who, existing: bool, peers: Vec<&Who>) -> T {
  let ticket = inviter
    .net
    .invite2(
      Duration::from_secs(60),
      existing.then(|| who.name.to_owned()),
      Some(local_addrs(inviter)),
    )
    .unwrap();
  let text = ticket.to_string();
  assert!(text.starts_with("STITCH2"));
  let ticket: crate::Ticket2 = text.parse().unwrap();
  let e = t
    .net
    .enroll(&ticket, &id_dir(d, who), who.name)
    .await
    .unwrap();
  assert_eq!(e.pin, inviter.state().identity().unwrap().pin);
  t.net.shutdown().await.unwrap();
  spawn(
    d,
    who,
    Opts {
      peers,
      ..Opts::default()
    },
  )
  .await
}

pub(crate) fn node_of(d: &Path, who: &Who) -> NodeId {
  std::fs::read_to_string(id_dir(d, who).join("node-id"))
    .unwrap()
    .trim()
    .parse()
    .unwrap()
}

/// Acceptance test 1: a node enrolled through `stitch/pair/2` reaches
/// node B with the inviter offline, B not having synced its `peer` record;
/// then B reaches it too. Pairing never makes an admin; only an admin
/// invites; a node with no pin serves no `pair/2`.
#[tokio::test(flavor = "multi_thread")]
async fn pair2_enrolls_and_the_new_node_reaches_b_with_the_inviter_offline() {
  let dir = tempfile::tempdir().unwrap();
  let d = dir.path();
  let (a, b, c) = (Who::new("a"), Who::new("b"), Who::new("c"));
  let ta = spawn(d, &a, Opts::default()).await;
  let ta = genesis_on(d, ta, &a, vec![]).await;
  let tb = spawn(d, &b, Opts::default()).await;
  // An unpinned node serves no `pair/2` invitation.
  assert!(tb.net.invite2(Duration::from_secs(5), None, None).is_err());
  let tb = enroll(d, &ta, tb, &b, false, vec![]).await;
  let tc = spawn(d, &c, Opts::default()).await;
  let tc = enroll(d, &ta, tc, &c, false, vec![]).await;
  // Pairing never makes an admin, and only an admin invites.
  let st = trust_of(&tc).await;
  let r = st.roster.as_ref().unwrap();
  assert_eq!(r.admins.len(), 1);
  assert!(tb.net.invite2(Duration::from_secs(5), None, None).is_err());

  // The inviter goes offline. c reaches b, which never synced c's record.
  ta.net.shutdown().await.unwrap();
  let (bn, cn) = (node_of(d, &b), node_of(d, &c));
  assert!(
    !trust_of(&tb)
      .await
      .roster
      .clone()
      .unwrap()
      .access
      .contains_key(&cn)
  );
  note(&tc, "from c");
  let rep = tc.net.sync_with(tb.addr(), &home_repo()).await.unwrap();
  assert_eq!(rep.version, 3);
  assert!(tc.pooled(&PeerKey::Node(bn)));
  // The sync brought c's records (its admission, its route): b knows c,
  // and dials it on `/2`.
  tb.state().forget_trusted();
  assert!(
    trust_of(&tb)
      .await
      .roster
      .clone()
      .unwrap()
      .access
      .contains_key(&cn)
  );
  let authed = auth_to(&tb, &tc, cn, NODE_ALPN_2).await.unwrap();
  assert_eq!(authed.name, "c");
}

/// Acceptance test 5: a man in the middle holding the inviter's iroh key
/// (its `node.key`, copied) relays a joiner's `stitch/pair/2` to the real
/// inviter. The joiner stops at `InviterProof` (the tag is bound to the
/// session it does not share), the inviter never sees a `JoinRequest`,
/// nothing relayed holds the secret, and the ticket still works for the
/// genuine joiner.
#[tokio::test(flavor = "multi_thread")]
async fn a_mitm_with_the_inviters_key_cannot_use_a_pair2_ticket() {
  use iroh::protocol::{AcceptError, ProtocolHandler, Router};
  let dir = tempfile::tempdir().unwrap();
  let d = dir.path();
  let (a, j) = (Who::new("a"), Who::new("j"));
  let ta = spawn(d, &a, Opts::default()).await;
  let ta = genesis_on(d, ta, &a, vec![]).await;
  let ticket = ta
    .net
    .invite2(Duration::from_secs(60), None, Some(local_addrs(&ta)))
    .unwrap();

  #[derive(Clone, Debug)]
  struct Relay {
    to: EndpointAddr,
    seen: Arc<std::sync::Mutex<Vec<u8>>>,
  }
  impl ProtocolHandler for Relay {
    async fn accept(&self, conn: Connection) -> std::result::Result<(), AcceptError> {
      let ep = bind_with(
        SecretKey::generate(),
        Discovery::Local,
        None,
        crate::pq::shared_crypto_provider(),
      )
      .await
      .unwrap();
      let up = ep
        .connect(self.to.clone(), crate::PAIR_ALPN_2)
        .await
        .unwrap();
      let Ok((mut js, mut jr)) = conn.accept_bi().await else {
        return Ok(());
      };
      let (mut us, mut ur) = up.open_bi().await.unwrap();
      let seen = self.seen.clone();
      let down = async move {
        let mut buf = vec![0u8; 1 << 16];
        while let Ok(Some(n)) = ur.read(&mut buf).await {
          seen.lock().unwrap().extend_from_slice(&buf[..n]);
          if js.write_all(&buf[..n]).await.is_err() {
            break;
          }
        }
      };
      let seen = self.seen.clone();
      let upward = async move {
        let mut buf = vec![0u8; 1 << 16];
        while let Ok(Some(n)) = jr.read(&mut buf).await {
          seen.lock().unwrap().extend_from_slice(&buf[..n]);
          if us.write_all(&buf[..n]).await.is_err() {
            break;
          }
        }
      };
      tokio::join!(down, upward);
      Ok(())
    }
  }
  // The relay answers as a: the same iroh key, its own address.
  let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
  let mitm_ep = bind_with(
    a.key.clone(),
    Discovery::Local,
    None,
    crate::pq::shared_crypto_provider(),
  )
  .await
  .unwrap();
  let port = mitm_ep
    .bound_sockets()
    .into_iter()
    .find(|s| s.is_ipv4())
    .unwrap()
    .port();
  let router = Router::builder(mitm_ep)
    .accept(
      crate::PAIR_ALPN_2,
      Relay {
        to: ta.addr(),
        seen: seen.clone(),
      },
    )
    .spawn();
  let mut forged = ticket.clone();
  forged.addrs = vec![([127, 0, 0, 1], port).into()];
  let tj = spawn(d, &j, Opts::default()).await;
  let err = tj
    .net
    .enroll(&forged, &id_dir(d, &j), "j")
    .await
    .unwrap_err();
  assert!(err.to_string().contains("secret"), "{err}");
  assert!(!id_dir(d, &j).join("fleet.toml").exists(), "nothing pinned");
  let relayed = seen.lock().unwrap().clone();
  assert!(!relayed.is_empty());
  assert!(
    !relayed.windows(32).any(|w| w == ticket.secret),
    "the secret never crossed the wire"
  );
  router.shutdown().await.unwrap();
  // The inviter saw no request: the same ticket enrolls the real joiner.
  let e = tj.net.enroll(&ticket, &id_dir(d, &j), "j").await.unwrap();
  assert_eq!(e.pin, ta.state().identity().unwrap().pin);
  // And only once.
  let k = Who::new("k");
  let tk = spawn(d, &k, Opts::default()).await;
  assert!(tk.net.enroll(&ticket, &id_dir(d, &k), "k").await.is_err());
}

/// The rehearsal (acceptance tests 6 and 16, the migration of §7), on a
/// scratch copy of a v1 roster: a seed `s`, two devices that upgrade
/// (`d1`, `d2`) and one offline through it all (`l`).
/// 1. v1 as it was, and no v2 file anywhere before the genesis.
/// 2. `genesis` on the seed (legacy list frozen: d1, d2, l).
/// 3. `pair/2 --existing` enrolls d1 and d2 out of band, l offline.
/// 4. The cutoff persists across a restart of the seed: d1's copied
///    endpoint gets no shell, sync or screen on `/1`.
/// 5. d2 reaches d1 directly on `/2` with the seed offline.
/// 6. l, back, still syncs on `/1` while it is on the legacy list; then
///    enrolls (`--existing`) and cuts over: `/2` from then on, its `/1`
///    refused.
#[tokio::test(flavor = "multi_thread")]
async fn rehearsal_of_a_v1_fleet_migrating() {
  use std::sync::atomic::Ordering;
  let dir = tempfile::tempdir().unwrap();
  let d = dir.path();
  let (s, d1, d2, l) = (Who::new("s"), Who::new("d1"), Who::new("d2"), Who::new("l"));
  let v1 = |me: &Who| -> Vec<&Who> {
    [&s, &d1, &d2, &l]
      .into_iter()
      .filter(|w| w.name != me.name)
      .collect()
  };
  let ts = spawn(
    d,
    &s,
    Opts {
      peers: v1(&s),
      ..Opts::default()
    },
  )
  .await;
  let t1 = spawn(
    d,
    &d1,
    Opts {
      peers: v1(&d1),
      ..Opts::default()
    },
  )
  .await;
  let t2 = spawn(
    d,
    &d2,
    Opts {
      peers: v1(&d2),
      ..Opts::default()
    },
  )
  .await;
  let tl = spawn(
    d,
    &l,
    Opts {
      peers: v1(&l),
      ..Opts::default()
    },
  )
  .await;
  // 1. v1 as before; nothing of v2 on disk.
  for t in [&t1, &t2, &tl] {
    note(t, "v1");
    assert_eq!(
      t.net
        .sync_with(ts.addr(), &home_repo())
        .await
        .unwrap()
        .version,
      3
    );
  }
  for w in [&s, &d1, &d2, &l] {
    assert!(
      !id_dir(d, w).exists(),
      "{}: no v2 file before the genesis",
      w.name
    );
  }
  // l goes offline.
  tl.net.shutdown().await.unwrap();

  // 2. The genesis on the seed.
  let ts = genesis_on(d, ts, &s, v1(&s)).await;
  let frozen = ts.state().legacy().unwrap();
  assert_eq!(frozen.active().count(), 3);
  // d1, still v1, keeps syncing with the pinned seed meanwhile.
  note(&t1, "before enrolling");
  assert!(t1.net.sync_with(ts.addr(), &home_repo()).await.is_ok());

  // 3. Each device once, `--existing`.
  let t1 = enroll(d, &ts, t1, &d1, true, v1(&d1)).await;
  let t2 = enroll(d, &ts, t2, &d2, true, v1(&d2)).await;
  let (n1, n2) = (node_of(d, &d1), node_of(d, &d2));
  let st = trust_of(&ts).await;
  let r = st.roster.as_ref().unwrap();
  assert_eq!(
    r.access[&n1].legacy_endpoint,
    Some(*d1.key.public().as_bytes())
  );
  // A wrong `--existing`: the name must come from its own v1 endpoint.
  let x = Who::new("x");
  let tx = spawn(d, &x, Opts::default()).await;
  let t = ts
    .net
    .invite2(
      Duration::from_secs(60),
      Some("l".into()),
      Some(local_addrs(&ts)),
    )
    .unwrap();
  let err = tx.net.enroll(&t, &id_dir(d, &x), "l").await.unwrap_err();
  assert!(err.to_string().contains("own v1 endpoint"), "{err}");
  tx.net.shutdown().await.unwrap();

  // 4. The seed restarts: the cutoff holds.
  ts.net.shutdown().await.unwrap();
  let ts = spawn(
    d,
    &s,
    Opts {
      peers: v1(&s),
      ..Opts::default()
    },
  )
  .await;
  let reached = counting_handlers(&ts);
  let legacy = ts.state().legacy().unwrap();
  assert_eq!(legacy.allows_v1(&d1.key.public().to_string()), None);
  assert_eq!(legacy.allows_v1(&l.key.public().to_string()), Some("l"));
  v1_refused_everything(d, &d1, &ts, "copyd1").await;
  assert_eq!(reached.load(Ordering::SeqCst), 0);
  // d1 itself syncs with the seed on `/2`.
  note(&t1, "on /2");
  let rep = t1.net.sync_with(ts.addr(), &home_repo()).await.unwrap();
  assert_eq!(rep.version, 3);
  assert!(t1.pooled(&PeerKey::Node(node_of(d, &s))));

  // 5. The seed offline: d2 reaches d1 directly, on `/2`.
  ts.net.shutdown().await.unwrap();
  note(&t2, "d2 to d1");
  let rep = t2.net.sync_with(t1.addr(), &home_repo()).await.unwrap();
  assert!(rep.sent > 0);
  assert!(t2.pooled(&PeerKey::Node(n1)));
  assert!(!t2.pooled(&PeerKey::Endpoint(d1.key.public())));

  // 6. l comes back, still v1: it syncs with the seed and with d1 on
  // `/1`, being on their frozen lists.
  let ts = spawn(
    d,
    &s,
    Opts {
      peers: v1(&s),
      ..Opts::default()
    },
  )
  .await;
  let tl = spawn(
    d,
    &l,
    Opts {
      peers: v1(&l),
      ..Opts::default()
    },
  )
  .await;
  note(&tl, "legacy l");
  assert!(tl.net.sync_with(ts.addr(), &home_repo()).await.is_ok());
  assert!(tl.net.sync_with(t1.addr(), &home_repo()).await.is_ok());
  // Then it enrolls and cuts over.
  let tl = enroll(d, &ts, tl, &l, true, v1(&l)).await;
  let nl = node_of(d, &l);
  note(&tl, "l on /2");
  let rep = tl.net.sync_with(ts.addr(), &home_repo()).await.unwrap();
  assert_eq!(rep.version, 3);
  assert!(tl.pooled(&PeerKey::Node(node_of(d, &s))));
  assert_eq!(
    ts.state()
      .legacy()
      .unwrap()
      .allows_v1(&l.key.public().to_string()),
    None
  );
  v1_refused_everything(d, &l, &ts, "copyl").await;
  // d1 learns of l's admission by sync and cuts it over too.
  note(&tl, "to d1");
  let rep = tl.net.sync_with(t1.addr(), &home_repo()).await.unwrap();
  assert_eq!(rep.version, 3);
  assert!(tl.pooled(&PeerKey::Node(n1)));
  t1.state().forget_trusted();
  let _ = trust_of(&t1).await;
  assert_eq!(
    t1.state()
      .legacy()
      .unwrap()
      .allows_v1(&l.key.public().to_string()),
    None
  );
  let _ = (n2, nl);
}

/// The fleet's changes (§6), end to end on scratch nodes: an admin added,
/// `legacy disable` guarded below two admins, a device admitted by the
/// fingerprint read off it (request and welcome as text, the genesis
/// pinned by its fingerprint), the seed rotating its own bundle
/// (`--compromised`: the old bundle dead) with every node re-issued, an
/// admin removed with the re-issue, and a node revoked (its kept
/// connection closed, refused after).
#[tokio::test(flavor = "multi_thread")]
async fn fleet_admin_rotation_and_revocation_flows() {
  let dir = tempfile::tempdir().unwrap();
  let d = dir.path();
  let (s, p, n, q) = (Who::new("s"), Who::new("p"), Who::new("n"), Who::new("q"));
  let ts = spawn(d, &s, Opts::default()).await;
  let ts = genesis_on(d, ts, &s, vec![]).await;
  let tp = spawn(d, &p, Opts::default()).await;
  let tp = enroll(d, &ts, tp, &p, false, vec![]).await;
  let tn = spawn(d, &n, Opts::default()).await;
  let tn = enroll(d, &ts, tn, &n, false, vec![]).await;
  let st = |t: &T| t.state().fleet_status().unwrap();

  // `legacy disable` below two admins: refused unless forced.
  assert!(ts.state().fleet_legacy_disable(false).is_err());
  ts.state().fleet_admin_add("p").unwrap();
  ts.state().forget_trusted();
  let status = st(&ts);
  assert_eq!(status.admins.len(), 2);
  assert!(status.members.iter().any(|m| m.0 == "p" && m.4));
  assert!(ts.state().fleet_legacy_disable(false).is_ok());
  assert!(ts.state().legacy().unwrap().disabled);
  // Pairing made no admin of n, and n cannot change the fleet.
  assert!(tn.state().fleet_admin_add("n").is_err());

  // q by fingerprint: a request shown on q, admitted on the seed, the
  // welcome pinned on q under the genesis fingerprint read off the seed.
  let local_q = crate::fleet::Local::load_or_create(&id_dir(d, &q)).unwrap();
  let req = crate::fleet::Request::new("q", &local_q, Some(q.key.public()));
  let text = req.to_string();
  let req: crate::fleet::Request = text.parse().unwrap();
  assert!(
    ts.state()
      .fleet_admit_request(&req, "AAAAA-BBBBB-CCCCC-DDDDD-EEEEEE", Reason::Lost)
      .is_err(),
    "a wrong fingerprint is refused"
  );
  let welcome = ts
    .state()
    .fleet_admit_request(&req, &local_q.fingerprint(), Reason::Lost)
    .unwrap();
  let welcome: crate::fleet::Welcome = welcome.to_string().parse().unwrap();
  let genesis = ts.state().identity().unwrap().pin.genesis;
  let (pin, qn) =
    crate::fleet::pin_welcome(&id_dir(d, &q), &local_q, &welcome, genesis, &[]).unwrap();
  assert_eq!(pin.genesis, genesis);
  assert_eq!(qn, local_q.node);
  let tq = spawn(d, &q, Opts::default()).await;
  let authed = auth_to(&tq, &ts, node_of(d, &s), NODE_ALPN_2)
    .await
    .unwrap();
  assert_eq!(authed.name, "s");

  // The seed rotates itself, compromised: the old bundle is dead, every
  // node keeps access (re-issued), the seed runs on with the new one.
  let old = SecretBundle::from_seeds(&ts.state().identity().unwrap().secret.to_seeds());
  // A thief's copy of the seed's identity directory, taken before.
  let thief = d.join("stolen/identity");
  std::fs::create_dir_all(thief.join("verified")).unwrap();
  for f in ["fleet.toml", "node-id", "bundle.key", "legacy.toml"] {
    std::fs::copy(id_dir(d, &s).join(f), thief.join(f)).unwrap();
  }
  for e in std::fs::read_dir(id_dir(d, &s).join("verified")).unwrap() {
    let e = e.unwrap();
    std::fs::copy(e.path(), thief.join("verified").join(e.file_name())).unwrap();
  }
  ts.state().fleet_rotate_admin(true).unwrap();
  ts.net.shutdown().await.unwrap();
  let ts = spawn(d, &s, Opts::default()).await;
  let status = st(&ts);
  assert!(status.admin);
  assert_eq!(status.members.len(), 4, "{:?}", status.members);
  assert!(
    status
      .admins
      .iter()
      .all(|(_, fp)| *fp != old.key_id().fingerprint())
  );
  let sn = node_of(d, &s);
  for t in [&tp, &tn, &tq] {
    // They learn the rotation as the seed carries it.
    let authed = auth_to(t, &ts, sn, NODE_ALPN_2).await.unwrap();
    assert_eq!(authed.key, ts.state().identity().unwrap().secret.key_id());
  }
  // The old bundle, from anywhere, opens nothing on a node that synced
  // the rotation.
  note(&ts, "rotated");
  tp.net.sync_with(ts.addr(), &home_repo()).await.unwrap();
  tp.state().forget_trusted();
  let stolen = spawn(
    d,
    &Who {
      name: "stolen",
      key: SecretKey::generate(),
      node: sn,
      secret: old,
    },
    Opts::default(),
  )
  .await;
  let pn = node_of(d, &p);
  let err = auth_to(&stolen, &tp, pn, NODE_ALPN_2).await.unwrap_err();
  assert!(err.to_string().contains("not admitted"), "{err}");

  // p is removed as an admin (the re-issue keeps it, and everyone, in).
  ts.state().fleet_admin_remove("p").unwrap();
  ts.state().forget_trusted();
  let status = st(&ts);
  assert_eq!(status.admins.len(), 1);
  assert_eq!(status.members.len(), 4);

  // n is revoked: its kept connection closes, and it is refused after.
  note(&tn, "before");
  tn.net.sync_with(ts.addr(), &home_repo()).await.unwrap();
  let nn = node_of(d, &n);
  ts.state().fleet_revoke("n", Reason::Lost).unwrap();
  ts.state().recheck_trust();
  assert!(!ts.pooled(&PeerKey::Node(nn)));
  let err = auth_to(&tn, &ts, sn, NODE_ALPN_2).await.unwrap_err();
  assert!(err.to_string().contains("not admitted"), "{err}");
}

/// Acceptance test 17: on a pinned node, a `device` or `seal-key` record's
/// X25519 key counts only when signed by its node's current bundle; a
/// legacy peer not upgraded keeps its unsigned format; an unpinned node is
/// as before.
#[tokio::test(flavor = "multi_thread")]
async fn device_keys_count_only_signed_by_the_current_bundle() {
  let dir = tempfile::tempdir().unwrap();
  let d = dir.path();
  let f = Fleet::new();
  let (a, b, l) = (Who::new("a"), Who::new("b"), Who::new("l"));
  let all = [f.admit(&a, 1, f.pin.genesis), f.admit(&b, 1, f.pin.genesis)];
  let ta = spawn(
    d,
    &a,
    Opts {
      fleet: Some(&f),
      statements: all.iter().collect(),
      peers: vec![&l],
      ..Opts::default()
    },
  )
  .await;
  let tb = spawn(
    d,
    &b,
    Opts {
      fleet: Some(&f),
      statements: all.iter().collect(),
      ..Opts::default()
    },
  )
  .await;
  let key = [5u8; 32];
  let k64 = data_encoding::BASE64.encode(&key);
  let signed = tb.state().sign_device_key(&key).unwrap();
  assert!(ta.state().device_key_ok("b", &k64, Some(&signed)));
  assert!(!ta.state().device_key_ok("b", &k64, None), "unsigned");
  let other = data_encoding::BASE64.encode(&[6u8; 32]);
  assert!(
    !ta.state().device_key_ok("b", &other, Some(&signed)),
    "another key"
  );
  let x = SecretBundle::generate();
  let forged = crate::fleet::device_key(f.pin.fleet, b.node, &x, key);
  assert!(
    !ta.state().device_key_ok("b", &k64, Some(&b64(&forged))),
    "not b's bundle"
  );
  assert!(ta.state().device_key_ok("l", &k64, None), "a legacy peer");
  assert!(!ta.state().device_key_ok("nobody", &k64, None));
  let tu = spawn(d, &Who::new("u"), Opts::default()).await;
  assert!(tu.state().sign_device_key(&key).is_none());
  assert!(
    tu.state().device_key_ok("anyone", &k64, None),
    "unpinned: as before"
  );
}

// --- Fable's review of Slice 2 ---------------------------------------

/// Fix 1: a joiner with an ordinary ticket, a fresh name and an admitted
/// node's ID is refused before anything is signed: the victim keeps
/// access, no revocation is written, and the invitation is as after any
/// refused request (still open: the genuine joiner then enrolls with it).
/// `stitch fleet admit` of a new name with a taken ID is refused too.
#[tokio::test(flavor = "multi_thread")]
async fn an_ordinary_ticket_cannot_take_over_another_nodes_id() {
  let dir = tempfile::tempdir().unwrap();
  let d = dir.path();
  let (s, v, x, g) = (Who::new("s"), Who::new("v"), Who::new("x"), Who::new("g"));
  let ts = spawn(d, &s, Opts::default()).await;
  let ts = genesis_on(d, ts, &s, vec![]).await;
  let tv = spawn(d, &v, Opts::default()).await;
  let _tv = enroll(d, &ts, tv, &v, false, vec![]).await;
  let victim = node_of(d, &v);
  let before = trust_of(&ts).await.roster.clone().unwrap();
  let seq = before.access[&victim].seq;

  // x claims v's node ID under a fresh name.
  std::fs::create_dir_all(id_dir(d, &x)).unwrap();
  std::fs::write(id_dir(d, &x).join("node-id"), format!("{victim}\n")).unwrap();
  let tx = spawn(d, &x, Opts::default()).await;
  let ticket = ts
    .net
    .invite2(Duration::from_secs(60), None, Some(local_addrs(&ts)))
    .unwrap();
  let err = tx
    .net
    .enroll(&ticket, &id_dir(d, &x), "x")
    .await
    .unwrap_err();
  assert!(err.to_string().contains("node ID"), "{err}");
  // The seed's own node ID likewise.
  std::fs::write(
    id_dir(d, &x).join("node-id"),
    format!("{}\n", node_of(d, &s)),
  )
  .unwrap();
  assert!(tx.net.enroll(&ticket, &id_dir(d, &x), "x").await.is_err());
  ts.state().forget_trusted();
  let after = trust_of(&ts).await;
  let r = after.roster.clone().unwrap();
  assert_eq!(r.access[&victim].seq, seq, "the victim keeps its admission");
  assert_eq!(r.access[&victim].key, before.access[&victim].key);
  assert!(
    after
      .ingested
      .statements
      .iter()
      .chain(&after.ingested.pending)
      .all(|s| s.kind != crate::trust::Kind::Revocation),
    "no revocation written"
  );
  assert!(!id_dir(d, &x).join("fleet.toml").exists());
  // The invitation is still open: the genuine joiner enrolls with it.
  let tg = spawn(d, &g, Opts::default()).await;
  tg.net.enroll(&ticket, &id_dir(d, &g), "g").await.unwrap();

  // `stitch fleet admit`: a new name with a taken node ID, refused.
  let local = crate::fleet::Local {
    node: victim,
    secret: SecretBundle::generate(),
    dir: d.join("nowhere"),
  };
  let req = crate::fleet::Request::new("y", &local, None);
  let err = ts
    .state()
    .fleet_admit_request(&req, &local.fingerprint(), Reason::Lost)
    .unwrap_err();
  assert!(err.to_string().contains("node ID"), "{err}");
  ts.state().forget_trusted();
  let r = trust_of(&ts).await.roster.clone().unwrap();
  assert_eq!(r.access[&victim].seq, seq);
}

/// Fix 2: a pinned node whose `legacy.toml` is gone restarts with an
/// empty legacy list, never frozen afresh from its v1 peers: an upgraded
/// peer's endpoint, a peer of `peers.toml` and one of an unsigned `peer`
/// record written since are all refused on `/1` and `screen/1`.
#[tokio::test(flavor = "multi_thread")]
async fn a_lost_legacy_toml_reopens_nothing() {
  use std::sync::atomic::Ordering;
  let dir = tempfile::tempdir().unwrap();
  let d = dir.path();
  let f = Fleet::new();
  let (a, b, c, x) = (Who::new("a"), Who::new("b"), Who::new("c"), Who::new("x"));
  let adm_a = f.admit(&a, 1, f.pin.genesis);
  let adm_b = f.admit(&b, 1, f.pin.genesis);
  let opts = || Opts {
    fleet: Some(&f),
    statements: vec![&adm_a, &adm_b],
    peers: vec![&a, &c],
    ..Opts::default()
  };
  let tb = spawn(d, &b, opts()).await;
  let _ = trust_of(&tb).await;
  // An unsigned v1 `peer` record for x, written after the freeze.
  let name: NodeName = "b".parse().unwrap();
  tb.home()
    .publish(
      &name,
      Draft::new(kinds::PEER, Author::node(name.clone()))
        .unwrap()
        .field("name", "x")
        .unwrap()
        .field("endpoint", x.key.public().to_string().as_str())
        .unwrap(),
    )
    .unwrap();
  let legacy = tb.state().legacy().unwrap();
  assert_eq!(legacy.allows_v1(&c.key.public().to_string()), Some("c"));
  assert_eq!(legacy.allows_v1(&a.key.public().to_string()), None);
  assert_eq!(legacy.allows_v1(&x.key.public().to_string()), None);

  tb.net.shutdown().await.unwrap();
  let path = d.join("b/identity/legacy.toml");
  std::fs::remove_file(&path).unwrap();
  // Restarted as the node starts: `with_identity` on what is on disk.
  let id = d.join("b/identity");
  let st = NodeState::new(
    "b".parse().unwrap(),
    BTreeMap::from([(home_repo(), RecordRoot::open(&d.join("b/home")).unwrap())]),
    Index::open_in_memory().unwrap(),
    BlobStore::open(&d.join("b/blobs")).unwrap(),
    {
      let mut p = Peers::default();
      for w in [&a, &c] {
        p.add(Peer {
          name: w.name.into(),
          id: w.key.public().to_string(),
          addrs: vec![],
        })
        .unwrap();
      }
      p
    },
    None,
    POLICY,
  )
  .with_identity(&id)
  .unwrap();
  let legacy = st.legacy().unwrap();
  assert!(
    legacy.peers.is_empty() && path.exists(),
    "an empty list, saved"
  );
  drop(st);
  let tb = spawn(d, &b, opts()).await;
  let reached = counting_handlers(&tb);
  let legacy = tb.state().legacy().unwrap();
  for w in [&a, &c, &x] {
    assert_eq!(
      legacy.allows_v1(&w.key.public().to_string()),
      None,
      "{}",
      w.name
    );
  }
  // No legacy peer left: `/1` and `screen/1` are not even served (a
  // dial gets nothing; bounded here, as an unserved ALPN times out).
  for (w, tag) in [(&a, "copya"), (&c, "copyc"), (&x, "copyx")] {
    let copy = spawn(
      d,
      &Who {
        name: tag,
        key: w.key.clone(),
        node: NodeId::generate(),
        secret: SecretBundle::generate(),
      },
      Opts::default(),
    )
    .await;
    copy
      .state()
      .remember([Peer {
        name: "target".into(),
        id: b.key.public().to_string(),
        addrs: vec![],
      }])
      .unwrap();
    note(&copy, "pushed");
    let short = Duration::from_secs(2);
    assert!(
      copy
        .net
        .sync_within(tb.addr(), &home_repo(), short)
        .await
        .is_err(),
      "{tag}: sync"
    );
    assert!(
      copy
        .net
        .ask_within(tb.addr(), b"q".to_vec(), short)
        .await
        .is_err(),
      "{tag}: shell"
    );
    let screen = tokio::time::timeout(short, copy.net.open_screen(tb.addr())).await;
    assert!(!matches!(screen, Ok(Ok(_))), "{tag}: screen");
    copy.net.shutdown().await.unwrap();
  }
  assert_eq!(
    reached.load(Ordering::SeqCst),
    0,
    "no shell or screen reached"
  );
}

/// Fix 3: a connection that never sends a valid `JoinRequest` (it lacks
/// the secret) gets the inviter's chain only: no admission, route or
/// device statement of any node but the inviter, and no welcome.
#[tokio::test(flavor = "multi_thread")]
async fn a_joiner_without_the_secret_learns_nothing_of_the_fleet() {
  let dir = tempfile::tempdir().unwrap();
  let d = dir.path();
  let (s, b, c) = (Who::new("s"), Who::new("b"), Who::new("c"));
  let ts = spawn(d, &s, Opts::default()).await;
  let ts = genesis_on(d, ts, &s, vec![]).await;
  let tb = spawn(d, &b, Opts::default()).await;
  let tb = enroll(d, &ts, tb, &b, false, vec![]).await;
  let tc = spawn(d, &c, Opts::default()).await;
  let _tc = enroll(d, &ts, tc, &c, false, vec![]).await;
  // b's device key in the seed's set too.
  let key = tb.state().sign_device_key(&[3; 32]).unwrap();
  let dev = Signed::from_bytes(&data_encoding::BASE64.decode(key.as_bytes()).unwrap()).unwrap();
  record(&ts, kinds::DEVICE, "statement", &dev);
  ts.state().forget_trusted();
  let held = trust_of(&ts).await;
  let sn = node_of(d, &s);
  assert!(
    held
      .ingested
      .statements
      .iter()
      .any(|s| s.kind == crate::trust::Kind::Device)
  );

  let ticket = ts
    .net
    .invite2(Duration::from_secs(60), None, Some(local_addrs(&ts)))
    .unwrap();
  let ep = bind_with(
    SecretKey::generate(),
    Discovery::Local,
    None,
    crate::pq::shared_crypto_provider(),
  )
  .await
  .unwrap();
  let (got, end) = crate::pair2::probe_without_secret(&ep, &ticket).await;
  assert!(!end.contains("welcomed"), "{end}");
  assert!(!got.is_empty(), "the inviter's chain came");
  for st in &got {
    use crate::trust::Kind;
    match st.kind {
      Kind::Admission => assert_eq!(st.decode::<Admission>().unwrap().node, sn),
      Kind::Route => assert_eq!(st.decode::<Route>().unwrap().node, sn),
      Kind::Authority | Kind::Batch => {}
      k => panic!("{k:?} sent before the joiner proved anything"),
    }
  }
  ep.close().await;
  // The ticket survives the wrong tag (one failure of five).
  let g = Who::new("g");
  let tg = spawn(d, &g, Opts::default()).await;
  tg.net.enroll(&ticket, &id_dir(d, &g), "g").await.unwrap();
}

/// Fix 4 (Gpt's review): one ticket, two joiners holding it, both past
/// every check at once: exactly one admission is signed, the other is
/// refused, and no second `peer` record is written.
#[tokio::test(flavor = "multi_thread")]
async fn one_ticket_admits_exactly_one_of_two_concurrent_joiners() {
  let dir = tempfile::tempdir().unwrap();
  let d = dir.path();
  let (s, j1, j2) = (Who::new("s"), Who::new("j1"), Who::new("j2"));
  let ts = spawn(d, &s, Opts::default()).await;
  let ts = genesis_on(d, ts, &s, vec![]).await;
  let peers_before = trust_of(&ts).await.roster.clone().unwrap().access.len();
  let (reached, go) = (
    Arc::new(tokio::sync::Barrier::new(3)),
    Arc::new(tokio::sync::Barrier::new(3)),
  );
  *ts.state().pair2_gate.lock().unwrap() = Some((reached.clone(), go.clone()));
  let ticket = ts
    .net
    .invite2(Duration::from_secs(60), None, Some(local_addrs(&ts)))
    .unwrap();
  let t1 = spawn(d, &j1, Opts::default()).await;
  let t2 = spawn(d, &j2, Opts::default()).await;
  let (dir1, dir2) = (id_dir(d, &j1), id_dir(d, &j2));
  let both = async {
    reached.wait().await;
    go.wait().await;
  };
  let (r1, r2, ()) = tokio::join!(
    t1.net.enroll(&ticket, &dir1, "j1"),
    t2.net.enroll(&ticket, &dir2, "j2"),
    both
  );
  assert!(r1.is_ok() ^ r2.is_ok(), "{r1:?} {r2:?}");
  let err = r1.err().or(r2.err()).unwrap();
  assert!(
    err.to_string().contains("wrong or expired invitation"),
    "{err}"
  );
  ts.state().forget_trusted();
  let r = trust_of(&ts).await.roster.clone().unwrap();
  assert_eq!(r.access.len(), peers_before + 1, "exactly one admission");
  let index = ts.state().index.lock().unwrap();
  let admitted: Vec<_> = index
    .records(Some(kinds::PEER))
    .unwrap()
    .into_iter()
    .filter(|r| {
      let n = r.fields.get("name").and_then(|v| v.as_str());
      n == Some("j1") || n == Some("j2")
    })
    .collect();
  assert_eq!(admitted.len(), 1, "one peer record");
}

/// Fix 4: ticket A replaced by B while A's handshake is in flight: A's
/// joiner is refused (it is not admitted under B's policy, nor does it
/// consume B), and B then enrolls with its own `--existing` policy.
#[tokio::test(flavor = "multi_thread")]
async fn a_replaced_ticket_admits_nothing_and_leaves_the_new_one_usable() {
  let dir = tempfile::tempdir().unwrap();
  let d = dir.path();
  let (s, l, n) = (Who::new("s"), Who::new("l"), Who::new("n"));
  // l is a v1 peer of the seed: B will be `--existing l`.
  let tl = spawn(
    d,
    &l,
    Opts {
      peers: vec![&s],
      ..Opts::default()
    },
  )
  .await;
  let ts = spawn(
    d,
    &s,
    Opts {
      peers: vec![&l],
      ..Opts::default()
    },
  )
  .await;
  let ts = genesis_on(d, ts, &s, vec![&l]).await;
  let (reached, go) = (
    Arc::new(tokio::sync::Barrier::new(2)),
    Arc::new(tokio::sync::Barrier::new(2)),
  );
  *ts.state().pair2_gate.lock().unwrap() = Some((reached.clone(), go.clone()));
  let a = ts
    .net
    .invite2(Duration::from_secs(60), None, Some(local_addrs(&ts)))
    .unwrap();
  let tn = spawn(d, &n, Opts::default()).await;
  let dir_n = id_dir(d, &n);
  let joining = tn.net.enroll(&a, &dir_n, "n");
  let replace = async {
    reached.wait().await;
    // A is in flight, past every check: replace it with B.
    let b = ts
      .net
      .invite2(
        Duration::from_secs(60),
        Some("l".into()),
        Some(local_addrs(&ts)),
      )
      .unwrap();
    *ts.state().pair2_gate.lock().unwrap() = None;
    go.wait().await;
    b
  };
  let (ra, b) = tokio::join!(joining, replace);
  let err = ra.unwrap_err();
  assert!(
    err.to_string().contains("wrong or expired invitation"),
    "{err}"
  );
  ts.state().forget_trusted();
  let r = trust_of(&ts).await.roster.clone().unwrap();
  assert!(
    r.access.values().all(|m| m.name != "n"),
    "A admitted nothing"
  );
  // B still open, with its own policy: only `l`, from its v1 endpoint.
  let err = tn.net.enroll(&b, &dir_n, "n").await.unwrap_err();
  assert!(err.to_string().contains("for `l`"), "{err}");
  let e = tl.net.enroll(&b, &id_dir(d, &l), "l").await.unwrap();
  assert_eq!(e.pin, ts.state().identity().unwrap().pin);
  ts.state().forget_trusted();
  let r = trust_of(&ts).await.roster.clone().unwrap();
  let m = r.access.values().find(|m| m.name == "l").unwrap();
  assert_eq!(m.legacy_endpoint, Some(*l.key.public().as_bytes()));
}

/// App service tunnels on `stitch/svc/2`: an admitted node's open is
/// served (its name the authenticated one); once it is revoked, the kept
/// tunnel connection is closed and nothing opens again.
#[tokio::test(flavor = "multi_thread")]
async fn service_tunnels_ride_svc_2_and_a_revocation_closes_them() {
  use tokio::io::{AsyncReadExt, AsyncWriteExt};
  let dir = tempfile::tempdir().unwrap();
  let d = dir.path();
  let f = Fleet::new();
  let (a, b) = (Who::new("a"), Who::new("b"));
  let adm_a = f.admit(&a, 1, f.pin.genesis);
  let adm_b = f.admit(&b, 1, f.pin.genesis);
  let opts = || Opts {
    fleet: Some(&f),
    statements: vec![&adm_a, &adm_b],
    ..Opts::default()
  };
  let ta = spawn(d, &a, opts()).await;
  let tb = spawn(d, &b, opts()).await;
  tb.state().set_svc_handler(Box::new(|peer, open| {
    Box::pin(async move {
      let (x, mut y) = tokio::io::duplex(1024);
      let said = format!("{peer}:{}:{}", open.app, open.service);
      tokio::spawn(async move {
        let _ = y.write_all(said.as_bytes()).await;
        let _ = y.shutdown().await;
        let mut sink = Vec::new();
        let _ = y.read_to_end(&mut sink).await;
      });
      Ok(Box::new(x) as Box<dyn crate::SvcIo>)
    })
  }));
  let open = crate::SvcOpen {
    version: crate::SVC_VERSION,
    thread: "t".into(),
    app: "App".into(),
    service: "gw".into(),
  };
  let mut t = ta.net.open_svc(tb.addr(), &open).await.unwrap();
  let mut got = String::new();
  t.read_to_string(&mut got).await.unwrap();
  assert_eq!(got, "a:App:gw");
  drop(t);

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
  assert!(ta.net.open_svc(tb.addr(), &open).await.is_err());
}

/// `forget_connections` closes accepted connections too (not only dialed ones),
/// so a peer whose network changed does not leave orphan connections open.
#[tokio::test(flavor = "multi_thread")]
async fn forget_connections_closes_accepted_connections() {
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
  assert!(tb.pooled(&PeerKey::Node(a.node)), "tb accepted ta");
  // `tb` only accepted the connection (never dialed `ta`). Forgetting must
  // actually close it so `ta` sees its pooled dialed connection close too.
  tb.net.forget_connections();
  assert!(!tb.pooled(&PeerKey::Node(a.node)));
  for _ in 0..50 {
    if !ta.pooled(&PeerKey::Node(b.node)) {
      break;
    }
    tokio::time::sleep(Duration::from_millis(20)).await;
  }
  assert!(
    !ta.pooled(&PeerKey::Node(b.node)),
    "ta's dialed connection should observe tb closing its accepted side"
  );
}
