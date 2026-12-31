use super::*;

fn uuid() -> String {
  Uuid::from_bytes(random().unwrap()).to_string()
}

async fn request(active: &Active, mut body: Value) -> Option<Value> {
  let key = &active.trial.key;
  let id = uuid();
  body["id"] = json!(id);
  body["at"] = json!(now());
  let mut encrypted = seal(key, REQUEST, serde_json::to_vec(&body).unwrap())?;
  let mut reply = active.trial.respond(&mut encrypted).await?;
  let result: Value = serde_json::from_slice(open(key, RESPONSE, &mut reply)?).unwrap();
  assert_eq!(result["id"], id);
  assert_eq!(result["node"], "sample");
  assert_eq!(
    &result["command"],
    body.get("status").unwrap_or(&body["start"]["command"])
  );
  Some(result["state"].clone())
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
  config.providers.insert(
    "anthropic".into(),
    ProviderConfig {
      kind: "anthropic".into(),
      base_url: Some("http://127.0.0.1:0".into()),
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
async fn exchange(ws: &mut WebSocketStream<TcpStream>, body: &[u8]) -> Vec<u8> {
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
      assert!(exchange(&mut ws, &[0; 1024]).await.is_empty());
      let mut reply = exchange(&mut ws, &pull).await;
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
        assert!(exchange(&mut ws, &pull).await.is_empty());
      }
      stop.send(true).unwrap();
      task.await.unwrap();
    }
  })
  .await
  .unwrap();
}
