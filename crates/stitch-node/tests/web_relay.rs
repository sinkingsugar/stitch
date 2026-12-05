//! The web gateway relay (design §2.24, "Through a web gateway"): the
//! node and a browser meet in a room of a relay that only forwards, and
//! talk end to end encrypted. Here the relay is a small one of the test's
//! own on the loopback (plain `ws://`, reached through the node's test
//! entry: the node itself only ever dials a public gateway over TLS), the
//! browser the test, doing what the web client does.
//!
//! Covered: the gateway checks and the refusal of addresses that are not
//! public; the key schedule against a fixed vector; the handshake; a relay
//! in the middle that swaps the node's key, or forges the browser's answer,
//! without the code's key; replayed, reordered, forged and plaintext frames;
//! the web client's protocol through the relay (Hello, Threads, blobs both
//! ways, the token redacted, the remote browser's refusals); read-only;
//! revocation and signing out cutting the connection at once.
//!
//! Not on iOS and visionOS, where the node serves no web client (the relay's
//! engine and `web_relay_over` are not built there).
#![cfg(not(any(target_os = "ios", target_os = "visionos")))]

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use stitch_node::api::{Reply, Request};
use stitch_node::apps::relay::crypto::{self, Dir, Opener, Sealer};
use stitch_node::apps::relay::{WebRelayLink, check_gateway, is_global};
use stitch_node::client::Client;
use stitch_node::config::{AppsSettings, Config};
use stitch_store::{Index, RecordRoot, Role};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;

const GATEWAY: &str = "relay.example.com";
const TOKEN: &str = "0123456789abcdef0123456789abcdef01234567";
const B64U: base64::engine::GeneralPurpose = base64::engine::general_purpose::URL_SAFE_NO_PAD;
const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;

type Ws = WebSocketStream<TcpStream>;

fn hex(b: &[u8]) -> String {
  b.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(s: &str) -> Vec<u8> {
  (0..s.len())
    .step_by(2)
    .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
    .collect()
}

fn random16() -> [u8; 16] {
  let mut b = [0u8; 16];
  ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut b).unwrap();
  b
}

fn free_port() -> u16 {
  std::net::TcpListener::bind("127.0.0.1:0")
    .unwrap()
    .local_addr()
    .unwrap()
    .port()
}

// ---------------------------------------------------------------------------
// A node with the apps' token known, and a thread whose title carries it.

async fn start(dir: &Path) -> (stitch_node::NodeHandle, Client) {
  let d = std::fs::canonicalize(dir).unwrap();
  let (data, home) = (d.join("data"), d.join("home"));
  let c = Config {
    node: Some("desk".into()),
    discovery: Some("local".into()),
    sync_interval_secs: Some(0),
    apps: Some(AppsSettings {
      port: Some(free_port()),
      remote_host: None,
    }),
    ..Config::default()
  };
  c.save(&data).unwrap();
  std::fs::write(data.join("apps.token"), TOKEN).unwrap();
  let root = RecordRoot::init(&home, "home".parse().unwrap(), Role::Home).unwrap();
  {
    use stitch_records::{Author, Draft, NodeName, kinds};
    let me: NodeName = "desk".parse().unwrap();
    root
      .publish(
        &me,
        Draft::new(kinds::THREAD, Author::user(me.clone()))
          .unwrap()
          .body(format!("# notes {TOKEN}\n")),
      )
      .unwrap();
  }
  Index::open(&data.join("index.sqlite"))
    .unwrap()
    .refresh(&root)
    .unwrap();
  let node = stitch_node::start(&data).await.unwrap();
  let client = Client::connect(&data).await.unwrap();
  (node, client)
}

fn lines_json(r: Reply) -> Value {
  match r {
    Reply::Lines(l) => serde_json::from_str(&l[0]).unwrap(),
    other => panic!("not lines: {other:?}"),
  }
}

async fn sessions(c: &mut Client) -> Vec<Value> {
  lines_json(
    c.request(&Request::WebSessions { node: None })
      .await
      .unwrap(),
  )
  .as_array()
  .unwrap()
  .clone()
}

// ---------------------------------------------------------------------------
// The relay: one room, two sides, frames forwarded (through `tamper`, which
// may change or drop them).

type Tamper = Arc<dyn Fn(Dir, Message) -> Option<Message> + Send + Sync>;

struct Relay {
  port: u16,
  room: String,
  node_ticket: String,
  browser_ticket: String,
}

#[allow(clippy::result_large_err)]
async fn relay(tamper: Tamper) -> Relay {
  let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
  let port = listener.local_addr().unwrap().port();
  let (room, node_ticket, browser_ticket) = (hex(&random16()), hex(&random16()), hex(&random16()));
  let (to_node, node_rx) = mpsc::unbounded_channel::<Message>();
  let (to_browser, browser_rx) = mpsc::unbounded_channel::<Message>();
  let rxs = Arc::new(Mutex::new((Some(node_rx), Some(browser_rx))));
  let (r, nt, bt) = (room.clone(), node_ticket.clone(), browser_ticket.clone());
  tokio::spawn(async move {
    loop {
      let Ok((tcp, _)) = listener.accept().await else {
        return;
      };
      let path = Arc::new(Mutex::new(String::new()));
      let seen = path.clone();
      let cb =
        move |req: &tokio_tungstenite::tungstenite::handshake::server::Request,
              resp: tokio_tungstenite::tungstenite::handshake::server::Response| {
          *seen.lock().unwrap() = req.uri().to_string();
          Ok(resp)
        };
      let Ok(ws) = tokio_tungstenite::accept_hdr_async(tcp, cb).await else {
        continue;
      };
      let uri = path.lock().unwrap().clone();
      let role = if uri == format!("/api/ws/{r}?role=node&ticket={nt}") {
        Dir::NodeToBrowser
      } else if uri == format!("/api/ws/{r}?role=browser&ticket={bt}") {
        Dir::BrowserToNode
      } else {
        continue;
      };
      let (mine, other) = match role {
        Dir::NodeToBrowser => (rxs.lock().unwrap().0.take(), to_browser.clone()),
        Dir::BrowserToNode => (rxs.lock().unwrap().1.take(), to_node.clone()),
      };
      let Some(mut mine) = mine else { continue };
      let tamper = tamper.clone();
      let (mut sink, mut stream) = ws.split();
      tokio::spawn(async move {
        while let Some(m) = mine.recv().await {
          let close = matches!(m, Message::Close(_));
          if sink.send(m).await.is_err() || close {
            break;
          }
        }
        let _ = sink.close().await;
      });
      tokio::spawn(async move {
        while let Some(Ok(m)) = stream.next().await {
          if matches!(m, Message::Close(_)) {
            break;
          }
          if let Some(m) = tamper(role, m) {
            let _ = other.send(m);
          }
        }
        let _ = other.send(Message::Close(None));
      });
    }
  });
  Relay {
    port,
    room,
    node_ticket,
    browser_ticket,
  }
}

fn forward() -> Tamper {
  Arc::new(|_, m| Some(m))
}

async fn join(relay: &Relay, role: &str, ticket: &str) -> Ws {
  let url = format!(
    "ws://127.0.0.1:{}/api/ws/{}?role={role}&ticket={ticket}",
    relay.port, relay.room
  );
  let tcp = TcpStream::connect(("127.0.0.1", relay.port)).await.unwrap();
  tokio_tungstenite::client_async(url, tcp).await.unwrap().0
}

// ---------------------------------------------------------------------------
// The browser: what the web client does.

struct Browser {
  ws: Ws,
  seal: Sealer,
  open: Opener,
}

/// What the browser keeps from its QR code.
struct Code {
  key: crypto::Ephemeral,
  psk: [u8; 16],
  link: WebRelayLink,
}

fn code(relay: &Relay) -> Code {
  let key = crypto::ephemeral().unwrap();
  let psk = random16();
  let link = WebRelayLink {
    gateway: GATEWAY.into(),
    room: relay.room.clone(),
    ticket: relay.node_ticket.clone(),
    psk: B64U.encode(psk),
    browser_pk: B64U.encode(key.public),
  };
  Code { key, psk, link }
}

async fn browser_side(mut ws: Ws, code: Code) -> Result<(Browser, Value), String> {
  let hello = loop {
    match tokio::time::timeout(Duration::from_secs(15), ws.next()).await {
      Ok(Some(Ok(Message::Text(t)))) => break serde_json::from_str::<Value>(t.as_str()).unwrap(),
      Ok(Some(Ok(Message::Ping(_) | Message::Pong(_)))) => continue,
      other => return Err(format!("no hello: {other:?}")),
    }
  };
  assert_eq!(hello["v"], 1, "{hello}");
  let pk_n = B64U.decode(hello["pk"].as_str().unwrap()).unwrap();
  assert_eq!(pk_n.len(), 65);
  let pk_b = code.key.public;
  let shared = crypto::agree(code.key, &pk_n).unwrap();
  let keys = crypto::derive(&shared, &code.psk, GATEWAY, &code.link.room, &pk_b, &pk_n);
  let mut open = Opener::new(&keys.n2b, Dir::NodeToBrowser, &code.link.room);
  let mut seal = Sealer::new(&keys.b2n, Dir::BrowserToNode, &code.link.room);
  let ready = match tokio::time::timeout(Duration::from_secs(15), ws.next()).await {
    Ok(Some(Ok(Message::Binary(b)))) => match open.open(&b) {
      Ok(p) => serde_json::from_slice::<Value>(&p).unwrap(),
      Err(e) => {
        // As the web client: a frame that does not open ends it.
        let _ = ws.close(None).await;
        return Err(format!("the ready frame: {e}"));
      }
    },
    other => return Err(format!("no ready frame: {other:?}")),
  };
  if ready["ready"] != true {
    return Err(format!("not ready: {ready}"));
  }
  let ack = seal.seal(br#"{"ack":true}"#).unwrap();
  ws.send(Message::binary(ack)).await.unwrap();
  Ok((Browser { ws, seal, open }, ready))
}

impl Browser {
  async fn send(&mut self, v: Value) {
    let f = self.seal.seal(v.to_string().as_bytes()).unwrap();
    self.ws.send(Message::binary(f)).await.unwrap();
  }

  async fn raw(&mut self, m: Message) {
    let _ = self.ws.send(m).await;
  }

  /// The next frame, opened; "closed" when the relay closed.
  async fn next(&mut self) -> Value {
    loop {
      match tokio::time::timeout(Duration::from_secs(20), self.ws.next())
        .await
        .expect("a frame in time")
      {
        Some(Ok(Message::Binary(b))) => {
          let p = self.open.open(&b).expect("a frame of the node's");
          let t = String::from_utf8(p).unwrap();
          return serde_json::from_str(&t).unwrap();
        }
        Some(Ok(Message::Close(_))) | None | Some(Err(_)) => return json!("closed"),
        Some(Ok(Message::Text(t))) => panic!("plaintext after the handshake: {t}"),
        Some(Ok(_)) => {}
      }
    }
  }

  /// The frame `pick` finds, skipping pushes; the raw text kept too.
  async fn find(&mut self, pick: impl Fn(&Value) -> bool) -> Value {
    loop {
      let v = self.next().await;
      if v == json!("closed") || pick(&v) {
        return v;
      }
    }
  }

  async fn reply(&mut self, id: u64) -> Value {
    self.find(|v| v["id"] == id).await
  }

  async fn request(&mut self, id: u64, request: Value) -> Value {
    self.send(json!({"id": id, "request": request})).await;
    self.reply(id).await
  }

  async fn closed_within(&mut self, d: Duration) -> bool {
    tokio::time::timeout(d, async { while self.next().await != json!("closed") {} })
      .await
      .is_ok()
  }
}

/// A browser let in through `relay` by `node`.
async fn signed_in(
  node: &stitch_node::NodeHandle,
  relay: &Relay,
  read_only: bool,
) -> (Browser, Value, Value) {
  let code = code(relay);
  let url = code.link.url();
  let bws = join(relay, "browser", &relay.browser_ticket).await;
  let browser = tokio::spawn(browser_side(bws, code));
  let nws = join(relay, "node", &relay.node_ticket).await;
  let info = node
    .web_relay_over(nws, &url, 3600, Some("laptop".into()), read_only)
    .await
    .unwrap();
  let (mut b, ready) = browser.await.unwrap().unwrap();
  let hello = b
    .request(1, json!({"Hello": {"version": stitch_node::VERSION}}))
    .await;
  assert!(hello["reply"]["Hello"].is_object(), "{hello}");
  (b, ready, serde_json::to_value(info).unwrap())
}

// ---------------------------------------------------------------------------

#[test]
fn gateways_must_be_public_https_hosts() {
  assert!(check_gateway("relay.example.com").is_ok());
  assert!(check_gateway("relay.example.com:8443").is_ok());
  for bad in [
    "",
    "https://relay.example.com",
    "relay.example.com/api",
    "me:pw@relay.example.com",
    " relay.example.com",
    "localhost",
    "relay.localhost",
    "[::1]",
    "RELAY.example.com",
  ] {
    assert!(check_gateway(bad).is_err(), "{bad:?}");
  }
  for ip in [
    "127.0.0.1",
    "10.0.0.8",
    "172.20.1.1",
    "192.168.0.10",
    "169.254.169.254",
    "100.100.100.100",
    "0.0.0.0",
    "::1",
    "fe80::1",
    "fd00::1",
    "::ffff:192.168.0.10",
    "ff02::1",
  ] {
    assert!(!is_global(ip.parse().unwrap()), "{ip}");
  }
  assert!(is_global("1.1.1.1".parse().unwrap()));
}

/// The key schedule and the frames against a fixed vector (computed apart,
/// with another implementation of P-256, HKDF and AES-GCM); the web
/// client's test checks the same vector with WebCrypto.
#[test]
fn the_key_schedule_matches_a_fixed_vector() {
  let pk_b = unhex(
    "040217e617f0b6443928278f96999e69a23a4f2c152bdf6d6cdf66e5b80282d4ed194a7debcb97712d2dda3ca85aa8765a56f45fc758599652f2897c65306e5794",
  );
  let pk_n = unhex(
    "04d65a93977caa3d1b081852ff57a79e465f1660577304baead505dd3a48589cf350185e895372df6221ea3a137557e473fddb6755f05bd507c3c533fce9c91285",
  );
  let shared = unhex("ccfc261f58193c98ca4ad4a53bbac6f0ee29bc4d48438090446908622ca79af6");
  let psk: Vec<u8> = (0..16).collect();
  let room = "00112233445566778899aabbccddeeff";
  let k = crypto::derive(&shared, &psk, GATEWAY, room, &pk_b, &pk_n);
  assert_eq!(
    hex(&k.n2b),
    "8431bc42d3707a786335106b1b2600416ecf43697af6901116afd6ba0625a30b"
  );
  assert_eq!(
    hex(&k.b2n),
    "b6f8f42a4b302e8b8949401fc0c8ba4c263bd1ba94c936c7bbd195fa1182ea58"
  );
  let mut seal = Sealer::new(&k.n2b, Dir::NodeToBrowser, room);
  assert_eq!(
    hex(&seal.seal(br#"{"ready":true}"#).unwrap()),
    "0000000000000000b43e0962464dadcd79dd4e6c609675de3c88b83529e48fdd3aa221be1d73"
  );
  // The browser's frame 1, opened after its frame 0.
  let mut b = Sealer::new(&k.b2n, Dir::BrowserToNode, room);
  let mut open = Opener::new(&k.b2n, Dir::BrowserToNode, room);
  open.open(&b.seal(b"first").unwrap()).unwrap();
  assert_eq!(
    open
      .open(&unhex(
        "00000000000000018842f8a84cc20487d67c6b0ed4c13eaad8d7b28e96990b0bca47439d"
      ))
      .unwrap(),
    br#"{"ack":true}"#
  );
  // The link's encodings: 22 and 87 characters.
  let link = WebRelayLink {
    gateway: GATEWAY.into(),
    room: room.into(),
    ticket: "ffeeddccbbaa99887766554433221100".into(),
    psk: B64U.encode(&psk),
    browser_pk: B64U.encode(&pk_b),
  };
  assert_eq!(link.psk, "AAECAwQFBgcICQoLDA0ODw");
  assert_eq!(link.browser_pk.len(), 87);
  assert_eq!(WebRelayLink::parse(&link.url()).unwrap(), link);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_node_dials_only_public_gateways() {
  let dir = tempfile::tempdir().unwrap();
  let (node, mut c) = start(dir.path()).await;
  let ask = |gateway: &str| Request::WebRelayConnect {
    node: String::new(),
    gateway: gateway.into(),
    room: hex(&random16()),
    ticket: hex(&random16()),
    browser_pk: B64U.encode(crypto::ephemeral().unwrap().public),
    psk: B64U.encode(random16()),
    ttl_secs: 3600,
    label: None,
    read_only: false,
  };
  for (gateway, why) in [
    ("127.0.0.1", "not a public address"),
    ("10.1.2.3:8443", "not a public address"),
    ("169.254.169.254", "not a public address"),
    ("localhost", "not this machine"),
    ("relay.localhost", "not this machine"),
    ("https://relay.example.com", "no scheme"),
    ("relay.example.com/x", "no path"),
  ] {
    let e = c.request(&ask(gateway)).await.unwrap_err().to_string();
    assert!(e.contains(why), "{gateway}: {e}");
  }
  // A bad link is refused before anything is dialed.
  let mut bad = ask("relay.example.com");
  if let Request::WebRelayConnect { psk, .. } = &mut bad {
    *psk = "short".into();
  }
  let e = c.request(&bad).await.unwrap_err().to_string();
  assert!(e.contains("16 bytes"), "{e}");
  assert!(sessions(&mut c).await.is_empty());
  node.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_browser_signs_in_through_a_relay_end_to_end() {
  let dir = tempfile::tempdir().unwrap();
  let (node, mut c) = start(dir.path()).await;
  let relay = relay(forward()).await;
  let (mut b, ready, info) = signed_in(&node, &relay, false).await;
  assert_eq!(ready["node"], "desk");
  assert_eq!(ready["version"], stitch_node::VERSION);
  assert_eq!(ready["session"]["id"], info["id"]);
  assert_eq!(ready["session"]["read_only"], false);
  assert_eq!(info["host"], GATEWAY);
  assert_eq!(info["label"], "laptop");
  // Listed with the remote host's sessions.
  let listed = sessions(&mut c).await;
  assert_eq!(listed.len(), 1, "{listed:?}");
  assert_eq!(listed[0]["id"], info["id"]);
  assert_eq!(listed[0]["host"], GATEWAY);

  // The list: the token in a title never leaves (it is redacted).
  let threads = b
    .request(
      2,
      json!({"Threads": {"status": null, "since": null, "limit": 50}}),
    )
    .await;
  let said = threads.to_string();
  assert!(said.contains("notes"), "{said}");
  assert!(!said.contains(TOKEN), "the token reached the relay: {said}");
  assert!(said.contains("[redacted]"), "{said}");

  // Blobs both ways: a PNG stored and read back, typed by its bytes.
  let png: Vec<u8> = [&b"\x89PNG\r\n\x1a\n"[..], &[0u8; 64][..]].concat();
  b.send(json!({"blob_put": {"req": 7, "name": "dot.png", "data": B64.encode(&png)}}))
    .await;
  let stored = b.find(|v| v.get("blob_stored").is_some()).await;
  assert_eq!(stored["blob_stored"]["req"], 7, "{stored}");
  assert_eq!(stored["blob_stored"]["ok"], true, "{stored}");
  let hash = stored["blob_stored"]["hash"].as_str().unwrap().to_owned();
  assert!(hash.starts_with("blake3:") && hash.len() == 71, "{hash}");
  b.send(json!({"blob_get": {"req": 8, "hash": hash.trim_start_matches("blake3:")}}))
    .await;
  let got = b.find(|v| v.get("blob").is_some()).await;
  assert_eq!(got["blob"]["req"], 8);
  assert_eq!(got["blob"]["ok"], true, "{got}");
  assert_eq!(got["blob"]["mime"], "image/png");
  assert_eq!(
    B64.decode(got["blob"]["data"].as_str().unwrap()).unwrap(),
    png
  );
  // Another file is only ever a download's type.
  b.send(json!({"blob_put": {"req": 9, "name": "a.svg", "data": B64.encode("<svg/>")}}))
    .await;
  let svg = b.find(|v| v.get("blob_stored").is_some()).await;
  b.send(json!({"blob_get": {"req": 10, "hash": svg["blob_stored"]["hash"]}}))
    .await;
  let got = b.find(|v| v.get("blob").is_some()).await;
  assert_eq!(got["blob"]["mime"], "application/octet-stream", "{got}");
  b.send(json!({"blob_get": {"req": 11, "hash": "0".repeat(64)}}))
    .await;
  let missing = b.find(|v| v.get("blob").is_some()).await;
  assert_eq!(missing["blob"]["ok"], false, "{missing}");
  // A hash that is not one is answered at once, nothing waited for.
  b.send(json!({"blob_get": {"req": 16, "hash": "../../etc/passwd"}}))
    .await;
  let bad = b.find(|v| v.get("blob").is_some()).await;
  assert_eq!(bad["blob"]["req"], 16);
  assert_eq!(bad["blob"]["error"], "no such file", "{bad}");
  // A file that holds the node's token is never sent (base64 would hide it
  // from the frames' redaction), in either case.
  for (req, body) in [
    (12, format!("key = \"{TOKEN}\"\n")),
    (14, TOKEN.to_uppercase()),
  ] {
    b.send(json!({"blob_put": {"req": req, "name": "config.toml", "data": B64.encode(&body)}}))
      .await;
    let stored = b.find(|v| v.get("blob_stored").is_some()).await;
    assert_eq!(stored["blob_stored"]["ok"], true, "{stored}");
    b.send(json!({"blob_get": {"req": req + 1, "hash": stored["blob_stored"]["hash"]}}))
      .await;
    let got = b.find(|v| v.get("blob").is_some()).await;
    assert_eq!(got["blob"]["ok"], false, "{got}");
    assert!(
      got["blob"]["error"]
        .as_str()
        .unwrap()
        .contains("apps token"),
      "{got}"
    );
    assert!(got["blob"].get("data").is_none());
  }

  // A remote browser's refusals hold through the relay.
  let secret_file = dir.path().join("secret.txt");
  std::fs::write(&secret_file, "private").unwrap();
  let chat = json!({"Chat": {
    "thread": null, "text": "hi", "attachments": [secret_file.display().to_string()],
    "model": null, "repo": null, "cwd": null, "global": true, "env": [], "tools": [],
    "skills": [], "place": null, "memory": null, "end_user": null, "node": null,
    "spoken": false, "scopes": []
  }});
  let issue = json!({"Issue": {"input": "{\"action\":\"set\",\"mode\":\"auto\"}", "thread": null}});
  let relay_again = json!({"WebRelayConnect": {
    "node": "", "gateway": GATEWAY, "room": relay.room, "ticket": relay.node_ticket,
    "browser_pk": "x", "psk": "y", "ttl_secs": 60, "label": null, "read_only": false
  }});
  for (id, request, why) in [
    (20, chat, "attaches only files it uploaded"),
    (21, issue, "not from a remote browser"),
    (22, relay_again, "not from a remote browser"),
    (
      23,
      json!({"Secret": {"op": "List", "cwd": null}}),
      "not from a remote browser",
    ),
    (24, json!("Client"), "not from a remote browser"),
  ] {
    let r = b.request(id, request.clone()).await;
    assert!(
      r["reply"]["Error"]
        .as_str()
        .unwrap_or_default()
        .contains(why),
      "{request}: {r}"
    );
  }

  // Revoked from a device of the user's: the browser is cut off at once.
  let Reply::Lines(n) = c
    .request(&Request::WebSessionRevoke {
      node: String::new(),
      id: info["id"].as_str().map(str::to_owned),
    })
    .await
    .unwrap()
  else {
    panic!("revoked")
  };
  assert_eq!(n, vec!["1".to_string()]);
  assert!(
    b.closed_within(Duration::from_secs(5)).await,
    "the relay connection closed on revocation"
  );
  assert!(sessions(&mut c).await.is_empty());
  node.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_read_only_relay_session_reads_and_signs_out() {
  let dir = tempfile::tempdir().unwrap();
  let (node, mut c) = start(dir.path()).await;
  let relay = relay(forward()).await;
  let (mut b, ready, info) = signed_in(&node, &relay, true).await;
  assert_eq!(ready["session"]["read_only"], true);
  let threads = b
    .request(
      2,
      json!({"Threads": {"status": null, "since": null, "limit": 50}}),
    )
    .await;
  assert!(threads["reply"]["Lines"].is_array(), "{threads}");
  let cancel = b.request(3, json!({"Cancel": {"thread": "t"}})).await;
  assert_eq!(
    cancel["reply"]["Error"],
    stitch_node::apps::remote::READ_ONLY,
    "{cancel}"
  );
  b.send(json!({"blob_put": {"req": 4, "name": "a.txt", "data": B64.encode("hi")}}))
    .await;
  let put = b.find(|v| v.get("blob_stored").is_some()).await;
  assert_eq!(put["blob_stored"]["ok"], false);
  assert_eq!(
    put["blob_stored"]["error"],
    stitch_node::apps::remote::READ_ONLY
  );
  assert_eq!(sessions(&mut c).await.len(), 1);
  // Signing out from the page: revoked, and cut at once.
  b.send(json!({"logout": true})).await;
  assert!(b.closed_within(Duration::from_secs(5)).await);
  assert!(sessions(&mut c).await.is_empty(), "{info}");
  node.stop().await.unwrap();
}

/// A relay that swaps the node's key for its own reaches nothing: the
/// browser's keys (from the code's psk and the node's real key) do not
/// open what it forwards, and it cannot answer for the browser.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_relay_in_the_middle_without_the_code_fails() {
  let dir = tempfile::tempdir().unwrap();
  let (node, mut c) = start(dir.path()).await;

  // 1. The node's key swapped on its way to the browser.
  let attacker = Arc::new(crypto::ephemeral().unwrap().public);
  let swap: Tamper = {
    let attacker = attacker.clone();
    Arc::new(move |dir, m| match (dir, &m) {
      (Dir::NodeToBrowser, Message::Text(_)) => Some(Message::text(
        json!({"v": 1, "pk": B64U.encode(*attacker)}).to_string(),
      )),
      _ => Some(m),
    })
  };
  let relay1 = relay(swap).await;
  let code1 = code(&relay1);
  let url = code1.link.url();
  let bws = join(&relay1, "browser", &relay1.browser_ticket).await;
  let browser = tokio::spawn(browser_side(bws, code1));
  let nws = join(&relay1, "node", &relay1.node_ticket).await;
  let e = node
    .web_relay_over(nws, &url, 3600, None, false)
    .await
    .unwrap_err()
    .to_string();
  assert!(e.contains("handshake failed"), "{e}");
  let b = browser.await.unwrap();
  assert!(
    b.as_ref()
      .err()
      .is_some_and(|e| e.contains("does not verify")),
    "the browser refused the swapped key: {:?}",
    b.as_ref().err()
  );
  assert!(sessions(&mut c).await.is_empty());

  // 2. Whoever holds the room's browser ticket (the relay itself) answers
  // for the browser: an ack under keys of its own ECDH with the node's key
  // and a psk it guessed.
  let relay2 = relay(forward()).await;
  let code2 = code(&relay2);
  let room = code2.link.room.clone();
  let url = code2.link.url();
  let mut aws = join(&relay2, "browser", &relay2.browser_ticket).await;
  let attack = tokio::spawn(async move {
    let pk_n: Vec<u8> = loop {
      match aws.next().await {
        Some(Ok(Message::Text(t))) => {
          let v: Value = serde_json::from_str(t.as_str()).unwrap();
          break B64U.decode(v["pk"].as_str().unwrap()).unwrap();
        }
        Some(Ok(_)) => {}
        other => panic!("no hello: {other:?}"),
      }
    };
    let mine = crypto::ephemeral().unwrap();
    let mine_pk = mine.public;
    let shared = crypto::agree(mine, &pk_n).unwrap();
    let k = crypto::derive(&shared, &random16(), GATEWAY, &room, &mine_pk, &pk_n);
    let mut seal = Sealer::new(&k.b2n, Dir::BrowserToNode, &room);
    let ack = seal.seal(br#"{"ack":true}"#).unwrap();
    aws.send(Message::binary(ack)).await.unwrap();
    // The node hangs up.
    tokio::time::timeout(Duration::from_secs(5), async {
      while let Some(Ok(m)) = aws.next().await {
        if matches!(m, Message::Close(_)) {
          break;
        }
      }
    })
    .await
    .is_ok()
  });
  let nws = join(&relay2, "node", &relay2.node_ticket).await;
  let started = std::time::Instant::now();
  let e = node
    .web_relay_over(nws, &url, 3600, None, false)
    .await
    .unwrap_err()
    .to_string();
  assert!(e.contains("does not hold this code's key"), "{e}");
  assert!(
    started.elapsed() < Duration::from_secs(5),
    "refused at once"
  );
  assert!(attack.await.unwrap(), "the connection closed");
  assert!(sessions(&mut c).await.is_empty());
  node.stop().await.unwrap();
}

/// After the handshake, a frame replayed, out of order, forged or in
/// plaintext ends the session at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replayed_reordered_or_forged_frames_end_the_session() {
  let dir = tempfile::tempdir().unwrap();
  let (node, mut c) = start(dir.path()).await;
  for case in ["replay", "reorder", "forged", "plaintext", "short"] {
    let relay = relay(forward()).await;
    let (mut b, _, _) = signed_in(&node, &relay, false).await;
    assert_eq!(sessions(&mut c).await.len(), 1, "{case}");
    // Frame 1 was the Hello; the next is 2.
    let status = json!({"id": 2, "request": "Status"}).to_string();
    match case {
      "replay" => {
        let f = b.seal.seal(status.as_bytes()).unwrap();
        b.raw(Message::binary(f.clone())).await;
        assert!(b.reply(2).await["reply"].is_object(), "{case}");
        b.raw(Message::binary(f)).await;
      }
      "reorder" => {
        let f2 = b.seal.seal(status.as_bytes()).unwrap();
        let f3 = b
          .seal
          .seal(json!({"id": 3, "request": "Status"}).to_string().as_bytes())
          .unwrap();
        b.raw(Message::binary(f3)).await;
        b.raw(Message::binary(f2)).await;
      }
      "forged" => {
        let mut f = b.seal.seal(status.as_bytes()).unwrap();
        let last = f.len() - 1;
        f[last] ^= 1;
        b.raw(Message::binary(f)).await;
      }
      "plaintext" => b.raw(Message::text(status)).await,
      _ => b.raw(Message::binary(vec![0u8; 12])).await,
    }
    assert!(
      b.closed_within(Duration::from_secs(5)).await,
      "{case}: the session ended"
    );
    // The session goes with its connection.
    let mut gone = false;
    for _ in 0..50 {
      if sessions(&mut c).await.is_empty() {
        gone = true;
        break;
      }
      tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(gone, "{case}: the session was revoked");
  }
  node.stop().await.unwrap();
}

/// A handshake that is not finished registers nothing: no session is listed
/// while it waits, nor after the approver gives up on it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unfinished_handshake_leaves_no_session() {
  let dir = tempfile::tempdir().unwrap();
  let (node, mut c) = start(dir.path()).await;
  let node = Arc::new(node);
  let relay = relay(forward()).await;
  let code = code(&relay);
  let url = code.link.url();
  // The browser's side reads the node's frames and never answers.
  let mut bws = join(&relay, "browser", &relay.browser_ticket).await;
  let silent = tokio::spawn(async move {
    let mut n = 0;
    while let Some(Ok(m)) = bws.next().await {
      if matches!(m, Message::Text(_) | Message::Binary(_)) {
        n += 1;
      }
      if n == 2 {
        tokio::time::sleep(Duration::from_secs(30)).await;
      }
    }
  });
  let nws = join(&relay, "node", &relay.node_ticket).await;
  let connecting = {
    let node = node.clone();
    tokio::spawn(async move { node.web_relay_over(nws, &url, 3600, None, false).await })
  };
  tokio::time::sleep(Duration::from_millis(500)).await;
  assert!(sessions(&mut c).await.is_empty(), "nothing while it waits");
  connecting.abort();
  let _ = connecting.await;
  assert!(
    sessions(&mut c).await.is_empty(),
    "nothing after it was dropped"
  );
  silent.abort();
  Arc::try_unwrap(node).ok().unwrap().stop().await.unwrap();
}
