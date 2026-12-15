//! App services (design §2.10, "Services"): a page reaches a TCP service
//! on the loopback of one of the user's nodes (a local web API: an image
//! generator's gateway, a home server), through the node that serves the
//! page and iroh (`stitch_net::svc`), from the phone off the LAN as from
//! a browser, without a port opened anywhere.
//!
//! - **Declared** in `stitch-app.json`: `"services": {"<name>": {"node":
//!   "<node>", "port": N, "paths": ["/api/"]}}`: the node, the port on its
//!   `127.0.0.1`, and the path prefixes the page may ask (all of them
//!   when none are given).
//! - **Granted** by the user once (`stitch app allow-service`), every
//!   service of the app together, by the hash of what it declares; kept on
//!   the app's thread (`services:<name>`), so it syncs to the node that
//!   runs the service. A changed declaration asks again.
//! - **Asked** at `/_svc/<name>/<path>` on the app's own origin: plain
//!   HTTP/1.1 (any method, headers, body), proxied whole to
//!   `http://127.0.0.1:<port>/<path>` on the declared node. The page's
//!   cookies, origin and referrer never reach the service; its cookies
//!   never reach the page. The phone's web view gives the node no request
//!   headers: the bridge's `stitch.service(name).fetch` carries them in
//!   the query (`__stitch_h`), taken off before the request goes on.
//! - **Twice checked:** the node serving the page checks the declaration,
//!   the grant standing for it and the path; the node running the service
//!   checks the grant again (with its own records) and connects only to
//!   the granted port, on itself alone.
//! - **Errors of the tunnel** (not granted, the node unreachable, nothing
//!   listening) answer with a header `X-Stitch-Service-Error: <kind>` and
//!   JSON `{error, kind, consent, allow}`; the service's own answers never
//!   carry it.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Bytes;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use stitch_net::{SVC_VERSION, SvcError, SvcIo, SvcOpen, SvcRefusal};
use stitch_records::{Author, RecordId};

use super::Manifest;
use super::serve::{Request, Response};
use crate::node::Shared;
use crate::{Error, Result};

/// Services an app may declare.
const MAX_SERVICES: usize = 8;
/// What one answer of a service may hold.
const MAX_RESPONSE: usize = 64 << 20;
/// How long a request may take, connection to last byte.
const REQUEST_TIME: Duration = Duration::from_secs(300);
/// How long connecting to the port on the node may take.
const CONNECT_TIME: Duration = Duration::from_secs(5);
/// The query parameter the bridge carries headers in (the phone).
pub const HEADERS_PARAM: &str = "__stitch_h";
/// The header that marks the tunnel's own errors.
pub const ERROR_HEADER: &str = "X-Stitch-Service-Error";

/// One service an app declares.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceNeeds {
  /// The node it runs on, by name.
  pub node: String,
  /// Its port on that node's `127.0.0.1`.
  pub port: u16,
  /// Path prefixes the page may ask (`/api/`); none: every path.
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  pub paths: Vec<String>,
  /// What it is, for the grant.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub description: Option<String>,
  /// Started on demand and stopped when idle (design §2.34, "On
  /// demand"); none: Stitch neither starts nor stops it.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub start: Option<super::lifecycle::StartNeeds>,
}

/// A plain path: `/`-led, nothing that leaves it or reads as a query.
pub(crate) fn plain_path(p: &str) -> bool {
  p.starts_with('/')
    && !p.contains(['?', '#', '%', '\\'])
    && !p.split('/').any(|seg| seg == ".." || seg == ".")
    && !p.chars().any(|c| c.is_control() || c == ' ')
}

/// An app's services, by name.
pub type Services = BTreeMap<String, ServiceNeeds>;

/// The services checked: what cannot be declared, said.
pub fn checked(mut services: Services) -> std::result::Result<Services, String> {
  if services.is_empty() {
    return Err("services: none declared (leave `services` out)".into());
  }
  if services.len() > MAX_SERVICES {
    return Err(format!("services: at most {MAX_SERVICES}"));
  }
  for (name, s) in &mut services {
    let ok_name = !name.is_empty()
      && name.len() <= 32
      && name
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
      && name
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphanumeric());
    if !ok_name {
      return Err(format!(
        "services: `{name}`: a name is 1 to 32 of a-z, 0-9, `-`, `_`, starting with a letter or digit"
      ));
    }
    s.node = s.node.trim().to_owned();
    if s.node.parse::<stitch_records::NodeName>().is_err() {
      return Err(format!(
        "services.{name}.node: `{}` is not a node's name",
        s.node
      ));
    }
    if s.port == 0 {
      return Err(format!("services.{name}.port: 1 to 65535"));
    }
    for p in &mut s.paths {
      *p = p.trim().to_owned();
      if !plain_path(p) {
        return Err(format!(
          "services.{name}.paths: `{p}`: a plain path prefix starting with `/`"
        ));
      }
    }
    s.paths.sort();
    s.paths.dedup();
    if s.description.as_ref().is_some_and(|d| d.len() > 300) {
      return Err(format!(
        "services.{name}.description: at most 300 characters"
      ));
    }
    if let Some(start) = s.start.as_mut() {
      start.checked(name)?;
    }
  }
  Ok(services)
}

/// The hash of what an app's services grant covers.
pub fn hash(services: &Services) -> String {
  let bytes = serde_json::to_vec(services).unwrap_or_default();
  blake3::hash(&bytes).to_hex()[..16].to_owned()
}

/// What the grant shows of each service.
pub fn said(services: &Services) -> Vec<String> {
  services
    .iter()
    .map(|(n, s)| {
      format!(
        "{n}: 127.0.0.1:{} on node {}, {}{}{}",
        s.port,
        s.node,
        if s.paths.is_empty() {
          "every path".to_owned()
        } else {
          format!("paths {}", s.paths.join(", "))
        },
        s.start
          .as_ref()
          .map(|st| format!("; {}", st.said()))
          .unwrap_or_default(),
        s.description
          .as_ref()
          .map(|d| format!(" ({d})"))
          .unwrap_or_default()
      )
    })
    .collect()
}

fn field(app: &str) -> String {
  format!("services:{app}")
}

/// The grant standing for an app's services (`None`: never answered;
/// `Some(None)`: denied), with the hash it was given for.
pub(crate) fn grant(
  index: &stitch_store::Index,
  thread: &RecordId,
  app: &str,
) -> Option<Option<(String, Services)>> {
  let set = index.current_user_value(thread, &field(app)).ok()??;
  let v: Value = match &set.value {
    Value::String(s) => serde_json::from_str(s).ok()?,
    v => v.clone(),
  };
  if v.get("allow").and_then(Value::as_bool) != Some(true) {
    return Some(None);
  }
  let spec: Services = serde_json::from_value(v.get("spec")?.clone()).ok()?;
  // Checked again, as a manifest's: what can no longer be declared is a
  // denial; so is a hash that does not cover it.
  let Ok(spec) = checked(spec) else {
    return Some(None);
  };
  let h = v.get("hash")?.as_str()?.to_owned();
  if hash(&spec) != h {
    return Some(None);
  }
  Some(Some((h, spec)))
}

/// Where an app stands with its services: `allowed`, `ask`, `changed`,
/// `denied`, or `none` (it declares none).
fn consent(s: &Shared, m: &Manifest) -> &'static str {
  let (Some(want), Some(t)) = (
    m.needs.as_ref().and_then(|n| n.services.as_ref()),
    &m.thread,
  ) else {
    return "none";
  };
  match grant(&s.state().index.lock().expect("index lock"), t, &m.name) {
    None => "ask",
    Some(None) => "denied",
    Some(Some((h, _))) if h == hash(want) => "allowed",
    Some(Some(_)) => "changed",
  }
}

fn how(app: &str, thread: &RecordId, h: &str) -> String {
  format!("stitch app allow-service \"{app}\" --thread {thread} --grant {h}")
}

/// What the page hears of its services (`GET /_stitch/services`).
pub(crate) fn page_said(s: &Shared, m: &Manifest) -> Value {
  let mut v = json!({"consent": consent(s, m)});
  if let (Some(sv), Some(t)) = (
    m.needs.as_ref().and_then(|n| n.services.as_ref()),
    &m.thread,
  ) {
    v["services"] = json!(sv);
    v["needs"] = json!(said(sv));
    v["allow"] = json!(how(&m.name, t, &hash(sv)));
  }
  v
}

/// The user grants an app's services what its latest version declares
/// (by the hash shown), or denies them. With no hash, only shown.
pub(crate) fn allow(
  s: &Arc<Shared>,
  app: &str,
  thread: Option<&str>,
  deny: bool,
  given: Option<&str>,
) -> Result<(RecordId, Vec<String>)> {
  let (thread, manifest) = super::threads::app_version(s, app, thread)?;
  let m = Manifest::read(&s.state().blobs, &manifest)
    .ok_or_else(|| Error::Config(format!("app version {manifest} is not here")))?;
  let name = m.name.clone();
  let author = Author::user(s.state().node.clone());
  if deny {
    crate::meta::set(
      s,
      &thread,
      &field(&name),
      json!({"allow": false}).to_string().into(),
      author,
    )?;
    s.apps.bump();
    return Ok((
      thread.clone(),
      vec![format!(
        "App \"{name}\" (thread {thread}) may no longer reach its services."
      )],
    ));
  }
  let sv = m
    .needs
    .as_ref()
    .and_then(|n| n.services.clone())
    .ok_or_else(|| {
      Error::Config(format!(
        "app \"{name}\" declares no services (no `services` in its {})",
        super::threads::NEEDS_FILE
      ))
    })?;
  let want = hash(&sv);
  let mut out = Vec::new();
  if let Some(g) = given {
    if g.trim() != want {
      return Err(Error::Config(format!(
        "app \"{name}\"'s latest version asks for other services ({want}) than {g}: nothing \
         granted. See them with `stitch app allow-service \"{name}\" --thread {thread}`."
      )));
    }
    crate::meta::set(
      s,
      &thread,
      &field(&name),
      json!({"allow": true, "hash": want, "spec": sv, "version": manifest.to_string()})
        .to_string()
        .into(),
      author,
    )?;
    s.apps.bump();
    out.push(format!(
      "App \"{name}\" (thread {thread}) may reach these services:"
    ));
  } else {
    let standing = match grant(&s.state().index.lock().expect("index lock"), &thread, &name) {
      None => "not granted",
      Some(None) => "denied",
      Some(Some((h, _))) if h == want => "granted",
      Some(Some(_)) => "granted for an older version: asks again",
    };
    out.push(format!(
      "App \"{name}\" (thread {thread}) asks to reach these services ({standing}; hash {want}):"
    ));
  }
  out.extend(said(&sv).into_iter().map(|l| format!("  {l}")));
  out.push(
    "  Its pages send them HTTP requests through your nodes: what the service does with them \
     is the service's."
      .into(),
  );
  if given.is_none() {
    out.push(format!(
      "Nothing was granted. To grant exactly this: {}",
      how(&name, &thread, &want)
    ));
  }
  Ok((thread, out))
}

/// The node running a service: the grant checked with its own records,
/// then its port on this node's loopback connected. The host's
/// `SvcHandler`, and the local path of a page served here.
pub(crate) async fn connect_here(
  s: &Arc<Shared>,
  open: &SvcOpen,
) -> std::result::Result<Box<dyn SvcIo>, (SvcRefusal, String)> {
  let refuse = |why: String| (SvcRefusal::Consent, why);
  let thread: RecordId = open
    .thread
    .parse()
    .map_err(|_| refuse(format!("`{}` is not a thread's ID", open.thread)))?;
  let me = s.state().node.to_string();
  let spec = {
    let index = s.state().index.lock().expect("index lock");
    match grant(&index, &thread, &open.app) {
      Some(Some((_, spec))) => spec,
      Some(None) => {
        return Err(refuse(format!(
          "app \"{}\"'s services are denied on {me}",
          open.app
        )));
      }
      None => {
        return Err(refuse(format!(
          "app \"{}\"'s services are not granted (or the grant has not reached {me} yet)",
          open.app
        )));
      }
    }
  };
  let Some(svc) = spec.get(&open.service) else {
    return Err(refuse(format!(
      "app \"{}\" was granted no service `{}`",
      open.app, open.service
    )));
  };
  if svc.node != me {
    return Err(refuse(format!(
      "service `{}` of app \"{}\" was granted on node {}, not {me}",
      open.service, open.app, svc.node
    )));
  }
  if let Some(start) = &svc.start {
    // Started on demand: here when it is up, else started and waited for.
    return super::lifecycle::connect(s, svc.port, start)
      .await
      .map(|io| Box::new(io) as Box<dyn SvcIo>);
  }
  let addr = std::net::SocketAddr::from(([127, 0, 0, 1], svc.port));
  match tokio::time::timeout(CONNECT_TIME, tokio::net::TcpStream::connect(addr)).await {
    Ok(Ok(tcp)) => {
      let _ = tcp.set_nodelay(true);
      Ok(Box::new(tcp))
    }
    Ok(Err(e)) => Err((
      SvcRefusal::Down,
      format!("nothing answers on 127.0.0.1:{} on {me}: {e}", svc.port),
    )),
    Err(_) => Err((
      SvcRefusal::Down,
      format!("127.0.0.1:{} on {me} did not answer in time", svc.port),
    )),
  }
}

/// A tunnel error, as the page gets it.
fn failed(status: u16, kind: &str, why: impl Into<String>, m: &Manifest, s: &Shared) -> Response {
  let mut v = json!({"error": why.into(), "kind": kind});
  if kind == "consent" {
    let p = page_said(s, m);
    v["consent"] = p["consent"].clone();
    v["allow"] = p["allow"].clone();
    v["needs"] = p["needs"].clone();
  }
  let mut r = Response::json(&v).header(ERROR_HEADER, kind);
  if kind == "starting" {
    // Started on demand, not up yet: the page asks again.
    r = r.header("Retry-After", "1");
  }
  r.status = status;
  r
}

/// Request headers that never reach the service: the node's cookie, where
/// the page is, hop-by-hop ones, what the transport sets itself.
fn dropped_request_header(n: &str) -> bool {
  let n = n.to_ascii_lowercase();
  matches!(
    n.as_str(),
    "host"
      | "cookie"
      | "origin"
      | "referer"
      | "connection"
      | "keep-alive"
      | "proxy-connection"
      | "proxy-authorization"
      | "te"
      | "trailer"
      | "transfer-encoding"
      | "upgrade"
      | "content-length"
      | "accept-encoding"
      | "expect"
      | "forwarded"
  ) || n.starts_with("sec-")
    || n.starts_with("x-forwarded-")
    || n.starts_with("cf-")
}

/// Response headers the page never gets from a service.
fn dropped_response_header(n: &str) -> bool {
  let n = n.to_ascii_lowercase();
  matches!(
    n.as_str(),
    "connection"
      | "keep-alive"
      | "proxy-connection"
      | "transfer-encoding"
      | "trailer"
      | "upgrade"
      | "content-length"
      | "set-cookie"
      | "set-cookie2"
      | "content-security-policy"
      | "content-security-policy-report-only"
      | "strict-transport-security"
      | "alt-svc"
  ) || n.eq_ignore_ascii_case(ERROR_HEADER)
}

/// Splits the bridge's headers off a query: what goes on, and the headers.
fn split_query(query: &str) -> (String, Vec<(String, String)>) {
  let mut kept = Vec::new();
  let mut headers = Vec::new();
  for kv in query.split('&').filter(|kv| !kv.is_empty()) {
    match kv.split_once('=') {
      Some((k, v)) if k == HEADERS_PARAM => {
        let raw = super::serve::percent_decode(v);
        let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
          .decode(raw.trim_end_matches('='))
          .unwrap_or_default();
        if let Ok(list) = serde_json::from_slice::<Vec<(String, String)>>(&bytes) {
          headers = list;
        }
      }
      _ => kept.push(kv),
    }
  }
  (kept.join("&"), headers)
}

/// `/_svc/<name>/<path>`: the request proxied to the app's service.
/// `raw` is the request's path as sent (percent-encoded, with its query).
pub(crate) async fn proxy(s: &Arc<Shared>, m: &Manifest, raw: &str, req: Request) -> Response {
  let (path, query) = match raw.split_once('?') {
    Some((p, q)) => (p, q),
    None => (raw, ""),
  };
  let rest = path.strip_prefix("/_svc/").unwrap_or("");
  let (name, sub) = match rest.split_once('/') {
    Some((n, p)) => (n, format!("/{p}")),
    None => (rest, "/".to_owned()),
  };
  let name = super::serve::percent_decode(name);
  let Some(sv) = m.needs.as_ref().and_then(|n| n.services.as_ref()) else {
    return failed(404, "undeclared", "this app declares no services", m, s);
  };
  let Some(spec) = sv.get(&name) else {
    return failed(
      404,
      "undeclared",
      format!("this app declares no service `{name}`"),
      m,
      s,
    );
  };
  // The path: no way out of what was granted, encoded or not.
  let decoded = super::serve::percent_decode(&sub);
  if decoded
    .split('/')
    .any(|seg| seg == ".." || seg == "." || seg.contains('\\'))
    || decoded.chars().any(char::is_control)
    || (!spec.paths.is_empty() && !spec.paths.iter().any(|p| decoded.starts_with(p.as_str())))
  {
    return failed(
      403,
      "path",
      format!("`{decoded}` is not among the paths service `{name}` declares"),
      m,
      s,
    );
  }
  let Some(thread) = m.thread.clone() else {
    return failed(
      403,
      "consent",
      "this app has no conversation to grant it",
      m,
      s,
    );
  };
  if consent(s, m) != "allowed" {
    return failed(
      403,
      "consent",
      format!("the user has not granted app \"{}\" its services", m.name),
      m,
      s,
    );
  }
  let (query, carried) = split_query(query);
  let target = if query.is_empty() {
    sub.clone()
  } else {
    format!("{sub}?{query}")
  };
  let mut headers: Vec<(String, String)> = req.headers.clone();
  // The bridge's headers stand in for what the transport lost.
  for (k, v) in carried {
    headers.retain(|(n, _)| !n.eq_ignore_ascii_case(&k));
    headers.push((k, v));
  }
  headers.retain(|(n, _)| !dropped_request_header(n));
  let open = SvcOpen {
    version: SVC_VERSION,
    thread: thread.to_string(),
    app: m.name.clone(),
    service: name.clone(),
  };
  let run = async {
    let io = match tunnel(s, &spec.node, &open).await {
      Ok(io) => io,
      Err(r) => return Err(r),
    };
    exchange(io, spec.port, &req.method, &target, headers, req.body)
      .await
      .map_err(|e| (502, "protocol", e))
  };
  match tokio::time::timeout(REQUEST_TIME, run).await {
    Ok(Ok(r)) => r,
    Ok(Err((status, kind, why))) => failed(status, kind, why, m, s),
    Err(_) => failed(
      504,
      "timeout",
      format!(
        "service `{name}` did not answer within {}s",
        REQUEST_TIME.as_secs()
      ),
      m,
      s,
    ),
  }
}

/// A byte stream to the service: here, or through the node running it.
async fn tunnel(
  s: &Arc<Shared>,
  node: &str,
  open: &SvcOpen,
) -> std::result::Result<Box<dyn SvcIo>, (u16, &'static str, String)> {
  let kind = |k: SvcRefusal| match k {
    SvcRefusal::Consent => (403, "consent"),
    SvcRefusal::Down => (503, "down"),
    SvcRefusal::Unavailable => (501, "unavailable"),
    SvcRefusal::Starting => (503, "starting"),
  };
  if node == s.state().node.as_str() {
    return connect_here(s, open).await.map_err(|(k, why)| {
      let (st, w) = kind(k);
      (st, w, why)
    });
  }
  let peers = crate::node::known_peers(s).await;
  let Some(peer) = peers.into_iter().find(|p| p.name == node) else {
    return Err((
      502,
      "unreachable",
      format!("no node of yours is named `{node}`"),
    ));
  };
  let addr = peer
    .addr()
    .map_err(|e| (502, "unreachable", format!("node {node}: {e}")))?;
  let Some(net) = s.net() else {
    return Err((502, "unreachable", crate::embedded::NO_NETWORK.to_owned()));
  };
  match net.open_svc(addr, open).await {
    Ok(t) => Ok(Box::new(t)),
    Err(SvcError::Unreachable(why)) => Err((
      502,
      "unreachable",
      format!("node {node} could not be reached: {why}"),
    )),
    Err(SvcError::Refused(k, why)) => {
      let (st, w) = kind(k);
      Err((st, w, why))
    }
  }
}

/// One HTTP/1.1 exchange over `io`, the answer read whole.
async fn exchange(
  io: Box<dyn SvcIo>,
  port: u16,
  method: &str,
  target: &str,
  headers: Vec<(String, String)>,
  body: Vec<u8>,
) -> std::result::Result<Response, String> {
  let (mut sender, conn) = hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(io))
    .await
    .map_err(|e| format!("the service's HTTP: {e}"))?;
  tokio::spawn(async move {
    let _ = conn.await;
  });
  let method =
    hyper::Method::from_bytes(method.as_bytes()).map_err(|_| format!("method `{method}`"))?;
  let mut b = hyper::Request::builder()
    .method(method)
    .uri(target)
    .header("Host", format!("127.0.0.1:{port}"));
  for (k, v) in &headers {
    if let (Ok(k), Ok(v)) = (
      hyper::header::HeaderName::from_bytes(k.as_bytes()),
      hyper::header::HeaderValue::from_str(v),
    ) {
      b = b.header(k, v);
    }
  }
  let request = b
    .body(Full::new(Bytes::from(body)))
    .map_err(|e| format!("the request: {e}"))?;
  let answer = sender
    .send_request(request)
    .await
    .map_err(|e| format!("the service's HTTP: {e}"))?;
  let status = answer.status().as_u16();
  let mut out = Vec::new();
  for (k, v) in answer.headers() {
    if dropped_response_header(k.as_str()) {
      continue;
    }
    if let Ok(v) = v.to_str() {
      out.push((k.as_str().to_owned(), v.to_owned()));
    }
  }
  let body = Limited::new(answer.into_body(), MAX_RESPONSE)
    .collect()
    .await
    .map_err(|e| {
      format!(
        "the service's answer (at most {} MiB): {e}",
        MAX_RESPONSE >> 20
      )
    })?
    .to_bytes()
    .to_vec();
  Ok(Response {
    status,
    headers: out,
    body,
  })
}

#[cfg(test)]
mod tests {
  use super::*;

  fn one(paths: &[&str]) -> Services {
    BTreeMap::from([(
      "gw".to_owned(),
      ServiceNeeds {
        node: "desktop".into(),
        port: 8189,
        paths: paths.iter().map(|p| p.to_string()).collect(),
        description: None,
        start: None,
      },
    )])
  }

  #[test]
  fn declarations_are_checked() {
    assert!(checked(one(&["/api/"])).is_ok());
    assert!(checked(one(&["api"])).is_err());
    assert!(checked(one(&["/a/../b"])).is_err());
    assert!(checked(one(&["/a%2e"])).is_err());
    let mut bad = one(&[]);
    bad.get_mut("gw").unwrap().port = 0;
    assert!(checked(bad).is_err());
    let mut bad = one(&[]);
    let v = bad.remove("gw").unwrap();
    bad.insert("Bad Name".into(), v);
    assert!(checked(bad).is_err());
    assert!(checked(Services::new()).is_err());
    assert_ne!(hash(&one(&["/api/"])), hash(&one(&["/"])));
  }

  #[test]
  fn the_bridge_headers_come_off_the_query() {
    let h = base64::engine::general_purpose::URL_SAFE_NO_PAD
      .encode(br#"[["Content-Type","multipart/form-data; boundary=x"]]"#);
    let (q, headers) = split_query(&format!("a=1&{HEADERS_PARAM}={h}&b=2"));
    assert_eq!(q, "a=1&b=2");
    assert_eq!(
      headers,
      vec![(
        "Content-Type".to_owned(),
        "multipart/form-data; boundary=x".to_owned()
      )]
    );
  }

  #[test]
  fn the_nodes_cookie_never_reaches_a_service() {
    for h in [
      "Cookie",
      "origin",
      "Referer",
      "Host",
      "Sec-Fetch-Site",
      "Content-Length",
    ] {
      assert!(dropped_request_header(h), "{h}");
    }
    for h in ["Content-Type", "Accept", "Authorization", "X-Api-Key"] {
      assert!(!dropped_request_header(h), "{h}");
    }
    assert!(dropped_response_header("Set-Cookie"));
    assert!(dropped_response_header(ERROR_HEADER));
    assert!(!dropped_response_header("Content-Type"));
  }
}
