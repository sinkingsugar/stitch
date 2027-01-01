use super::*;

fn uuid() -> String {
  Uuid::from_bytes(random().unwrap()).to_string()
}

async fn request(active: &Active, body: Value) -> Option<Value> {
  let result = exchange(active, body.clone()).await?;
  assert_eq!(
    &result["command"],
    body.get("status").unwrap_or(&body["start"]["command"])
  );
  Some(result["state"].clone())
}
async fn exchange(active: &Active, mut body: Value) -> Option<Value> {
  let key = &active.trial.key;
  let id = uuid();
  body["id"] = json!(id);
  body["at"] = json!(now());
  let mut encrypted = seal(key, REQUEST, serde_json::to_vec(&body).unwrap())?;
  let mut reply = active.trial.respond(&mut encrypted).await?;
  let result: Value = serde_json::from_slice(open(key, RESPONSE, &mut reply)?).unwrap();
  assert_eq!(result["id"], id);
  assert_eq!(result["node"], "sample");
  Some(result)
}

#[tokio::test]
async fn only_a_new_start_grant_can_dispatch_once() {
  use crate::config::{AppsSettings, Config, ProviderConfig};
  use stitch_store::{RecordRoot, Role};
  let registration = fixture();
  let path = registration.path();
  let gateway = "https://example.org";
  provision(path, gateway, &path.join("read"), 1, true).unwrap();
  assert!(provision_scoped(path, gateway, &path.join("write"), 1, true, true).is_err());
  let command = uuid();
  let prompt = "synthetic bounded request";
  let start = json!({"start":{"command":command,"text":prompt,"expires":now()+50}});
  let status = json!({"status":command});
  let read = Active::load(path, "sample").unwrap();
  assert!(request(&read, start.clone()).await.is_none());
  assert!(request(&read, status.clone()).await.is_none());
  drop(read);
  revoke(path).unwrap();
  provision_scoped(path, gateway, &path.join("write"), 1, false, true).unwrap();
  let grant: Value = serde_json::from_slice(&fs::read(path.join("write")).unwrap()).unwrap();
  assert_eq!(grant["start"], true);
  assert!(grant.get("threads").is_none());

  // Separate registration directory so the test drives the connection itself.
  let data = fixture();
  let home = tempfile::tempdir().unwrap();
  let root = RecordRoot::init(home.path(), "home".parse().unwrap(), Role::Home).unwrap();
  let mut db = Index::open(&data.path().join("index.sqlite")).unwrap();
  db.refresh(&root).unwrap();
  let mut config = Config {
    node: Some("sample".into()),
    discovery: Some("local".into()),
    sync_interval_secs: Some(0),
    apps: Some(AppsSettings {
      port: Some(0),
      ..Default::default()
    }),
    ..Default::default()
  };
  let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
  let base_url = format!("http://{}", listener.local_addr().unwrap());
  tokio::spawn(async move {
    while let Ok((sock, _)) = listener.accept().await {
      let service = service_fn(|req: Request<Incoming>| async move {
        let bytes = req.into_body().collect().await.unwrap().to_bytes();
        let text = if String::from_utf8_lossy(&bytes).contains("turn-two-812") {
          "Second reply"
        } else {
          "First reply"
        };
        let events = [
          json!({"type":"message_start","message":{"model":"claude-opus-5-5","usage":{"input_tokens":8}}}),
          json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
          json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}}),
          json!({"type":"content_block_stop","index":0}),
          json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":5}}),
          json!({"type":"message_stop"}),
        ];
        let body: String = events
          .iter()
          .map(|v| format!("event: {}\ndata: {v}\n\n", v["type"].as_str().unwrap()))
          .collect();
        Ok::<_, Infallible>(
          Response::builder()
            .header("Content-Type", "text/event-stream")
            .header("Connection", "close")
            .body(Full::new(Bytes::from(body)))
            .unwrap(),
        )
      });
      let _ = http1::Builder::new()
        .serve_connection(hyper_util::rt::TokioIo::new(sock), service)
        .await;
    }
  });
  config.providers.insert(
    "anthropic".into(),
    ProviderConfig {
      kind: "anthropic".into(),
      base_url: Some(base_url),
      ..Default::default()
    },
  );
  config.save(data.path()).unwrap();
  crate::keys::set(
    data.path(),
    "anthropic",
    "sk-test",
    crate::keys::Store::File,
  )
  .unwrap();
  let node = crate::start(data.path()).await.unwrap();
  let load = || Active::load_for(path, "sample", Arc::downgrade(node.shared())).unwrap();
  let a = load();
  assert_eq!(request(&a, status.clone()).await, Some(json!("unknown")));
  for bad in [
    json!({"status":"bad"}),
    json!({"start":null}),
    json!({"thread":"abc","status":command}),
    json!({"start":start["start"],"status":command}),
    json!({"start":start["start"],"node":"other"}),
    json!({"start":{"command":command,"text":"run","expires":now()+30,"tools":true}}),
  ] {
    assert!(request(&a, bad).await.is_none());
  }
  let mut rejected = vec![];
  for (text, expires) in [
    (" ".into(), now() + 20),
    ("é".repeat(301), now() + 30),
    ("expired".into(), now() - 1),
    ("long".into(), now() + 500),
  ] {
    let bad = uuid();
    assert_eq!(
      request(
        &a,
        json!({"start":{"command":bad,"text":text,"expires":expires}})
      )
      .await,
      Some(json!("rejected"))
    );
    rejected.push(bad);
  }
  let (first, second) = tokio::join!(request(&a, start.clone()), request(&a, start.clone()));
  for state in [first, second] {
    assert!(matches!(
      state.unwrap().as_str(),
      Some("accepted" | "pending")
    ));
  }
  assert_eq!(request(&a, status.clone()).await, Some(json!("accepted")));
  let lost = uuid();
  let journal = a.trial.journal.as_ref().unwrap();
  journal.record(Uuid::from_bytes(random().unwrap())).unwrap();
  journal.append(1, lost.parse().unwrap()).unwrap(); // crash after claim
  drop(a);
  let a = load();
  assert_eq!(request(&a, status).await, Some(json!("accepted")));
  assert_eq!(request(&a, start.clone()).await, Some(json!("accepted")));
  assert_eq!(
    request(
      &a,
      json!({"start":{"command":lost,"text":prompt,"expires":now()+30}})
    )
    .await,
    Some(json!("unknown"))
  );
  for bad in rejected {
    assert_eq!(
      request(&a, json!({"status":bad})).await,
      Some(json!("rejected"))
    );
  }
  assert!(
    !fs::read(path.join(FILE))
      .unwrap()
      .windows(prompt.len())
      .any(|p| p == prompt.as_bytes())
  );
  let threads = db.records(Some("thread")).unwrap();
  assert_eq!(threads.len(), 1);
  let t = &threads[0];
  assert_eq!(t.node, "sample");
  assert_eq!(t.fields["approval"], "read-only");
  assert_eq!(t.fields["tools"], false);
  assert_eq!(
    node.shared().thread_place(&t.id).unwrap().1,
    crate::place::Place::Global
  );
  assert!(
    exchange(
      &a,
      json!({"reply":{"command":uuid(),"expires":now()+50,"thread":"fake","text":"hi"}})
    )
    .await
    .is_none()
  );
  drop(a);
  revoke(path).unwrap();
  let writes = Writes {
    start: true,
    reply: true,
    answer: true,
  };
  assert!(provision_with(path, gateway, &path.join("all"), 1, false, writes).is_err());
  provision_with(path, gateway, &path.join("all"), 1, true, writes).unwrap();
  let mut a = load();
  Arc::get_mut(&mut a.trial).unwrap().index = data.path().join("index.sqlite");
  let started = exchange(&a, start).await.unwrap();
  let handle = started["thread"].as_str().unwrap();
  let status = json!({"status":command});
  assert_eq!(exchange(&a, status).await.unwrap()["thread"], handle);
  let s = node.shared();
  let thread = a
    .trial
    .threads
    .as_ref()
    .unwrap()
    .offers
    .lock()
    .unwrap()
    .resolve(handle)
    .unwrap();
  for _ in 0..200 {
    if !crate::detached::is_running(s, &thread) {
      break;
    }
    sleep(Duration::from_millis(25)).await;
  }
  let pull = json!({"thread":handle});
  assert_eq!(exchange(&a, pull.clone()).await.unwrap()["canReply"], true);
  let reply =
    json!({"reply":{"command":uuid(),"expires":now()+50,"thread":handle,"text":"turn-two-812"}});
  let accepted = exchange(&a, reply.clone()).await.unwrap();
  assert_eq!(accepted["state"], "accepted");
  assert_eq!(accepted["thread"], handle);
  assert_eq!(exchange(&a, reply).await.unwrap()["state"], "accepted");
  for _ in 0..200 {
    if !crate::detached::is_running(s, &thread) {
      break;
    }
    sleep(Duration::from_millis(25)).await;
  }
  let first = exchange(&a, json!({"status":command})).await.unwrap();
  let second = exchange(&a, json!({"status":accepted["command"]}))
    .await
    .unwrap();
  assert_eq!(first["response"], "First reply");
  assert_eq!(second["response"], "Second reply");
  use stitch_records::{Author, Draft, Ref, kinds};
  let me = &s.state().node;
  let ask = || {
    Draft::new(kinds::QUESTION, Author::node(me.clone()))
      .unwrap()
      .reference("thread", Ref::to(thread.clone()))
      .unwrap()
  };
  let approval = || {
    ask()
      .field("approval", true)
      .unwrap()
      .field("session", "main")
      .unwrap()
      .field("command", "echo ok")
      .unwrap()
      .field(
        "choices",
        toml::Value::Array(vec!["allow".into(), "decline".into()]),
      )
      .unwrap()
      .body("Approve?")
  };
  root
    .publish(me, approval().field("user_only", true).unwrap())
    .unwrap();
  let q = root.publish(me, approval()).unwrap();
  let tail = exchange(&a, pull.clone()).await.unwrap();
  assert_eq!(tail["questions"].as_array().unwrap().len(), 1);
  let answer = |review: &Value, choice: &str| json!({"answer":{"command":uuid(),"thread":handle,"review":review,"expires":now()+50,"choice":choice}});
  let review = &tail["questions"][0]["review"];
  assert_eq!(
    exchange(&a, answer(review, "always")).await.unwrap()["state"],
    "rejected"
  );
  let review = &exchange(&a, pull.clone()).await.unwrap()["questions"][0]["review"];
  let allow = answer(review, "allow");
  for _ in 0..2 {
    assert_eq!(
      exchange(&a, allow.clone()).await.unwrap()["state"],
      "accepted"
    );
  }
  assert_eq!(
    exchange(&a, answer(review, "deny")).await.unwrap()["state"],
    "rejected"
  );
  let answers = db.sources(kinds::ANSWER, "answers", &q.id, None).unwrap();
  assert_eq!(answers.len(), 1);
  assert_eq!(answers[0].fields["choice"], "allow");
  let pending = root.publish(me, approval()).unwrap();
  let stale = exchange(&a, pull.clone()).await.unwrap();
  crate::detached::answer(s, &pending.id, crate::tools::Decision::decline(None)).unwrap();
  assert_eq!(
    exchange(&a, answer(&stale["questions"][0]["review"], "allow"))
      .await
      .unwrap()["state"],
    "rejected"
  );
  root.publish(me, ask().body("Colour?")).unwrap();
  let mut text = answer(
    &exchange(&a, pull).await.unwrap()["questions"][0]["review"],
    "text",
  );
  text["answer"]["text"] = json!("Blue");
  assert_eq!(exchange(&a, text).await.unwrap()["state"], "accepted");
  node.stop().await.unwrap();
}
use std::os::unix::fs::PermissionsExt;
use tokio_tungstenite::{
  accept_hdr_async,
  tungstenite::handshake::server::{Request as Upgrade, Response as Switching},
};
fn fixture() -> tempfile::TempDir {
  let dir = tempfile::tempdir().unwrap();
  fs::write(dir.path().join("config.toml"), "node = \"sample\"\n").unwrap();
  drop(Index::open(&dir.path().join("index.sqlite")).unwrap());
  dir
}
#[test]
fn rejects_unsafe_or_damaged_registration() {
  let dir = fixture();
  let data = dir.path();
  let path = data.join(FILE);
  let grant = data.join("grant");
  for bad in [
    "http://example.org",
    "http://127.0.0.1.example.org",
    "https://user@example.org",
    "https://example.org/foo",
    "https://example.org/?q",
    "https://example.org/#a",
    "wss://example.org",
  ] {
    assert!(origin(bad).is_none());
  }
  let gateway = "https://example.org";
  assert!(provision(data, gateway, &grant, 0, true).is_err());
  provision(data, gateway, &grant, 1, false).unwrap();
  assert!(provision(data, gateway, &data.join("other"), 1, true).is_err());
  let obj: Value = serde_json::from_slice(&fs::read(&grant).unwrap()).unwrap();
  assert!(obj.get("threads").is_none());
  for p in [&path, &grant] {
    assert_eq!(fs::metadata(p).unwrap().mode() & 0o777, 0o600);
  }
  assert!(Active::load(data, "wrong").is_none());
  assert!(Active::load(data, "sample").is_some());
  fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
  assert!(Active::load(data, "sample").is_none());
  fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
  let mut reg: Registration = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
  OpenOptions::new()
    .append(true)
    .open(&path)
    .unwrap()
    .write_all(&[1])
    .unwrap();
  assert!(Active::load(data, "sample").is_none());
  reg.expires = now();
  fs::write(&path, format!("{}\n", serde_json::to_string(&reg).unwrap())).unwrap();
  assert!(Active::load(data, "sample").is_none());
  revoke(data).unwrap();
  assert!(provision(data, gateway, &grant, 1, true).is_err());
  assert!(!path.exists());
}
#[allow(clippy::result_large_err)] // tungstenite's callback fixes the response type
async fn accept(listener: &TcpListener, grant: &Value) -> WebSocketStream<TcpStream> {
  let (tcp, _) = listener.accept().await.unwrap();
  accept_hdr_async(tcp, |req: &Upgrade, res: Switching| {
    assert_eq!(req.uri(), "/_light/v1/connect");
    let raw = req.headers()["authorization"]
      .to_str()
      .unwrap()
      .strip_prefix("Bearer ")
      .unwrap();
    assert_eq!(raw.len(), 64);
    let secret = (0..64)
      .step_by(2)
      .map(|i| u8::from_str_radix(&raw[i..i + 2], 16).unwrap())
      .collect::<Vec<_>>();
    assert_eq!(hex(&secret), raw);
    assert_ne!(STANDARD.encode(&secret), grant["key"]);
    assert!(grant["url"].as_str().unwrap().ends_with(&format!(
      "/_light/v1/{}{PATH}",
      hex(&Sha256::digest(secret))
    )));
    Ok(res)
  })
  .await
  .unwrap()
}
async fn ws_exchange(ws: &mut WebSocketStream<TcpStream>, body: &[u8]) -> Vec<u8> {
  let id = random::<16>().unwrap();
  let mut data = id.to_vec();
  data.extend(body);
  ws.send(Message::Binary(data.into())).await.unwrap();
  let Message::Binary(reply) = ws.next().await.unwrap().unwrap() else {
    panic!()
  };
  assert_eq!(&reply[..16], &id);
  reply[16..].to_vec()
}
#[tokio::test]
async fn restart_reconnect_and_revoke() {
  timeout(15 * SECOND, async {
    let dir = fixture();
    let data = dir.path();
    let grant = data.join("grant");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    provision(
      data,
      &format!("http://{}", listener.local_addr().unwrap()),
      &grant,
      1,
      true,
    )
    .unwrap();
    let grant: Value = serde_json::from_slice(&fs::read(grant).unwrap()).unwrap();
    assert_eq!(grant["threads"], true);
    let bytes = STANDARD.decode(grant["key"].as_str().unwrap()).unwrap();
    let key = LessSafeKey::new(UnboundKey::new(&AES_256_GCM, &bytes).unwrap());
    let id = "12345678-1234-4234-8234-123456789abc";
    let pull = seal(
      &key,
      REQUEST,
      json!({"id":id,"at":now()}).to_string().into_bytes(),
    )
    .unwrap();
    for restart in [false, true] {
      let (stop, rx) = watch::channel(false);
      let task = tokio::spawn(run(data.into(), "sample".into(), Weak::new(), rx));
      let mut ws = accept(&listener, &grant).await;
      ws.send(Message::Ping(vec![7].into())).await.unwrap();
      assert_eq!(
        ws.next().await.unwrap().unwrap(),
        Message::Pong(vec![7].into())
      );
      assert!(ws_exchange(&mut ws, &[0; 1024]).await.is_empty());
      let mut reply = ws_exchange(&mut ws, &pull).await;
      if restart {
        assert!(reply.is_empty());
        revoke(data).unwrap();
        assert!(ws.next().await.is_none_or(|m| m.is_err()));
      } else {
        let obj: Value = serde_json::from_slice(open(&key, RESPONSE, &mut reply).unwrap()).unwrap();
        assert_eq!(obj["id"], id);
        assert_eq!(obj["node"], "sample");
        assert_eq!(obj["cards"], json!([]));
        assert!(obj["sampledAt"].is_number());
        drop(ws);
        let mut ws = accept(&listener, &grant).await;
        assert!(ws_exchange(&mut ws, &pull).await.is_empty());
      }
      stop.send(true).unwrap();
      task.await.unwrap();
    }
  })
  .await
  .unwrap();
}
