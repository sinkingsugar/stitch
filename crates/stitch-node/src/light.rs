//! Encrypted light reads and (only on explicitly scoped registrations) local starts.
//! See docs/light.md.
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
use serde_json::Value;
use serde_json::json;
use std::io::Read;
use std::{
  collections::HashSet,
  convert::Infallible,
  path::{Path, PathBuf},
  sync::{Arc, Mutex},
  time::{Duration, Instant},
};
mod gateway;
pub(crate) use gateway::run;
pub use gateway::{Writes, provision, provision_scoped, provision_with, revoke};
use stitch_records::{Event, Part, RecordId, Role, Segment};
use stitch_store::Index;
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

#[path = "light/tail.rs"]
mod tail;
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Pull {
  id: String,
  at: i64,
  #[serde(default, deserialize_with = "handle")]
  thread: Option<String>,
  #[serde(default, deserialize_with = "handle")]
  start: Option<Start>,
  #[serde(default, deserialize_with = "handle")]
  status: Option<String>,
  #[serde(default, deserialize_with = "handle")]
  reply: Option<Reply>,
  #[serde(default, deserialize_with = "handle")]
  answer: Option<Answer>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reply {
  command: String,
  expires: i64,
  thread: String,
  text: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Answer {
  command: String,
  expires: i64,
  thread: String,
  review: String,
  choice: String,
  #[serde(default, deserialize_with = "handle")]
  text: Option<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Start {
  command: String,
  text: String,
  expires: i64,
}
fn handle<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
  d: D,
) -> Result<Option<T>, D::Error> {
  T::deserialize(d).map(Some)
}
#[derive(Default)]
struct Threads {
  offers: Mutex<tail::Offers>,
  cache: Mutex<Option<(Instant, Value)>>,
}

struct Trial {
  index: PathBuf,
  node: String,
  key: LessSafeKey,
  expires: i64,
  seen: Mutex<HashSet<Uuid>>,
  journal: Option<gateway::Journal>,
  reader: Arc<Semaphore>,
  tail_reader: Arc<Semaphore>,
  threads: Option<Threads>,
}
impl Trial {
  fn authenticate(&self, data: &mut [u8], time: i64) -> Option<Pull> {
    let pull: Pull = serde_json::from_slice(open(&self.key, REQUEST, data)?).ok()?;
    let Pull { ref id, at, .. } = pull;
    if time >= self.expires || at.abs_diff(time) > 90 || id.len() != 36 {
      return None;
    }
    let uuid = Uuid::parse_str(id).ok()?;
    // Never evict an ID under this key, even if the wall clock jumps.
    let mut seen = self.seen.lock().ok()?;
    (seen.len() < 16384 && seen.insert(uuid)).then_some(pull)
  }
  async fn answer(self: Arc<Self>, req: Request<Incoming>) -> Option<Vec<u8>> {
    if req.method() != Method::POST || req.uri() != PATH {
      return None;
    }
    let mut data = Limited::new(req.into_body(), 1024)
      .collect()
      .await
      .ok()?
      .to_bytes()
      .to_vec();
    self.respond(&mut data).await
  }
  async fn respond(self: &Arc<Self>, data: &mut [u8]) -> Option<Vec<u8>> {
    if data.len() > 1024 {
      return None;
    }
    let Pull {
      id,
      thread,
      start,
      reply,
      answer,
      status,
      at,
    } = self.authenticate(data, now())?;
    if self.journal.is_some() {
      let trial = self.clone();
      let uuid = Uuid::parse_str(&id).ok()?;
      tokio::task::spawn_blocking(move || trial.journal.as_ref()?.record(uuid))
        .await
        .ok()??;
    }
    if start.is_some() || reply.is_some() || answer.is_some() || status.is_some() {
      if thread.is_some() {
        return None;
      }
      let mut result = self.command(at, start, reply, answer, status).await?;
      result["id"] = json!(id);
      result["at"] = json!(now());
      result["node"] = json!(self.node);
      if now() >= self.expires {
        return None;
      }
      return seal(&self.key, RESPONSE, serde_json::to_vec(&result).ok()?);
    }
    let reader = if thread.is_some() {
      self.threads.as_ref()?;
      &self.tail_reader
    } else {
      &self.reader
    };
    // A disconnect or HTTP timeout must not free a still-busy worker slot.
    let permit = reader.clone().acquire_owned().await.ok()?;
    let trial = self.clone();
    let mut reply = tokio::task::spawn_blocking(move || {
      let _permit = permit;
      if now() >= trial.expires {
        return None;
      }
      if let Some(token) = thread {
        let id = trial
          .threads
          .as_ref()?
          .offers
          .lock()
          .ok()?
          .resolve(&token)?;
        let messages = tail::read(&trial.index, &id)?;
        let mut result = json!({"thread":token,"messages":messages});
        trial.actions(&id, &mut result);
        Some(result)
      } else {
        trial.dashboard()
      }
    })
    .await
    .ok()??;
    let at = now();
    if at >= self.expires {
      return None;
    }
    reply["id"] = json!(id);
    reply["at"] = json!(at);
    reply["node"] = json!(self.node);
    seal(&self.key, RESPONSE, serde_json::to_vec(&reply).ok()?)
  }
  fn dashboard(&self) -> Option<Value> {
    if let Some(t) = &self.threads
      && let Some((start, v)) = &*t.cache.lock().ok()?
      && start.elapsed() < Duration::from_secs(5)
    {
      return Some(v.clone());
    }
    let sampled = now();
    let index = Index::snapshot(&self.index).ok()?;
    let (snapshot, _) = crate::overview::cards(&index, Vec::new(), |_, state| {
      state.unwrap_or_else(|| "Thread".into())
    })
    .ok()?;
    let mut cards = Vec::new();
    for card in snapshot {
      let mut row = json!({"lane":card.lane,"title":short(&card.title),"subtitle":short(&card.subtitle),"at":card.at});
      if let Some(t) = &self.threads {
        let ix = &index;
        row["pinned"] = json!(card.pinned);
        if let Some(id) = card.thread.and_then(|s| s.parse().ok())
          && tail::visible(ix, &id).is_some()
        {
          if card.question.is_some() {
            row["pinned"] = json!(ix.lineage_pinned(&id));
          }
          row["thread"] = json!(t.offers.lock().ok()?.offer(id)?);
        }
      }
      cards.push(row);
    }
    let mut reply = json!({"cards":cards});
    if let Some(t) = &self.threads {
      reply["sampledAt"] = json!(sampled);
      *t.cache.lock().ok()? = Some((Instant::now(), reply.clone()));
    }
    Some(reply)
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
pub async fn trial() -> Result<(), &'static str> {
  let args: Vec<_> = std::env::args_os().collect();
  let threads = args.len() == 6 && args[5] == "--threads";
  let port = if threads { 39762 } else { 39761 };
  let [_, index, node, origin, file] = &args[..args.len() - usize::from(threads)] else {
    return Err("usage: light INDEX_PATH NODE_LABEL HTTPS_ORIGIN NEW_GRANT_FILE [--threads]");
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
  let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port))
    .await
    .map_err(|_| "cannot bind trial port")?;
  let start = Instant::now();
  let expires = now() + LIFE.as_secs() as i64;
  let bytes = random::<32>().ok_or("random source failed")?;
  let key =
    LessSafeKey::new(UnboundKey::new(&AES_256_GCM, &bytes).map_err(|_| "key setup failed")?);
  let mut grant = json!({"url":url,"key":STANDARD.encode(bytes),"expires":expires,"node":node});
  if threads {
    grant["threads"] = json!(true);
  }
  write_grant(file.as_ref(), grant.to_string().as_bytes())
    .map_err(|_| "cannot create private grant file")?;
  let trial = Arc::new(Trial {
    index,
    node,
    key,
    expires,
    seen: Mutex::default(),
    journal: None,
    reader: Arc::new(Semaphore::new(1)),
    tail_reader: Arc::new(Semaphore::new(1)),
    threads: threads.then(Threads::default),
  });
  eprintln!("Light dashboard listening on 127.0.0.1:{port} for four hours");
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
      journal: None,
      reader: Arc::new(Semaphore::new(1)),
      tail_reader: Arc::new(Semaphore::new(1)),
      threads: None,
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
      t.authenticate(&mut pull(id, 10, REQUEST), 100)
        .map(|p| p.id)
        .as_deref(),
      Some(id)
    );
    assert!(
      t.authenticate(&mut pull(&id.to_lowercase(), 100, REQUEST), 100)
        .is_none()
    );
  }

  #[tokio::test]
  async fn only_recent_grant_offers_read_visible_sealed_text() {
    use stitch_records::{Msg, ToolResult};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("index.sqlite");
    drop(Index::open(&path).unwrap());
    let db = rusqlite::Connection::open(&path).unwrap();
    let at = jiff::Timestamp::now();
    let node = "sample".parse().unwrap();
    let thread = RecordId::random(at, &node);
    let id = RecordId::random(at, &node);
    let mut s = Segment::new(id.clone(), thread.clone(), at, node, None);
    for i in 0..15 {
      let (role, from, text) = match i {
        11 => (Role::Assistant, None, "🦀".repeat(1300)),
        12 => (Role::System, None, "secret".into()),
        13 => (Role::User, Some("tool".into()), "secret".into()),
        14 => (Role::User, Some("stitch".into()), "secret".into()),
        _ => (
          Role::User,
          Some("user@sample".into()),
          format!("message {i}"),
        ),
      };
      s.events.push(Event::Msg(Msg {
        id: format!("m{i}"),
        at,
        role,
        from,
        model: None,
        parts: vec![
          Part::Text { text },
          Part::Context {
            context: "secret".into(),
          },
        ],
        native: Some(json!({"reasoning":"secret"})),
      }));
    }
    s.events.push(Event::ToolResult(ToolResult {
      id: "c".into(),
      at,
      ok: true,
      output: json!("secret"),
    }));
    let folder = dir.path().join("threads").join(thread.as_str());
    std::fs::create_dir_all(&folder).unwrap();
    let file = folder.join(format!("{id}.jsonl"));
    std::fs::write(&file, s.to_text()).unwrap();
    db.execute(
      "INSERT INTO roots(repo,dir) VALUES('sample',?1)",
      [dir.path().to_str().unwrap()],
    )
    .unwrap();
    db.execute(
      "INSERT INTO records VALUES(?1,'sample','','thread',0,'sample',1,NULL,'title','{}')",
      [thread.as_str()],
    )
    .unwrap();
    db.execute(
      "INSERT INTO segments VALUES(?1,'sample','',?2,NULL,0,'sample',NULL)",
      [id.as_str(), thread.as_str()],
    )
    .unwrap();
    let trial = |threads: bool| {
      Arc::new(Trial {
        key: LessSafeKey::new(UnboundKey::new(&AES_256_GCM, &random::<32>().unwrap()).unwrap()),
        index: path.clone(),
        node: "sample".into(),
        expires: now() + 120,
        seen: Mutex::default(),
        journal: None,
        reader: Arc::new(Semaphore::new(1)),
        tail_reader: Arc::new(Semaphore::new(1)),
        threads: threads.then(Threads::default),
      })
    };
    let t = trial(true);
    let board = t.dashboard().unwrap();
    let token = board["cards"][0]["thread"].as_str().unwrap();
    assert_ne!(token, thread.as_str());
    assert_eq!(board["cards"][0]["pinned"], false);
    assert!(board["sampledAt"].is_i64());
    let pull = |t: &Trial, n: u32, handle: Option<&str>| {
      let mut v = json!({"id":format!("abcdef00-0000-4000-8000-{n:012}"),"at":now()});
      if let Some(h) = handle {
        v["thread"] = json!(h);
      }
      seal(&t.key, REQUEST, v.to_string().into_bytes()).unwrap()
    };
    for other in [trial(false), trial(true)] {
      let other_board = other.dashboard().unwrap();
      assert_ne!(other_board["cards"][0]["thread"], token);
      if other.threads.is_none() {
        assert!(other_board["cards"][0].get("thread").is_none());
      }
      assert!(
        other
          .respond(&mut pull(&other, 1, Some(token)))
          .await
          .is_none()
      );
    }
    assert!(
      t.respond(&mut pull(&t, 1, Some(thread.as_str())))
        .await
        .is_none()
    );
    let mut a = pull(&t, 2, None);
    let mut b = pull(&t, 3, Some(token));
    let mut replay = b.clone();
    let (a, b) = tokio::join!(t.respond(&mut a), t.respond(&mut b));
    let decode = |mut data: Vec<u8>| {
      serde_json::from_slice::<Value>(open(&t.key, RESPONSE, &mut data).unwrap()).unwrap()
    };
    assert_eq!(decode(a.unwrap())["cards"], board["cards"]);
    let reply = decode(b.unwrap());
    assert_eq!(reply["thread"], token);
    assert!(!reply.to_string().contains("secret"));
    let messages = reply["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 10);
    assert_eq!(messages[0], json!({"role":"user","text":"message 2"}));
    assert_eq!(
      messages[9],
      json!({"role":"assistant","text":"🦀".repeat(1200)})
    );
    assert!(t.respond(&mut replay).await.is_none());
    assert!(t.respond(&mut pull(&t, 3, None)).await.is_none());
    s.header.thread = id;
    std::fs::write(&file, s.to_text()).unwrap();
    assert!(t.respond(&mut pull(&t, 4, Some(token))).await.is_none());
    db.execute("DELETE FROM records", []).unwrap();
    assert_eq!(t.dashboard().unwrap(), board);
    assert!(t.respond(&mut pull(&t, 5, Some(token))).await.is_none());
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
