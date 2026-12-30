//! Disposable read-only light-client trial. See docs/light.md.
use base64::{Engine, engine::general_purpose::STANDARD};
use http_body_util::{BodyExt, Full, Limited};
use hyper::{
  Method, Request, Response,
  body::{Bytes, Incoming},
  server::conn::http1,
  service::service_fn,
};
use hyper_util::rt::TokioIo;
use ring::{
  aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey},
  rand::{SecureRandom, SystemRandom},
};
use serde::Deserialize;
use serde_json::json;
use std::{
  collections::HashSet,
  convert::Infallible,
  path::{Path, PathBuf},
  sync::{Arc, Mutex},
  time::{Duration, Instant},
};
use stitch_ffi::DashboardSnapshot;
use tokio::{net::TcpListener, sync::Semaphore, time::timeout};
use uuid::Uuid;

const PATH: &str = "/v1/dashboard";
const REQUEST: &[u8] = b"stitch.light.v1.request";
const RESPONSE: &[u8] = b"stitch.light.v1.response";
const LIFE: Duration = Duration::from_secs(4 * 3600);
fn now() -> i64 {
  jiff::Timestamp::now().as_second()
}

fn endpoint(origin: &str) -> Option<String> {
  let url = url::Url::parse(origin).ok()?;
  let canonical = url.origin().ascii_serialization();
  if url.scheme() != "https" || !(origin == canonical || origin == format!("{canonical}/")) {
    return None;
  }
  Some(format!("{canonical}{PATH}"))
}

fn random<const N: usize>() -> Option<[u8; N]> {
  let mut bytes = [0; N];
  SystemRandom::new().fill(&mut bytes).ok()?;
  Some(bytes)
}
fn seal(key: &LessSafeKey, aad: &[u8], mut data: Vec<u8>) -> Option<Vec<u8>> {
  let nonce = random::<12>()?;
  key
    .seal_in_place_append_tag(
      Nonce::assume_unique_for_key(nonce),
      Aad::from(aad),
      &mut data,
    )
    .ok()?;
  let mut out = nonce.to_vec();
  out.extend(data);
  Some(out)
}
fn open<'a>(key: &LessSafeKey, aad: &[u8], data: &'a mut [u8]) -> Option<&'a [u8]> {
  let (nonce, body) = data.split_at_mut_checked(12)?;
  Some(
    key
      .open_in_place(
        Nonce::try_assume_unique_for_key(nonce).ok()?,
        Aad::from(aad),
        body,
      )
      .ok()?,
  )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Pull {
  id: String,
  at: i64,
}
struct Trial {
  index: PathBuf,
  node: String,
  key: LessSafeKey,
  expires: i64,
  seen: Mutex<HashSet<Uuid>>,
  reader: Arc<Semaphore>,
}
impl Trial {
  fn authenticate(&self, data: &mut [u8], time: i64) -> Option<String> {
    let Pull { id, at } = serde_json::from_slice(open(&self.key, REQUEST, data)?).ok()?;
    if time >= self.expires || at.abs_diff(time) > 90 || id.len() != 36 {
      return None;
    }
    let uuid = Uuid::parse_str(&id).ok()?;
    // Never evict an ID under this key, even if the wall clock jumps.
    let mut seen = self.seen.lock().ok()?;
    (seen.len() < 16384 && seen.insert(uuid)).then_some(id)
  }
  async fn answer(&self, req: Request<Incoming>) -> Option<Vec<u8>> {
    if req.method() != Method::POST || req.uri() != PATH {
      return None;
    }
    let mut data = Limited::new(req.into_body(), 1024)
      .collect()
      .await
      .ok()?
      .to_bytes()
      .to_vec();
    let id = self.authenticate(&mut data, now())?;
    let index = self.index.clone();
    // A disconnect or HTTP timeout must not free a still-busy worker slot.
    let permit = self.reader.clone().try_acquire_owned().ok()?;
    let snapshot = tokio::task::spawn_blocking(move || {
      let _permit = permit;
      DashboardSnapshot::from_index(&index)
    })
    .await
    .ok()?
    .ok()?;
    let cards: Vec<_> = snapshot
      .cards
      .into_iter()
      .map(|card| {
        json!({
          "lane": card.lane,
          "title": short(&card.title),
          "subtitle": short(&card.subtitle),
          "at": card.at
        })
      })
      .collect();
    let at = now();
    if at >= self.expires {
      return None;
    }
    let reply = json!({"id":id,"at":at,"node":self.node,"cards":cards});
    seal(&self.key, RESPONSE, serde_json::to_vec(&reply).ok()?)
  }
}
fn short(text: &str) -> String {
  text
    .chars()
    .take(120)
    .map(|c| if c.is_control() { ' ' } else { c })
    .collect()
}

async fn serve(listener: TcpListener, trial: Arc<Trial>) -> std::io::Result<()> {
  let slots = Arc::new(Semaphore::new(16));
  loop {
    let slot = slots.clone().acquire_owned().await.unwrap();
    let (stream, _) = listener.accept().await?;
    let trial = trial.clone();
    tokio::spawn(async move {
      let _slot = slot;
      let service = service_fn(move |req| {
        let trial = trial.clone();
        async move {
          let reply = trial.answer(req).await;
          Ok::<_, Infallible>(
            Response::builder()
              .status(if reply.is_some() { 200 } else { 400 })
              .header("cache-control", "no-store")
              .header("content-type", "application/octet-stream")
              .body(Full::new(Bytes::from(reply.unwrap_or_default())))
              .unwrap(),
          )
        }
      });
      let conn = http1::Builder::new()
        .keep_alive(false)
        .max_buf_size(16384)
        .max_headers(48)
        .serve_connection(TokioIo::new(stream), service);
      let _ = timeout(Duration::from_secs(6), conn).await;
    });
  }
}

fn write_grant(path: &Path, data: &[u8]) -> std::io::Result<()> {
  #[cfg(not(unix))]
  {
    let _ = (path, data);
    Err(std::io::ErrorKind::Unsupported.into())
  }
  #[cfg(unix)]
  {
    use std::{fs::OpenOptions, io::Write, os::unix::fs::OpenOptionsExt};
    OpenOptions::new()
      .write(true)
      .create_new(true)
      .mode(0o600)
      .open(path)?
      .write_all(data)
  }
}
#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), &'static str> {
  let args: Vec<_> = std::env::args_os().collect();
  let [_, index, node, origin, file] = args.as_slice() else {
    return Err("usage: light INDEX_PATH NODE_LABEL HTTPS_ORIGIN NEW_GRANT_FILE");
  };
  let url = origin
    .to_str()
    .and_then(endpoint)
    .ok_or("expected canonical HTTPS origin")?;
  let node = node
    .to_str()
    .filter(|n| !n.trim().is_empty() && n.len() <= 64 && !n.chars().any(char::is_control))
    .ok_or("invalid label")?
    .to_owned();
  let index = PathBuf::from(index);
  if !index.is_file() || stitch_store::Index::snapshot(&index).is_err() {
    return Err("expected existing readable index");
  }
  let listener = TcpListener::bind("127.0.0.1:39761")
    .await
    .map_err(|_| "cannot bind trial port")?;
  let start = Instant::now();
  let expires = now() + LIFE.as_secs() as i64;
  let bytes = random::<32>().ok_or("random source failed")?;
  let key =
    LessSafeKey::new(UnboundKey::new(&AES_256_GCM, &bytes).map_err(|_| "key setup failed")?);
  let grant = json!({"url":url,"key":STANDARD.encode(bytes),"expires":expires,"node":node});
  write_grant(file.as_ref(), grant.to_string().as_bytes())
    .map_err(|_| "cannot create private grant file")?;
  let trial = Arc::new(Trial {
    index,
    node,
    key,
    expires,
    seen: Mutex::default(),
    reader: Arc::new(Semaphore::new(1)),
  });
  eprintln!("Light dashboard listening on 127.0.0.1:39761 for four hours");
  match timeout(LIFE.saturating_sub(start.elapsed()), serve(listener, trial)).await {
    Ok(_) => Err("listener stopped"),
    Err(_) => Ok(()),
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn authenticated_fresh_unique_pulls_only() {
    let t = Trial {
      key: LessSafeKey::new(UnboundKey::new(&AES_256_GCM, &random::<32>().unwrap()).unwrap()),
      index: PathBuf::new(),
      node: "sample".into(),
      expires: 200,
      seen: Mutex::default(),
      reader: Arc::new(Semaphore::new(1)),
    };
    let id = "ABCDEF00-0000-4000-8000-000000000001";
    let pull = |id: &str, at: i64, aad: &[u8]| {
      seal(
        &t.key,
        aad,
        json!({"id":id,"at":at}).to_string().into_bytes(),
      )
      .unwrap()
    };
    for mut bad in [
      vec![0; 11],
      pull(id, 100, RESPONSE),
      pull(id, 9, REQUEST),
      pull(id, 191, REQUEST),
      pull(id, i64::MIN, REQUEST),
      pull("bad", 100, REQUEST),
    ] {
      assert!(t.authenticate(&mut bad, 100).is_none());
    }
    let mut tampered = pull(id, 100, REQUEST);
    tampered[12] ^= 1;
    assert!(t.authenticate(&mut tampered, 100).is_none());
    assert!(t.authenticate(&mut pull(id, 200, REQUEST), 200).is_none());
    assert_eq!(
      t.authenticate(&mut pull(id, 10, REQUEST), 100).as_deref(),
      Some(id)
    );
    assert!(
      t.authenticate(&mut pull(&id.to_lowercase(), 100, REQUEST), 100)
        .is_none()
    );
  }

  #[test]
  fn strict_origin_and_bounded_text() {
    for invalid in [
      "http://example.org",
      "https://user@example.org",
      "https://example.org/a",
      "https://example.org?x",
      "https://example.org/#x",
    ] {
      assert!(endpoint(invalid).is_none())
    }
    assert_eq!(
      endpoint("https://example.org/").unwrap(),
      "https://example.org/v1/dashboard"
    );
    assert_eq!(short(&"🦀\n".repeat(100)), "🦀 ".repeat(60));
  }

  #[cfg(unix)]
  #[test]
  fn grant_private_and_exclusive() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("grant");
    write_grant(&path, b"test").unwrap();
    assert!(write_grant(&path, b"new").is_err());
    assert_eq!(
      std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
      0o600
    );
  }
}
