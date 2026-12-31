//! Zero-touch migration to Peer identity v2 on running nodes (design
//! §2.6, *Zero-touch migration*), Gpt's scenario: a phone and two
//! desktops paired on v1, the phone registered for pushes, then offline.
//! One desktop is marked as seed while a turn waits on the model. The
//! other desktop discovers it and migrates; the turn ends normally. The
//! returning phone discovers the seed from v1 records alone, no ticket,
//! prompt or re-registration. The seed's notice of the phone's admission
//! is pushed to it at once, sealed for the key it registered on v1; and
//! its records reach it over a verified `/2` (its `/1` is cut). A node
//! with no seed configured writes nothing of v2.

#[path = "support/ports.rs"]
mod ports;
use ports::{bind_on, free_port};
#[path = "support/restart.rs"]
mod restart_support;
use restart_support::restart;

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use serde_json::{Value, json};
use stitch_net::{BlobPolicy, Net, NodeState, Peers, Policy, Ticket};
use stitch_node::api::{Reply, Request};
use stitch_node::client::Client;
use stitch_node::config::{ApnsSettings, AppsSettings, Config, ProviderConfig};
use stitch_node::keys::{self, Store};
use stitch_store::{BlobStore, Index, RecordRoot, Role};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

type Seen = Arc<Mutex<Vec<(String, Value)>>>;

/// Reads one HTTP request: its path and JSON body.
async fn read_request(sock: &mut tokio::net::TcpStream) -> (String, Value) {
  let mut buf = Vec::new();
  let mut chunk = [0u8; 65536];
  loop {
    let n = sock.read(&mut chunk).await.unwrap();
    if n == 0 {
      return (String::new(), Value::Null);
    }
    buf.extend_from_slice(&chunk[..n]);
    if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
      let head = String::from_utf8_lossy(&buf[..end]).to_ascii_lowercase();
      let len: usize = head
        .lines()
        .find_map(|l| {
          l.strip_prefix("content-length:")
            .map(|v| v.trim().parse().unwrap())
        })
        .unwrap_or(0);
      while buf.len() < end + 4 + len {
        let n = sock.read(&mut chunk).await.unwrap();
        buf.extend_from_slice(&chunk[..n]);
      }
      let path = head
        .split_whitespace()
        .nth(1)
        .unwrap_or_default()
        .to_owned();
      let body = serde_json::from_slice(&buf[end + 4..end + 4 + len]).unwrap_or(Value::Null);
      return (path, body);
    }
  }
}

/// A server answering every request with `respond(n)` (the `n`th), after
/// `gate` opens for the first one; each request recorded.
async fn serve(
  gate: Option<tokio::sync::watch::Receiver<bool>>,
  respond: impl Fn(usize) -> String + Send + Sync + 'static,
) -> (String, Seen) {
  let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
  let base = format!("http://{}", listener.local_addr().unwrap());
  let seen: Seen = Arc::default();
  let log = seen.clone();
  let respond = Arc::new(respond);
  tokio::spawn(async move {
    let mut n = 0;
    loop {
      let (mut sock, _) = listener.accept().await.unwrap();
      let i = n;
      n += 1;
      let (log, respond, mut gate) = (log.clone(), respond.clone(), gate.clone());
      tokio::spawn(async move {
        let got = read_request(&mut sock).await;
        log.lock().unwrap().push(got);
        if i == 0
          && let Some(g) = gate.as_mut()
        {
          let _ = g.wait_for(|open| *open).await;
        }
        let _ = sock.write_all(respond(i).as_bytes()).await;
        let _ = sock.shutdown().await;
      });
    }
  });
  (base, seen)
}

fn sse(events: Vec<(&str, Value)>) -> String {
  let body: String = events
    .iter()
    .map(|(n, d)| format!("event: {n}\ndata: {d}\n\n"))
    .collect();
  format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n{body}")
}

fn answer(text: &str) -> String {
  sse(vec![
    (
      "message_start",
      json!({"type": "message_start", "message": {"model": "claude-opus-5-5", "usage": {"input_tokens": 80}}}),
    ),
    (
      "content_block_start",
      json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
    ),
    (
      "content_block_delta",
      json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}}),
    ),
    (
      "content_block_stop",
      json!({"type": "content_block_stop", "index": 0}),
    ),
    (
      "message_delta",
      json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 5}}),
    ),
    ("message_stop", json!({"type": "message_stop"})),
  ])
}

const OK: &str = "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 11\r\nconnection: close\r\n\r\n{\"ok\":true}";

fn config(data: &Path, name: &str, port: u16, anthropic: &str) {
  let mut c = Config {
    node: Some(name.into()),
    discovery: Some("local".into()),
    sync_interval_secs: Some(0),
    threads: Some(stitch_node::config::ThreadSettings {
      titles: Some(false),
      ..Default::default()
    }),
    port: Some(port),
    apps: Some(AppsSettings {
      port: Some(0),
      ..Default::default()
    }),
    ..Config::default()
  };
  c.providers.insert(
    "anthropic".into(),
    ProviderConfig {
      kind: "anthropic".into(),
      base_url: Some(anthropic.into()),
      ..ProviderConfig::default()
    },
  );
  c.save(data).unwrap();
  keys::set(data, "anthropic", "sk-test", Store::File).unwrap();
}

fn enable_seed(data: &Path) {
  stitch_net::set_migrate_seed_marker(&data.join("identity"), true).unwrap();
}

/// Joins `data` to the inviter of `ticket`, as `stitch join` does.
async fn join(data: &Path, name: &str, port: u16, ticket: &Ticket) {
  let key = stitch_net::load_or_create_key(&data.join("node.key")).unwrap();
  let index = || Index::open(&data.join("index.sqlite")).unwrap();
  let state = |roots| {
    let peers_path = data.join("peers.toml");
    NodeState::new(
      name.parse().unwrap(),
      roots,
      index(),
      BlobStore::open(&data.join("blobs")).unwrap(),
      Peers::load(&peers_path).unwrap(),
      Some(peers_path),
      Policy {
        blobs: BlobPolicy::Lazy,
      },
    )
  };
  let endpoint = bind_on(&key, port).await;
  let net = Net::spawn(endpoint, Arc::new(state(Default::default())));
  let joined = net.join(ticket).await.unwrap();
  net.shutdown().await.unwrap();
  let repo = joined.home.expect("the inviter holds the home workspace");
  let root = RecordRoot::init(&data.join("home"), repo.parse().unwrap(), Role::Home).unwrap();
  index().refresh(&root).unwrap();
  let roots = [(root.repo().clone(), root.clone())].into_iter().collect();
  let endpoint = bind_on(&key, port).await;
  let net = Net::spawn(endpoint, Arc::new(state(roots)));
  net
    .sync_with(joined.inviter.addr().unwrap(), root.repo())
    .await
    .unwrap();
  net.shutdown().await.unwrap();
}

async fn until(what: &str, mut ok: impl AsyncFnMut() -> bool) {
  for _ in 0..600 {
    if ok().await {
      return;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
  }
  panic!("timed out waiting for {what}");
}

fn records(data: &Path, kind: &str) -> Vec<stitch_store::IndexedRecord> {
  Index::open(&data.join("index.sqlite"))
    .unwrap()
    .records(Some(kind))
    .unwrap()
}

fn journal_state(data: &Path) -> Option<String> {
  stitch_net::MigrateJournal::load(&data.join("identity"))
    .ok()?
    .state
}

fn chat(text: &str) -> Request {
  Request::Chat {
    thread: None,
    text: text.into(),
    attachments: vec![],
    model: None,
    repo: None,
    cwd: None,
    global: true,
    env: Vec::new(),
    tools: Vec::new(),
    skills: Vec::new(),
    place: None,
    memory: None,
    end_user: None,
    node: None,
    spoken: false,
    scopes: Vec::new(),
    ttl_secs: None,
  }
}

async fn ticket(c: &mut Client) -> Ticket {
  let Reply::Ticket(t) = c.request(&Request::Invite { ttl_secs: 60 }).await.unwrap() else {
    panic!()
  };
  t.parse().unwrap()
}

async fn sync(c: &mut Client) {
  let _ = c.request(&Request::Sync { peer: None }).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn generic_desktop_and_record_only_phone_migrate_live_and_keep_pushes() {
  // Passes a second apart (the default is a minute).
  stitch_node::fleet_migrate::set_pass_interval(Duration::from_secs(1));
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let (open, gate) = tokio::sync::watch::channel(false);
  let (mac_api, mac_sent) = serve(Some(gate), |i| {
    answer(if i == 0 {
      "during-the-move"
    } else {
      "after-the-move"
    })
  })
  .await;
  let (other_api, _) = serve(None, |_| answer("unused")).await;
  let (relay, relayed) = serve(None, |_| OK.to_owned()).await;
  let (phone, mac, pi) = (d.join("phone"), d.join("mac"), d.join("pi"));
  let (phone_port, mac_port, pi_port) = (free_port(), free_port(), free_port());
  config(&phone, "phone", phone_port, &other_api);
  config(&mac, "mac", mac_port, &mac_api);
  config(&pi, "pi", pi_port, &other_api);
  let mut c = Config::load(&mac).unwrap();
  c.apns = Some(ApnsSettings {
    relay: Some(relay.clone()),
    ..Default::default()
  });
  c.save(&mac).unwrap();
  let home = RecordRoot::init(&d.join("phone-home"), "home".parse().unwrap(), Role::Home).unwrap();
  Index::open(&phone.join("index.sqlite"))
    .unwrap()
    .refresh(&home)
    .unwrap();

  // Paired on v1: the phone invites the Mac, the Mac the Pi.
  let phone_node = restart(&phone).await;
  let mut p = Client::connect(&phone).await.unwrap();
  let t = ticket(&mut p).await;
  join(&mac, "mac", mac_port, &t).await;
  let mac_node = restart(&mac).await;
  let mut m = Client::connect(&mac).await.unwrap();
  let t = ticket(&mut m).await;
  join(&pi, "pi", pi_port, &t).await;
  let pi_node = restart(&pi).await;
  let mut r = Client::connect(&pi).await.unwrap();

  // Publishing a synced secret registers a real v1 sealing key.
  let reply = p
    .request(&Request::Secret {
      cwd: None,
      op: stitch_node::api::SecretOp::Set {
        name: "example".into(),
        scope: "global".into(),
        value: Some("fixture".into()),
        device_only: Some(false),
        file: true,
      },
    })
    .await
    .unwrap();
  assert!(matches!(reply, Reply::Lines(_)), "{reply:?}");
  // The phone registers for pushes on v1: its token, its key.
  let private = [9u8; 32];
  let public =
    base64::engine::general_purpose::STANDARD.encode(stitch_node::apns::public_of(&private));
  let token = "beef".repeat(16);
  let reply = p
    .request(&Request::RegisterDevice {
      token: token.clone(),
      env: "sandbox".into(),
      key: public.clone(),
    })
    .await
    .unwrap();
  assert!(matches!(reply, Reply::Ok), "{reply:?}");
  let voip = "cafe".repeat(16);
  let reply = p
    .request(&Request::RegisterVoip {
      token: voip.clone(),
      env: "sandbox".into(),
      key: public.clone(),
    })
    .await
    .unwrap();
  assert!(matches!(reply, Reply::Ok), "{reply:?}");
  until(
    "the phone's registration on the Mac and the Pi",
    async || {
      sync(&mut p).await;
      sync(&mut m).await;
      sync(&mut r).await;
      [&mac, &pi].iter().all(|n| {
        records(n, "device").iter().any(|r| {
          r.fields.get("token") == Some(&json!(token)) && r.fields.get("voip") == Some(&json!(voip))
        })
      })
    },
  )
  .await;
  // As the inviter, this phone knows the seed only from its v1 peer record.
  drop(p);
  phone_node.stop().await.unwrap();
  let mac_id = stitch_net::load_or_create_key(&mac.join("node.key"))
    .unwrap()
    .public()
    .to_string();
  assert!(
    Peers::load(&phone.join("peers.toml"))
      .unwrap()
      .peers
      .is_empty()
  );
  assert!(
    records(&phone, "peer")
      .iter()
      .any(|r| r.fields.get("endpoint") == Some(&json!(mac_id)))
  );
  assert!(!mac.join("identity").exists() && !pi.join("identity").exists());

  // A turn on the Mac waits on its model throughout the move.
  let turn = {
    let mac = mac.clone();
    tokio::spawn(async move {
      let mut c = Client::connect(&mac).await.unwrap();
      let mut said = String::new();
      let done = c
        .chat(&chat("a long task"), |r| {
          if let Reply::Text(t) = r {
            said.push_str(t);
          }
          None
        })
        .await
        .unwrap();
      (done, said)
    })
  };
  until("the turn reached the model", async || {
    !mac_sent.lock().unwrap().is_empty()
  })
  .await;
  // The only user action, on one running desktop.
  enable_seed(&mac);
  until("the Mac's genesis, live", async || {
    mac.join("identity").join("fleet.toml").exists()
  })
  .await;
  until("the Pi moved", async || {
    journal_state(&pi).as_deref() == Some("committed")
  })
  .await;
  assert!(!turn.is_finished(), "the turn still runs");
  // The model answers: the turn ends as it would have.
  open.send(true).unwrap();
  let (done, said) = turn.await.unwrap();
  assert!(matches!(done, Reply::ChatDone { .. }), "{done:?}");
  assert_eq!(said, "during-the-move");
  // The phone, still offline, is on `/1` for the Mac meanwhile.
  let legacy =
    stitch_net::legacy::Legacy::load(&stitch_net::legacy::Legacy::path(&mac.join("identity")))
      .unwrap()
      .unwrap();
  let phone_id = stitch_net::load_or_create_key(&phone.join("node.key"))
    .unwrap()
    .public()
    .to_string();
  assert!(legacy.allows_v1(&phone_id).is_some());
  let before = relayed.lock().unwrap().len();

  // The phone comes back: it moves by itself.
  let phone_node = restart(&phone).await;
  let mut p = Client::connect(&phone).await.unwrap();
  // Local discovery has no address lookup. The phone's peer record has
  // only the Mac's ID, and restarting lost iroh's learned paths. Give it
  // an incoming connection from the side with an address instead of
  // depending on the timing of a background push. No seed hint or ticket.
  let reply = m
    .request(&Request::Sync {
      peer: Some("phone".into()),
    })
    .await
    .unwrap();
  // Synced also wraps failures. Only a reached peer has a tally, even
  // when a background push already got everything there.
  assert!(
    matches!(&reply, Reply::Synced(lines) if lines.iter().any(|line| {
      line.starts_with("phone: ") && line.contains(" the same, ") && line.contains(" synced in ")
    })),
    "sync to the restarted phone did not reach it: {reply:?}"
  );
  until("the phone moved", async || {
    journal_state(&phone).as_deref() == Some("committed")
  })
  .await;
  // The Mac's notice of its admission reaches it at once, sealed for the
  // key it registered on v1 (signed in the move, never registered again).
  until("the notice of the phone's admission, pushed", async || {
    relayed.lock().unwrap()[before..]
      .iter()
      .any(|(path, body)| {
        body["token"] == json!(token)
          && body["e"]
            .as_str()
            .and_then(|e| stitch_node::apns::open(&private, e))
            .is_some_and(|c| String::from_utf8_lossy(&c).contains("phone moved"))
          && path == "/push"
      })
  })
  .await;
  let device = records(&mac, "device")
    .into_iter()
    .filter(|r| r.node == "phone")
    .max_by_key(|r| r.created)
    .unwrap();
  assert_eq!(device.fields["key"], json!(public), "the same key");
  assert_eq!(device.fields["voip"], json!(voip));
  assert!(
    records(&mac, "seal-key")
      .iter()
      .any(|r| r.node == "phone" && r.fields.get("statement").is_some())
  );
  assert!(
    device.fields.get("statement").is_some(),
    "signed in the move"
  );
  // The phone is upgraded on the Mac: `/1` cut, so what reaches it now
  // comes over a verified `/2`.
  let legacy =
    stitch_net::legacy::Legacy::load(&stitch_net::legacy::Legacy::path(&mac.join("identity")))
      .unwrap()
      .unwrap();
  assert!(legacy.allows_v1(&phone_id).is_none());
  let threads = records(&phone, "thread").len();
  let mut c = Client::connect(&mac).await.unwrap();
  let done = c.chat(&chat("after"), |_| None).await.unwrap();
  assert!(matches!(done, Reply::ChatDone { .. }), "{done:?}");
  until("the Mac's new thread on the phone", async || {
    sync(&mut m).await;
    sync(&mut p).await;
    records(&phone, "thread").len() > threads
  })
  .await;
  drop((p, m, r, c));
  phone_node.stop().await.unwrap();
  pi_node.stop().await.unwrap();
  mac_node.stop().await.unwrap();
}

/// Two reachable v1 peers enabled independently, before the joiner starts.
#[tokio::test(flavor = "multi_thread")]
async fn competing_seeds_pause_notify_and_hold_no_admission() {
  let dir = tempfile::tempdir().unwrap();
  let d = dir.path();
  let (api, _) = serve(None, |_| answer("unused")).await;
  let mut peers = Peers::default();
  for name in ["left", "right", "joiner"] {
    let data = d.join(name);
    let port = free_port();
    config(&data, name, port, &api);
    let home = RecordRoot::init(&data.join("home"), "home".parse().unwrap(), Role::Home).unwrap();
    Index::open(&data.join("index.sqlite"))
      .unwrap()
      .refresh(&home)
      .unwrap();
    peers
      .add(stitch_net::Peer {
        name: name.into(),
        id: stitch_net::load_or_create_key(&data.join("node.key"))
          .unwrap()
          .public()
          .to_string(),
        addrs: vec![([127, 0, 0, 1], port).into()],
      })
      .unwrap();
  }
  for p in &peers.peers {
    let mut list = peers.clone();
    list.peers.retain(|other| other.id != p.id);
    list.save(&d.join(&p.name).join("peers.toml")).unwrap();
  }
  let mut nodes = Vec::new();
  for name in ["left", "right"] {
    let data = d.join(name);
    enable_seed(&data);
    nodes.push(restart(&data).await);
    until("seed live", async || {
      data.join("identity/fleet.toml").exists()
    })
    .await;
  }
  let data = d.join("joiner");
  let joiner = restart(&data).await;
  until("competing seed notice", async || {
    joiner
      .take_notices()
      .iter()
      .any(|n| n.title.contains("paused") && n.body.contains("different geneses"))
  })
  .await;
  let journal = stitch_net::MigrateJournal::load(&data.join("identity")).unwrap();
  assert!(journal.paused.is_some() && journal.seed.is_none());
  for file in ["fleet.toml", "legacy.toml", "bundle.key"] {
    assert!(!data.join("identity").join(file).exists());
  }
  for name in ["left", "right"] {
    assert!(!d.join(name).join("identity/migrate-held").exists());
  }
  joiner.stop().await.unwrap();
  for node in nodes {
    node.stop().await.unwrap();
  }
}

/// No seed configured: a running node writes nothing of v2 and serves no
/// migration.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_without_a_seed_writes_nothing_of_v2() {
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let (api, _) = serve(None, |_| answer("unused")).await;
  let data = d.join("n");
  config(&data, "n", free_port(), &api);
  let home = RecordRoot::init(&d.join("n-home"), "home".parse().unwrap(), Role::Home).unwrap();
  Index::open(&data.join("index.sqlite"))
    .unwrap()
    .refresh(&home)
    .unwrap();
  let node = restart(&data).await;
  tokio::time::sleep(Duration::from_secs(3)).await;
  assert!(!data.join("identity").exists());
  node.stop().await.unwrap();
}
