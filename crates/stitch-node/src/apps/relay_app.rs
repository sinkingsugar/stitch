//! Apps through a web gateway (design §2.24, "Apps through a web gateway"):
//! a relay session's `app_fetch`, what an app's origin would answer, asked
//! over the sealed socket.
//!
//! The browser runs the app on an origin of the gateway's own (a shim and
//! its service worker, `apps/client/src/appshim/`), never on the client's
//! page; each request of the app's page comes here as
//! `{"app_fetch": {req, app, method, path, headers, body}}` and is answered
//! by `serve` exactly as the app's origin answers it locally (its files from
//! its version's tree, the bridge's state, reports, live state, its threads
//! and data folder, `/_svc/` through the service tunnel with its grants),
//! as `{"app_fetched": {req, ok, status, headers, body}}`, bodies base64.
//!
//! What is checked here, before `serve` sees anything:
//! - the app is a version (`blake3:<hex>` of a manifest), never a pin: no
//!   pinned app's authority (the built-in client's, the dashboard's) is
//!   reached through it;
//! - the method and path are among what an app's origin answers
//!   (`access`), and a read-only session gets the reads alone;
//! - bodies both ways are at most `relay::MAX_BLOB`;
//! - nothing that holds the node's apps token leaves (base64 would hide it
//!   from the frames' redaction), inflated first when it is compressed.

use std::sync::Arc;

use base64::Engine;
use serde::Deserialize;
use serde_json::{Value, json};

use super::serve::{self, Client, Response, Via};
use crate::node::Shared;

/// A request's headers through the relay: at most this many, this large in
/// all (only an app service's request takes any along).
const MAX_HEADERS: usize = 64;
const MAX_HEADER_BYTES: usize = 16 << 10;
/// The longest path (with its query).
const MAX_PATH: usize = 8 << 10;
/// A request body this large or smaller waits for its turn; a larger one is
/// refused when the app transfers are busy (it holds its bytes already).
pub(crate) const WAITS_UP_TO: usize = 256 << 10;

/// `{"app_fetch": …}`: one request of an app's page.
#[derive(Debug, Deserialize)]
pub(crate) struct AppFetch {
  pub req: u64,
  /// The app's version: its manifest's hash (`blake3:<hex>`, or the hex).
  pub app: String,
  #[serde(default = "get")]
  pub method: String,
  /// The path on the app's origin, with its query.
  pub path: String,
  #[serde(default)]
  pub headers: Vec<(String, String)>,
  /// Base64.
  #[serde(default)]
  pub body: Option<String>,
}

fn get() -> String {
  "GET".into()
}

/// What a request of an app's page is, for the session it comes through.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Access {
  /// Reads: the app's files, the shared libraries and the bridge, its
  /// state, its long poll, its info, live state (within its own consent),
  /// its threads and data folder read.
  Read,
  /// What changes something or wakes an agent: state written, a report or
  /// an error to its thread, its threads and data folder written.
  Write,
  /// An app service (`/_svc/`): anything may happen there.
  Service,
  /// Not something an app's origin answers.
  Refused,
}

impl Access {
  /// Whether a session (read-only or not) may ask it.
  pub(crate) fn allowed(self, read_only: bool) -> bool {
    match self {
      Access::Read => true,
      Access::Write | Access::Service => !read_only,
      Access::Refused => false,
    }
  }
}

/// The methods a page may use (an app service's request any of them).
const METHODS: [&str; 7] = ["GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"];

/// Every path an app's origin answers, by method (`serve`): anything else
/// is refused, so a new route needs a decision here.
pub(crate) fn access(method: &str, path: &str) -> Access {
  if !METHODS.contains(&method) {
    return Access::Refused;
  }
  let read = matches!(method, "GET" | "HEAD");
  let bare = path.split('?').next().unwrap_or("");
  let path = serve::percent_decode(bare);
  if path.starts_with("/_svc/") {
    return Access::Service;
  }
  let shared =
    path.starts_with("/_lib/") || path == "/_stitch/bridge.js" || path == "/_stitch/stitch.css";
  if shared {
    return if read { Access::Read } else { Access::Refused };
  }
  let Some(api) = path.strip_prefix("/_stitch/") else {
    // The app's own files: read alone.
    return if read { Access::Read } else { Access::Refused };
  };
  let family = |name: &str| {
    api == name
      || api
        .strip_prefix(name)
        .is_some_and(|rest| rest.starts_with('/'))
  };
  match api {
    "info" | "services" | "events" | "state" | "manifest.webmanifest" if read => Access::Read,
    "state" | "report" | "error" if method == "POST" => Access::Write,
    // Read alone: its one write (loose ends) is the built-in dashboard's,
    // a pin, never a version.
    _ if api.starts_with("live/") => {
      if read {
        Access::Read
      } else {
        Access::Refused
      }
    }
    _ if family("threads") || family("files") => {
      if read {
        Access::Read
      } else {
        Access::Write
      }
    }
    _ => Access::Refused,
  }
}

/// Whether a request is the bridge's long poll (it holds its turn up to
/// 25 s, so it waits in a lane of its own).
pub(crate) fn is_poll(f: &AppFetch) -> bool {
  f.method == "GET" && f.path.split('?').next() == Some("/_stitch/events")
}

/// A request checked: what `serve` is given, or the answer at once.
pub(crate) struct Checked {
  pub req: u64,
  pub request: serve::Request,
  pub access: Access,
}

/// Checks a request before anything waits: the app, the path, the access,
/// the headers and the body's size. `Err` is the frame that answers it.
pub(crate) fn check(f: AppFetch, read_only: bool) -> Result<Checked, Value> {
  let req = f.req;
  let fail = |why: &str| json!({"req": req, "ok": false, "error": why});
  let Some(app) = super::ws::blob_hash(&f.app) else {
    return Err(fail("not an app's version"));
  };
  if !f.path.starts_with('/')
    || f.path.starts_with("//")
    || f.path.len() > MAX_PATH
    || f.path.contains('#')
    || f.path.chars().any(char::is_control)
  {
    return Err(fail("not a path of the app's"));
  }
  let access = access(&f.method, &f.path);
  if access == Access::Refused {
    return Err(answer(
      req,
      &Response::text(404, "not something an app's origin answers"),
    ));
  }
  if !access.allowed(read_only) {
    let mut r = Response::text(403, super::remote::READ_ONLY);
    if access == Access::Service {
      r = r.header(super::services::ERROR_HEADER, "read-only");
    }
    return Err(answer(req, &r));
  }
  let body = match &f.body {
    Some(b) if b.len() > super::relay::MAX_BLOB.div_ceil(3) * 4 + 4 => {
      return Err(answer(req, &too_large(access)));
    }
    Some(b) => match base64::engine::general_purpose::STANDARD.decode(b.as_bytes()) {
      Ok(b) => b,
      Err(_) => return Err(fail("a body that is not base64")),
    },
    None => Vec::new(),
  };
  if body.len() > super::relay::MAX_BLOB {
    return Err(answer(req, &too_large(access)));
  }
  // Only an app service takes the page's headers (as on this machine);
  // which of them reach it is the tunnel's business (`services`).
  let headers = if access == Access::Service {
    if f.headers.len() > MAX_HEADERS
      || f
        .headers
        .iter()
        .map(|(k, v)| k.len() + v.len())
        .sum::<usize>()
        > MAX_HEADER_BYTES
      || f.headers.iter().any(|(k, v)| {
        k.is_empty()
          || !k
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
          || v.chars().any(|c| c.is_control() && c != '\t')
      })
    {
      return Err(fail("headers too many, too large, or not headers"));
    }
    f.headers
  } else {
    Vec::new()
  };
  Ok(Checked {
    req,
    request: serve::Request {
      host: super::version_host(&app),
      path: f.path,
      method: f.method,
      headers,
      body,
    },
    access,
  })
}

fn too_large(access: Access) -> Response {
  let r = Response::text(413, "at most 14 MB through the gateway");
  if access == Access::Service {
    r.header(super::services::ERROR_HEADER, "size")
  } else {
    r
  }
}

/// The frame of an answer.
fn answer(req: u64, r: &Response) -> Value {
  json!({
    "req": req,
    "ok": true,
    "status": r.status,
    "headers": r.headers,
    "body": base64::engine::general_purpose::STANDARD.encode(&r.body),
  })
}

/// Serves a checked request: `serve`'s answer, for the gateway's origin.
pub(crate) async fn fetch(s: &Arc<Shared>, c: Checked, gateway: &str, token: &str) -> Value {
  let (req, access) = (c.req, c.access);
  // A version's host, never a pin's (`check`): no pin's authority comes
  // through here; `serve` reads the manifest, from a peer when missing.
  let mut r = serve::serve_with(
    s,
    c.request,
    // gzip: the shared libraries go as the binary holds them (the shim
    // inflates them), a third of their size.
    Client::Browser { gzip: true },
    Via::Gateway(gateway),
  )
  .await;
  r.headers.retain(|(n, _)| {
    !n.eq_ignore_ascii_case("set-cookie") && !n.eq_ignore_ascii_case("content-length")
  });
  if r.body.len() > super::relay::MAX_BLOB {
    return answer(req, &too_large(access));
  }
  // The node's token never leaves, not in a header, not inside a body
  // (inflated to look when it is gzipped).
  let token = token.to_owned();
  let held = tokio::task::spawn_blocking(move || {
    let holds = holds_token(&r, &token);
    (r, holds)
  })
  .await;
  let Ok((r, holds)) = held else {
    return answer(req, &Response::text(500, "the answer could not be checked"));
  };
  if holds {
    return answer(
      req,
      &Response::text(
        403,
        "this answer holds the node's apps token: not sent to a remote browser",
      ),
    );
  }
  answer(req, &r)
}

/// Whether an answer holds the token, in a header or its body (inflated
/// when gzipped; another encoding, which cannot be looked into, counts as
/// holding it).
fn holds_token(r: &Response, token: &str) -> bool {
  use std::io::Read;
  if token.len() < 16 {
    return false;
  }
  if r.headers.iter().any(|(n, v)| {
    super::ws::contains_token(n.as_bytes(), token) || super::ws::contains_token(v.as_bytes(), token)
  }) {
    return true;
  }
  match r
    .get("Content-Encoding")
    .map(str::to_ascii_lowercase)
    .as_deref()
  {
    None | Some("identity") => super::ws::contains_token(&r.body, token),
    Some("gzip") | Some("x-gzip") => {
      let mut plain = Vec::new();
      let mut d =
        flate2::read::MultiGzDecoder::new(&r.body[..]).take(4 * super::relay::MAX_BLOB as u64 + 1);
      if d.read_to_end(&mut plain).is_err() || plain.len() > 4 * super::relay::MAX_BLOB {
        return true;
      }
      super::ws::contains_token(&plain, token)
    }
    Some(_) => true,
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn every_route_of_an_apps_origin_has_a_decision() {
    use Access::*;
    for (method, path, want) in [
      ("GET", "/", Read),
      ("GET", "/index.html", Read),
      ("HEAD", "/js/main.js?v=2", Read),
      ("POST", "/index.html", Refused),
      ("GET", "/_lib/chart.min.js", Read),
      ("POST", "/_lib/chart.min.js", Refused),
      ("GET", "/_stitch/bridge.js", Read),
      ("GET", "/_stitch/stitch.css", Read),
      ("GET", "/_stitch/info", Read),
      ("GET", "/_stitch/services", Read),
      ("GET", "/_stitch/state", Read),
      ("POST", "/_stitch/state", Write),
      ("GET", "/_stitch/events?generation=3&live=0", Read),
      ("POST", "/_stitch/report", Write),
      ("GET", "/_stitch/report", Refused),
      ("POST", "/_stitch/error", Write),
      ("GET", "/_stitch/live/threads?all=true", Read),
      ("POST", "/_stitch/live/loose-ends?check", Refused),
      ("POST", "/_stitch/live/availability", Refused),
      ("GET", "/_stitch/threads", Read),
      ("GET", "/_stitch/threads/abc/messages?after=3", Read),
      ("POST", "/_stitch/threads", Write),
      ("POST", "/_stitch/threads/abc/cancel", Write),
      ("GET", "/_stitch/threadsx", Refused),
      ("GET", "/_stitch/files?dir=a", Read),
      ("PUT", "/_stitch/files/a/b.json", Write),
      ("DELETE", "/_stitch/files/a/b.json", Write),
      ("GET", "/_stitch/filesystem", Refused),
      ("GET", "/_stitch/ws", Refused),
      ("GET", "/_stitch/session", Refused),
      ("POST", "/_stitch/login", Refused),
      ("GET", "/_stitch/blob/abc", Refused),
      ("GET", "/_stitch/%73ession", Refused),
      ("GET", "/_svc/gw/api/x", Service),
      ("DELETE", "/_svc/gw/api/x", Service),
      ("POST", "/%5fsvc/gw/api/x", Service),
      ("TRACE", "/", Refused),
      ("get", "/", Refused),
    ] {
      assert_eq!(access(method, path), want, "{method} {path}");
    }
    assert!(Read.allowed(true) && Read.allowed(false));
    assert!(!Write.allowed(true) && Write.allowed(false));
    assert!(!Service.allowed(true) && Service.allowed(false));
    assert!(!Refused.allowed(false));
  }

  fn fetch_of(v: Value) -> AppFetch {
    serde_json::from_value(v).unwrap()
  }

  #[test]
  fn requests_are_checked_before_anything_waits() {
    let app = "a".repeat(64);
    let ok = |path: &str| fetch_of(json!({"req": 1, "app": app, "path": path}));
    let c = check(ok("/x/y.js?z=1"), false).ok().unwrap();
    assert_eq!(c.request.host, format!("{}.{}", &app[..32], &app[32..]));
    assert_eq!(c.request.method, "GET");
    for bad in ["x", "//evil.example/x", "/a#b", "/a\nb"] {
      let e = check(ok(bad), false).err().unwrap();
      assert_eq!(e["ok"], false, "{bad}");
    }
    let e = check(
      fetch_of(json!({"req": 2, "app": "../../x", "path": "/"})),
      false,
    )
    .err()
    .unwrap();
    assert_eq!(e["error"], "not an app's version");
    // Read-only: reads alone; a service says why, apart from its own answers.
    let w = fetch_of(
      json!({"req": 3, "app": app, "method": "POST", "path": "/_stitch/state",
      "body": base64::engine::general_purpose::STANDARD.encode("{}")}),
    );
    let e = check(w, true).err().unwrap();
    assert_eq!(e["status"], 403);
    let svc = fetch_of(json!({"req": 4, "app": app, "path": "/_svc/gw/api"}));
    let e = check(svc, true).err().unwrap();
    assert_eq!(e["status"], 403);
    assert!(e["headers"].to_string().contains("read-only"), "{e}");
    assert!(check(ok("/_svc/gw/api"), true).is_err());
    assert!(check(ok("/_stitch/state"), true).is_ok());
    // Headers only for a service, and bounded.
    let h = fetch_of(json!({"req": 5, "app": app, "path": "/a", "headers": [["x-a", "1"]]}));
    assert!(check(h, false).ok().unwrap().request.headers.is_empty());
    let h = fetch_of(json!({"req": 6, "app": app, "path": "/_svc/gw/a",
      "headers": [["content-type", "multipart/form-data; boundary=Q"]]}));
    assert_eq!(check(h, false).ok().unwrap().request.headers.len(), 1);
    let many: Vec<(String, String)> = (0..65).map(|i| (format!("x-{i}"), "v".into())).collect();
    let h = fetch_of(json!({"req": 7, "app": app, "path": "/_svc/gw/a", "headers": many}));
    assert!(check(h, false).is_err());
    let h =
      fetch_of(json!({"req": 8, "app": app, "path": "/_svc/gw/a", "headers": [["a b", "v"]]}));
    assert!(check(h, false).is_err());
    // Bodies: at most 14 MB.
    let big =
      base64::engine::general_purpose::STANDARD
        .encode(vec![0u8; super::super::relay::MAX_BLOB + 1]);
    let b =
      fetch_of(json!({"req": 9, "app": app, "method": "POST", "path": "/_svc/gw/a", "body": big}));
    let e = check(b, false).err().unwrap();
    assert_eq!(e["status"], 413);
    assert!(e["headers"].to_string().contains("size"), "{e}");
  }

  #[test]
  fn the_token_is_found_in_headers_and_inside_gzip() {
    use std::io::Write;
    let token = "0123456789abcdef0123456789abcdef";
    let plain = Response::text(200, format!("k={token}"));
    assert!(holds_token(&plain, token));
    assert!(!holds_token(&Response::text(200, "nothing"), token));
    let loc = Response::text(302, "").header("Location", format!("/?k={token}"));
    assert!(holds_token(&loc, token));
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gz.write_all(format!("var k='{}';", token.to_uppercase()).as_bytes())
      .unwrap();
    let zipped = Response::new(200, "text/javascript", gz.finish().unwrap())
      .header("Content-Encoding", "gzip");
    assert!(holds_token(&zipped, token));
    let br = Response::new(200, "text/plain", b"xx".to_vec()).header("Content-Encoding", "br");
    assert!(
      holds_token(&br, token),
      "what cannot be looked into is not sent"
    );
  }
}
