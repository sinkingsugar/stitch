//! App services (design §2.10, "Services"): an app shown on the phone
//! declares an HTTP service on the Mac's loopback; once the user grants
//! it, the phone's pages reach it at `/_svc/<name>/…` through the peer
//! tunnel (`stitch/svc/1`), headers, bodies and errors as the page needs
//! them; without the grant, off its paths, or with the Mac away, the
//! tunnel says so apart from the service's own answers.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use serde_json::{Value, json};
use stitch_net::{BlobPolicy, Discovery, Net, NodeState, Peers, Policy, Ticket, bind};
use stitch_node::api::{Reply, Request};
use stitch_node::apps::serve::{Request as AppRequest, Response};
use stitch_node::client::Client;
use stitch_node::config::{AppsSettings, Config, ProviderConfig};
use stitch_node::keys::{self, Store};
use stitch_store::{BlobStore, Index, RecordRoot, Role};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[cfg(not(any(target_os = "ios", target_os = "visionos")))]
#[path = "support/relay.rs"]
mod relay_support;

/// Answers model requests in order.
async fn model(responses: Vec<String>) -> String {
  let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
  let base = format!("http://{}", listener.local_addr().unwrap());
  tokio::spawn(async move {
    for response in responses {
      let (mut sock, _) = listener.accept().await.unwrap();
      let _ = read_request(&mut sock).await;
      sock.write_all(response.as_bytes()).await.unwrap();
      sock.shutdown().await.unwrap();
    }
  });
  base
}

/// One HTTP/1.1 request off a socket: its head (lowercase) and body.
async fn read_request(sock: &mut tokio::net::TcpStream) -> Option<(String, Vec<u8>)> {
  let mut buf = Vec::new();
  let mut chunk = [0u8; 65536];
  loop {
    let n = sock.read(&mut chunk).await.ok()?;
    if n == 0 {
      return None;
    }
    buf.extend_from_slice(&chunk[..n]);
    if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
      let head = String::from_utf8_lossy(&buf[..end]).into_owned();
      let len: usize = head
        .to_ascii_lowercase()
        .lines()
        .find_map(|l| {
          l.strip_prefix("content-length:")
            .map(|v| v.trim().parse().unwrap())
        })
        .unwrap_or(0);
      while buf.len() < end + 4 + len {
        let n = sock.read(&mut chunk).await.ok()?;
        if n == 0 {
          return None;
        }
        buf.extend_from_slice(&chunk[..n]);
      }
      return Some((head, buf[end + 4..end + 4 + len].to_vec()));
    }
  }
}

/// The service: says what it got (request line, headers, body size), with
/// a cookie the page must never get; `/api/big` answers 3 MiB, `/api/fail`
/// a 500 of its own.
async fn service(listener: TcpListener) {
  loop {
    let Ok((mut sock, _)) = listener.accept().await else {
      return;
    };
    tokio::spawn(async move {
      // Keep-alive: several requests may come on one connection.
      while let Some((head, body)) = read_request(&mut sock).await {
        let line = head.lines().next().unwrap_or("").to_owned();
        let headers: Vec<String> = head.lines().skip(1).map(str::to_owned).collect();
        let (status, out): (&str, Vec<u8>) = if line.starts_with("GET /api/big") {
          (
            "200 OK",
            (0..3 * 1024 * 1024).map(|i| (i % 251) as u8).collect(),
          )
        } else if line.starts_with("GET /api/fail") {
          (
            "500 Internal Server Error",
            b"{\"error\":\"its own\"}".to_vec(),
          )
        } else {
          (
            "200 OK",
            json!({"line": line, "headers": headers, "body": body.len(),
                   "sum": body.iter().map(|b| *b as u64).sum::<u64>()})
            .to_string()
            .into_bytes(),
          )
        };
        let reply = format!(
          "HTTP/1.1 {status}\r\ncontent-type: application/json\r\nset-cookie: s=1\r\nx-service: yes\r\ncontent-length: {}\r\n\r\n",
          out.len()
        );
        if sock.write_all(reply.as_bytes()).await.is_err() || sock.write_all(&out).await.is_err() {
          return;
        }
      }
    });
  }
}

fn sse(events: Vec<(&str, Value)>) -> String {
  let body: String = events
    .iter()
    .map(|(n, d)| format!("event: {n}\ndata: {d}\n\n"))
    .collect();
  format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n{body}")
}

fn tool_use(id: &str, name: &str, input: Value) -> String {
  sse(vec![
    (
      "message_start",
      json!({"type": "message_start", "message": {"model": "claude-opus-5-5", "usage": {"input_tokens": 50}}}),
    ),
    (
      "content_block_start",
      json!({"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": id, "name": name, "input": {}}}),
    ),
    (
      "content_block_delta",
      json!({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": input.to_string()}}),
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
  ])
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

fn free_udp_port() -> u16 {
  std::net::UdpSocket::bind("127.0.0.1:0")
    .unwrap()
    .local_addr()
    .unwrap()
    .port()
}

fn config(data: &Path, name: &str, port: u16, anthropic: &str, systemctl: Option<&Path>) {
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
      systemctl: systemctl.map(|p| p.display().to_string()),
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
  let endpoint = bind(key.clone(), Discovery::Local, Some(port))
    .await
    .unwrap();
  let net = Net::spawn(endpoint, Arc::new(state(Default::default())));
  let joined = net.join(ticket).await.unwrap();
  net.shutdown().await.unwrap();
  let repo = joined.home.expect("the inviter holds the home workspace");
  let root = RecordRoot::init(&data.join("home"), repo.parse().unwrap(), Role::Home).unwrap();
  index().refresh(&root).unwrap();
  let roots = [(root.repo().clone(), root.clone())].into_iter().collect();
  let endpoint = bind(key, Discovery::Local, Some(port)).await.unwrap();
  let net = Net::spawn(endpoint, Arc::new(state(roots)));
  net
    .sync_with(joined.inviter.addr().unwrap(), root.repo())
    .await
    .unwrap();
  net.shutdown().await.unwrap();
}

fn chat(text: &str, cwd: &Path) -> Request {
  Request::Chat {
    thread: None,
    text: text.into(),
    attachments: vec![],
    model: None,
    repo: None,
    cwd: Some(cwd.display().to_string()),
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

fn req(
  host: &str,
  method: &str,
  path: &str,
  headers: &[(&str, &str)],
  body: Vec<u8>,
) -> AppRequest {
  AppRequest {
    host: host.into(),
    path: path.into(),
    method: method.into(),
    headers: headers
      .iter()
      .map(|(k, v)| (k.to_string(), v.to_string()))
      .collect(),
    body,
  }
}

fn json_of(r: &Response) -> Value {
  serde_json::from_slice(&r.body)
    .unwrap_or_else(|_| panic!("{} {}", r.status, String::from_utf8_lossy(&r.body)))
}

/// The version of the app a thread showed last, as its host.
async fn shown_host(c: &mut Client, thread: &str) -> String {
  let Reply::Apps { apps, .. } = c
    .request(&Request::AppPin {
      what: thread.into(),
      name: Some("Probe".into()),
      icon: None,
      fixed: Some(true),
    })
    .await
    .unwrap()
  else {
    panic!()
  };
  c.request(&Request::AppUnpin {
    app: apps[0].id.clone(),
  })
  .await
  .unwrap();
  stitch_node::apps::version_host(&apps[0].version.parse().unwrap())
}

/// Two nodes, the phone and the Mac, and an app shown on the phone that
/// declares a service on the Mac's loopback (not granted yet).
struct Setup {
  _dir: tempfile::TempDir,
  phone_node: stitch_node::NodeHandle,
  mac_node: stitch_node::NodeHandle,
  p: Client,
  thread: String,
  host: String,
  svc_port: u16,
  served: tokio::task::JoinHandle<()>,
}

async fn setup() -> Setup {
  let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
  let svc_port = listener.local_addr().unwrap().port();
  let dir = tempfile::tempdir().unwrap();
  setup_with(dir, svc_port, tokio::spawn(service(listener)), None).await
}

/// `setup` with the service's port and what serves it given, and its
/// declaration's `start` (on demand).
async fn setup_with(
  dir: tempfile::TempDir,
  svc_port: u16,
  served: tokio::task::JoinHandle<()>,
  start: Option<Value>,
) -> Setup {
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let mut gw = json!({"node": "mac", "port": svc_port, "paths": ["/api/"],
                      "description": "the test gateway"});
  if let Some(start) = start {
    gw["start"] = start;
  }

  let app = d.join("work/gw");
  std::fs::create_dir_all(&app).unwrap();
  std::fs::write(app.join("index.html"), "<p>gateway</p>").unwrap();
  std::fs::write(
    app.join("stitch-app.json"),
    json!({"services": {"gw": gw}}).to_string(),
  )
  .unwrap();
  let phone_api = model(vec![
    tool_use(
      "c1",
      "show_app",
      json!({"path": app.display().to_string(), "name": "Gateway"}),
    ),
    answer("Shown."),
  ])
  .await;
  let mac_api = model(vec![]).await;
  let (phone, mac) = (d.join("phone"), d.join("mac"));
  let (phone_port, mac_port) = (free_udp_port(), free_udp_port());
  config(&phone, "phone", phone_port, &phone_api, None);
  let systemctl = d.join("systemd/systemctl");
  config(
    &mac,
    "mac",
    mac_port,
    &mac_api,
    systemctl.exists().then_some(systemctl.as_path()),
  );
  let home = RecordRoot::init(&d.join("phone-home"), "home".parse().unwrap(), Role::Home).unwrap();
  Index::open(&phone.join("index.sqlite"))
    .unwrap()
    .refresh(&home)
    .unwrap();
  let phone_node = stitch_node::start(&phone).await.unwrap();
  let mut p = Client::connect(&phone).await.unwrap();
  let Reply::Ticket(ticket) = p.request(&Request::Invite { ttl_secs: 60 }).await.unwrap() else {
    panic!()
  };
  join(&mac, "mac", mac_port, &ticket.parse().unwrap()).await;
  let mac_node = stitch_node::start(&mac).await.unwrap();

  let Reply::ChatDone { thread, .. } = p
    .chat(&chat("a gateway app", &d.join("work")), |_| None)
    .await
    .unwrap()
  else {
    panic!()
  };
  let host = shown_host(&mut p, &thread).await;
  Setup {
    _dir: dir,
    phone_node,
    mac_node,
    p,
    thread,
    host,
    svc_port,
    served,
  }
}

/// The user sees the app's services, then grants exactly that.
#[cfg(not(any(target_os = "ios", target_os = "visionos")))]
async fn grant(p: &mut Client, thread: &str) -> String {
  let Reply::Lines(shown) = p
    .request(&Request::AppServices {
      app: "Gateway".into(),
      thread: Some(thread.to_owned()),
      deny: false,
      grant: None,
    })
    .await
    .unwrap()
  else {
    panic!()
  };
  let shown = shown.join("\n");
  let hash = shown.rsplit("--grant ").next().unwrap().trim().to_owned();
  p.request(&Request::AppServices {
    app: "Gateway".into(),
    thread: Some(thread.to_owned()),
    deny: false,
    grant: Some(hash),
  })
  .await
  .unwrap();
  shown
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phones_app_reaches_a_granted_service_on_the_mac() {
  let Setup {
    _dir,
    phone_node,
    mac_node,
    mut p,
    thread,
    host,
    svc_port,
    served,
  } = setup().await;

  // Not granted: the tunnel's own refusal, saying how to grant it.
  let r = phone_node
    .serve_app(req(&host, "GET", "/_svc/gw/api/status", &[], vec![]))
    .await;
  assert_eq!(r.status, 403);
  assert_eq!(r.get("X-Stitch-Service-Error"), Some("consent"));
  let refused = json_of(&r);
  assert_eq!(refused["consent"], "ask", "{refused}");
  assert!(
    refused["allow"].as_str().unwrap().starts_with(&format!(
      "stitch app allow-service \"Gateway\" --thread {thread} --grant "
    )),
    "{refused}"
  );
  let status = json_of(
    &phone_node
      .serve_app(req(&host, "GET", "/_stitch/services", &[], vec![]))
      .await,
  );
  assert_eq!(status["services"]["gw"]["port"], svc_port);
  assert_eq!(status["consent"], "ask");

  // The user sees it, then grants exactly that.
  let Reply::Lines(shown) = p
    .request(&Request::AppServices {
      app: "Gateway".into(),
      thread: Some(thread.clone()),
      deny: false,
      grant: None,
    })
    .await
    .unwrap()
  else {
    panic!()
  };
  let shown = shown.join("\n");
  assert!(
    shown.contains(&format!(
      "gw: 127.0.0.1:{svc_port} on node mac, paths /api/"
    )),
    "{shown}"
  );
  let hash = shown.rsplit("--grant ").next().unwrap().trim().to_owned();
  assert!(
    p.request(&Request::AppServices {
      app: "Gateway".into(),
      thread: Some(thread.clone()),
      deny: false,
      grant: Some("0000".into()),
    })
    .await
    .is_err()
  );
  p.request(&Request::AppServices {
    app: "Gateway".into(),
    thread: Some(thread.clone()),
    deny: false,
    grant: Some(hash),
  })
  .await
  .unwrap();

  // Once the grant reached the Mac (its own check), the request goes
  // through: until then the Mac refuses it as not granted there.
  let mut ok = None;
  for _ in 0..200 {
    let r = phone_node
      .serve_app(req(
        &host,
        "GET",
        "/_svc/gw/api/status?x=1",
        &[("Cookie", "stitch=secret"), ("Accept", "application/json")],
        vec![],
      ))
      .await;
    if r.status == 200 {
      ok = Some(r);
      break;
    }
    assert_eq!(
      r.get("X-Stitch-Service-Error"),
      Some("consent"),
      "{}",
      r.status
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
  }
  let r = ok.expect("the grant reached the Mac");
  let got = json_of(&r);
  assert_eq!(got["line"], "GET /api/status?x=1 HTTP/1.1");
  let headers = got["headers"].to_string().to_ascii_lowercase();
  assert!(
    headers.contains(&format!("host: 127.0.0.1:{svc_port}")),
    "{headers}"
  );
  assert!(headers.contains("accept: application/json"), "{headers}");
  assert!(
    !headers.contains("cookie"),
    "the node's cookie leaked: {headers}"
  );
  assert_eq!(r.get("x-service"), Some("yes"));
  assert_eq!(r.get("set-cookie"), None);
  assert!(r.get("X-Stitch-Service-Error").is_none());

  // A multipart upload as the phone's bridge sends it: its headers in the
  // query, its body whole.
  let body: Vec<u8> = (0..2 * 1024 * 1024).map(|i| (i % 7) as u8).collect();
  let sum: u64 = body.iter().map(|b| *b as u64).sum();
  let carried = base64::engine::general_purpose::URL_SAFE_NO_PAD
    .encode(br#"[["content-type","multipart/form-data; boundary=XyZ"]]"#);
  let r = phone_node
    .serve_app(req(
      &host,
      "POST",
      &format!("/_svc/gw/api/edit?__stitch_h={carried}"),
      &[],
      body.clone(),
    ))
    .await;
  assert_eq!(r.status, 200);
  let got = json_of(&r);
  assert_eq!(got["line"], "POST /api/edit HTTP/1.1");
  assert_eq!(got["body"], body.len());
  assert_eq!(got["sum"], sum);
  assert!(
    got["headers"]
      .to_string()
      .contains("multipart/form-data; boundary=XyZ"),
    "{got}"
  );

  // Large answers, and many small requests in a row (one connection kept).
  let r = phone_node
    .serve_app(req(&host, "GET", "/_svc/gw/api/big", &[], vec![]))
    .await;
  assert_eq!(r.status, 200);
  assert_eq!(r.body.len(), 3 * 1024 * 1024);
  let started = std::time::Instant::now();
  for _ in 0..20 {
    let r = phone_node
      .serve_app(req(&host, "GET", "/_svc/gw/api/job/1", &[], vec![]))
      .await;
    assert_eq!(r.status, 200);
  }
  assert!(started.elapsed() < Duration::from_secs(10));

  // The service's own error is the page's to read, unmarked.
  let r = phone_node
    .serve_app(req(&host, "GET", "/_svc/gw/api/fail", &[], vec![]))
    .await;
  assert_eq!(r.status, 500);
  assert!(r.get("X-Stitch-Service-Error").is_none());

  // Off its paths, or undeclared: refused here, nothing sent.
  for (path, kind) in [
    ("/_svc/gw/admin", "path"),
    ("/_svc/gw/api/../admin", "path"),
    ("/_svc/gw/api/%2e%2e/admin", "path"),
    ("/_svc/other/api/x", "undeclared"),
  ] {
    let r = phone_node
      .serve_app(req(&host, "GET", path, &[], vec![]))
      .await;
    assert_eq!(r.get("X-Stitch-Service-Error"), Some(kind), "{path}");
  }

  // Nothing listening on the port: `down`.
  served.abort();
  let _ = served.await;
  let mut down = None;
  for _ in 0..50 {
    let r = phone_node
      .serve_app(req(&host, "GET", "/_svc/gw/api/status", &[], vec![]))
      .await;
    if r.get("X-Stitch-Service-Error") == Some("down") {
      down = Some(r);
      break;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
  }
  assert_eq!(down.expect("down").status, 503);

  // The user takes it back: refused at once.
  p.request(&Request::AppServices {
    app: "Gateway".into(),
    thread: Some(thread.clone()),
    deny: true,
    grant: None,
  })
  .await
  .unwrap();
  let r = phone_node
    .serve_app(req(&host, "GET", "/_svc/gw/api/status", &[], vec![]))
    .await;
  assert_eq!(r.get("X-Stitch-Service-Error"), Some("consent"));
  assert_eq!(json_of(&r)["consent"], "denied");

  drop(p);
  mac_node.stop().await.unwrap();
  phone_node.stop().await.unwrap();
}

/// Through a web gateway (design §2.24, "Apps through a web gateway"): a
/// remote browser's app page asks `/_svc/` over the sealed relay socket
/// (`app_fetch`), and the phone's node carries it through the same tunnel,
/// with the same grant, the same error kinds and the same answers.
#[cfg(not(any(target_os = "ios", target_os = "visionos")))]
#[tokio::test(flavor = "multi_thread")]
async fn a_gateway_page_reaches_a_granted_service_through_the_relay() {
  use relay_support::*;
  let Setup {
    _dir,
    phone_node,
    mac_node,
    mut p,
    thread,
    host,
    served,
    ..
  } = setup().await;
  let manifest = {
    let (a, b) = host.split_once('.').unwrap();
    format!("blake3:{a}{b}")
  };
  let relay = relay(forward()).await;
  let (mut b, _, _) = signed_in(&phone_node, &relay, false).await;
  let mut n = 0u64;
  let mut ask = async |b: &mut Browser, method: &str, path: &str, headers: Value, body: &[u8]| {
    n += 1;
    let req = n;
    b.send(
      json!({"app_fetch": {"req": req, "app": manifest, "method": method, "path": path,
      "headers": headers, "body": B64.encode(body)}}),
    )
    .await;
    let a = b.find(|v| v["app_fetched"]["req"] == req).await["app_fetched"].clone();
    assert_eq!(a["ok"], true, "{a}");
    let header = |name: &str| {
      a["headers"].as_array().unwrap().iter().find_map(|h| {
        h[0]
          .as_str()
          .unwrap()
          .eq_ignore_ascii_case(name)
          .then(|| h[1].as_str().unwrap().to_owned())
      })
    };
    let kind = header(stitch_node::apps::services::ERROR_HEADER);
    let body = B64.decode(a["body"].as_str().unwrap()).unwrap();
    (
      a["status"].as_u64().unwrap(),
      kind,
      body,
      header("x-service"),
    )
  };

  // Not granted: the tunnel's own refusal, its shape as on the phone.
  let (status, kind, body, _) = ask(&mut b, "GET", "/_svc/gw/api/status", json!([]), b"").await;
  assert_eq!((status, kind.as_deref()), (403, Some("consent")));
  let refused: Value = serde_json::from_slice(&body).unwrap();
  assert_eq!(refused["consent"], "ask", "{refused}");
  assert!(
    refused["allow"].as_str().unwrap().starts_with(&format!(
      "stitch app allow-service \"Gateway\" --thread {thread} --grant "
    )),
    "{refused}"
  );
  grant(&mut p, &thread).await;
  // Once the grant reached the Mac, through: the service's own answer.
  let mut ok = None;
  for _ in 0..200 {
    let got = ask(
      &mut b,
      "POST",
      "/_svc/gw/api/edit?x=1",
      json!([
        ["content-type", "multipart/form-data; boundary=XyZ"],
        ["cookie", "a=b"]
      ]),
      b"0123456789",
    )
    .await;
    if got.0 == 200 {
      ok = Some(got);
      break;
    }
    assert_eq!(got.1.as_deref(), Some("consent"), "{}", got.0);
    tokio::time::sleep(Duration::from_millis(100)).await;
  }
  let (_, kind, body, x) = ok.expect("the grant reached the Mac");
  assert!(kind.is_none());
  assert_eq!(x.as_deref(), Some("yes"));
  let got: Value = serde_json::from_slice(&body).unwrap();
  assert_eq!(got["line"], "POST /api/edit?x=1 HTTP/1.1");
  assert_eq!(got["body"], 10);
  let headers = got["headers"].to_string().to_ascii_lowercase();
  assert!(
    headers.contains("multipart/form-data; boundary=xyz"),
    "{headers}"
  );
  assert!(!headers.contains("cookie"), "{headers}");
  // The service's own error, unmarked; the tunnel's, marked.
  let (status, kind, _, _) = ask(&mut b, "GET", "/_svc/gw/api/fail", json!([]), b"").await;
  assert_eq!((status, kind), (500, None));
  for (path, want) in [
    ("/_svc/gw/admin", "path"),
    ("/_svc/gw/api/%2e%2e/admin", "path"),
    ("/_svc/other/api/x", "undeclared"),
  ] {
    let (_, kind, _, _) = ask(&mut b, "GET", path, json!([]), b"").await;
    assert_eq!(kind.as_deref(), Some(want), "{path}");
  }
  served.abort();
  let _ = served.await;
  let mut down = false;
  for _ in 0..50 {
    let (status, kind, _, _) = ask(&mut b, "GET", "/_svc/gw/api/status", json!([]), b"").await;
    if kind.as_deref() == Some("down") {
      assert_eq!(status, 503);
      down = true;
      break;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
  }
  assert!(down, "down");
  drop(p);
  mac_node.stop().await.unwrap();
  phone_node.stop().await.unwrap();
}

/// A service started on demand (design §2.34, "On demand"): its port is
/// closed until the node starts its systemd user unit (here a stand-in
/// for `systemctl`, `[apps] systemctl`); the first requests are held, then
/// answered `starting` (the page asks again), then reach it once it is up;
/// the unit is started once, and the node remembers it started it.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn a_service_is_started_on_demand() {
  use std::os::unix::fs::PermissionsExt;
  let dir = tempfile::tempdir().unwrap();
  let fake = std::fs::canonicalize(dir.path()).unwrap().join("systemd");
  std::fs::create_dir_all(&fake).unwrap();
  let systemctl = fake.join("systemctl");
  std::fs::write(
    &systemctl,
    r#"#!/bin/sh
d="$(dirname "$0")"
[ "$1" = --user ] || exit 2
shift
echo "$*" >> "$d/calls"
case "$1" in
  show)
    echo LoadState=loaded
    echo "ActiveState=$(cat "$d/state" 2>/dev/null || echo inactive)"
    echo "InvocationID=$(cat "$d/inv" 2>/dev/null)";;
  start) echo activating > "$d/state"; echo inv-1 > "$d/inv";;
  stop) echo inactive > "$d/state";;
  *) exit 1;;
esac
"#,
  )
  .unwrap();
  std::fs::set_permissions(&systemctl, std::fs::Permissions::from_mode(0o755)).unwrap();

  // The unit's service: bound only a while after its start (longer than
  // a request is held), then active.
  let svc_port = TcpListener::bind("127.0.0.1:0")
    .await
    .unwrap()
    .local_addr()
    .unwrap()
    .port();
  let state = fake.clone();
  let served = tokio::spawn(async move {
    while std::fs::read_to_string(state.join("state"))
      .unwrap_or_default()
      .trim()
      != "activating"
    {
      tokio::time::sleep(Duration::from_millis(100)).await;
    }
    tokio::time::sleep(Duration::from_secs(13)).await;
    let listener = TcpListener::bind(("127.0.0.1", svc_port)).await.unwrap();
    std::fs::write(state.join("state"), "active\n").unwrap();
    service(listener).await;
  });
  let Setup {
    _dir,
    phone_node,
    mac_node,
    mut p,
    thread,
    host,
    svc_port: _,
    served,
  } = setup_with(
    dir,
    svc_port,
    served,
    Some(json!({"systemd": "gw.service", "ready": "/api/status", "idle_secs": 600})),
  )
  .await;

  let shown = grant(&mut p, &thread).await;
  assert!(
    shown.contains("started on demand as systemd user unit gw.service (ready when /api/status answers), stopped after 600 s unused"),
    "{shown}"
  );

  // Two pages asking at once, again and again, as `stitch.service` does.
  let ask = |path: &'static str| {
    let (node, host) = (&phone_node, host.clone());
    async move {
      let mut kinds = Vec::new();
      for _ in 0..300 {
        let r = node.serve_app(req(&host, "GET", path, &[], vec![])).await;
        if r.status == 200 {
          return (kinds, r);
        }
        let kind = r.get("X-Stitch-Service-Error").unwrap_or("none").to_owned();
        assert!(
          kind == "consent" || kind == "starting",
          "{} {kind}",
          r.status
        );
        if kind == "starting" {
          assert_eq!(r.status, 503);
          assert_eq!(r.get("Retry-After"), Some("1"));
        }
        kinds.push(kind);
        tokio::time::sleep(Duration::from_millis(100)).await;
      }
      panic!("never up: {kinds:?}");
    }
  };
  let ((a, ra), (b, rb)) = tokio::join!(ask("/_svc/gw/api/a"), ask("/_svc/gw/api/b"));
  assert!(a.iter().chain(&b).any(|k| k == "starting"), "{a:?} {b:?}");
  assert_eq!(json_of(&ra)["line"], "GET /api/a HTTP/1.1");
  assert_eq!(json_of(&rb)["line"], "GET /api/b HTTP/1.1");

  let calls = std::fs::read_to_string(fake.join("calls")).unwrap();
  assert_eq!(
    calls
      .lines()
      .filter(|l| l.starts_with("start"))
      .collect::<Vec<_>>(),
    vec!["start --no-block gw.service"],
    "{calls}"
  );
  // Up: the next request goes straight through, asking systemd nothing.
  let before = calls.lines().count();
  let r = phone_node
    .serve_app(req(&host, "GET", "/_svc/gw/api/c", &[], vec![]))
    .await;
  assert_eq!(r.status, 200);
  let calls = std::fs::read_to_string(fake.join("calls")).unwrap();
  assert_eq!(calls.lines().count(), before, "{calls}");
  // What it started, kept for its next run.
  let mac = std::fs::canonicalize(_dir.path()).unwrap().join("mac");
  let units = std::fs::read_to_string(mac.join("apps/units.json")).unwrap();
  let units: Value = serde_json::from_str(&units).unwrap();
  assert_eq!(units["gw.service"]["invocation"], "inv-1", "{units}");
  assert_eq!(units["gw.service"]["idle_secs"], 600, "{units}");

  served.abort();
  let _ = served.await;
  drop(p);
  phone_node.stop().await.unwrap();
  mac_node.stop().await.unwrap();
}
