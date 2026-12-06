//! An in-process stand-in for the vault service (protocol v4), enough for the client's
//! integration tests: signed requests (dual signatures, spent once), the membership
//! log (verified with the crate's own `Membership`), objects with their declared
//! epoch, commits, and the write gate (423 while `rotation_due`, 409 for a stale epoch,
//! checked when an upload starts and again when it finishes). `collude` turns every
//! check off: a service that accepts anything, for the client's own enforcement and
//! recovery's checks. Plain HTTP/1.1, one request per connection.
//!
//! A vault with a 16-byte ID is served as protocol v3 instead, without checks (what
//! existing nodes' binaries speak; their client verifies everything it reads), so the
//! migration gates can run a v3 node against it. One vault per service: the first
//! request names it when `start` is given an empty ID.
#![allow(dead_code)]
use serde_json::{Value, json};
use std::{
  collections::{BTreeMap, HashMap, HashSet},
  sync::{Arc, Mutex},
};
use stitch_vault::{
  Commit, Membership, RequestSigner, SIGN_PUBLIC, Statement, sha256, unb64, verify_dual_text,
};
use tokio::{
  io::{AsyncReadExt, AsyncWriteExt},
  net::{TcpListener, TcpStream},
};

#[derive(Default)]
pub struct State {
  pub vault: String,
  pub log: Vec<Statement>,
  /// Pack ID → (declared epoch, bytes).
  pub objects: HashMap<String, (u32, Vec<u8>)>,
  pub commits: Vec<Commit>,
  /// Device → (sequence, commit hash, cursor) of its accepted commits.
  pub chains: HashMap<String, Vec<(u64, String, u64)>>,
  pub spent: HashSet<String>,
  pub collude: bool,
  /// Object uploads that reached the service (attempts, refused or not).
  pub puts: u64,
  /// Every request that reached the service.
  pub requests: u64,
  /// Refuse (503) membership posts once the log has this many statements: a creation
  /// interrupted after its first remote write.
  pub fail_member_posts_after: Option<usize>,
  /// v3: the log and the commits as posted.
  pub log3: Vec<Value>,
  pub commits3: Vec<Value>,
}
impl State {
  pub fn membership(&self) -> Membership {
    Membership::verify(&self.vault, &self.log).0
  }
}
pub type Shared = Arc<Mutex<State>>;

pub struct Service {
  pub endpoint: String,
  pub state: Shared,
}
pub async fn start(vault: &str) -> Service {
  let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
  let endpoint = format!("http://{}", listener.local_addr().unwrap());
  let state: Shared = Arc::new(Mutex::new(State {
    vault: vault.into(),
    ..State::default()
  }));
  let s = state.clone();
  tokio::spawn(async move {
    loop {
      let Ok((stream, _)) = listener.accept().await else {
        return;
      };
      let s = s.clone();
      tokio::spawn(async move {
        let _ = serve(stream, s).await;
      });
    }
  });
  Service { endpoint, state }
}

pub struct Head {
  pub method: String,
  pub path: String,
  pub headers: BTreeMap<String, String>,
}
/// Read a request's head (and whatever of the body came with it).
pub async fn read_head(stream: &mut TcpStream) -> std::io::Result<(Head, Vec<u8>)> {
  let mut buf = vec![];
  let mut chunk = [0u8; 8192];
  loop {
    let n = stream.read(&mut chunk).await?;
    if n == 0 {
      return Err(std::io::ErrorKind::UnexpectedEof.into());
    }
    buf.extend_from_slice(&chunk[..n]);
    if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
      let head = String::from_utf8_lossy(&buf[..end]).into_owned();
      let rest = buf[end + 4..].to_vec();
      let mut lines = head.split("\r\n");
      let mut first = lines.next().unwrap_or_default().split(' ');
      let method = first.next().unwrap_or_default().to_string();
      let path = first.next().unwrap_or_default().to_string();
      let headers = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect();
      return Ok((
        Head {
          method,
          path,
          headers,
        },
        rest,
      ));
    }
  }
}
async fn respond(stream: &mut TcpStream, status: u16, body: &[u8]) -> std::io::Result<()> {
  let head = format!(
    "HTTP/1.1 {status} X\r\ncontent-length: {}\r\ncontent-type: application/json\r\nconnection: close\r\n\r\n",
    body.len()
  );
  stream.write_all(head.as_bytes()).await?;
  stream.write_all(body).await?;
  stream.shutdown().await
}
fn query(path: &str, key: &str) -> Option<u64> {
  path
    .split_once('?')?
    .1
    .split('&')
    .find_map(|kv| kv.strip_prefix(&format!("{key}=")))?
    .parse()
    .ok()
}
/// The write gate: 423 while a rotation is due, 409 for another epoch than the current.
fn gate(m: &Membership, epoch: u32) -> Option<u16> {
  if m.rotation_due {
    Some(423)
  } else if epoch != m.epoch {
    Some(409)
  } else {
    None
  }
}
/// Check the request's dual signature (spent once). The first statement (genesis) is
/// posted before any key is known: allowed unsigned-by-membership.
fn authorized(st: &mut State, h: &Head, digest: &str) -> bool {
  let Some(auth) = h.headers.get("x-vault-auth") else {
    return false;
  };
  let mut parts = auth.splitn(3, ':');
  let (Some(id), Some(at), Some(sig)) = (parts.next(), parts.next(), parts.next()) else {
    return false;
  };
  let Ok(at) = at.parse::<u64>() else {
    return false;
  };
  let prefix = format!("/v1/vaults/{}", st.vault);
  let Some(rest) = h.path.strip_prefix(&prefix) else {
    return false;
  };
  let text = RequestSigner::text(&st.vault, &h.method, rest, at, digest);
  let m = st.membership();
  let public = match m.public(id) {
    Some(p) => p.to_string(),
    None if st.log.is_empty() => return true,
    None => return false,
  };
  if verify_dual_text(&public, text.as_bytes(), sig).is_err() {
    return false;
  }
  st.spent
    .insert(format!("{id}:{at}:{}", sha256(text.as_bytes())))
}

async fn serve(mut stream: TcpStream, state: Shared) -> std::io::Result<()> {
  let (h, mut body) = read_head(&mut stream).await?;
  let vault = h
    .path
    .split_once("/v1/vaults/")
    .map(|(_, r)| r.split(['/', '?']).next().unwrap_or_default().to_string())
    .unwrap_or_default();
  let known = {
    let mut st = state.lock().unwrap();
    st.requests += 1;
    if st.vault.is_empty() {
      st.vault = vault.clone();
    }
    st.vault == vault
  };
  if !known {
    return respond(&mut stream, 404, b"{}").await;
  }
  let v3 = vault.len() == 32;
  let length: usize = h
    .headers
    .get("content-length")
    .and_then(|l| l.parse().ok())
    .unwrap_or(0);
  let route = h
    .path
    .split_once("/v1/vaults/")
    .map(|(_, r)| r.split_once('/').map_or("", |(_, r)| r).to_string())
    .unwrap_or_default();
  let route = format!("/{route}");
  let bare = route.split('?').next().unwrap_or_default().to_string();
  if v3 {
    let length: usize = h
      .headers
      .get("content-length")
      .and_then(|l| l.parse().ok())
      .unwrap_or(0);
    while body.len() < length {
      let mut chunk = vec![0u8; 65536];
      let n = stream.read(&mut chunk).await?;
      if n == 0 {
        return Ok(());
      }
      body.extend_from_slice(&chunk[..n]);
    }
    let (status, reply, raw) = {
      let mut st = state.lock().unwrap();
      handle_v3(&mut st, &h, &route, &bare, &body)
    };
    return match raw {
      Some(bytes) => respond(&mut stream, status, &bytes).await,
      None => respond(&mut stream, status, reply.to_string().as_bytes()).await,
    };
  }
  // An upload is gated before its body is read (the reservation) and again after.
  if h.method == "PUT" && bare.starts_with("/objects/") {
    let epoch = query(&route, "epoch").unwrap_or(0) as u32;
    let reserved = {
      let mut st = state.lock().unwrap();
      st.puts += 1;
      if st.collude {
        None
      } else {
        gate(&st.membership(), epoch)
      }
    };
    if let Some(code) = reserved {
      return respond(&mut stream, code, b"{}").await;
    }
    while body.len() < length {
      let mut chunk = vec![0u8; 65536];
      let n = stream.read(&mut chunk).await?;
      if n == 0 {
        return Ok(());
      }
      body.extend_from_slice(&chunk[..n]);
    }
    let finished = {
      let mut st = state.lock().unwrap();
      let digest = sha256(&body);
      if !authorized(&mut st, &h, &digest) {
        401
      } else if let Some(code) = (!st.collude)
        .then(|| gate(&st.membership(), epoch))
        .flatten()
      {
        code
      } else {
        let id = bare.trim_start_matches("/objects/").to_string();
        st.objects.insert(id, (epoch, body));
        200
      }
    };
    return respond(&mut stream, finished, b"{}").await;
  }
  while body.len() < length {
    let mut chunk = vec![0u8; 65536];
    let n = stream.read(&mut chunk).await?;
    if n == 0 {
      return Ok(());
    }
    body.extend_from_slice(&chunk[..n]);
  }
  let digest = if length > 0 {
    sha256(&body)
  } else {
    String::new()
  };
  let (status, reply, raw) = {
    let mut st = state.lock().unwrap();
    if !authorized(&mut st, &h, &digest) {
      (401, json!({}), None)
    } else {
      handle(&mut st, &h, &route, &bare, &body)
    }
  };
  match raw {
    Some(bytes) => respond(&mut stream, status, &bytes).await,
    None => respond(&mut stream, status, reply.to_string().as_bytes()).await,
  }
}

fn handle(
  st: &mut State,
  h: &Head,
  route: &str,
  bare: &str,
  body: &[u8],
) -> (u16, Value, Option<Vec<u8>>) {
  match (h.method.as_str(), bare) {
    ("GET", "/members") => {
      let after = query(route, "after").unwrap_or(0) as usize;
      let members: Vec<&Statement> = st.log.iter().skip(after).take(64).collect();
      (
        200,
        json!({"head": st.log.len(), "members": members, "pending": [], "deleted": false}),
        None,
      )
    }
    ("POST", "/members") => {
      let Ok(s) = serde_json::from_slice::<Statement>(body) else {
        return (400, json!({}), None);
      };
      if let Some(existing) = st.log.get(s.seq as usize - 1)
        && existing.hash().ok() == s.hash().ok()
      {
        return (200, json!({}), None);
      }
      if st
        .fail_member_posts_after
        .is_some_and(|n| st.log.len() >= n)
      {
        return (503, json!({}), None);
      }
      let mut next = st.log.clone();
      next.push(s.clone());
      if !st.collude && Membership::verify(&st.vault, &next).1.is_some() {
        return (409, json!({}), None);
      }
      st.log.push(s);
      (200, json!({}), None)
    }
    ("GET", "/checkpoints") => (200, json!({"checkpoints": []}), None),
    ("GET", _) if bare.starts_with("/objects/") => {
      let id = bare.trim_start_matches("/objects/");
      let Some((_, bytes)) = st.objects.get(id) else {
        return (404, json!({}), None);
      };
      let range = h
        .headers
        .get("range")
        .and_then(|r| r.strip_prefix("bytes="));
      let Some((a, b)) = range.and_then(|r| r.split_once('-')) else {
        return (200, json!({}), Some(bytes.clone()));
      };
      let (a, b): (usize, usize) = (a.parse().unwrap_or(0), b.parse().unwrap_or(0));
      if b >= bytes.len() || a > b {
        return (416, json!({}), None);
      }
      (206, json!({}), Some(bytes[a..=b].to_vec()))
    }
    ("POST", "/commits") => {
      let Ok(c) = serde_json::from_slice::<Commit>(body) else {
        return (400, json!({}), None);
      };
      let Ok(hash) = c.hash() else {
        return (400, json!({}), None);
      };
      // A retry: the same device, sequence and signing text (whatever its hedged
      // signature bytes): the same cursor.
      if let Some((_, _, cursor)) = st.chains.get(&c.device).and_then(|v| {
        v.iter()
          .find(|(seq, hsh, _)| *seq == c.sequence && *hsh == hash)
      }) {
        return (200, json!({"cursor": cursor}), None);
      }
      if !st.collude {
        let m = st.membership();
        let Some(public) = m.public(&c.device).and_then(|p| unb64(p, SIGN_PUBLIC).ok()) else {
          return (403, json!({}), None);
        };
        if c.verify(&st.vault, &public).is_err() {
          return (403, json!({}), None);
        }
        if let Some(code) = gate(&m, c.epoch) {
          return (code, json!({}), None);
        }
        let head_ok = m
          .snapshot(c.members)
          .is_some_and(|s| s.head == c.members_head && !s.rotation_due);
        let packs_ok = c.packs.iter().all(|p| {
          st.objects
            .get(&p.id)
            .is_some_and(|(e, b)| *e == c.epoch && sha256(b) == p.digest)
        });
        let (last, prev) = st
          .chains
          .get(&c.device)
          .and_then(|v| v.last())
          .map_or((0, stitch_vault::ZERO.to_string()), |(s, h, _)| {
            (*s, h.clone())
          });
        if !head_ok || !packs_ok || c.sequence != last + 1 || c.previous != prev {
          return (409, json!({}), None);
        }
      }
      st.commits.push(c.clone());
      let cursor = st.commits.len() as u64;
      st.chains
        .entry(c.device.clone())
        .or_default()
        .push((c.sequence, hash, cursor));
      (200, json!({"cursor": cursor}), None)
    }
    ("GET", "/commits") => {
      let after = query(route, "after").unwrap_or(0) as usize;
      let head = query(route, "through").map_or(st.commits.len(), |t| t as usize);
      let entries: Vec<Value> = st
        .commits
        .iter()
        .enumerate()
        .skip(after)
        .take(100)
        .take_while(|(i, _)| *i < head)
        .map(|(i, c)| json!({"cursor": i + 1, "commit": c}))
        .collect();
      (200, json!({"head": head, "entries": entries}), None)
    }
    _ => (404, json!({}), None),
  }
}

/// Protocol v3, as existing nodes speak it: stored as posted, served back; no checks.
fn handle_v3(
  st: &mut State,
  h: &Head,
  route: &str,
  bare: &str,
  body: &[u8],
) -> (u16, Value, Option<Vec<u8>>) {
  match (h.method.as_str(), bare) {
    ("GET", "/members") => (
      200,
      json!({"members": st.log3, "pending": [], "deleted": false}),
      None,
    ),
    ("POST", "/members") => {
      let Ok(s) = serde_json::from_slice::<Value>(body) else {
        return (400, json!({}), None);
      };
      if !st.log3.contains(&s) {
        st.log3.push(s);
      }
      (200, json!({}), None)
    }
    ("PUT", _) if bare.starts_with("/devices/") => (200, json!({}), None),
    ("PUT", _) if bare.starts_with("/objects/") => {
      let id = bare.trim_start_matches("/objects/").to_string();
      st.puts += 1;
      st.objects.entry(id).or_insert((0, body.to_vec()));
      (200, json!({}), None)
    }
    ("POST", "/commits") => {
      let Ok(c) = serde_json::from_slice::<Value>(body) else {
        return (400, json!({}), None);
      };
      let same = |o: &Value| o["device"] == c["device"] && o["sequence"] == c["sequence"];
      if let Some(i) = st.commits3.iter().position(same) {
        return if st.commits3[i] == c {
          (200, json!({"cursor": i + 1}), None)
        } else {
          (409, json!({}), None)
        };
      }
      st.commits3.push(c);
      (200, json!({"cursor": st.commits3.len()}), None)
    }
    ("GET", "/commits") => {
      let after = query(route, "after").unwrap_or(0) as usize;
      let head = query(route, "through").map_or(st.commits3.len(), |t| t as usize);
      let entries: Vec<Value> = st
        .commits3
        .iter()
        .enumerate()
        .skip(after)
        .take(100)
        .take_while(|(i, _)| *i < head)
        .map(|(i, c)| json!({"cursor": i + 1, "commit": c}))
        .collect();
      (200, json!({"head": head, "entries": entries}), None)
    }
    _ => handle(st, h, route, bare, body),
  }
}
