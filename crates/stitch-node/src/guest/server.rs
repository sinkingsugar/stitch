//! The guest's loopback bridge (design §2.32): an HTTP server on
//! `127.0.0.1`, an ephemeral port, for the one web view that runs the
//! guest. Every path starts with a random token made for this server
//! (`/<token>/…`): the page's relative URLs, the SDK's own (its wasm, next
//! to it) and its worker's carry it without knowing it, and nothing else
//! on the device guesses it. The Host must be this server's address (no
//! DNS rebinding), a WebSocket's Origin this server's origin.
//!
//! Every response is cross-origin isolated (COOP `same-origin`, COEP
//! `require-corp`, CORP `same-origin`): WebKit then gives the page
//! `SharedArrayBuffer`, so the kernel runs in a worker with shared memory,
//! and loopback keeps wasm's JIT (a LAN address loses it).
//!
//! - `/<token>/`, `guest.js`: the page (`page/`, in the binary);
//! - `sdk/…`: the plugin's SDK files; `image.erofs`: its tool image, with
//!   Range requests (the kernel reads it lazily);
//! - `ws`: the page's control connection (handed to the node's `Vm`);
//! - `wisp`: the guest's network (`wisp::serve`).

use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use futures_util::TryStreamExt;
use http_body_util::{BodyExt, Full, StreamBody, combinators::BoxBody};
use hyper::body::{Bytes, Frame, Incoming};
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::{Role, WebSocketConfig};

use super::plugin::Assets;

const PAGE: &str = include_str!("page/index.html");
const SCRIPT: &str = include_str!("page/guest.js");

/// The page's control connection, upgraded.
pub(crate) type Control = WebSocketStream<TokioIo<hyper::upgrade::Upgraded>>;

type Body = BoxBody<Bytes, std::io::Error>;

/// A running bridge; stops when dropped.
pub(crate) struct Server {
  pub port: u16,
  pub token: String,
  stop: watch::Sender<bool>,
  /// Why the listener stopped accepting (reclaimed by the system), once
  /// it did.
  pub lost: watch::Receiver<Option<String>>,
}

impl Server {
  /// The page's address.
  pub fn url(&self) -> String {
    format!("http://127.0.0.1:{}/{}/", self.port, self.token)
  }
}

impl Server {
  /// Stops it now: its port is free again (a guest booted again on its
  /// disk's port takes it).
  pub fn stop(&self) {
    let _ = self.stop.send(true);
  }
}

impl Drop for Server {
  fn drop(&mut self) {
    let _ = self.stop.send(true);
  }
}

pub(crate) fn token() -> String {
  let mut b = [0u8; 16];
  ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut b)
    .expect("randomness for the guest's token");
  b.iter().map(|x| format!("{x:02x}")).collect()
}

struct Ctx {
  port: u16,
  token: String,
  assets: Assets,
  control: mpsc::UnboundedSender<Control>,
}

/// Starts a bridge serving `assets` on `port` (0: any free one; a guest
/// with a disk keeps its port, its page's origin, where the disk is kept);
/// the page's control connections come on `control`.
pub(crate) async fn start(
  assets: Assets,
  control: mpsc::UnboundedSender<Control>,
  port: u16,
) -> std::io::Result<Server> {
  let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], port))).await?;
  let port = listener.local_addr()?.port();
  let token = token();
  let (stop, mut stopped) = watch::channel(false);
  let (lost_tx, lost) = watch::channel(None);
  let ctx = Arc::new(Ctx {
    port,
    token: token.clone(),
    assets,
    control,
  });
  tokio::spawn(async move {
    let mut failing = 0u32;
    loop {
      let stream = tokio::select! {
        a = listener.accept() => match a {
          Ok((s, _)) => {
            failing = 0;
            s
          }
          Err(e) => {
            // One connection's trouble (aborted, out of descriptors for a
            // moment), or the listener's own: iOS reclaims a suspended
            // app's listening sockets ("defunct"), after which every
            // accept fails at once. Never spun on: a listener failing for
            // a second on end is lost, and the guest with it (it reads its
            // image through this bridge), so the next command boots a
            // fresh one.
            failing += 1;
            if failing >= 20 {
              eprintln!("guest: its loopback bridge stopped accepting: {e}");
              let _ = lost_tx.send(Some(format!("its loopback listener failed: {e}")));
              break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            continue;
          }
        },
        _ = stopped.changed() => break,
      };
      let ctx = ctx.clone();
      let mut stopped = stopped.clone();
      tokio::spawn(async move {
        let service = service_fn(move |req| {
          let ctx = ctx.clone();
          async move { Ok::<_, Infallible>(handle(&ctx, req).await) }
        });
        let conn = hyper::server::conn::http1::Builder::new()
          .serve_connection(TokioIo::new(stream), service)
          .with_upgrades();
        tokio::select! {
          _ = conn => {}
          _ = stopped.changed() => {}
        }
      });
    }
  });
  Ok(Server {
    port,
    token,
    stop,
    lost,
  })
}

fn full(status: u16, mime: &str, body: impl Into<Bytes>) -> hyper::Response<Body> {
  response(status, mime)
    .body(Full::new(body.into()).map_err(|n| match n {}).boxed())
    .expect("a response")
}

fn response(status: u16, mime: &str) -> hyper::http::response::Builder {
  hyper::Response::builder()
    .status(status)
    .header("Content-Type", mime)
    .header("Cross-Origin-Opener-Policy", "same-origin")
    .header("Cross-Origin-Embedder-Policy", "require-corp")
    .header("Cross-Origin-Resource-Policy", "same-origin")
    .header("Cache-Control", "no-store")
    .header("X-Content-Type-Options", "nosniff")
}

fn mime_of(path: &Path) -> &'static str {
  match path.extension().and_then(|e| e.to_str()) {
    Some("html") => "text/html; charset=utf-8",
    Some("js" | "mjs") => "text/javascript; charset=utf-8",
    Some("wasm") => "application/wasm",
    Some("json") => "application/json",
    _ => "application/octet-stream",
  }
}

/// Equal, in a time that does not tell how much of it matched.
fn same(a: &str, b: &str) -> bool {
  a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |x, (p, q)| x | (p ^ q)) == 0
}

/// What follows the token, when the path starts with it.
pub(crate) fn after_token<'a>(path: &'a str, token: &str) -> Option<&'a str> {
  let rest = path.strip_prefix('/')?;
  let (t, rest) = rest.split_once('/').unwrap_or((rest, ""));
  same(t, token).then_some(rest)
}

/// A file under `dir` by a relative URL path: none when it would leave it.
pub(crate) fn under(dir: &Path, rel: &str) -> Option<PathBuf> {
  let rel = Path::new(rel);
  if rel.as_os_str().is_empty() || !rel.components().all(|c| matches!(c, Component::Normal(_))) {
    return None;
  }
  Some(dir.join(rel))
}

/// A single byte range of a `len`-byte file, inclusive: `Ok(None)` for the
/// whole file (no header, or one this does not serve: several ranges),
/// `Err` when it is not satisfiable.
pub(crate) fn range(header: Option<&str>, len: u64) -> Result<Option<(u64, u64)>, ()> {
  let Some(spec) = header.and_then(|h| h.trim().strip_prefix("bytes=")) else {
    return Ok(None);
  };
  if spec.contains(',') {
    return Ok(None);
  }
  let (a, b) = spec.split_once('-').ok_or(())?;
  let (a, b) = (a.trim(), b.trim());
  let (start, end) = if a.is_empty() {
    let n: u64 = b.parse().map_err(|_| ())?;
    if n == 0 {
      return Err(());
    }
    (len.saturating_sub(n), len.checked_sub(1).ok_or(())?)
  } else {
    let start: u64 = a.parse().map_err(|_| ())?;
    let end = if b.is_empty() {
      len.checked_sub(1).ok_or(())?
    } else {
      b.parse::<u64>().map_err(|_| ())?.min(len.saturating_sub(1))
    };
    (start, end)
  };
  if start >= len || end < start {
    return Err(());
  }
  Ok(Some((start, end)))
}

async fn file(path: &Path, range_header: Option<&str>) -> hyper::Response<Body> {
  let Ok(mut f) = tokio::fs::File::open(path).await else {
    return full(404, "text/plain", "not found");
  };
  let Ok(len) = f.metadata().await.map(|m| m.len()) else {
    return full(404, "text/plain", "not found");
  };
  let mime = mime_of(path);
  let (status, start, end) = match range(range_header, len) {
    Ok(None) => (200, 0, len.saturating_sub(1)),
    Ok(Some((s, e))) => (206, s, e),
    Err(()) => {
      return response(416, "text/plain")
        .header("Content-Range", format!("bytes */{len}"))
        .body(Full::new(Bytes::new()).map_err(|n| match n {}).boxed())
        .expect("a response");
    }
  };
  let count = if len == 0 { 0 } else { end - start + 1 };
  if start > 0 && f.seek(std::io::SeekFrom::Start(start)).await.is_err() {
    return full(500, "text/plain", "seek failed");
  }
  let stream = futures_util::stream::try_unfold((f, count), |(mut f, left)| async move {
    if left == 0 {
      return Ok(None);
    }
    let mut buf = vec![0u8; left.min(256 * 1024) as usize];
    let n = f.read(&mut buf).await?;
    if n == 0 {
      return Ok(None);
    }
    buf.truncate(n);
    Ok(Some((Frame::data(Bytes::from(buf)), (f, left - n as u64))))
  });
  let mut b = response(status, mime)
    .header("Content-Length", count.to_string())
    .header("Accept-Ranges", "bytes");
  if status == 206 {
    b = b.header("Content-Range", format!("bytes {start}-{end}/{len}"));
  }
  b.body(BodyExt::boxed(StreamBody::new(
    stream.map_err(|e: std::io::Error| e),
  )))
  .expect("a response")
}

/// A request's answer; a HEAD's with its headers and no body (no file
/// read for it).
async fn handle(ctx: &Ctx, req: hyper::Request<Incoming>) -> hyper::Response<Body> {
  let head = req.method() == hyper::Method::HEAD;
  let r = answer(ctx, req).await;
  if !head {
    return r;
  }
  let (parts, _) = r.into_parts();
  hyper::Response::from_parts(
    parts,
    Full::new(Bytes::new()).map_err(|n| match n {}).boxed(),
  )
}

async fn answer(ctx: &Ctx, mut req: hyper::Request<Incoming>) -> hyper::Response<Body> {
  let header = |r: &hyper::Request<Incoming>, n: &str| {
    r.headers()
      .get(n)
      .and_then(|v| v.to_str().ok())
      .map(str::to_owned)
  };
  let me = format!("127.0.0.1:{}", ctx.port);
  if header(&req, "host").as_deref() != Some(me.as_str()) {
    return full(421, "text/plain", "not this server");
  }
  let Some(rest) = after_token(req.uri().path(), &ctx.token).map(str::to_owned) else {
    return full(404, "text/plain", "not found");
  };
  if req.method() != hyper::Method::GET && req.method() != hyper::Method::HEAD {
    return full(405, "text/plain", "GET only");
  }
  match rest.as_str() {
    "" | "index.html" => full(200, "text/html; charset=utf-8", PAGE),
    "guest.js" => full(200, "text/javascript; charset=utf-8", SCRIPT),
    "image.erofs" => file(&ctx.assets.image, header(&req, "range").as_deref()).await,
    "ws" | "wisp" => {
      let origin = header(&req, "origin");
      if origin.as_deref() != Some(format!("http://{me}").as_str()) {
        return full(403, "text/plain", "not this page's");
      }
      let h = |n: &str| header(&req, n);
      let wants = h("upgrade").is_some_and(|u| u.eq_ignore_ascii_case("websocket"))
        && h("sec-websocket-version").as_deref() == Some("13");
      let Some(key) = h("sec-websocket-key").filter(|_| wants) else {
        return full(400, "text/plain", "a WebSocket upgrade, version 13");
      };
      let on = hyper::upgrade::on(&mut req);
      let control = (rest == "ws").then(|| ctx.control.clone());
      tokio::spawn(async move {
        let Ok(up) = on.await else { return };
        let config = WebSocketConfig::default()
          .max_message_size(Some(64 << 20))
          .max_frame_size(Some(64 << 20));
        let ws =
          WebSocketStream::from_raw_socket(TokioIo::new(up), Role::Server, Some(config)).await;
        match control {
          Some(c) => {
            let _ = c.send(ws);
          }
          None => super::wisp::serve(ws).await,
        }
      });
      hyper::Response::builder()
        .status(101)
        .header("Upgrade", "websocket")
        .header("Connection", "Upgrade")
        .header("Sec-WebSocket-Accept", derive_accept_key(key.as_bytes()))
        .body(Full::new(Bytes::new()).map_err(|n| match n {}).boxed())
        .expect("a response")
    }
    _ => match rest
      .strip_prefix("sdk/")
      .and_then(|r| under(&ctx.assets.sdk, r))
    {
      Some(p) => file(&p, header(&req, "range").as_deref()).await,
      None => full(404, "text/plain", "not found"),
    },
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn ranges_are_single_and_bounded() {
    assert_eq!(range(None, 100), Ok(None));
    assert_eq!(range(Some("bytes=0-9"), 100), Ok(Some((0, 9))));
    assert_eq!(range(Some("bytes=90-"), 100), Ok(Some((90, 99))));
    assert_eq!(range(Some("bytes=-10"), 100), Ok(Some((90, 99))));
    assert_eq!(range(Some("bytes=95-200"), 100), Ok(Some((95, 99))));
    assert_eq!(range(Some("bytes=0-1,5-6"), 100), Ok(None));
    assert_eq!(range(Some("bytes=100-"), 100), Err(()));
    assert_eq!(range(Some("bytes=5-2"), 100), Err(()));
    assert_eq!(range(Some("bytes=x-2"), 100), Err(()));
    assert_eq!(range(Some("bytes=-0"), 100), Err(()));
  }

  #[test]
  fn paths_need_the_token_and_stay_in_their_directory() {
    assert_eq!(after_token("/abc/guest.js", "abc"), Some("guest.js"));
    assert_eq!(after_token("/abc/", "abc"), Some(""));
    assert_eq!(after_token("/abc", "abc"), Some(""));
    assert_eq!(after_token("/abd/guest.js", "abc"), None);
    assert_eq!(after_token("/guest.js", "abc"), None);
    let d = Path::new("/x/sdk");
    assert_eq!(under(d, "web.mjs"), Some(PathBuf::from("/x/sdk/web.mjs")));
    assert_eq!(
      under(d, "_chunks/core.mjs"),
      Some(PathBuf::from("/x/sdk/_chunks/core.mjs"))
    );
    assert_eq!(under(d, "../image.erofs"), None);
    assert_eq!(under(d, "/etc/passwd"), None);
    assert_eq!(under(d, ""), None);
  }

  async fn get(port: u16, path: &str, extra: &str) -> (String, Vec<u8>) {
    use tokio::io::AsyncWriteExt;
    let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port))
      .await
      .unwrap();
    let req =
      format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{extra}Connection: close\r\n\r\n");
    s.write_all(req.as_bytes()).await.unwrap();
    let mut out = Vec::new();
    s.read_to_end(&mut out).await.unwrap();
    let split = out.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    (
      String::from_utf8_lossy(&out[..split]).into_owned(),
      out[split + 4..].to_vec(),
    )
  }

  #[tokio::test]
  async fn the_bridge_serves_the_page_and_ranges_behind_its_token() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("sdk")).unwrap();
    std::fs::write(dir.path().join("sdk/web.mjs"), "export {}").unwrap();
    let image: Vec<u8> = (0..10_000u32).map(|i| (i % 256) as u8).collect();
    std::fs::write(dir.path().join("t.erofs"), &image).unwrap();
    std::fs::write(dir.path().join("secret"), "s").unwrap();
    let assets = Assets::in_dir(dir.path()).unwrap();
    let (tx, _rx) = mpsc::unbounded_channel();
    let server = start(assets, tx, 0).await.unwrap();
    let (p, t) = (server.port, server.token.clone());
    let (head, body) = get(p, &format!("/{t}/"), "").await;
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert!(
      head
        .to_lowercase()
        .contains("cross-origin-embedder-policy: require-corp")
    );
    assert!(
      head
        .to_lowercase()
        .contains("cross-origin-opener-policy: same-origin")
    );
    assert!(String::from_utf8_lossy(&body).contains("guest.js"));
    let (head, body) = get(p, &format!("/{t}/image.erofs"), "Range: bytes=100-199\r\n").await;
    assert!(head.starts_with("HTTP/1.1 206"), "{head}");
    assert!(head.contains("bytes 100-199/10000"), "{head}");
    assert_eq!(body, image[100..200]);
    let (head, body) = get(p, &format!("/{t}/image.erofs"), "").await;
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert_eq!(body, image);
    let (head, _) = get(p, &format!("/{t}/image.erofs"), "Range: bytes=20000-\r\n").await;
    assert!(head.starts_with("HTTP/1.1 416"), "{head}");
    let (head, _) = get(p, &format!("/{t}/sdk/web.mjs"), "").await;
    assert!(head.contains("text/javascript"), "{head}");
    // Without the token, or out of the SDK's directory: nothing.
    let (head, _) = get(p, "/guest.js", "").await;
    assert!(head.starts_with("HTTP/1.1 404"), "{head}");
    let (head, _) = get(p, &format!("/{}/guest.js", token()), "").await;
    assert!(head.starts_with("HTTP/1.1 404"), "{head}");
    let (head, _) = get(p, &format!("/{t}/sdk/../secret"), "").await;
    assert!(head.starts_with("HTTP/1.1 404"), "{head}");
    let (head, _) = get(p, &format!("/{t}/sdk/%2e%2e/secret"), "").await;
    assert!(head.starts_with("HTTP/1.1 404"), "{head}");
    // HEAD: the length, no body.
    let mut s = tokio::net::TcpStream::connect(("127.0.0.1", p))
      .await
      .unwrap();
    use tokio::io::AsyncWriteExt;
    s.write_all(
      format!("HEAD /{t}/image.erofs HTTP/1.1\r\nHost: 127.0.0.1:{p}\r\nConnection: close\r\n\r\n")
        .as_bytes(),
    )
    .await
    .unwrap();
    let mut out = Vec::new();
    s.read_to_end(&mut out).await.unwrap();
    let out = String::from_utf8_lossy(&out).into_owned();
    assert!(
      out.starts_with("HTTP/1.1 200") && out.to_lowercase().contains("content-length: 10000"),
      "{out}"
    );
    assert!(out.ends_with("\r\n\r\n"), "no body: {out}");
    // Another Host (a rebinding page): refused.
    let mut s = tokio::net::TcpStream::connect(("127.0.0.1", p))
      .await
      .unwrap();
    s.write_all(
      format!("GET /{t}/ HTTP/1.1\r\nHost: evil.example:{p}\r\nConnection: close\r\n\r\n")
        .as_bytes(),
    )
    .await
    .unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).await.unwrap();
    assert!(out.starts_with("HTTP/1.1 421"), "{out}");
    // The WebSocket wants this page's origin.
    let (head, _) = get(
      p,
      &format!("/{t}/ws"),
      "Upgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nOrigin: http://evil.example\r\n",
    )
    .await;
    assert!(head.starts_with("HTTP/1.1 403"), "{head}");
    drop(server);
  }
}
