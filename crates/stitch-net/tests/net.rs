//! Two nodes over real iroh connections on localhost, without relays.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use iroh::{EndpointAddr, SecretKey};
use stitch_net::{BlobPolicy, Discovery, Net, NodeState, Peer, PeerSync, Peers, Policy, bind};
use stitch_records::{Attachment, Author, BlobHash, Draft, NodeName, Ref};
use stitch_store::{BlobStore, Index, RecordRoot, Role, TaskStatus};

#[path = "../../stitch-node/tests/support/ports.rs"]
mod ports;

#[tokio::test]
async fn configured_port_survives_restart_on_both_families() {
  let key = SecretKey::generate();
  let port = ports::free_port();
  let ipv6 = std::net::UdpSocket::bind(("::", port)).is_ok();
  for _ in 0..2 {
    let ep = bind(key.clone(), Discovery::Local, Some(port))
      .await
      .unwrap();
    let sockets = ep.bound_sockets();
    assert!(sockets.iter().any(|a| a.is_ipv4()), "{sockets:?}");
    assert!(!ipv6 || sockets.iter().any(|a| a.is_ipv6()), "{sockets:?}");
    assert!(
      sockets.iter().all(|a| a.port() == port),
      "{port}: {sockets:?}"
    );
    ep.close().await;
  }
}

#[tokio::test]
async fn configured_port_with_ipv6_taken_still_serves_ipv4() {
  let port = ports::free_port();
  let Ok(_held) = std::net::UdpSocket::bind(("::1", port)) else {
    return;
  };
  let ep = bind(SecretKey::generate(), Discovery::Local, Some(port))
    .await
    .unwrap();
  assert_eq!(
    ep.bound_sockets(),
    [std::net::SocketAddr::from(([0; 4], port))]
  );
  ep.close().await;
}

struct TestNode {
  net: Net,
  key: SecretKey,
}

impl TestNode {
  fn state(&self) -> &Arc<NodeState> {
    self.net.state()
  }

  fn root(&self) -> RecordRoot {
    self.state().roots().remove(0)
  }

  fn name(&self) -> &NodeName {
    &self.state().node
  }

  /// Its endpoint ID alone: reached only on a connection already kept.
  fn addr_unknown(&self) -> EndpointAddr {
    EndpointAddr::new(self.key.public())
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
}

const PHONE: Policy = Policy {
  blobs: BlobPolicy::Lazy,
};
const LAPTOP: Policy = Policy {
  blobs: BlobPolicy::All,
};

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_and_a_laptop_sync_records_and_blobs() {
  let dir = tempfile::tempdir().unwrap();
  let d = dir.path();
  RecordRoot::init(
    &d.join("phone-root"),
    "proj".parse().unwrap(),
    Role::Project,
  )
  .unwrap();
  RecordRoot::init(
    &d.join("laptop-root"),
    "proj".parse().unwrap(),
    Role::Project,
  )
  .unwrap();
  let (pk, lk) = (SecretKey::generate(), SecretKey::generate());
  let phone = node(
    d,
    "phone",
    &d.join("phone-root"),
    PHONE,
    pk.clone(),
    &[("mbp", &lk)],
  )
  .await;
  let laptop = node(
    d,
    "mbp",
    &d.join("laptop-root"),
    LAPTOP,
    lk,
    &[("phone", &pk)],
  )
  .await;

  // The phone writes a task with a photo.
  let photo = vec![42u8; 300_000];
  let hash = phone.state().blobs.put_bytes(&photo).unwrap();
  let task = phone
    .root()
    .publish(
      phone.name(),
      Draft::new("task", Author::user(phone.name().clone()))
        .unwrap()
        .attach(Attachment {
          hash,
          media_type: "image/jpeg".into(),
          name: Some("photo.jpg".into()),
          bytes: photo.len() as u64,
        })
        .body("# From the phone\n"),
    )
    .unwrap();

  let report = phone
    .net
    .sync_with(laptop.addr(), phone.root().repo())
    .await
    .unwrap();
  assert_eq!(report.sent, 1);
  assert!(report.received.is_empty());
  assert_eq!(report.version, 3);

  // The laptop has the record, and fetches the photo once the session is
  // over, on the same connection.
  assert!(laptop.root().read_record(&task.id).is_ok());
  for _ in 0..100 {
    if laptop.state().blobs.contains(&hash) {
      break;
    }
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
  }
  assert!(laptop.state().blobs.contains(&hash));
  assert!(laptop.state().blobs.verify(&hash).unwrap());

  // The laptop answers with a run and its own attachment; the phone, lazy,
  // gets the records but not the blob until it asks.
  let log_blob = laptop.state().blobs.put_bytes(b"build log").unwrap();
  let run = laptop
    .root()
    .publish(
      laptop.name(),
      Draft::new("run", Author::node(laptop.name().clone()))
        .unwrap()
        .reference("task", Ref::to(task.id.clone()))
        .unwrap()
        .attach(Attachment {
          hash: log_blob,
          media_type: "text/plain".into(),
          name: None,
          bytes: 9,
        }),
    )
    .unwrap();
  let report = phone
    .net
    .sync_with(laptop.addr(), phone.root().repo())
    .await
    .unwrap();
  assert_eq!(
    report.received,
    vec![format!("records/{}/{}.md", run.id.month(), run.id)]
  );
  assert_eq!(report.blobs_received, 0);
  assert!(!phone.state().blobs.contains(&log_blob));
  {
    let index = phone.state().index.lock().unwrap();
    assert_eq!(index.task_status(&task.id).unwrap(), TaskStatus::Running);
  }
  assert!(
    phone
      .net
      .fetch_blob(laptop.addr(), &log_blob)
      .await
      .unwrap()
  );
  assert!(phone.state().blobs.contains(&log_blob));
  assert!(
    !phone
      .net
      .fetch_blob(laptop.addr(), &BlobHash::of(b"nobody has this"))
      .await
      .unwrap()
  );

  // From whichever peer holds it, asked at once: one that cannot be
  // reached costs nothing.
  let notes = laptop.state().blobs.put_bytes(b"meeting notes").unwrap();
  let gone =
    EndpointAddr::new(SecretKey::generate().public()).with_ip_addr(([127, 0, 0, 1], 9).into());
  let find = std::time::Duration::from_secs(5);
  assert!(
    phone
      .net
      .fetch_blob_any(&[gone.clone(), laptop.addr()], &notes, find)
      .await
      .unwrap()
  );
  assert!(phone.state().blobs.contains(&notes));
  // A bound: a larger blob is refused before any of it is taken.
  let big = laptop.state().blobs.put_bytes(&[7u8; 4096]).unwrap();
  assert!(
    !phone
      .net
      .fetch_blob_any_max(&[laptop.addr()], &big, find, 4095)
      .await
      .unwrap()
  );
  assert!(!phone.state().blobs.contains(&big));
  assert!(
    phone
      .net
      .fetch_blob_any_max(&[laptop.addr()], &big, find, 4096)
      .await
      .unwrap()
  );
  assert!(phone.state().blobs.contains(&big));
  assert!(
    !phone
      .net
      .fetch_blob_any(&[gone, laptop.addr()], &BlobHash::of(b"nobody"), find)
      .await
      .unwrap()
  );

  // Nothing left to exchange: one round.
  let report = phone
    .net
    .sync_with(laptop.addr(), phone.root().repo())
    .await
    .unwrap();
  assert_eq!(
    (report.rounds, report.sent, report.received.len()),
    (1, 0, 0)
  );

  // A summary: the same on both sides, no session at all.
  let how = PeerSync {
    seal: true,
    connect: std::time::Duration::from_secs(5),
    parallel: 4,
  };
  let repos = [phone.root().repo().clone(), "elsewhere".parse().unwrap()];
  let r = phone
    .net
    .sync_peer(&laptop.addr(), &repos[..1], how)
    .await
    .unwrap();
  assert_eq!((r.same.len(), r.synced.len()), (1, 0), "{r:?}");
  // Something new on the laptop: one session, that repository's only. A
  // repository the peer does not hold is said so, not tried.
  let note = laptop
    .root()
    .publish(
      laptop.name(),
      Draft::new("note", Author::user(laptop.name().clone())).unwrap(),
    )
    .unwrap();
  let r = phone
    .net
    .sync_peer(&laptop.addr(), &repos, how)
    .await
    .unwrap();
  assert_eq!(r.synced.len(), 1, "{r:?}");
  assert_eq!(r.not_held.len(), 1, "{r:?}");
  assert!(r.synced[0].1.as_ref().unwrap().received[0].contains(note.id.as_str()));
  // The laptop syncs back on the connection the phone dialed.
  let r = laptop
    .net
    .sync_peer(&phone.addr_unknown(), &repos[..1], how)
    .await
    .unwrap();
  assert_eq!((r.same.len(), r.synced.len()), (1, 0), "{r:?}");
}

async fn node(
  dir: &Path,
  name: &str,
  root_dir: &Path,
  policy: Policy,
  key: SecretKey,
  peers: &[(&str, &SecretKey)],
) -> TestNode {
  let root = RecordRoot::open(root_dir).unwrap();
  let mut allow = Peers::default();
  for (n, k) in peers {
    allow
      .add(Peer {
        name: n.to_string(),
        id: k.public().to_string(),
        addrs: vec![],
      })
      .unwrap();
  }
  let state = NodeState::new(
    name.parse().unwrap(),
    BTreeMap::from([(root.repo().clone(), root)]),
    Index::open_in_memory().unwrap(),
    BlobStore::open(&dir.join(format!("{name}-blobs"))).unwrap(),
    allow,
    None,
    policy,
  );
  let endpoint = bind(key.clone(), Discovery::Local, None).await.unwrap();
  TestNode {
    net: Net::spawn(endpoint, Arc::new(state)),
    key,
  }
}

#[tokio::test(flavor = "multi_thread")]
async fn strangers_and_unknown_repositories_are_refused() {
  let dir = tempfile::tempdir().unwrap();
  let d = dir.path();
  let a_key = SecretKey::generate();
  let b_key = SecretKey::generate();
  let stranger_key = SecretKey::generate();
  RecordRoot::init(&d.join("a"), "proj".parse().unwrap(), Role::Project).unwrap();
  RecordRoot::init(&d.join("b"), "other".parse().unwrap(), Role::Project).unwrap();
  RecordRoot::init(&d.join("s"), "proj".parse().unwrap(), Role::Project).unwrap();
  let a = node(d, "a", &d.join("a"), PHONE, a_key.clone(), &[("b", &b_key)]).await;
  let b = node(
    d,
    "b",
    &d.join("b"),
    LAPTOP,
    b_key.clone(),
    &[("a", &a_key)],
  )
  .await;
  let stranger = node(d, "s", &d.join("s"), PHONE, stranger_key, &[("a", &a_key)]).await;

  // b holds no `proj`.
  let err = a
    .net
    .sync_with(b.addr(), a.root().repo())
    .await
    .unwrap_err();
  assert!(err.to_string().contains("not held here"), "{err}");
  // a does not know the stranger: the connection is closed on it.
  let err = stranger
    .net
    .sync_with(a.addr(), stranger.root().repo())
    .await
    .unwrap_err();
  assert!(
    err.to_string().contains("not one of this user's nodes"),
    "{err}"
  );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_of_version_2_is_synced_as_before() {
  let dir = tempfile::tempdir().unwrap();
  let d = dir.path();
  RecordRoot::init(&d.join("new"), "proj".parse().unwrap(), Role::Project).unwrap();
  RecordRoot::init(&d.join("old"), "proj".parse().unwrap(), Role::Project).unwrap();
  let (nk, ok) = (SecretKey::generate(), SecretKey::generate());
  let new = node(
    d,
    "new",
    &d.join("new"),
    LAPTOP,
    nk.clone(),
    &[("old", &ok)],
  )
  .await;
  let old = {
    let root = RecordRoot::open(&d.join("old")).unwrap();
    let mut allow = Peers::default();
    allow
      .add(Peer {
        name: "new".into(),
        id: nk.public().to_string(),
        addrs: vec![],
      })
      .unwrap();
    let mut state = NodeState::new(
      "old".parse().unwrap(),
      BTreeMap::from([(root.repo().clone(), root)]),
      Index::open_in_memory().unwrap(),
      BlobStore::open(&d.join("old-blobs")).unwrap(),
      allow,
      None,
      LAPTOP,
    );
    state.speaks = 2;
    let endpoint = bind(ok.clone(), Discovery::Local, None).await.unwrap();
    TestNode {
      net: Net::spawn(endpoint, Arc::new(state)),
      key: ok,
    }
  };
  let photo = vec![7u8; 100_000];
  let hash = old.state().blobs.put_bytes(&photo).unwrap();
  old
    .root()
    .publish(
      old.name(),
      Draft::new("task", Author::user(old.name().clone()))
        .unwrap()
        .attach(Attachment {
          hash,
          media_type: "image/jpeg".into(),
          name: None,
          bytes: photo.len() as u64,
        }),
    )
    .unwrap();
  let how = PeerSync {
    seal: true,
    connect: std::time::Duration::from_secs(5),
    parallel: 4,
  };
  // The new node's summary goes unanswered: every repository is synced in
  // version 2, blobs inside the session.
  let r = new
    .net
    .sync_peer(&old.addr(), &[new.root().repo().clone()], how)
    .await
    .unwrap();
  assert_eq!(r.version, 2);
  let s = r.synced[0].1.as_ref().unwrap();
  assert_eq!(
    (s.version, s.received.len(), s.blobs_received),
    (2, 1, 1),
    "{s:?}"
  );
  assert!(new.state().blobs.contains(&hash));
  // The old node syncs with the new one as it always did.
  new
    .root()
    .publish(
      new.name(),
      Draft::new("note", Author::user(new.name().clone())).unwrap(),
    )
    .unwrap();
  let s = old
    .net
    .sync_with(new.addr(), old.root().repo())
    .await
    .unwrap();
  assert_eq!((s.version, s.received.len()), (2, 1), "{s:?}");
  // And again from the new side, on what it learned.
  let r = new
    .net
    .sync_peer(&old.addr(), &[new.root().repo().clone()], how)
    .await
    .unwrap();
  assert_eq!((r.version, r.synced.len()), (2, 1));
}

/// A sync that worked reached the peer, over a connection kept since or
/// a new one: `peer ls` (and "not delivered yet") read when it last was.
#[test]
fn a_sync_that_worked_counts_as_reaching_the_peer() {
  let dir = tempfile::tempdir().unwrap();
  let d = dir.path();
  let root_dir = d.join("a");
  RecordRoot::init(&root_dir, "proj".parse().unwrap(), Role::Project).unwrap();
  let root = RecordRoot::open(&root_dir).unwrap();
  let state = NodeState::new(
    "a".parse().unwrap(),
    BTreeMap::from([(root.repo().clone(), root)]),
    Index::open_in_memory().unwrap(),
    BlobStore::open(&d.join("blobs")).unwrap(),
    Peers::default(),
    None,
    PHONE,
  );
  state.note_failed("b", "not reached within 10s");
  state.note_synced("b", std::time::Duration::from_millis(90));
  let seen = state.seen().peer["b"].clone();
  let now = std::time::SystemTime::now()
    .duration_since(std::time::UNIX_EPOCH)
    .unwrap()
    .as_secs();
  assert!(seen.reached.is_some_and(|r| now - r < 5), "{seen:?}");
  assert_eq!(
    (seen.failed, seen.error, seen.sync_ms),
    (None, None, Some(90))
  );
}

/// A kept connection is re-sampled: the handshake's path (the relay, before
/// iroh punches through) must not stay in `peers-seen` forever.
#[tokio::test(flavor = "multi_thread")]
async fn a_kept_connection_refreshes_the_seen_path() {
  let dir = tempfile::tempdir().unwrap();
  let d = dir.path();
  for r in ["phone-root", "laptop-root"] {
    RecordRoot::init(&d.join(r), "proj".parse().unwrap(), Role::Project).unwrap();
  }
  let (pk, lk) = (SecretKey::generate(), SecretKey::generate());
  let phone = node(
    d,
    "phone",
    &d.join("phone-root"),
    PHONE,
    pk.clone(),
    &[("mbp", &lk)],
  )
  .await;
  let laptop = node(
    d,
    "mbp",
    &d.join("laptop-root"),
    LAPTOP,
    lk,
    &[("phone", &pk)],
  )
  .await;

  phone
    .net
    .sync_with(laptop.addr(), phone.root().repo())
    .await
    .unwrap();
  assert_eq!(
    phone.state().seen().peer["mbp"].path,
    Some(stitch_net::PathKind::Direct)
  );

  // The stale handshake sample.
  phone
    .state()
    .set_seen_path("mbp", Some(stitch_net::PathKind::Relay));
  // Second exchange, on the kept connection.
  phone
    .net
    .sync_with(laptop.addr_unknown(), phone.root().repo())
    .await
    .unwrap();
  assert_eq!(
    phone.state().seen().peer["mbp"].path,
    Some(stitch_net::PathKind::Direct)
  );
}

#[tokio::test(flavor = "multi_thread")]
async fn screen_stream_transfers_frames_and_rejects_untrusted() {
  use stitch_net::{
    SCREEN_VERSION, ScreenButton, ScreenClientMsg, ScreenCodec, ScreenInput, ScreenServerMsg,
    ScreenTarget,
  };

  let dir = tempfile::tempdir().unwrap();
  let d = dir.path();
  for name in ["phone-root", "desktop-root", "stranger-root"] {
    RecordRoot::init(&d.join(name), "proj".parse().unwrap(), Role::Project).unwrap();
  }
  let (pk, dk, sk) = (
    SecretKey::generate(),
    SecretKey::generate(),
    SecretKey::generate(),
  );
  let phone = node(
    d,
    "phone",
    &d.join("phone-root"),
    PHONE,
    pk.clone(),
    &[("desktop", &dk)],
  )
  .await;
  let desktop = node(
    d,
    "desktop",
    &d.join("desktop-root"),
    LAPTOP,
    dk.clone(),
    &[("phone", &pk)],
  )
  .await;
  let stranger = node(
    d,
    "stranger",
    &d.join("stranger-root"),
    PHONE,
    sk,
    &[("desktop", &dk)],
  )
  .await;

  desktop
    .state()
    .set_screen_handler(Box::new(|peer, mut stream| {
      Box::pin(async move {
        assert_eq!(peer, "phone");
        let hello = stream.recv_client().await.unwrap();
        assert!(matches!(hello, ScreenClientMsg::Hello { version: 1, .. }));
        stream
          .send_server(&ScreenServerMsg::Welcome {
            version: SCREEN_VERSION,
            node: "desktop".into(),
            target: ScreenTarget {
              id: "display:0".into(),
              title: "Main".into(),
              kind: "display".into(),
              width: 1920,
              height: 1080,
              interactive: true,
            },
            handoff: Some("dh-1".into()),
            reason: Some("log in".into()),
          })
          .await
          .unwrap();
        stream
          .send_server(&ScreenServerMsg::Frame {
            seq: 1,
            width: 1920,
            height: 1080,
            encoded_width: 960,
            encoded_height: 540,
            codec: ScreenCodec::Jpeg,
            data: vec![0xff, 0xd8, 0xff, 0xd9],
          })
          .await
          .unwrap();
        let input = stream.recv_client().await.unwrap();
        assert!(matches!(
          input,
          ScreenClientMsg::Input(ScreenInput::Click {
            button: ScreenButton::Left,
            ..
          })
        ));
        let back = stream.recv_client().await.unwrap();
        assert!(matches!(back, ScreenClientMsg::HandBack { done: true, .. }));
        stream
          .send_server(&ScreenServerMsg::Ended {
            reason: "handed back".into(),
          })
          .await
          .unwrap();
        stream.finish().await;
      })
    }));

  // Trusted peer connects, receives frame, sends input and hands back.
  let mut s = phone.net.open_screen(desktop.addr()).await.unwrap();
  s.send_client(&ScreenClientMsg::Hello {
    version: SCREEN_VERSION,
    handoff: Some("dh-1".into()),
    target: None,
    fps: 8,
    max_width: 1280,
    quality: 70,
  })
  .await
  .unwrap();
  let welcome = s.recv_server().await.unwrap();
  assert!(matches!(
    welcome,
    ScreenServerMsg::Welcome {
      handoff: Some(ref h),
      ..
    } if h == "dh-1"
  ));
  let frame = s.recv_server().await.unwrap();
  assert!(matches!(
    frame,
    ScreenServerMsg::Frame {
      seq: 1,
      codec: ScreenCodec::Jpeg,
      ..
    }
  ));
  s.send_client(&ScreenClientMsg::Input(ScreenInput::Click {
    x: 100.0,
    y: 200.0,
    button: ScreenButton::Left,
    count: 1,
  }))
  .await
  .unwrap();
  s.send_client(&ScreenClientMsg::HandBack {
    done: true,
    note: Some("logged in".into()),
  })
  .await
  .unwrap();
  let ended = s.recv_server().await.unwrap();
  assert!(matches!(ended, ScreenServerMsg::Ended { .. }));
  s.close();

  // Untrusted peer cannot stream.
  if let Ok(mut bad) = stranger.net.open_screen(desktop.addr()).await {
    let _ = bad
      .send_client(&ScreenClientMsg::Hello {
        version: SCREEN_VERSION,
        handoff: None,
        target: None,
        fps: 5,
        max_width: 800,
        quality: 60,
      })
      .await;
    assert!(bad.recv_server().await.is_err());
  }
}

#[tokio::test(flavor = "multi_thread")]
async fn service_tunnels_carry_bytes_and_refuse_strangers_and_refusals() {
  use stitch_net::{SVC_VERSION, SvcError, SvcIo, SvcOpen, SvcRefusal};
  use tokio::io::{AsyncReadExt, AsyncWriteExt};

  let dir = tempfile::tempdir().unwrap();
  let d = dir.path();
  for name in ["phone-root", "desktop-root", "stranger-root"] {
    RecordRoot::init(&d.join(name), "proj".parse().unwrap(), Role::Project).unwrap();
  }
  let (pk, dk, sk) = (
    SecretKey::generate(),
    SecretKey::generate(),
    SecretKey::generate(),
  );
  let phone = node(
    d,
    "phone",
    &d.join("phone-root"),
    PHONE,
    pk.clone(),
    &[("desktop", &dk)],
  )
  .await;
  let desktop = node(
    d,
    "desktop",
    &d.join("desktop-root"),
    LAPTOP,
    dk.clone(),
    &[("phone", &pk)],
  )
  .await;
  let stranger = node(
    d,
    "stranger",
    &d.join("stranger-root"),
    PHONE,
    sk,
    &[("desktop", &dk)],
  )
  .await;

  let open = |service: &str| SvcOpen {
    version: SVC_VERSION,
    thread: "t".into(),
    app: "App".into(),
    service: service.into(),
  };

  // No handler yet: refused as unavailable.
  match phone.net.open_svc(desktop.addr(), &open("echo")).await {
    Err(SvcError::Refused(SvcRefusal::Unavailable, _)) => {}
    Err(e) => panic!("unexpected: {e}"),
    Ok(_) => panic!("served without a handler"),
  }

  // The host's handler: `echo` is an in-memory echo, `nope` is refused.
  desktop.state().set_svc_handler(Box::new(|peer, open| {
    Box::pin(async move {
      assert_eq!(peer, "phone");
      match open.service.as_str() {
        "echo" => {
          let (a, mut b) = tokio::io::duplex(1 << 16);
          tokio::spawn(async move {
            let mut buf = vec![0u8; 1 << 16];
            loop {
              let n = b.read(&mut buf).await.unwrap_or(0);
              if n == 0 {
                break;
              }
              if b.write_all(&buf[..n]).await.is_err() {
                break;
              }
            }
          });
          Ok(Box::new(a) as Box<dyn SvcIo>)
        }
        "slow" => Err((SvcRefusal::Starting, "starting".to_owned())),
        _ => Err((SvcRefusal::Consent, "not granted".to_owned())),
      }
    })
  }));

  // Several tunnels on the one connection kept, a large payload each.
  let payload = payload_of(3 * 1024 * 1024);
  for _ in 0..3 {
    let mut t = phone
      .net
      .open_svc(desktop.addr(), &open("echo"))
      .await
      .unwrap();
    let (mut r, mut w) = tokio::io::split(&mut t);
    let sent = payload.clone();
    let (wrote, back) = tokio::join!(
      async move {
        w.write_all(&sent).await.unwrap();
        w.shutdown().await.unwrap();
      },
      async move {
        let mut back = vec![0u8; 3 * 1024 * 1024];
        r.read_exact(&mut back).await.unwrap();
        back
      }
    );
    let () = wrote;
    assert!(back == payload);
  }

  match phone.net.open_svc(desktop.addr(), &open("nope")).await {
    Err(SvcError::Refused(SvcRefusal::Consent, why)) => assert_eq!(why, "not granted"),
    Err(e) => panic!("unexpected: {e}"),
    Ok(_) => panic!("refused service served"),
  }

  // A service started on demand, not up yet: `Starting` for a dialer of
  // version 2, `Down` for one of version 1, which cannot read it.
  match phone.net.open_svc(desktop.addr(), &open("slow")).await {
    Err(SvcError::Refused(SvcRefusal::Starting, why)) => assert_eq!(why, "starting"),
    Err(e) => panic!("unexpected: {e}"),
    Ok(_) => panic!("a starting service served"),
  }
  let old = SvcOpen {
    version: 1,
    ..open("slow")
  };
  match phone.net.open_svc(desktop.addr(), &old).await {
    Err(SvcError::Refused(SvcRefusal::Down, why)) => assert_eq!(why, "starting"),
    Err(e) => panic!("unexpected: {e}"),
    Ok(_) => panic!("a starting service served"),
  }
  // A version the serving node does not speak is refused as unavailable
  // (as a node of an older build refuses version 2): the dialer asks
  // again in the oldest version, and is served.
  let future = SvcOpen {
    version: 99,
    ..open("echo")
  };
  let mut t = phone
    .net
    .open_svc(desktop.addr(), &future)
    .await
    .expect("served in the oldest version");
  t.write_all(b"hi").await.unwrap();
  let mut back = [0u8; 2];
  t.read_exact(&mut back).await.unwrap();
  assert_eq!(&back, b"hi");
  drop(t);

  // A stranger is not let in at all.
  assert!(matches!(
    stranger.net.open_svc(desktop.addr(), &open("echo")).await,
    Err(SvcError::Unreachable(_))
  ));
}

/// Bulk transfers use a dedicated `stitch/transfer/1` connection isolated from
/// sync, stream directly from registered source files (`TransferSources`) with
/// zero staging copy, resume from an interrupted partial file on disk, and
/// survive concurrent sync + main-link `drop_link` without dropping live `Ask`
/// RPCs.
#[tokio::test(flavor = "multi_thread")]
async fn transfer_uses_dedicated_connection_resumes_and_isolates_from_sync() {
  use std::collections::HashMap;
  use std::time::Duration;

  let dir = tempfile::tempdir().unwrap();
  let d = dir.path();
  RecordRoot::init(&d.join("a-root"), "home".parse().unwrap(), Role::Home).unwrap();
  RecordRoot::init(&d.join("b-root"), "home".parse().unwrap(), Role::Home).unwrap();
  let (ka, kb) = (SecretKey::generate(), SecretKey::generate());
  let sender = node(
    d,
    "sender",
    &d.join("a-root"),
    LAPTOP,
    ka.clone(),
    &[("receiver", &kb)],
  )
  .await;
  let receiver = node(
    d,
    "receiver",
    &d.join("b-root"),
    LAPTOP,
    kb.clone(),
    &[("sender", &ka)],
  )
  .await;

  // Register a 4 MB source file directly in `transfer_sources` (never copied into `blobs`).
  let big_data = payload_of(4 * 1024 * 1024);
  let big_hash = BlobHash::of(&big_data);
  let big_src = d.join("big.bin");
  std::fs::write(&big_src, &big_data).unwrap();
  let small_data = payload_of(128 * 1024);
  let small_hash = BlobHash::of(&small_data);
  let small_src = d.join("small.bin");
  std::fs::write(&small_src, &small_data).unwrap();
  let mut map = HashMap::new();
  map.insert(*big_hash.0.as_bytes(), big_src);
  map.insert(*small_hash.0.as_bytes(), small_src);
  let lease = sender.state().transfer_sources().register(map);

  // Pre-seed the first 1 MB of the partial file on the receiver to verify resume.
  let big_part = d.join("recv_big.part");
  std::fs::write(&big_part, &big_data[..1024 * 1024]).unwrap();
  let small_part = d.join("recv_small.part");

  // Warm up the sync connection, then run heavy transfer + small transfer +
  // sync concurrently.
  let report0 = receiver
    .net
    .sync_with(sender.addr(), receiver.root().repo())
    .await
    .unwrap();
  assert_eq!(report0.version, 3);

  let repo = receiver.root().repo().clone();
  let (big_res, small_res, sync_res) = tokio::join!(
    receiver.net.fetch_transfer_blob_to_path(
      sender.addr(),
      &big_hash,
      &big_part,
      Duration::from_secs(10),
    ),
    receiver.net.fetch_transfer_blob_to_path(
      sender.addr(),
      &small_hash,
      &small_part,
      Duration::from_secs(10),
    ),
    receiver.net.sync_with(sender.addr(), &repo),
  );
  let big_out = big_res.unwrap();
  assert!(big_out.found);
  assert_eq!(big_out.resumed_from, 1024 * 1024);
  assert_eq!(big_out.bytes_received, 3 * 1024 * 1024);
  assert_eq!(big_out.total_bytes, 4 * 1024 * 1024);
  assert!(std::fs::read(&big_part).unwrap() == big_data);

  let small_out = small_res.unwrap();
  assert!(small_out.found);
  assert_eq!(small_out.resumed_from, 0);
  assert!(std::fs::read(&small_part).unwrap() == small_data);
  sync_res.unwrap();

  // Dedicated transfer connection was established separately from sync.
  assert!(receiver.net.has_transfer_link(&sender.key.public()).await);

  // An in-flight long `Ask` on the main connection survives a concurrent
  // `ask_again_within` timeout (`Error::Stale` -> `drop_link`), proving sync
  // timeouts no longer close a live connection under active `TransferReceive`
  // or other `Ask` streams.
  let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
  let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
  let started_tx = Arc::new(std::sync::Mutex::new(Some(started_tx)));
  let release_rx = Arc::new(tokio::sync::Mutex::new(Some(release_rx)));
  sender.state().set_answerer(Box::new(move |_peer, q| {
    let started_tx = started_tx.clone();
    let release_rx = release_rx.clone();
    Box::pin(async move {
      if q == b"long" {
        if let Some(tx) = started_tx.lock().unwrap().take() {
          let _ = tx.send(());
        }
        let rx = release_rx.lock().await.take().unwrap();
        let _ = rx.await;
        b"long-done".to_vec()
      } else {
        // Deliberately slow reply to trigger `ask_again_within` Stale timeout.
        tokio::time::sleep(Duration::from_millis(600)).await;
        b"slow-done".to_vec()
      }
    })
  }));

  let (long_ans, stale_res) =
    tokio::join!(receiver.net.ask(sender.addr(), b"long".to_vec()), async {
      started_rx.await.unwrap();
      // Trigger `Error::Stale` on the kept main connection with a 100 ms reply timeout.
      let r = receiver
        .net
        .ask_again_within(
          sender.addr(),
          b"slow".to_vec(),
          Duration::from_secs(5),
          Duration::from_millis(100),
        )
        .await;
      // Release the long Ask after `drop_link` ran: it must STILL succeed!
      let _ = release_tx.send(());
      r
    });
  assert!(stale_res.is_err(), "short-timeout slow ask should time out");
  assert_eq!(
    long_ans.expect("in-flight long Ask must survive sync/stale drop_link"),
    b"long-done"
  );

  // Releasing the sender lease stops serving the source file.
  sender.state().transfer_sources().release_lease(lease);
  let missing_part = d.join("after_release.part");
  let after = receiver
    .net
    .fetch_transfer_blob_to_path(
      sender.addr(),
      &small_hash,
      &missing_part,
      Duration::from_secs(5),
    )
    .await
    .unwrap();
  assert!(!after.found);
  assert!(!missing_part.exists());

  receiver.net.shutdown().await.unwrap();
  sender.net.shutdown().await.unwrap();
}

fn payload_of(n: usize) -> Vec<u8> {
  (0..n).map(|i| (i % 251) as u8).collect()
}
