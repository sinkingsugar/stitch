//! The remote web client (design §2.24, "Remote browser login"): the login
//! page and its QR code, the local token refused under the remote host,
//! the claim a poll must hold, approval once, the session's cookie, Origin
//! checks, read-only sessions, revocation closing a live WebSocket, and
//! signing out.

#[path = "support/ports.rs"]
mod ports;
use ports::free_port;

use std::path::Path;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use stitch_node::api::{Reply, Request};
use stitch_node::client::Client;
use stitch_node::config::{AppsSettings, Config};
use stitch_store::{Index, RecordRoot, Role};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

const RH: &str = "stitch.example.com";
const ORIGIN: &str = "https://stitch.example.com";
const LOGIN: &str = "__Host-stitch_login";
const SESSION: &str = "__Host-stitch_remote";
const CHROME_MAC: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 \
                          (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

fn setup(data: &Path, home: &Path, port: u16) {
  let c = Config {
    node: Some("desk".into()),
    discovery: Some("local".into()),
    sync_interval_secs: Some(0),
    apps: Some(AppsSettings {
      port: Some(port),
      // Normalized when read: case, a trailing dot, the default port.
      remote_host: Some("Stitch.Example.com.:443".into()),
      ..Default::default()
    }),
    ..Config::default()
  };
  c.save(data).unwrap();
  let root = RecordRoot::init(home, "home".parse().unwrap(), Role::Home).unwrap();
  Index::open(&data.join("index.sqlite"))
    .unwrap()
    .refresh(&root)
    .unwrap();
}

struct Answer {
  status: u16,
  headers: Vec<(String, String)>,
  body: String,
}

impl Answer {
  fn header(&self, name: &str) -> Option<&str> {
    self
      .headers
      .iter()
      .find(|(n, _)| n.eq_ignore_ascii_case(name))
      .map(|(_, v)| v.as_str())
  }

  fn cookies(&self) -> Vec<&str> {
    self
      .headers
      .iter()
      .filter(|(n, _)| n.eq_ignore_ascii_case("set-cookie"))
      .map(|(_, v)| v.as_str())
      .collect()
  }

  fn cookie(&self, name: &str) -> Option<&str> {
    self
      .cookies()
      .into_iter()
      .find(|c| c.starts_with(&format!("{name}=")))
  }

  fn json(&self) -> Value {
    serde_json::from_str(&self.body).unwrap_or(Value::Null)
  }
}

/// One HTTP/1.1 request to the apps server, as a proxy would forward it.
async fn http(
  port: u16,
  method: &str,
  host: &str,
  path: &str,
  headers: &[(&str, &str)],
  body: &[u8],
) -> Answer {
  let mut sock = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
  let mut head = format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n");
  for (n, v) in headers {
    head.push_str(&format!("{n}: {v}\r\n"));
  }
  head.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
  sock.write_all(head.as_bytes()).await.unwrap();
  sock.write_all(body).await.unwrap();
  let mut buf = Vec::new();
  tokio::time::timeout(
    std::time::Duration::from_secs(40),
    sock.read_to_end(&mut buf),
  )
  .await
  .expect("an answer in time")
  .unwrap();
  let end = buf
    .windows(4)
    .position(|w| w == b"\r\n\r\n")
    .expect("a head");
  let head = String::from_utf8_lossy(&buf[..end]).to_string();
  let mut lines = head.lines();
  let status = lines
    .next()
    .unwrap()
    .split(' ')
    .nth(1)
    .unwrap()
    .parse()
    .unwrap();
  let headers = lines
    .filter_map(|l| l.split_once(':'))
    .map(|(n, v)| (n.trim().to_owned(), v.trim().to_owned()))
    .collect();
  Answer {
    status,
    headers,
    body: String::from_utf8_lossy(&buf[end + 4..]).to_string(),
  }
}

/// A browser navigating to the remote host with no session: the login
/// page (static), then its script's `POST /_stitch/login`: that answer,
/// the challenge and the claim.
/// A request refused before its body was read: the browser, still sending
/// it, reads the refusal, not a connection reset.
#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_reaches_a_browser_still_sending() {
  let dir = tempfile::tempdir().unwrap();
  let (_node, _c, port, _data) = start(dir.path()).await;
  let mut sock = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
  let head = "POST /_stitch/blob HTTP/1.1\r\nHost: elsewhere.example\r\n\
              Connection: close\r\nContent-Length: 100000\r\n\r\n";
  sock.write_all(head.as_bytes()).await.unwrap();
  // Answered already, none of the body sent.
  sock.readable().await.unwrap();
  tokio::time::sleep(std::time::Duration::from_millis(200)).await;
  for _ in 0..10 {
    sock.write_all(&[b'x'; 10_000]).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
  }
  let mut answer = Vec::new();
  sock.read_to_end(&mut answer).await.expect("no reset");
  assert!(answer.starts_with(b"HTTP/1.1 421 "), "{answer:?}");
}

async fn login(port: u16, extra: &[(&str, &str)]) -> (Answer, String, String) {
  let page = http(
    port,
    "GET",
    RH,
    "/",
    &[("Sec-Fetch-Dest", "document"), ("User-Agent", CHROME_MAC)],
    b"",
  )
  .await;
  assert_eq!(page.status, 200, "{}", page.body);
  assert!(page.cookies().is_empty(), "the page makes no login");
  let mut h = vec![
    ("Origin", ORIGIN),
    ("Sec-Fetch-Site", "same-origin"),
    ("User-Agent", CHROME_MAC),
  ];
  h.extend_from_slice(extra);
  let a = http(port, "POST", RH, "/_stitch/login", &h, b"").await;
  assert_eq!(a.status, 200, "{}", a.body);
  let c = a.json()["challenge"].as_str().unwrap().to_owned();
  let claim = a
    .cookie(LOGIN)
    .and_then(|c| c.strip_prefix(&format!("{LOGIN}=")))
    .and_then(|c| c.split(';').next())
    .expect("the claim")
    .to_owned();
  (a, c, claim)
}

async fn wait(port: u16, challenge: &str, claim: Option<&str>) -> Answer {
  let cookie = claim.map(|c| format!("{LOGIN}={c}"));
  let mut h = Vec::new();
  if let Some(c) = &cookie {
    h.push(("Cookie", c.as_str()));
  }
  http(
    port,
    "GET",
    RH,
    &format!("/_stitch/login/wait?c={challenge}"),
    &h,
    b"",
  )
  .await
}

fn lines_json(r: Reply) -> Value {
  match r {
    Reply::Lines(l) => serde_json::from_str(&l[0]).unwrap(),
    other => panic!("{other:?}"),
  }
}

async fn approve(
  c: &mut Client,
  challenge: &str,
  ttl: u64,
  read_only: bool,
) -> stitch_node::Result<Reply> {
  c.request(&Request::WebLoginApprove {
    node: String::new(),
    challenge: challenge.into(),
    ttl_secs: ttl,
    label: Some("laptop".into()),
    read_only,
  })
  .await
}

/// A browser signed in: its session cookie (`stitch_remote=…`) and ID.
async fn signed_in(port: u16, c: &mut Client, read_only: bool) -> (String, String) {
  let (_, challenge, claim) = login(port, &[]).await;
  let poll = {
    let challenge = challenge.clone();
    tokio::spawn(async move { wait(port, &challenge, Some(&claim)).await })
  };
  // Approved while the page waits.
  tokio::time::sleep(std::time::Duration::from_millis(100)).await;
  let session = lines_json(approve(c, &challenge, 3600, read_only).await.unwrap());
  let a = poll.await.unwrap();
  assert_eq!(a.json()["status"], "approved", "{}", a.body);
  let cookie = a
    .cookie(SESSION)
    .unwrap()
    .split(';')
    .next()
    .unwrap()
    .to_owned();
  (cookie, session["id"].as_str().unwrap().to_owned())
}

type Ws = tokio_tungstenite::WebSocketStream<TcpStream>;

async fn open(port: u16, origin: &str, cookie: &str) -> Result<Ws, u16> {
  let mut req = format!("ws://127.0.0.1:{port}/_stitch/ws")
    .into_client_request()
    .unwrap();
  let h = req.headers_mut();
  h.insert("host", RH.parse().unwrap());
  h.insert("origin", origin.parse().unwrap());
  h.insert("cookie", cookie.parse().unwrap());
  let tcp = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
  match tokio_tungstenite::client_async(req, tcp).await {
    Ok((ws, _)) => Ok(ws),
    Err(tokio_tungstenite::tungstenite::Error::Http(r)) => Err(r.status().as_u16()),
    Err(e) => panic!("{e}"),
  }
}

async fn next(ws: &mut Ws) -> Value {
  loop {
    match tokio::time::timeout(std::time::Duration::from_secs(20), ws.next())
      .await
      .expect("a frame in time")
    {
      Some(Ok(Message::Text(t))) => return serde_json::from_str(t.as_str()).unwrap(),
      Some(Ok(Message::Close(_))) | None => return json!("closed"),
      Some(Ok(_)) => {}
      Some(Err(_)) => return json!("closed"),
    }
  }
}

/// The reply of request `id`, skipping pushes.
async fn reply(ws: &mut Ws, id: u64) -> Value {
  loop {
    let v = next(ws).await;
    if v == json!("closed") || v["id"] == id {
      return v;
    }
  }
}

async fn start(dir: &Path) -> (stitch_node::NodeHandle, Client, u16, std::path::PathBuf) {
  let d = std::fs::canonicalize(dir).unwrap();
  let (data, home, port) = (d.join("data"), d.join("home"), free_port());
  setup(&data, &home, port);
  let node = stitch_node::start(&data).await.unwrap();
  let c = Client::connect(&data).await.unwrap();
  (node, c, port, data)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dashboard_availability_is_shared_but_read_only_sessions_cannot_set_it() {
  let dir = tempfile::tempdir().unwrap();
  let (_node, mut c, port, _) = start(dir.path()).await;
  for read_only in [false, true] {
    let (cookie, _) = signed_in(port, &mut c, read_only).await;
    let mut ws = open(port, ORIGIN, &cookie).await.unwrap();
    let mode = if read_only { "always" } else { "portable" };
    for (id, request) in [
      (1, json!({"Hello":{"version":stitch_node::VERSION}})),
      (2, json!({"SetAvailability":{"node":"desk","mode":mode}})),
      (3, json!({"Live":{"what":"availability"}})),
    ] {
      ws.send(Message::text(
        json!({"id":id,"request":request}).to_string(),
      ))
      .await
      .unwrap();
      let r = reply(&mut ws, id).await;
      if id == 1 {
        assert!(r["reply"]["Hello"].is_object());
      } else if id == 2 && read_only {
        assert_eq!(
          r["reply"]["Error"],
          "this remote browser session is read-only"
        );
      } else {
        let rows: Value = serde_json::from_str(
          r["reply"]["Lines"][0]
            .as_str()
            .unwrap_or_else(|| panic!("{r}")),
        )
        .unwrap();
        assert_eq!(rows[0]["mode"], "portable");
        assert_eq!(rows[0]["portable"], true);
      }
    }
  }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_remote_browser_signs_in_with_a_qr_code_once() {
  let dir = tempfile::tempdir().unwrap();
  let (_node, mut c, port, data) = start(dir.path()).await;

  // The login page: static, the node's name, nothing kept.
  let shell = http(port, "GET", RH, "/", &[("Sec-Fetch-Dest", "document")], b"").await;
  assert!(
    shell
      .header("content-type")
      .unwrap()
      .starts_with("text/html")
  );
  assert_eq!(shell.header("cache-control"), Some("no-store"));
  assert!(
    shell
      .header("content-security-policy")
      .unwrap()
      .contains("default-src 'none'")
  );
  assert!(shell.body.contains("desk"), "the node's name");
  // A login is made only by the page's own POST.
  let a = http(port, "POST", RH, "/_stitch/login", &[], b"").await;
  assert_eq!(a.status, 403, "no Origin");
  let a = http(port, "GET", RH, "/_stitch/login", &[], b"").await;
  assert_eq!(a.status, 405);
  // Its QR code, a claim only it holds.
  let (page, challenge, claim) = login(port, &[("CF-Connecting-IP", "203.0.113.7")]).await;
  assert_eq!(page.header("cache-control"), Some("no-store"));
  let svg = page.json()["svg"].as_str().unwrap().to_owned();
  assert!(svg.starts_with("<svg") && svg.contains("<path"));
  assert!(
    !page.body.contains(&claim),
    "the claim is never in the answer"
  );
  let login_cookie = page.cookie(LOGIN).unwrap();
  assert!(!login_cookie.contains("Domain"), "{login_cookie}");
  for flag in [
    "Path=/",
    "HttpOnly",
    "Secure",
    "SameSite=Strict",
    "Max-Age=180",
  ] {
    assert!(login_cookie.contains(flag), "{login_cookie}");
  }
  assert_eq!(challenge.len(), 32);
  assert_eq!(claim.len(), 32);

  // The local token is never taken under the remote host.
  let token = std::fs::read_to_string(data.join("apps.token")).unwrap();
  let token = token.trim();
  let a = http(
    port,
    "GET",
    RH,
    &format!("/?k={token}"),
    &[("Sec-Fetch-Dest", "document")],
    b"",
  )
  .await;
  assert_eq!(a.status, 200);
  assert!(a.header("location").is_none() && a.cookies().is_empty());
  assert!(
    !a.body.contains(token),
    "the login page, nothing of the token's"
  );
  let local = format!("stitch={token}");
  let a = http(
    port,
    "GET",
    RH,
    "/_stitch/session",
    &[("Cookie", &local)],
    b"",
  )
  .await;
  assert_eq!(a.status, 401, "the local cookie is no session");
  // What is not a page navigated to is refused, never a login.
  for (method, path, dest) in [
    ("GET", "/_stitch/ws", "empty"),
    ("POST", "/_stitch/blob", "empty"),
    ("POST", "/", "document"),
    ("GET", "/_stitch/session", "empty"),
    ("POST", "/_stitch/logout", "empty"),
    ("GET", "/favicon.ico", "image"),
  ] {
    let a = http(port, method, RH, path, &[("Sec-Fetch-Dest", dest)], b"").await;
    assert_eq!(a.status, 401, "{method} {path}");
    assert!(a.cookies().is_empty(), "{method} {path}");
  }
  // The icon and manifest carry nothing of the user's.
  let a = http(port, "GET", RH, "/_stitch/icon.svg", &[], b"").await;
  assert_eq!(a.status, 200);

  // The poll needs the claim.
  assert_eq!(wait(port, &challenge, None).await.status, 403);
  assert_eq!(
    wait(port, &challenge, Some(&"0".repeat(32))).await.status,
    403
  );

  // Inspected, as the approving device shows it.
  let p = lines_json(
    c.request(&Request::WebLoginInspect {
      node: String::new(),
      challenge: challenge.clone(),
    })
    .await
    .unwrap(),
  );
  assert_eq!(p["node"], "desk");
  assert_eq!(p["host"], RH);
  assert_eq!(p["user_agent"], "Chrome on macOS");
  assert_eq!(p["peer_ip"], "203.0.113.7");

  // Approved while the page waits: the session's cookie, once.
  let poll = {
    let (challenge, claim) = (challenge.clone(), claim.clone());
    tokio::spawn(async move { wait(port, &challenge, Some(&claim)).await })
  };
  tokio::time::sleep(std::time::Duration::from_millis(200)).await;
  let session = lines_json(approve(&mut c, &challenge, 3600, false).await.unwrap());
  assert_eq!(session["label"], "laptop");
  assert_eq!(session["approved_by"], "desk");
  assert_eq!(session["read_only"], false);
  let a = poll.await.unwrap();
  assert_eq!(a.status, 200);
  assert_eq!(a.json()["status"], "approved");
  assert_eq!(a.header("cache-control"), Some("no-store"));
  let set = a.cookie(SESSION).unwrap().to_owned();
  for flag in ["Path=/", "HttpOnly", "Secure", "SameSite=Lax"] {
    assert!(set.contains(flag), "{set}");
  }
  // What is left of the hour approved, no more.
  let max_age: u64 = set
    .split("Max-Age=")
    .nth(1)
    .and_then(|v| v.split(';').next())
    .unwrap()
    .parse()
    .unwrap();
  assert!((3590..3600).contains(&max_age), "{set}");
  assert!(!set.contains("Domain"), "host-only: {set}");
  // The login cookie is left to expire on its own (consumed server-side)
  // so an older tab's collection cannot clear a newer tab's claim.
  assert!(a.cookie(LOGIN).is_none());
  let remote_cookie = set.split(';').next().unwrap().to_owned();
  assert_eq!(remote_cookie.len(), SESSION.len() + 1 + 64);
  // Once: the claim gets nothing again (its cookie left alone: whose it
  // is cannot be told any more), nor is it approved twice.
  let again = wait(port, &challenge, Some(&claim)).await;
  assert_eq!(again.json()["status"], "expired");
  assert!(again.cookies().is_empty());
  assert!(approve(&mut c, &challenge, 3600, false).await.is_err());

  // The session.
  let a = http(
    port,
    "GET",
    RH,
    "/_stitch/session",
    &[("Cookie", &remote_cookie)],
    b"",
  )
  .await;
  assert_eq!(a.status, 200);
  assert_eq!(a.header("cache-control"), Some("no-store"));
  let v = a.json();
  assert_eq!(v["remote"], true);
  assert_eq!(v["id"], session["id"]);
  assert_eq!(v["read_only"], false);
  // The web client itself, which frames no `.localhost` app here.
  let a = http(
    port,
    "GET",
    RH,
    "/",
    &[("Cookie", &remote_cookie), ("Sec-Fetch-Dest", "document")],
    b"",
  )
  .await;
  assert_eq!(a.status, 200);
  assert!(!a.body.contains("Sign in · Stitch"), "not the login page");
  let csp = a.header("content-security-policy").unwrap();
  assert!(!csp.contains("localhost"), "{csp}");
  assert!(csp.contains("frame-ancestors 'none'"), "{csp}");
  // A cookie twice is refused.
  let twice = format!("{remote_cookie}; {SESSION}=x");
  let a = http(
    port,
    "GET",
    RH,
    "/_stitch/session",
    &[("Cookie", &twice)],
    b"",
  )
  .await;
  assert_eq!(a.status, 400);
  // A proxy forwarding under a local name is not local.
  let a = http(
    port,
    "GET",
    &format!("localhost:{port}"),
    "/",
    &[("X-Forwarded-For", "203.0.113.7")],
    b"",
  )
  .await;
  assert_eq!(a.status, 421);

  // A POST from another origin is refused; from its own, taken.
  let png = {
    let mut b = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    b.extend_from_slice(&[0u8; 32]);
    b
  };
  let a = http(
    port,
    "POST",
    RH,
    "/_stitch/blob?name=a.png",
    &[
      ("Cookie", &remote_cookie),
      ("Origin", "https://evil.example"),
      ("Sec-Fetch-Site", "cross-site"),
    ],
    &png,
  )
  .await;
  assert_eq!(a.status, 403);
  let a = http(
    port,
    "POST",
    RH,
    "/_stitch/blob?name=a.png",
    &[
      ("Cookie", &remote_cookie),
      ("Origin", "http://stitch.example.com"),
      ("Sec-Fetch-Site", "same-origin"),
    ],
    &png,
  )
  .await;
  assert_eq!(a.status, 403, "http:// is not the page's origin");
  let a = http(
    port,
    "POST",
    RH,
    "/_stitch/blob?name=a.png",
    &[
      ("Cookie", &remote_cookie),
      ("Origin", ORIGIN),
      ("Sec-Fetch-Site", "same-origin"),
    ],
    &png,
  )
  .await;
  assert_eq!(a.status, 200, "{}", a.body);
  let hash = a.json()["hash"].as_str().unwrap().to_owned();
  assert!(hash.starts_with("blake3:"));
  let a = http(
    port,
    "GET",
    RH,
    &format!("/_stitch/blob/{hash}"),
    &[("Cookie", &remote_cookie)],
    b"",
  )
  .await;
  assert_eq!(a.status, 200);
  assert_eq!(a.header("cache-control"), Some("no-store"));

  // The WebSocket: its https origin alone.
  assert_eq!(
    open(port, "http://stitch.example.com", &remote_cookie)
      .await
      .err(),
    Some(403)
  );
  assert_eq!(
    open(port, "https://evil.example", &remote_cookie)
      .await
      .err(),
    Some(403)
  );
  assert_eq!(
    open(port, ORIGIN, &format!("{SESSION}=nope")).await.err(),
    Some(401)
  );
  // A Hello of another version is answered at the socket, never by the
  // node's handler (which may restart or stop for it).
  let mut ws = open(port, ORIGIN, &remote_cookie).await.unwrap();
  ws.send(Message::text(
    json!({"id": 1, "request": {"Hello": {"version": "9.9.9/local-999"}}}).to_string(),
  ))
  .await
  .unwrap();
  let r = reply(&mut ws, 1).await;
  assert!(
    r["reply"]["Error"]
      .as_str()
      .unwrap()
      .contains("version mismatch"),
    "{r}"
  );
  assert_eq!(next(&mut ws).await, json!("closed"));
  let mut ws = open(port, ORIGIN, &remote_cookie).await.unwrap();
  ws.send(Message::text(
    json!({"id": 1, "request": {"Hello": {"version": stitch_node::VERSION}}}).to_string(),
  ))
  .await
  .unwrap();
  assert!(reply(&mut ws, 1).await["reply"]["Hello"].is_object());
  // Administration is refused; nothing that comes back carries the token.
  let mut frames = Vec::new();
  for (id, request) in [
    (
      2,
      json!({"WebLoginApprove": {
        "node": "", "challenge": "x", "ttl_secs": 60, "label": null, "read_only": false
      }}),
    ),
    (3, json!("Client")),
    (4, json!("Dashboard")),
    (5, json!({"AppOpen": {"what": "Stitch"}})),
    (6, json!({"Secret": {"op": "List", "cwd": null}})),
    (7, json!("Stop")),
  ] {
    ws.send(Message::text(
      json!({"id": id, "request": request}).to_string(),
    ))
    .await
    .unwrap();
    let r = reply(&mut ws, id).await;
    let said = r["reply"]["Error"].as_str().unwrap_or_default().to_owned();
    assert!(
      said.contains("not from a remote browser") || r["error"].is_string(),
      "{request}: {r}"
    );
    frames.push(r.to_string());
  }
  ws.send(Message::text(
    json!({"id": 8, "request": "Apps"}).to_string(),
  ))
  .await
  .unwrap();
  let apps = reply(&mut ws, 8).await;
  assert!(apps["reply"]["Apps"].is_object(), "{apps}");
  assert!(apps["reply"]["Apps"]["launcher"].is_null(), "{apps}");
  frames.push(apps.to_string());
  for f in &frames {
    assert!(
      !f.contains(token),
      "the token reached a remote browser: {f}"
    );
  }
  // A path on the node is never an attachment from a remote browser, and
  // the fixer's settings are not a remote browser's to change.
  let secret_file = dir.path().join("secret.txt");
  std::fs::write(&secret_file, "private").unwrap();
  let path = secret_file.display().to_string();
  let chat = json!({"Chat": {
    "thread": null, "text": "hi", "attachments": [path], "model": null, "repo": null,
    "cwd": null, "global": true, "env": [], "tools": [], "skills": [], "place": null,
    "memory": null, "end_user": null, "node": null, "spoken": false, "scopes": []
  }});
  let interject =
    json!({"Interject": {"id": 1, "text": "hi", "attachments": [path], "scopes": []}});
  let blob = format!("blake3:{}#a.txt", "0".repeat(64));
  let bad_blob =
    json!({"Interject": {"id": 1, "text": "hi", "attachments": ["blake3:nothex"], "scopes": []}});
  let issue = json!({"Issue": {
    "input": "{\"action\":\"set\",\"mode\":\"auto\"}", "thread": null
  }});
  for (id, request, why) in [
    (9, chat, "attaches only files it uploaded"),
    (10, interject, "attaches only files it uploaded"),
    (11, bad_blob, "attaches only files it uploaded"),
    (12, issue, "not from a remote browser"),
  ] {
    ws.send(Message::text(
      json!({"id": id, "request": request}).to_string(),
    ))
    .await
    .unwrap();
    let r = reply(&mut ws, id).await;
    assert!(
      r["reply"]["Error"]
        .as_str()
        .unwrap_or_default()
        .contains(why),
      "{request}: {r}"
    );
  }
  // An uploaded blob is not refused as an attachment (nothing runs to take
  // the Interject: no reply).
  assert!(stitch_node::apps::remote::blob_attachments_only(
    &serde_json::from_value(json!({"Interject": {
      "id": 1, "text": "hi", "attachments": [blob], "scopes": []
    }}))
    .unwrap()
  ));

  // Listed, then revoked: the live socket closes at once.
  let all = lines_json(
    c.request(&Request::WebSessions { node: None })
      .await
      .unwrap(),
  );
  assert_eq!(all.as_array().unwrap().len(), 1, "{all}");
  let Reply::Lines(n) = c
    .request(&Request::WebSessionRevoke {
      node: String::new(),
      id: session["id"].as_str().map(str::to_owned),
    })
    .await
    .unwrap()
  else {
    panic!("revoked")
  };
  assert_eq!(n, vec!["1".to_string()]);
  let closed = tokio::time::timeout(std::time::Duration::from_secs(5), async {
    loop {
      if next(&mut ws).await == json!("closed") {
        break;
      }
    }
  })
  .await;
  assert!(closed.is_ok(), "the socket closed on revocation");
  let a = http(
    port,
    "GET",
    RH,
    "/_stitch/session",
    &[("Cookie", &remote_cookie)],
    b"",
  )
  .await;
  assert_eq!(a.status, 401);
  // A cookie of a session gone is cleared, with what the page kept.
  assert_eq!(a.header("clear-site-data"), Some("\"cache\", \"storage\""));
  assert!(a.cookie(SESSION).unwrap().contains("Max-Age=0"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_remote_browser_is_denied_read_only_or_signs_out() {
  let dir = tempfile::tempdir().unwrap();
  let (_node, mut c, port, data) = start(dir.path()).await;

  // Denied: the page hears it, and no session is made.
  let (_, challenge, claim) = login(port, &[]).await;
  let poll = {
    let (challenge, claim) = (challenge.clone(), claim.clone());
    tokio::spawn(async move { wait(port, &challenge, Some(&claim)).await })
  };
  tokio::time::sleep(std::time::Duration::from_millis(200)).await;
  assert!(matches!(
    approve(&mut c, &challenge, 0, false).await,
    Ok(Reply::Ok)
  ));
  let a = poll.await.unwrap();
  assert_eq!(a.json()["status"], "denied");
  assert!(a.cookie(SESSION).is_none());
  assert_eq!(
    lines_json(
      c.request(&Request::WebSessions {
        node: Some("desk".into())
      })
      .await
      .unwrap()
    ),
    json!([])
  );

  // Read-only: reads, nothing else.
  let (ro, _) = signed_in(port, &mut c, true).await;
  let v = http(port, "GET", RH, "/_stitch/session", &[("Cookie", &ro)], b"")
    .await
    .json();
  assert_eq!(v["read_only"], true);
  let a = http(
    port,
    "POST",
    RH,
    "/_stitch/blob?name=a.txt",
    &[
      ("Cookie", &ro),
      ("Origin", ORIGIN),
      ("Sec-Fetch-Site", "same-origin"),
    ],
    b"hello",
  )
  .await;
  assert_eq!(a.status, 403);
  assert!(a.body.contains("read-only"), "{}", a.body);
  let mut ws = open(port, ORIGIN, &ro).await.unwrap();
  ws.send(Message::text(
    json!({"id": 1, "request": {"Hello": {"version": stitch_node::VERSION}}}).to_string(),
  ))
  .await
  .unwrap();
  assert!(reply(&mut ws, 1).await["reply"]["Hello"].is_object());
  ws.send(Message::text(
    json!({"id": 2, "request": "Status"}).to_string(),
  ))
  .await
  .unwrap();
  let r = reply(&mut ws, 2).await;
  assert!(r["reply"].get("Error").is_none(), "{r}");
  for (id, request) in [
    (
      7,
      json!({"SetAvailability": {"node":"desk", "mode":"always"}}),
    ),
    (3, json!({"Rename": {"thread": "t", "title": "x"}})),
    (4, json!({"Cancel": {"thread": "t"}})),
    (5, json!("Interrupt")),
    (
      6,
      json!({"Schedule": {"input": "{\"action\":\"delete\"}", "cwd": null}}),
    ),
  ] {
    ws.send(Message::text(
      json!({"id": id, "request": request}).to_string(),
    ))
    .await
    .unwrap();
    let r = reply(&mut ws, id).await;
    assert_eq!(
      r["reply"]["Error"], "this remote browser session is read-only",
      "{request}: {r}"
    );
  }
  drop(ws);

  // Signing out: from the page itself, the session revoked.
  let (full, _) = signed_in(port, &mut c, false).await;
  let a = http(
    port,
    "POST",
    RH,
    "/_stitch/logout",
    &[("Cookie", &full)],
    b"",
  )
  .await;
  assert_eq!(a.status, 403, "no Origin");
  let a = http(
    port,
    "POST",
    RH,
    "/_stitch/logout",
    &[
      ("Cookie", &full),
      ("Origin", ORIGIN),
      ("Sec-Fetch-Site", "same-origin"),
    ],
    b"",
  )
  .await;
  assert_eq!(a.status, 200);
  assert_eq!(a.json(), json!({"ok": true}));
  assert_eq!(a.header("clear-site-data"), Some("\"cache\", \"storage\""));
  let cleared = a.cookie(SESSION).unwrap();
  for flag in ["Max-Age=0", "Path=/", "HttpOnly", "Secure", "SameSite=Lax"] {
    assert!(cleared.contains(flag), "{cleared}");
  }
  let a = http(
    port,
    "GET",
    RH,
    "/_stitch/session",
    &[("Cookie", &full)],
    b"",
  )
  .await;
  assert_eq!(a.status, 401);

  // Revoke all: the read-only one goes too.
  let Reply::Lines(n) = c
    .request(&Request::WebSessionRevoke {
      node: "desk".into(),
      id: None,
    })
    .await
    .unwrap()
  else {
    panic!("revoked")
  };
  assert_eq!(n, vec!["1".to_string()]);

  // The local client says it is not remote.
  let token = std::fs::read_to_string(data.join("apps.token")).unwrap();
  let Reply::App { url, .. } = c
    .request(&Request::AppOpen {
      what: "Stitch".into(),
    })
    .await
    .unwrap()
  else {
    panic!("the client is pinned")
  };
  let client_host = url
    .unwrap()
    .strip_prefix("http://")
    .unwrap()
    .split('/')
    .next()
    .unwrap()
    .to_owned();
  let a = http(
    port,
    "GET",
    &client_host,
    "/_stitch/session",
    &[("Cookie", &format!("stitch={}", token.trim()))],
    b"",
  )
  .await;
  assert_eq!(a.status, 200);
  assert_eq!(a.json(), json!({"remote": false}));
}
