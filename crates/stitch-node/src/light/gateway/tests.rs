use super::*;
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
      let task = tokio::spawn(run(data.into(), "sample".into(), rx));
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
