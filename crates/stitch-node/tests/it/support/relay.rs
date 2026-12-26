//! The test relay and browser of the web gateway's tests (design §2.24,
//! "Through a web gateway"): a relay of the test's own on the loopback
//! (plain `ws://`, reached through the node's test entry), and a browser
//! doing what the web client does. Included by `web_relay.rs` and
//! `app_services.rs`.
#![allow(dead_code)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use stitch_node::apps::relay::WebRelayLink;
use stitch_node::apps::relay::crypto::{self, Dir, Opener, Sealer};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;

pub const GATEWAY: &str = "relay.example.com";
pub const B64U: base64::engine::general_purpose::GeneralPurpose =
  base64::engine::general_purpose::URL_SAFE_NO_PAD;
pub const B64: base64::engine::general_purpose::GeneralPurpose =
  base64::engine::general_purpose::STANDARD;

pub type Ws = WebSocketStream<TcpStream>;

pub fn hex(b: &[u8]) -> String {
  b.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn unhex(s: &str) -> Vec<u8> {
  (0..s.len())
    .step_by(2)
    .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
    .collect()
}

pub fn random16() -> [u8; 16] {
  let mut b = [0u8; 16];
  ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut b).unwrap();
  b
}

// ---------------------------------------------------------------------------
// The relay: one room, two sides, frames forwarded (through `tamper`, which
// may change or drop them).

pub type Tamper = Arc<dyn Fn(Dir, Message) -> Option<Message> + Send + Sync>;

pub struct Relay {
  pub port: u16,
  pub room: String,
  pub node_ticket: String,
  pub browser_ticket: String,
}

#[allow(clippy::result_large_err)]
pub async fn relay(tamper: Tamper) -> Relay {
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

pub fn forward() -> Tamper {
  Arc::new(|_, m| Some(m))
}

pub async fn join(relay: &Relay, role: &str, ticket: &str) -> Ws {
  let url = format!(
    "ws://127.0.0.1:{}/api/ws/{}?role={role}&ticket={ticket}",
    relay.port, relay.room
  );
  let tcp = TcpStream::connect(("127.0.0.1", relay.port)).await.unwrap();
  tokio_tungstenite::client_async(url, tcp).await.unwrap().0
}

// ---------------------------------------------------------------------------
// The browser: what the web client does.

pub struct Browser {
  pub ws: Ws,
  pub seal: Sealer,
  pub open: Opener,
}

/// What the browser keeps from its QR code.
pub struct Code {
  pub key: crypto::Ephemeral,
  pub psk: [u8; 16],
  pub link: WebRelayLink,
}

pub fn code(relay: &Relay) -> Code {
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

pub async fn browser_side(mut ws: Ws, code: Code) -> Result<(Browser, Value), String> {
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
  pub async fn send(&mut self, v: Value) {
    let f = self.seal.seal(v.to_string().as_bytes()).unwrap();
    self.ws.send(Message::binary(f)).await.unwrap();
  }

  pub async fn raw(&mut self, m: Message) {
    let _ = self.ws.send(m).await;
  }

  /// The next frame, opened; "closed" when the relay closed.
  pub async fn next(&mut self) -> Value {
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
  pub async fn find(&mut self, pick: impl Fn(&Value) -> bool) -> Value {
    loop {
      let v = self.next().await;
      if v == json!("closed") || pick(&v) {
        return v;
      }
    }
  }

  pub async fn reply(&mut self, id: u64) -> Value {
    self.find(|v| v["id"] == id).await
  }

  pub async fn request(&mut self, id: u64, request: Value) -> Value {
    self.send(json!({"id": id, "request": request})).await;
    self.reply(id).await
  }

  pub async fn closed_within(&mut self, d: Duration) -> bool {
    tokio::time::timeout(d, async { while self.next().await != json!("closed") {} })
      .await
      .is_ok()
  }
}

/// A browser let in through `relay` by `node`.
pub async fn signed_in(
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
