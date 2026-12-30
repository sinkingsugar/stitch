//! Apps in a desktop browser (design §2.10): the node serves them over HTTP
//! on this machine only (`127.0.0.1` and `::1`, `[apps] port`), each app at
//! a host of its own under `localhost` (browsers and the system resolve
//! `*.localhost` there), so apps are origins apart.
//!
//! Only the user's own browser gets in: a link the node gives (`stitch app
//! open`, `show_app`'s result) carries the node's token once (`?k=`); the
//! answer sets it as a cookie of that host and drops it from the address.
//! A request must name this server as its host (no DNS rebinding), and a
//! POST must come from the page's own origin.
//!
//! `localhost` itself lists the pinned apps.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use http_body_util::{BodyExt, Full, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;
use tokio::sync::watch;

use super::linger::Linger;
use super::remote;
use super::serve::{self, Client, Request, Response};
use super::ws;
use crate::node::Shared;
use crate::{Error, Result};

/// The port apps are served on, unless `[apps] port` says otherwise
/// (0: not served).
pub const PORT: u16 = 7177;
/// Largest request body taken.
const MAX_BODY: usize = 16 << 20;
/// A request to an app's service (`services`), at most.
const MAX_SVC_BODY: usize = 64 << 20;
const COOKIE: &str = "stitch";

/// Where this node serves apps, and the token a browser needs.
#[derive(Clone)]
pub(crate) struct Desktop {
  pub port: u16,
  token: String,
  /// `[apps] remote_host`, normalized: the remote web client's name.
  remote_host: Option<String>,
  /// Addresses given to a browser's opener (`opening`): each lets one
  /// browser in, once, for a short while.
  nonces: Arc<std::sync::Mutex<Vec<Nonce>>>,
}

/// A nonce of `Desktop::opening`: taken once, at the host and path it was
/// made for.
struct Nonce {
  nonce: String,
  host: String,
  path: String,
  made: std::time::Instant,
}

/// Who a request is, by what it presents (`Desktop::presented`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Cred {
  /// The user's browser: the token, or a session made from it.
  User,
  /// The node's own browser for a thread's web tools (`browse_web`,
  /// `web_eval`): an app's pages only, never the launcher, the built-in
  /// client or dashboard, nor the node's WebSocket.
  Tools,
}

/// How long an address handed to a browser's opener lets it in.
const NONCE_TTL: Duration = Duration::from_secs(30);

impl Desktop {
  /// A link that lets the browser in: on `host` (an app's, or `""` for
  /// the list of pinned apps), at `path`.
  pub(crate) fn url(&self, host: &str, path: &str) -> String {
    let sep = if path.contains('?') { '&' } else { '?' };
    format!("{}{path}{sep}k={}", self.origin(host), self.token)
  }

  /// A key derived from the token for `what`: what is made with it is not
  /// the token, nor leads back to it.
  fn key(&self, what: &str) -> [u8; 32] {
    blake3::derive_key(what, self.token.as_bytes())
  }

  /// A cookie's value for a browser let in as the user: `s<id>.<mac>`,
  /// checked without being kept anywhere, and never the long-lived token
  /// itself (a cookie is read by whatever reads the browser's files).
  fn session(&self) -> String {
    let mut id = [0u8; 16];
    let _ = ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut id);
    let id: String = id.iter().map(|b| format!("{b:02x}")).collect();
    let mac = blake3::keyed_hash(&self.key("stitch apps session v1"), id.as_bytes());
    format!("s{id}.{}", mac.to_hex())
  }

  /// What the node's own browser presents for a thread's web tools: let
  /// into an app's pages only (`Cred::Tools`).
  fn tools(&self) -> String {
    let mac = blake3::keyed_hash(&self.key("stitch apps tools v1"), b"tools");
    format!("t{}", mac.to_hex())
  }

  /// Who presents `value` (a `k=` of the address, or the cookie).
  pub(crate) fn presented(&self, value: &str) -> Option<Cred> {
    if value.is_empty() {
      return None;
    }
    if value == self.token {
      return Some(Cred::User);
    }
    if value == self.tools() {
      return Some(Cred::Tools);
    }
    let (id, mac) = value.strip_prefix('s')?.split_once('.')?;
    let want = blake3::keyed_hash(&self.key("stitch apps session v1"), id.as_bytes());
    (blake3::Hash::from_hex(mac).ok()? == want).then_some(Cred::User)
  }

  /// `url` (an address of this server's, with the token or without) as
  /// it is handed to a browser's opener: on a command line, which every
  /// process of the user reads (`ps`), so never with the token. It
  /// carries a nonce instead (`?n=`), taken once, within `NONCE_TTL`, at
  /// that host and path only, for a session cookie. None for an address
  /// that is not this server's.
  pub(crate) fn opening(&self, url: &str) -> Option<String> {
    let u = url::Url::parse(url).ok()?;
    let host = u.host_str()?.to_ascii_lowercase();
    let ours = u.scheme() == "http"
      && u.port() == Some(self.port)
      && (host == "localhost" || host.ends_with(".localhost"));
    if !ours {
      return None;
    }
    let mut bytes = [0u8; 20];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes).ok()?;
    let nonce: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let kept: Vec<(String, String)> = u
      .query_pairs()
      .filter(|(k, _)| k != "k" && k != "n")
      .map(|(k, v)| (k.into_owned(), v.into_owned()))
      .collect();
    let mut u = u;
    u.set_query(None);
    {
      let mut q = u.query_pairs_mut();
      for (k, v) in &kept {
        q.append_pair(k, v);
      }
      q.append_pair("n", &nonce);
    }
    let mut nonces = self.nonces.lock().expect("nonces lock");
    let now = std::time::Instant::now();
    nonces.retain(|n| now.duration_since(n.made) < NONCE_TTL);
    nonces.push(Nonce {
      nonce,
      host,
      path: u.path().to_owned(),
      made: now,
    });
    Some(u.to_string())
  }

  /// Takes a nonce of `opening`: whether it was one, not taken yet, not
  /// too old, and presented at the host and path it was made for.
  fn redeem(&self, nonce: &str, host: &str, path: &str) -> bool {
    let mut nonces = self.nonces.lock().expect("nonces lock");
    let now = std::time::Instant::now();
    nonces.retain(|n| now.duration_since(n.made) < NONCE_TTL);
    match nonces.iter().position(|n| n.nonce == nonce) {
      Some(i) => {
        let n = nonces.remove(i);
        n.host == host && n.path == path
      }
      None => false,
    }
  }

  /// The node's token, to keep it out of what a remote browser gets.
  pub(crate) fn secret(&self) -> &str {
    &self.token
  }

  /// The same without the token: what a transcript may keep (it syncs,
  /// and goes to the model's provider).
  pub(crate) fn address(&self, host: &str, path: &str) -> String {
    format!("{}{path}", self.origin(host))
  }

  fn origin(&self, host: &str) -> String {
    if host.is_empty() {
      format!("http://localhost:{}", self.port)
    } else {
      format!("http://{host}.localhost:{}", self.port)
    }
  }

  /// An address of an app here with what lets the node's own browser in
  /// for a thread's web tools (`browse_web`, `web_eval`): a credential
  /// for apps' pages alone (`Cred::Tools`), never the token. Not the
  /// launcher (`localhost` itself), whose page is the user's; another
  /// address as it is. The built-in client and dashboard refuse the
  /// credential where they are served (`serve`).
  pub(crate) fn admit(&self, url: &str) -> Option<String> {
    let u = url::Url::parse(url).ok()?;
    let host = u.host_str()?.to_ascii_lowercase();
    let ours = u.scheme() == "http" && u.port() == Some(self.port) && host.ends_with(".localhost");
    if !ours || u.query_pairs().any(|(k, _)| k == "k") {
      return None;
    }
    let mut u = u;
    u.query_pairs_mut().append_pair("k", &self.tools());
    Some(u.to_string())
  }
}

/// The node's token, made once and kept (`apps.token`, readable by the user
/// only).
fn token(data: &Path) -> Result<String> {
  let path = data.join("apps.token");
  if let Ok(t) = std::fs::read_to_string(&path) {
    let t = t.trim();
    if t.len() >= 32 && t.bytes().all(|b| b.is_ascii_hexdigit()) {
      return Ok(t.to_owned());
    }
  }
  let mut bytes = [0u8; 20];
  ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes)
    .map_err(|_| Error::Config("no randomness for the apps' token".into()))?;
  let t: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
  std::fs::write(&path, &t).map_err(Error::io(path.display()))?;
  #[cfg(unix)]
  {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
  }
  Ok(t)
}

/// Serves apps until the node stops; `Ok(None)` when the port is 0.
pub(crate) async fn start(
  s: &Arc<Shared>,
  port: u16,
  remote_host: Option<String>,
  stop: watch::Receiver<bool>,
) -> Result<Option<Desktop>> {
  if port == 0 {
    return Ok(None);
  }
  let remote_host = match remote_host
    .as_deref()
    .map(crate::config::normalize_remote_host)
    .transpose()
  {
    Ok(h) => h,
    Err(e) => {
      eprintln!("{e}: the remote web client is off");
      None
    }
  };
  let desktop = Desktop {
    port,
    token: token(&s.data)?,
    remote_host,
    nonces: Arc::default(),
  };
  let v4 = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], port)))
    .await
    .map_err(|e| {
      Error::Config(format!(
        "apps: port {port}: {e} (set another with [apps] port)"
      ))
    })?;
  // `localhost` may resolve to `::1` first.
  let v6 = TcpListener::bind(SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, port)))
    .await
    .ok();
  for listener in std::iter::once(v4).chain(v6) {
    let (s, d, mut stop) = (s.clone(), desktop.clone(), stop.clone());
    tokio::spawn(async move {
      loop {
        let stream = tokio::select! {
          a = listener.accept() => match a {
            Ok((stream, _)) => stream,
            Err(_) => continue,
          },
          _ = stop.changed() => break,
        };
        let (s, d) = (s.clone(), d.clone());
        tokio::spawn(async move {
          let service = service_fn(move |req| {
            let (s, d) = (s.clone(), d.clone());
            async move { Ok::<_, Infallible>(handle(&s, &d, req).await) }
          });
          let _ = hyper::server::conn::http1::Builder::new()
            .serve_connection(TokioIo::new(Linger::new(stream)), service)
            .with_upgrades()
            .await;
        });
      }
    });
  }
  Ok(Some(desktop))
}

type HttpResponse = hyper::Response<Full<Bytes>>;

fn to_http(r: Response) -> HttpResponse {
  let mut b = hyper::Response::builder().status(r.status);
  for (n, v) in &r.headers {
    b = b.header(n.as_str(), v.as_str());
  }
  b.header("X-Content-Type-Options", "nosniff")
    .body(Full::new(Bytes::from(r.body)))
    .unwrap_or_else(|_| hyper::Response::new(Full::new(Bytes::new())))
}

fn page(status: u16, title: &str, body: &str) -> Response {
  Response {
    status,
    headers: vec![("Content-Type".into(), "text/html; charset=utf-8".into())],
    body: format!(
      "<!doctype html><meta charset=utf-8><meta name=viewport \
       content=\"width=device-width,initial-scale=1\"><title>{title}</title>\
       <link rel=stylesheet href=\"/_stitch/stitch.css\"><body><h1>{title}</h1>{body}</body>"
    )
    .into_bytes(),
  }
}

async fn handle(s: &Arc<Shared>, d: &Desktop, mut req: hyper::Request<Incoming>) -> HttpResponse {
  let header = |n: &str| {
    req
      .headers()
      .get(n)
      .and_then(|v| v.to_str().ok())
      .map(str::to_owned)
  };
  // The host this server is, by name: a page of another site that resolves
  // its own name here (DNS rebinding) is not let in.
  let host = header("host").unwrap_or_default().to_ascii_lowercase();
  // The remote web client: its own gate, never the local token.
  if let Some(rh) = d.remote_host.as_deref()
    && remote::host_matches(rh, &host)
  {
    return remote_request(s, rh, req).await;
  }
  // With a remote host, a proxy forwards to this server: what it forwards
  // under another name (a proxy rewriting `Host`) is not let in as local.
  if d.remote_host.is_some()
    && ["x-forwarded-for", "forwarded", "cf-ray", "cf-connecting-ip"]
      .iter()
      .any(|n| req.headers().contains_key(*n))
  {
    return to_http(Response {
      status: 421,
      headers: Vec::new(),
      body: b"forwarded by a proxy under another name".to_vec(),
    });
  }
  let Some(name) = host
    .strip_suffix(&format!(":{}", d.port))
    .map(str::to_owned)
  else {
    return to_http(Response {
      status: 421,
      headers: Vec::new(),
      body: Vec::new(),
    });
  };
  let launcher = matches!(name.as_str(), "localhost" | "127.0.0.1" | "[::1]");
  if !launcher && !name.ends_with(".localhost") {
    return to_http(Response {
      status: 421,
      headers: Vec::new(),
      body: Vec::new(),
    });
  }
  let path = req
    .uri()
    .path_and_query()
    .map(|p| p.as_str().to_owned())
    .unwrap_or_else(|| "/".into());
  let method = req.method().as_str().to_owned();
  // What lets a browser in, once in the address: a cookie of this host
  // from then on. Never the long-lived token as the cookie: a session
  // made from it (the user's browser), or the tools' own credential.
  let (bare, given) = without_token(&path);
  if let Some((k, nonce)) = given {
    let bare_path = bare.split('?').next().unwrap_or("/");
    let cookie = if nonce {
      d.redeem(&k, &name, bare_path).then(|| d.session())
    } else {
      match d.presented(&k) {
        Some(Cred::User) => Some(d.session()),
        Some(Cred::Tools) => Some(d.tools()),
        None => None,
      }
    };
    let Some(cookie) = cookie else {
      return to_http(denied());
    };
    return to_http(Response {
      status: 303,
      headers: vec![
        ("Location".into(), bare),
        (
          "Set-Cookie".into(),
          // In an iframe (the web client shows apps inline, §2.24) the
          // page is cross-site to its embedder: a Lax cookie is not sent,
          // so it is set partitioned under the embedder, for it alone.
          if header("sec-fetch-dest").as_deref() == Some("iframe") {
            format!(
              "{COOKIE}={cookie}; Path=/; HttpOnly; Secure; SameSite=None; Partitioned; Max-Age=31536000"
            )
          } else {
            format!("{COOKIE}={cookie}; Path=/; HttpOnly; SameSite=Lax; Max-Age=31536000")
          },
        ),
        ("Cache-Control".into(), "no-store".into()),
      ],
      body: Vec::new(),
    });
  }
  let cred = header("cookie").and_then(|c| {
    c.split(';')
      .filter_map(|kv| kv.trim().split_once('='))
      .filter(|(k, _)| *k == COOKIE)
      .find_map(|(_, v)| d.presented(v))
  });
  let has_cookie = cred.is_some();
  // The shared files of every app carry nothing of the user's.
  let public = path.starts_with("/_lib/")
    || path.starts_with("/_stitch/stitch.css")
    || path.starts_with("/_stitch/bridge.js");
  if !has_cookie && !public {
    return to_http(denied());
  }
  // A thread's web tools see apps' pages: not the launcher, not the
  // built-in client or dashboard (the user's threads, approvals and the
  // node's WebSocket are behind those), nor anything of the client's own.
  let bare_path = path.split('?').next().unwrap_or("/").to_owned();
  if cred == Some(Cred::Tools)
    && !public
    && (launcher
      || builtin_host(s, &name)
      || bare_path == ws::PATH
      || bare_path == remote::SESSION_PATH
      || super::blob::is_blob_path(&bare_path)
      || bare_path == OPEN_PATH)
  {
    return to_http(denied());
  }
  // The launcher's links: an app's address with a nonce made as the link
  // is followed (the page itself carries nothing that lets a browser in).
  if launcher && bare_path == OPEN_PATH {
    let host = path
      .split_once('?')
      .map(|(_, q)| q)
      .and_then(|q| q.split('&').find_map(|kv| kv.strip_prefix("h=")))
      .unwrap_or("");
    let ok = !host.is_empty()
      && host
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.');
    return to_http(
      match ok.then(|| d.opening(&d.address(host, "/"))).flatten() {
        Some(to) => Response {
          status: 303,
          headers: vec![
            ("Location".into(), to),
            ("Cache-Control".into(), "no-store".into()),
          ],
          body: Vec::new(),
        },
        None => denied(),
      },
    );
  }
  // The web client asks whether it is a remote browser's: here, never.
  if path.split('?').next() == Some(remote::SESSION_PATH) {
    return to_http(Response::json(&serde_json::json!({"remote": false})));
  }
  // The web client's WebSocket: a browser applies no CORS to it, so its
  // Origin is checked here (design §2.24).
  if path.split('?').next() == Some(ws::PATH) {
    if let Some(no) = ws::refusal(
      s,
      &name,
      &format!("http://{host}"),
      header("origin").as_deref(),
      header("sec-fetch-site").as_deref(),
    ) {
      return to_http(no);
    }
    return to_http(ws::upgrade(s, &mut req, None));
  }
  if method != "GET" && method != "HEAD" {
    let own = format!("http://{host}");
    if header("origin").is_some_and(|o| o != own)
      || header("sec-fetch-site").is_some_and(|f| f != "same-origin")
    {
      return to_http(Response {
        status: 403,
        headers: Vec::new(),
        body: b"not from this app".to_vec(),
      });
    }
  }
  let (origin, site) = (header("origin"), header("sec-fetch-site"));
  let gzip = header("accept-encoding").is_some_and(|a| a.contains("gzip"));
  // The web client's uploads (any file) have a larger limit of their own;
  // so do app services' requests, which take the page's headers along.
  let is_svc = path.starts_with("/_svc/");
  let limit = if super::blob::is_blob_path(path.split('?').next().unwrap_or(&path)) {
    super::blob::MAX_UPLOAD
  } else if is_svc {
    MAX_SVC_BODY
  } else {
    MAX_BODY
  };
  let headers: Vec<(String, String)> = if is_svc {
    req
      .headers()
      .iter()
      .filter_map(|(k, v)| Some((k.as_str().to_owned(), v.to_str().ok()?.to_owned())))
      .collect()
  } else {
    Vec::new()
  };
  let body = match Limited::new(req.into_body(), limit).collect().await {
    Ok(b) => b.to_bytes().to_vec(),
    Err(_) => {
      return to_http(Response {
        status: 413,
        headers: Vec::new(),
        body: Vec::new(),
      });
    }
  };
  // The web client's image blobs (design §2.24): its origin alone.
  if path
    .split('?')
    .next()
    .is_some_and(super::blob::is_blob_path)
  {
    return to_http(
      super::blob::serve(
        s,
        &name,
        &format!("http://{host}"),
        &method,
        &path,
        origin.as_deref(),
        site.as_deref(),
        body,
      )
      .await,
    );
  }
  // TinyASR speech models cached on this node for the web client.
  if path.split('?').next().is_some_and(super::asr::is_asr_path) {
    return to_http(
      super::asr::serve(
        s,
        &name,
        &format!("http://{host}"),
        &method,
        &path,
        origin.as_deref(),
        site.as_deref(),
      )
      .await,
    );
  }
  if launcher && !public {
    return to_http(list(s));
  }
  let r = serve::serve(
    s,
    Request {
      host: name,
      path,
      method,
      headers,
      body,
    },
    Client::Browser { gzip },
  )
  .await;
  to_http(r)
}

/// The launcher's link to an app: `/_open?h=<host>`.
const OPEN_PATH: &str = "/_open";

/// Whether `name` (a Host without its port) is a built-in app's pin: the
/// web client's, the dashboard's.
fn builtin_host(s: &Arc<Shared>, name: &str) -> bool {
  let Some(super::Host::Pinned(p)) = super::Host::parse(name) else {
    return false;
  };
  super::pinned_all(&s.state().index.lock().expect("index lock"))
    .unwrap_or_default()
    .iter()
    .any(|a| a.host == p && a.builtin.is_some())
}

/// The pin of the built-in web client: the app the remote host serves.
fn client_pin(s: &Arc<Shared>) -> Option<String> {
  super::pinned_all(&s.state().index.lock().expect("index lock"))
    .unwrap_or_default()
    .into_iter()
    .find(super::live::is_client)
    .map(|p| p.host)
}

/// A request to the remote host (`[apps] remote_host`, design §2.24,
/// "Remote browser login"): the web client alone, for a browser with a
/// session a device of the user's approved; the login page otherwise. The
/// local token and its cookie are never taken here.
async fn remote_request(
  s: &Arc<Shared>,
  rh: &str,
  mut req: hyper::Request<Incoming>,
) -> HttpResponse {
  let h = |n: &str| {
    req
      .headers()
      .get(n)
      .and_then(|v| v.to_str().ok())
      .map(str::to_owned)
  };
  let (cookies, origin, site, dest) = (
    h("cookie"),
    h("origin"),
    h("sec-fetch-site"),
    h("sec-fetch-dest"),
  );
  let (ua, cf, xff) = (h("user-agent"), h("cf-connecting-ip"), h("x-forwarded-for"));
  let gzip = h("accept-encoding").is_some_and(|a| a.contains("gzip"));
  let path = req
    .uri()
    .path_and_query()
    .map(|p| p.as_str().to_owned())
    .unwrap_or_else(|| "/".into());
  let (bare, query) = path.split_once('?').unwrap_or((path.as_str(), ""));
  let bare = bare.to_owned();
  let method = req.method().as_str().to_owned();
  let read = method == "GET" || method == "HEAD";
  let auth = &s.apps.remote;
  let node = s.state().node.to_string();
  if bare == remote::WAIT_PATH {
    if !read {
      return to_http(Response::text(405, "GET /_stitch/login/wait"));
    }
    return to_http(remote::wait(auth, query, cookies.as_deref()).await);
  }
  if bare == remote::LOGIN_PATH {
    return to_http(remote::login(
      auth,
      &node,
      rh,
      &method,
      origin.as_deref(),
      site.as_deref(),
      ua.as_deref(),
      remote::peer_ip(cf.as_deref(), xff.as_deref()),
    ));
  }
  let client = client_pin(s);
  // The client's icon and manifest carry nothing of the user's.
  if read && (bare == "/_stitch/icon.svg" || bare == "/_stitch/manifest.webmanifest") {
    let Some(client) = client else {
      return to_http(Response::text(404, "no web client here"));
    };
    let r = serve::serve_with(
      s,
      Request {
        host: client,
        path,
        method,
        headers: Vec::new(),
        body: Vec::new(),
      },
      Client::Browser { gzip },
      serve::Via::Remote,
    )
    .await;
    return to_http(r);
  }
  let presented = match remote::cookie(cookies.as_deref(), remote::SESSION_COOKIE) {
    Ok(t) => t,
    Err(()) => {
      return to_http(Response::text(400, "a cookie twice").header("Cache-Control", "no-store"));
    }
  };
  let current = presented.and_then(|t| auth.session(t));
  let Some(current) = current else {
    let api = bare == ws::PATH
      || super::blob::is_blob_path(&bare)
      || bare == remote::SESSION_PATH
      || bare == remote::LOGOUT_PATH;
    // Only a page the browser navigates to gets the login page.
    if api || !read || dest.as_deref().is_some_and(|d| d != "document") {
      return to_http(remote::unauthorized(presented.is_some()));
    }
    return to_http(remote::login_shell(&node));
  };
  let expected_origin = format!("https://{rh}");
  if bare == remote::SESSION_PATH {
    if !read {
      return to_http(Response::text(405, "GET /_stitch/session"));
    }
    return to_http(remote::session_info(&current));
  }
  if bare == remote::LOGOUT_PATH {
    return to_http(remote::logout(
      auth,
      &current,
      &method,
      &expected_origin,
      origin.as_deref(),
      site.as_deref(),
    ));
  }
  let Some(client) = client else {
    return to_http(Response::text(
      503,
      "the web client is not pinned on this node",
    ));
  };
  if bare == ws::PATH {
    if let Some(no) = ws::refusal(
      s,
      &client,
      &expected_origin,
      origin.as_deref(),
      site.as_deref(),
    ) {
      return to_http(no);
    }
    return to_http(ws::upgrade(s, &mut req, Some(current.guard())));
  }
  if !read {
    // Its own page alone, which a browser says on every POST.
    if origin.as_deref() != Some(expected_origin.as_str())
      || site.as_deref().is_some_and(|f| f != "same-origin")
    {
      return to_http(Response::text(403, "not from this app"));
    }
    if current.read_only {
      return to_http(Response::text(403, remote::READ_ONLY));
    }
  }
  let blob = super::blob::is_blob_path(&bare);
  let limit = if blob {
    super::blob::MAX_UPLOAD
  } else {
    MAX_BODY
  };
  let body = match Limited::new(req.into_body(), limit).collect().await {
    Ok(b) => b.to_bytes().to_vec(),
    Err(_) => {
      return to_http(Response {
        status: 413,
        headers: Vec::new(),
        body: Vec::new(),
      });
    }
  };
  if blob {
    let mut r = super::blob::serve(
      s,
      &client,
      &expected_origin,
      &method,
      &path,
      origin.as_deref(),
      site.as_deref(),
      body,
    )
    .await;
    // Nothing of the user's is kept by a browser that is not theirs.
    r.headers
      .retain(|(n, _)| !n.eq_ignore_ascii_case("cache-control"));
    return to_http(r.header("Cache-Control", "no-store"));
  }
  let r = serve::serve_with(
    s,
    Request {
      host: client,
      path,
      method,
      headers: Vec::new(),
      body,
    },
    Client::Browser { gzip },
    serve::Via::Remote,
  )
  .await;
  to_http(r)
}

/// The path without `k=` or `n=`, and the token or the nonce (true) it
/// had.
fn without_token(path: &str) -> (String, Option<(String, bool)>) {
  let Some((p, q)) = path.split_once('?') else {
    return (path.to_owned(), None);
  };
  let mut token = None;
  let rest: Vec<&str> = q
    .split('&')
    .filter(|kv| {
      if let Some(t) = kv.strip_prefix("k=") {
        token = Some((t.to_owned(), false));
        false
      } else if let Some(t) = kv.strip_prefix("n=") {
        token.get_or_insert((t.to_owned(), true));
        false
      } else {
        !kv.is_empty()
      }
    })
    .collect();
  let bare = if rest.is_empty() {
    p.to_owned()
  } else {
    format!("{p}?{}", rest.join("&"))
  };
  (bare, token)
}

fn denied() -> Response {
  page(
    403,
    "Not let in",
    "<p>Open apps with a link from Stitch: <code>stitch app open</code> (the pinned apps), \
     <code>stitch app open &lt;thread&gt;</code> (the latest app a thread showed), or the link \
     the chat prints when an agent shows one (<code>/app</code> in the TUI opens it).</p>",
  )
}

/// The pinned apps, as links (each with the token: they are other hosts).
fn list(s: &Arc<Shared>) -> Response {
  let pinned = super::pinned(&s.state().index.lock().expect("index lock")).unwrap_or_default();
  let mut body = String::new();
  if pinned.is_empty() {
    body.push_str(
      "<p>No pinned apps yet. Pin one from the phone, or with <code>stitch app pin</code>.</p>",
    );
  } else {
    body.push_str("<ul style=\"list-style:none;padding:0\">");
    for p in &pinned {
      body.push_str(&format!(
        "<li style=\"margin:10px 0\"><a href=\"{}\" style=\"display:flex;align-items:center;\
         gap:12px;text-decoration:none;color:inherit\"><img src=\"data:image/svg+xml;base64,{}\" \
         width=40 height=40 alt=\"\"><span>{}</span></a></li>",
        // Not the address that lets a browser in: a page keeps what it
        // shows, and whoever reads the page reads it.
        format_args!("{OPEN_PATH}?h={}", p.host),
        base64::Engine::encode(
          &base64::engine::general_purpose::STANDARD,
          serve::icon(&p.name)
        ),
        p.name
          .replace('&', "&amp;")
          .replace('<', "&lt;")
          .replace('>', "&gt;")
      ));
    }
    body.push_str("</ul><p style=\"color:var(--fg2)\">An app's page can be installed as an app of its own (the browser's Install, or Add to Dock).</p>");
  }
  page(200, "Apps", &body)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn the_token_leaves_the_address() {
    assert_eq!(
      without_token("/x?k=abc&y=1"),
      ("/x?y=1".into(), Some(("abc".into(), false)))
    );
    assert_eq!(
      without_token("/?k=abc"),
      ("/".into(), Some(("abc".into(), false)))
    );
    assert_eq!(
      without_token("/x?y=1&n=once"),
      ("/x?y=1".into(), Some(("once".into(), true)))
    );
    assert_eq!(without_token("/x?y=1"), ("/x?y=1".into(), None));
    let d = Desktop {
      port: 7177,
      token: "t".into(),
      remote_host: None,
      nonces: Arc::default(),
    };
    assert_eq!(d.url("", "/"), "http://localhost:7177/?k=t");
    assert_eq!(
      d.url("pab", "/a?b=1"),
      "http://pab.localhost:7177/a?b=1&k=t"
    );
    assert_eq!(d.address("pab", "/"), "http://pab.localhost:7177/");
    // The node's own browser gets into an app's pages here, with a
    // credential of its own (never the token), and nowhere else: not the
    // launcher, whose page is the user's.
    let admitted = d.admit("http://pab.localhost:7177/x?y=1").unwrap();
    let k = admitted
      .strip_prefix("http://pab.localhost:7177/x?y=1&k=")
      .unwrap();
    assert_ne!(k, "t");
    assert_eq!(d.presented(k), Some(Cred::Tools));
    assert_eq!(d.admit("http://localhost:7177/"), None);
    assert_eq!(d.admit("http://127.0.0.1:7177/"), None);
    // The user's browser: the token, or a session made from it (which is
    // not the token, and not another node's).
    assert_eq!(d.presented("t"), Some(Cred::User));
    let session = d.session();
    assert!(!session.contains('t') || session != "t");
    assert_eq!(d.presented(&session), Some(Cred::User));
    assert_eq!(d.presented("s00.00"), None);
    assert_eq!(d.presented(""), None);
    let other = Desktop {
      port: 7177,
      token: "u".into(),
      remote_host: None,
      nonces: Arc::default(),
    };
    assert_eq!(other.presented(&session), None);
    assert_eq!(other.presented(k), None);
    assert_eq!(d.admit("http://pab.localhost:7178/"), None);
    assert_eq!(d.admit("https://example.com/"), None);
    assert_eq!(d.admit("http://evil.com:7177/"), None);
  }

  /// What a browser's opener is handed (a command line, which every
  /// process of the user reads) never carries the token: a nonce, taken
  /// once.
  #[test]
  fn an_opener_is_handed_a_nonce_never_the_token() {
    let d = Desktop {
      port: 7177,
      token: "long-lived-token".into(),
      remote_host: None,
      nonces: Arc::default(),
    };
    let handed = d
      .opening("http://pab.localhost:7177/a?b=1&k=long-lived-token#/t/x")
      .unwrap();
    assert!(!handed.contains("long-lived-token"), "{handed}");
    let (start, rest) = handed.split_once("&n=").expect("a nonce");
    assert_eq!(start, "http://pab.localhost:7177/a?b=1");
    let (nonce, fragment) = rest.split_once('#').unwrap();
    assert_eq!(fragment, "/t/x");
    // Once, at the host and path it was made for, and only what was
    // made here.
    assert!(d.redeem(nonce, "pab.localhost", "/a"));
    assert!(!d.redeem(nonce, "pab.localhost", "/a"));
    assert!(!d.redeem("long-lived-token", "pab.localhost", "/a"));
    for (host, path) in [("other.localhost", "/a"), ("pab.localhost", "/b")] {
      let handed = d.opening("http://pab.localhost:7177/a").unwrap();
      let nonce = handed.split_once("n=").unwrap().1;
      assert!(!d.redeem(nonce, host, path), "{host}{path}");
      // Taken by the try: not good after it.
      assert!(!d.redeem(nonce, "pab.localhost", "/a"));
    }
    // Not for an address that is not this server's.
    assert_eq!(d.opening("https://example.com/?k=x"), None);
    assert_eq!(d.opening("http://localhost:7178/"), None);
    // Too old: not taken.
    let old = d.opening("http://localhost:7177/").unwrap();
    let nonce = old.split_once("n=").unwrap().1.to_owned();
    d.nonces.lock().unwrap()[0].made -= NONCE_TTL + Duration::from_secs(1);
    assert!(!d.redeem(&nonce, "localhost", "/"));
  }
}
