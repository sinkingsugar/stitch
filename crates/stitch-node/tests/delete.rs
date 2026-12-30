//! Deleting a thread between two nodes over iroh on localhost (design
//! §2.5, "Deleting a thread"): deleted on the phone while the Mac is
//! offline holding it; the Mac comes back, gives none of it back to the
//! phone, and purges it itself. Its fork stays and opens; search no
//! longer finds it.

#[path = "support/ports.rs"]
mod ports;
use ports::free_port;
#[path = "support/restart.rs"]
mod restart_support;
use restart_support::restart;

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use stitch_net::{BlobPolicy, Discovery, Net, NodeState, Peers, Policy, Ticket, bind};
use stitch_node::api::{Reply, Request};
use stitch_node::client::Client;
use stitch_node::config::{AppsSettings, Config, ProviderConfig};
use stitch_node::keys::{self, Store};
use stitch_store::{BlobStore, Index, RecordRoot, Role};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// Answers model requests in order, recording each.
async fn serve(responses: Vec<String>) -> (String, Arc<Mutex<Vec<Value>>>) {
  let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
  let base = format!("http://{}", listener.local_addr().unwrap());
  let seen = Arc::new(Mutex::new(Vec::new()));
  let log = seen.clone();
  tokio::spawn(async move {
    for response in responses {
      let (mut sock, _) = listener.accept().await.unwrap();
      let mut buf = Vec::new();
      let mut chunk = [0u8; 65536];
      loop {
        let n = sock.read(&mut chunk).await.unwrap();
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
          log
            .lock()
            .unwrap()
            .push(serde_json::from_slice(&buf[end + 4..end + 4 + len]).unwrap());
          break;
        }
      }
      // A slow model: answers after a while (unless the loop is stopped).
      let response = match response.strip_prefix("SLOW ") {
        Some(r) => {
          tokio::time::sleep(Duration::from_secs(4)).await;
          r.to_owned()
        }
        None => response,
      };
      let _ = sock.write_all(response.as_bytes()).await;
      let _ = sock.shutdown().await;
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

fn config(data: &Path, name: &str, port: u16, anthropic: &str) {
  let mut c = Config {
    node: Some(name.into()),
    discovery: Some("local".into()),
    sync_interval_secs: Some(0),
    // No titles asked of the mock model: its answers go in order.
    threads: Some(stitch_node::config::ThreadSettings {
      titles: Some(false),
      ..Default::default()
    }),
    port: Some(port),
    // Apps not served: a test node never takes the fixed port 7177.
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

/// Joins `data` (a node named `name`) to the inviter of `ticket`, as
/// `stitch join` does: trust, then the home workspace.
async fn join(data: &Path, name: &str, ticket: &Ticket) {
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
  let endpoint = bind(key.clone(), Discovery::Local, None).await.unwrap();
  let net = Net::spawn(endpoint, Arc::new(state(Default::default())));
  let joined = net.join(ticket).await.unwrap();
  net.shutdown().await.unwrap();
  let repo = joined.home.expect("the inviter holds the home workspace");
  let root = RecordRoot::init(&data.join("home"), repo.parse().unwrap(), Role::Home).unwrap();
  index().refresh(&root).unwrap();
  let roots = [(root.repo().clone(), root.clone())].into_iter().collect();
  let endpoint = bind(key, Discovery::Local, None).await.unwrap();
  let net = Net::spawn(endpoint, Arc::new(state(roots)));
  net
    .sync_with(joined.inviter.addr().unwrap(), root.repo())
    .await
    .unwrap();
  net.shutdown().await.unwrap();
}

async fn until(what: &str, mut ok: impl FnMut() -> bool) {
  for _ in 0..300 {
    if ok() {
      return;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
  }
  panic!("timed out waiting for {what}");
}

/// Two nodes, the phone holding the home workspace and the Mac joined to
/// it, both running; each node's model answers from its own list.
async fn pair(
  d: &Path,
  phone_says: Vec<String>,
  mac_says: Vec<String>,
) -> (
  stitch_node::NodeHandle,
  stitch_node::NodeHandle,
  Client,
  Client,
  Arc<Mutex<Vec<Value>>>,
  Arc<Mutex<Vec<Value>>>,
) {
  let (phone_api, phone_sent) = serve(phone_says).await;
  let (mac_api, mac_sent) = serve(mac_says).await;
  let (phone, mac) = (d.join("phone"), d.join("mac"));
  let (phone_port, mac_port) = (free_port(), free_port());
  config(&phone, "phone", phone_port, &phone_api);
  config(&mac, "mac", mac_port, &mac_api);
  let home = RecordRoot::init(&d.join("phone-home"), "home".parse().unwrap(), Role::Home).unwrap();
  Index::open(&phone.join("index.sqlite"))
    .unwrap()
    .refresh(&home)
    .unwrap();
  let phone_node = restart(&phone).await;
  let mut p = Client::connect(&phone).await.unwrap();
  let Reply::Ticket(ticket) = p.request(&Request::Invite { ttl_secs: 60 }).await.unwrap() else {
    panic!()
  };
  join(&mac, "mac", &ticket.parse().unwrap()).await;
  let mac_node = restart(&mac).await;
  let m = Client::connect(&mac).await.unwrap();
  (phone_node, mac_node, p, m, phone_sent, mac_sent)
}

fn global_chat(thread: Option<String>, text: &str) -> Request {
  Request::Chat {
    thread,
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
async fn chat_thread(c: &mut Client, text: &str) -> String {
  match c.chat(&global_chat(None, text), |_| None).await.unwrap() {
    Reply::ChatDone { thread, .. } => thread,
    other => panic!("{other:?}"),
  }
}

fn has(data: &Path, id: &str) -> bool {
  Index::open(&data.join("index.sqlite"))
    .unwrap()
    .record(&id.parse().unwrap())
    .unwrap()
    .is_some()
}

async fn hits(c: &mut Client, query: &str) -> Vec<String> {
  let words = c
    .request(&Request::SearchWords {
      query: query.into(),
      limit: 10,
    })
    .await
    .unwrap();
  let Reply::Hits(words) = words else {
    panic!("{words:?}")
  };
  assert!(words.iter().all(|h| h.found_by == "words"));
  match c
    .request(&Request::Search {
      query: query.into(),
      here: false,
      cwd: None,
      limit: 10,
    })
    .await
    .unwrap()
  {
    Reply::Hits(h) => {
      assert_eq!(
        words.iter().map(|h| &h.thread).collect::<Vec<_>>(),
        h.iter().map(|h| &h.thread).collect::<Vec<_>>()
      );
      h.into_iter().map(|h| h.thread).collect()
    }
    other => panic!("{other:?}"),
  }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_thread_deleted_while_a_node_is_offline_stays_deleted() {
  let d = tempfile::tempdir().unwrap();
  let (phone_node, mac_node, mut p, _m, _, _) = pair(
    d.path(),
    vec![answer("Noted: the purple elephant plan.")],
    vec![],
  )
  .await;
  let (phone, mac) = (d.path().join("phone"), d.path().join("mac"));
  let thread = chat_thread(&mut p, "Remember the purple elephant plan.").await;
  let Reply::Forked(fork) = p
    .request(&Request::Fork {
      thread: thread.clone(),
      upto: None,
      last: None,
      no_attachments: false,
      no_tools: false,
      summarize: false,
      as_chat: false,
    })
    .await
    .unwrap()
  else {
    panic!()
  };
  p.request(&Request::Sync { peer: None }).await.unwrap();
  until("the Mac has the thread", || has(&mac, &thread)).await;
  assert!(hits(&mut p, "elephant").await.contains(&thread));
  // The Mac goes offline, holding it.
  mac_node.stop().await.unwrap();
  let mac_files = d.path().join("mac/home/threads").join(&thread);
  assert!(mac_files.exists());

  // Listed first; refused from a thread's shell; then deleted.
  let delete = |dry_run: bool, from: Option<&str>| Request::DeleteThreads {
    threads: vec![thread.clone()],
    spawned_by: None,
    dry_run,
    from_thread: from.map(str::to_owned),
  };
  let Reply::Lines(listed) = p.request(&delete(true, None)).await.unwrap() else {
    panic!()
  };
  assert_eq!(listed.len(), 1, "the thread, not its fork: {listed:?}");
  assert!(listed[0].starts_with(&thread));
  assert!(matches!(
    p.request(&delete(false, Some(&fork))).await,
    Err(_) | Ok(Reply::Error(_))
  ));
  assert!(
    has(&phone, &thread),
    "nothing deleted from a thread's shell"
  );
  let Reply::Lines(gone) = p.request(&delete(false, None)).await.unwrap() else {
    panic!()
  };
  assert_eq!(gone, listed);
  assert!(!has(&phone, &thread));
  assert!(!d.path().join("phone-home/threads").join(&thread).exists());
  assert!(
    hits(&mut p, "elephant").await.is_empty(),
    "search forgot it"
  );
  // Its fork stays, and opens, saying its source was deleted.
  assert!(has(&phone, &fork));
  {
    let root = RecordRoot::open(&d.path().join("phone-home")).unwrap();
    let index = std::sync::Mutex::new(Index::open(&phone.join("index.sqlite")).unwrap());
    let blobs = BlobStore::open(&phone.join("blobs")).unwrap();
    let node: stitch_records::NodeName = "phone".parse().unwrap();
    let ctx = stitch_node::chat::ChatContext {
      node: &node,
      root: &root,
      index: &index,
      blobs: &blobs,
    };
    let fork_id = fork.parse().unwrap();
    let shown = stitch_node::chat::transcript_shown(&ctx, &fork_id, None).unwrap();
    assert!(shown[0].text.contains("deleted"), "{:?}", shown[0].text);
    assert!(stitch_node::chat::history(&ctx, &fork_id).is_ok());
  }

  // The Mac comes back with all of it: the phone takes none of it back,
  // and the Mac purges it once the tombstone reaches it.
  let mac_node = restart(&mac).await;
  p.request(&Request::Sync { peer: None }).await.unwrap();
  until("the Mac purged it", || {
    !has(&mac, &thread) && !mac_files.exists()
  })
  .await;
  assert!(!has(&phone, &thread), "not brought back");
  assert!(has(&mac, &fork), "the fork stays on the Mac too");
  p.request(&Request::Sync { peer: None }).await.unwrap();
  assert!(!has(&phone, &thread));
  assert!(!d.path().join("phone-home/threads").join(&thread).exists());
  mac_node.stop().await.unwrap();
  phone_node.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn ephemeral_threads_expire_after_idle_unless_kept_or_pinned_and_sync_purge() {
  let d = tempfile::tempdir().unwrap();
  let spawn_call = sse(vec![
    (
      "message_start",
      json!({"type": "message_start", "message": {"model": "claude-opus-5-5", "usage": {"input_tokens": 80}}}),
    ),
    (
      "content_block_start",
      json!({"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": "tu_1", "name": "spawn", "input": {}}}),
    ),
    (
      "content_block_delta",
      json!({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": r#"{"goal":"quick throwaway check","tools":false,"ttl":"24h","wake":false}"#}}),
    ),
    (
      "content_block_stop",
      json!({"type": "content_block_stop", "index": 0}),
    ),
    (
      "message_delta",
      json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 20}}),
    ),
    ("message_stop", json!({"type": "message_stop"})),
  ]);
  let (phone_node, mac_node, _p, mut c, _, _) = pair(
    d.path(),
    vec![],
    vec![
      answer("throwaway answer"),
      answer("saved via keep"),
      answer("saved via pin"),
      answer("permanent chat"),
      spawn_call,
      answer("spawned throwaway child"),
      answer("child finished"),
    ],
  )
  .await;
  let (phone, mac) = (d.path().join("phone"), d.path().join("mac"));

  let send_chat = |text: &str, ttl_secs: Option<u64>| {
    let mut r = global_chat(None, text);
    if let Request::Chat { ttl_secs: t, .. } = &mut r {
      *t = ttl_secs;
    }
    r
  };

  // 1. Ephemeral thread (1h idle) that will expire.
  let Reply::ChatDone { thread: doomed, .. } = c
    .chat(&send_chat("ephemeral one", Some(3600)), |_| None)
    .await
    .unwrap()
  else {
    panic!()
  };
  // 2. Ephemeral thread that the user explicitly keeps permanently.
  let Reply::ChatDone { thread: kept, .. } = c
    .chat(&send_chat("ephemeral kept", Some(3600)), |_| None)
    .await
    .unwrap()
  else {
    panic!()
  };
  // 3. Ephemeral thread that the user pins (auto-permanent, even after unpin).
  let Reply::ChatDone { thread: pinned, .. } = c
    .chat(&send_chat("ephemeral pinned", Some(3600)), |_| None)
    .await
    .unwrap()
  else {
    panic!()
  };
  // 4. Normal permanent thread.
  let Reply::ChatDone { thread: perm, .. } = c
    .chat(&send_chat("permanent one", None), |_| None)
    .await
    .unwrap()
  else {
    panic!()
  };
  // 5. Model spawns an ephemeral child thread (`ttl: "24h"`).
  let Reply::ChatDone {
    thread: spawner, ..
  } = c
    .chat(&send_chat("spawn a quick throwaway check", None), |_| None)
    .await
    .unwrap()
  else {
    panic!()
  };

  // Verify web client thread list exposes ttl_secs & expires_at for ephemeral threads only.
  async fn rows(c: &mut Client) -> Vec<Value> {
    let Reply::Lines(lines) = c
      .request(&Request::Threads {
        status: None,
        since: None,
        limit: None,
        thread: None,
        place: None,
        forest: None,
      })
      .await
      .unwrap()
    else {
      panic!()
    };
    let v: Value = serde_json::from_str(&lines[0]).unwrap();
    v["threads"].as_array().unwrap().clone()
  }
  let find = |list: &[Value], id: &str| list.iter().find(|r| r["id"].as_str() == Some(id)).cloned();

  // Wait for the spawned ephemeral child to finish its turn and appear idle.
  until("spawned ephemeral child idle", || {
    let idx = Index::open(&mac.join("index.sqlite")).unwrap();
    idx
      .sources(
        stitch_records::kinds::THREAD,
        "spawned-by",
        &spawner.parse().unwrap(),
        None,
      )
      .unwrap_or_default()
      .into_iter()
      .any(|r| {
        stitch_node::meta::thread_ttl(&idx, &r.id) == Some(86_400)
          && stitch_node::chat::detached_state(&idx, &r)
            .ok()
            .flatten()
            .is_some_and(|s| s != "running" && s != "waiting")
      })
  })
  .await;
  let child: String = {
    let idx = Index::open(&mac.join("index.sqlite")).unwrap();
    idx
      .sources(
        stitch_records::kinds::THREAD,
        "spawned-by",
        &spawner.parse().unwrap(),
        None,
      )
      .unwrap()[0]
      .id
      .to_string()
  };

  let list = rows(&mut c).await;
  assert_eq!(find(&list, &doomed).unwrap()["ttl_secs"], 3600);
  assert!(find(&list, &doomed).unwrap()["expires_at"].is_string());
  assert_eq!(find(&list, &child).unwrap()["ttl_secs"], 86_400);
  assert!(find(&list, &child).unwrap()["expires_at"].is_string());
  assert!(find(&list, &perm).unwrap().get("ttl_secs").is_none());

  // SetExpiry from a thread's shell is refused.
  assert!(matches!(
    c.request(&Request::SetExpiry {
      thread: doomed.clone(),
      ttl_secs: None,
      from_thread: Some(perm.clone()),
    })
    .await,
    Err(_) | Ok(Reply::Error(_))
  ));

  // User makes `kept` permanent via SetExpiry.
  let Reply::Lines(kept_lines) = c
    .request(&Request::SetExpiry {
      thread: kept.clone(),
      ttl_secs: None,
      from_thread: None,
    })
    .await
    .unwrap()
  else {
    panic!()
  };
  assert_eq!(kept_lines, vec!["permanent"]);

  // User pins then unpins `pinned`: pinning cleared its TTL permanently.
  c.request(&Request::Pin {
    thread: pinned.clone(),
    on: true,
  })
  .await
  .unwrap();
  c.request(&Request::Pin {
    thread: pinned.clone(),
    on: false,
  })
  .await
  .unwrap();

  let list = rows(&mut c).await;
  assert!(find(&list, &kept).unwrap().get("ttl_secs").is_none());
  assert!(find(&list, &pinned).unwrap().get("ttl_secs").is_none());
  assert_eq!(find(&list, &doomed).unwrap()["ttl_secs"], 3600);

  // Sync to phone before expiry so both nodes hold all threads.
  c.request(&Request::Sync { peer: None }).await.unwrap();
  until("phone has all threads", || {
    has(&phone, &doomed)
      && has(&phone, &kept)
      && has(&phone, &pinned)
      && has(&phone, &perm)
      && has(&phone, &child)
  })
  .await;

  // Before TTL elapses (now + 30m): nothing expires.
  let now = jiff::Timestamp::now();
  let half_hour = now
    .checked_add(jiff::SignedDuration::from_mins(30))
    .unwrap();
  assert_eq!(mac_node.expire_at(half_hour).await, 0);
  assert!(has(&mac, &doomed));
  assert!(has(&mac, &child));

  // Non-owner node (phone) waits the 7-day fallback grace period past expires_at.
  let just_past = now
    .checked_add(jiff::SignedDuration::from_mins(65))
    .unwrap();
  let six_days = now
    .checked_add(jiff::SignedDuration::from_hours(24 * 6))
    .unwrap();
  assert_eq!(phone_node.expire_at(just_past).await, 0);
  assert_eq!(phone_node.expire_at(six_days).await, 0);
  assert!(has(&phone, &doomed));

  // Owner node (mac) reaps `doomed` (1h TTL), leaving 24h child, kept, pinned, and perm.
  assert_eq!(mac_node.expire_at(just_past).await, 1);
  assert!(!has(&mac, &doomed), "expired 1h thread purged on owner");
  assert!(has(&mac, &child), "24h spawned child still alive at 65m");
  assert!(has(&mac, &kept), "explicitly kept thread stays");
  assert!(has(&mac, &pinned), "pinned-then-unpinned thread stays");
  assert!(has(&mac, &perm), "permanent thread stays");

  // Wait for `doomed`'s tombstone sync + purge to finish on `phone` before
  // triggering another sync from `phone`.
  until("phone purges doomed", || !has(&phone, &doomed)).await;

  // Past 24h + 7d fallback grace: non-owner (phone) can reap `child` too, leaving parent intact.
  let past_grace = now
    .checked_add(jiff::SignedDuration::from_hours(24 * 9))
    .unwrap();
  assert_eq!(phone_node.expire_at(past_grace).await, 1);
  assert!(!has(&phone, &child), "non-owner reaps after 7d grace");
  assert!(has(&phone, &spawner), "parent thread stays intact");

  // Expiry tombstones sync between phone and mac and purge both expired threads on both nodes.
  c.request(&Request::Sync { peer: None }).await.unwrap();
  until("both nodes purge expired threads", || {
    !has(&phone, &doomed) && !has(&phone, &child) && !has(&mac, &child)
  })
  .await;
  assert!(has(&phone, &kept));
  assert!(has(&phone, &pinned));
  assert!(has(&phone, &perm));
  assert!(has(&phone, &spawner));

  mac_node.stop().await.unwrap();
  phone_node.stop().await.unwrap();
}

/// A stale or offline node never deletes an ephemeral thread that was kept
/// elsewhere (it refuses to reap when isolated from peers, never reaps at
/// startup, and syncs first before reaping). Also verifies a remote spawn
/// carries `ttl_secs` to the target node.
#[tokio::test]
async fn ephemeral_stale_offline_node_never_deletes_and_remote_spawn_carries_ttl() {
  let d = tempfile::tempdir().unwrap();
  let (phone_node, mac_node, p, mut m, _, _) = pair(
    d.path(),
    vec![answer("phone ok")],
    vec![answer("mac ok"), answer("remote child done")],
  )
  .await;
  let (phone, mac) = (d.path().join("phone"), d.path().join("mac"));

  // Create an ephemeral thread on mac (1h TTL) and sync it to phone.
  let mut req = global_chat(None, "keep me later");
  if let Request::Chat {
    ref mut ttl_secs, ..
  } = req
  {
    *ttl_secs = Some(3600);
  }
  let Reply::ChatDone { thread: t, .. } = m.chat(&req, |_| None).await.unwrap() else {
    panic!()
  };
  m.request(&Request::Sync { peer: None }).await.unwrap();
  until("phone has ephemeral thread", || has(&phone, &t)).await;

  // Stop mac: phone is now isolated from its only peer.
  drop(m);
  mac_node.stop().await.unwrap();

  let way_future = jiff::Timestamp::now()
    .checked_add(jiff::SignedDuration::from_hours(24 * 10))
    .unwrap();
  // Isolated phone must refuse to reap even far past the 7-day grace.
  assert_eq!(phone_node.expire_at(way_future).await, 0);
  assert!(has(&phone, &t), "isolated node must not reap");

  // Stop phone, restart mac, and click Keep on mac while phone is offline.
  drop(p);
  phone_node.stop().await.unwrap();
  let mac_node = restart(&mac).await;
  let mut m = Client::connect(&mac).await.unwrap();
  let Reply::Lines(kept) = m
    .request(&Request::SetExpiry {
      thread: t.clone(),
      ttl_secs: None,
      from_thread: None,
    })
    .await
    .unwrap()
  else {
    panic!()
  };
  assert_eq!(kept, vec!["permanent"]);

  // The inviter knows only the Mac's ID from the peer record. Local
  // discovery cannot resolve it after restart. Supply the actual bound
  // address so expiry itself can sync, without waiting for a reverse dial
  // or pre-syncing the Keep from the Mac.
  let path = phone.join("peers.toml");
  let mut peers = Peers::load(&path).unwrap();
  let port = Config::load(&mac).unwrap().port.unwrap();
  peers
    .add(stitch_net::Peer {
      name: "mac".into(),
      id: stitch_net::load_or_create_key(&mac.join("node.key"))
        .unwrap()
        .public()
        .to_string(),
      addrs: vec![([127, 0, 0, 1], port).into()],
    })
    .unwrap();
  peers.save(&path).unwrap();
  // Restart stale phone: startup must NOT reap, and expire_at syncs with mac
  // first, sees the Keep, and leaves the thread alive on both nodes.
  let phone_node = restart(&phone).await;
  let mut p = Client::connect(&phone).await.unwrap();
  assert_eq!(phone_node.expire_at(way_future).await, 0);
  assert!(has(&phone, &t), "stale phone synced Keep and did not reap");
  assert_eq!(
    stitch_node::meta::thread_ttl(
      &Index::open(&phone.join("index.sqlite")).unwrap(),
      &t.parse().unwrap(),
    ),
    None,
    "the phone actually synced Keep, not just skipped expiry while offline"
  );
  assert!(has(&mac, &t), "mac still has kept thread");

  // Remote spawn from phone onto mac with a 2h TTL carries ttl_secs across the assignment.
  let Reply::Detached(remote_child) = p
    .request(&Request::Detach {
      goal: "remote ephemeral work".into(),
      model: None,
      repo: None,
      cwd: None,
      parent: Some(t.clone()),
      budget_usd: None,
      budget_tokens: None,
      budget_minutes: None,
      max_steps: None,
      global: true,
      node: Some("mac".into()),
      context: None,
      no_tools: false,
      tools: Vec::new(),
      skills: Vec::new(),
      keep: true,
      memory: false,
      read_only: false,
      scopes: Vec::new(),
      ttl_secs: Some(7200),
    })
    .await
    .unwrap()
  else {
    panic!()
  };
  p.request(&Request::Sync { peer: None }).await.unwrap();
  until("mac runs remote ephemeral child", || {
    let idx = Index::open(&mac.join("index.sqlite")).unwrap();
    let Ok(id) = remote_child.parse() else {
      return false;
    };
    idx.record(&id).ok().flatten().is_some_and(|r| {
      stitch_node::meta::thread_ttl(&idx, &id) == Some(7200)
        && stitch_node::chat::detached_state(&idx, &r)
          .ok()
          .flatten()
          .is_some_and(|s| s != "running" && s != "waiting")
    })
  })
  .await;

  let three_hours = jiff::Timestamp::now()
    .checked_add(jiff::SignedDuration::from_hours(3))
    .unwrap();
  assert_eq!(mac_node.expire_at(three_hours).await, 1);
  assert!(
    !has(&mac, &remote_child),
    "remote ephemeral child reaped after 3h"
  );

  mac_node.stop().await.unwrap();
  phone_node.stop().await.unwrap();
}
