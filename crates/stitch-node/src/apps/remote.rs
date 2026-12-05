//! The remote web client (design §2.24, "Remote browser login"): the web
//! client served under a public name (`[apps] remote_host`) that a reverse
//! proxy (a tunnel) forwards to the apps server on this machine's loopback.
//!
//! The local token (`apps.token`, `?k=`, the `stitch` cookie) is never
//! taken there. A browser that has no session gets a login page instead: a
//! QR code of `stitch://web-login?node=…&c=<challenge>&host=…`, which one
//! of the user's devices scans and approves (`stitch client approve`, the
//! app), as the user, on this node or through the peer network
//! (`Question::WebLoginApprove`). The page polls `/_stitch/login/wait`
//! holding a second secret, the claim, that only it has (an `HttpOnly`
//! cookie, never in the QR): whoever sees the QR cannot collect the session.
//! Approved, the browser gets a session cookie (`stitch_remote`, host-only,
//! `HttpOnly; Secure; SameSite=Lax`) for a bounded time; a session can be
//! read-only, and is revoked from any device (its WebSockets close at once).
//!
//! Everything is in memory: a node that restarts signs every remote
//! browser out.
//!
//! The types and the peer questions are on every target (a phone approves);
//! the state and the HTTP side are desktop-only.

use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::api::{Reply, Request};
use crate::node::{Question, Shared};
use crate::{Error, Result};

/// A browser waiting to be let in, as the approving device sees it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct WebLoginPending {
  pub node: String,
  pub host: String,
  pub challenge: String,
  pub user_agent: String,
  pub peer_ip: Option<String>,
  pub expires_in_secs: u64,
}

/// A remote browser's session.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct WebSessionInfo {
  pub id: String,
  pub node: String,
  pub host: String,
  pub label: String,
  pub approved_by: String,
  pub created_at: String,
  pub expires_at: String,
  pub read_only: bool,
}

/// How long a login page's QR code is good for.
pub const LOGIN_TTL_SECS: u64 = 180;
/// A session's length when none is asked for.
pub const DEFAULT_TTL_SECS: u64 = 8 * 3600;
/// The shortest and the longest session.
pub const MIN_TTL_SECS: u64 = 60;
pub const MAX_TTL_SECS: u64 = 30 * 86400;
/// The scheme and host of a login QR code.
pub const LOGIN_URL_PREFIX: &str = "stitch://web-login";
/// Why a read-only session is refused something.
pub const READ_ONLY: &str = "this remote browser session is read-only";
/// What a node that serves no web client answers.
pub const NO_WEB_CLIENT: &str = "this node does not serve a web client";

/// A session's length: `None` for 0 (a denial), else clamped to
/// `MIN_TTL_SECS..=MAX_TTL_SECS`.
pub fn clamp_ttl(ttl_secs: u64) -> Option<u64> {
  (ttl_secs > 0).then(|| ttl_secs.clamp(MIN_TTL_SECS, MAX_TTL_SECS))
}

/// The QR code's text.
pub fn login_url(node: &str, challenge: &str, host: &str) -> String {
  let enc = |s: &str| url::form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>();
  format!(
    "{LOGIN_URL_PREFIX}?node={}&c={challenge}&host={}",
    enc(node),
    enc(host)
  )
}

/// A login QR code's text, read: its node, challenge and host.
pub fn parse_login_url(text: &str) -> Option<(String, String, Option<String>)> {
  let u = url::Url::parse(text.trim()).ok()?;
  if u.scheme() != "stitch" || u.host_str() != Some("web-login") {
    return None;
  }
  let (mut node, mut c, mut host) = (None, None, None);
  for (k, v) in u.query_pairs() {
    match k.as_ref() {
      "node" => node = Some(v.into_owned()),
      "c" => c = Some(v.into_owned()),
      "host" => host = Some(v.into_owned()),
      _ => {}
    }
  }
  let c = c.filter(|c| good_challenge(c))?;
  Some((node.filter(|n| !n.is_empty())?, c, host))
}

/// A challenge's form: 32 lowercase hex digits.
pub fn good_challenge(c: &str) -> bool {
  c.len() == 32 && c.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Whether a read-only session may make this request of the node: what
/// only reads (lists, transcripts, live state, models, search). Anything
/// that writes, runs, answers or attaches is refused.
pub fn read_only_allows(r: &Request) -> bool {
  match r {
    Request::Hello { .. }
    | Request::Status
    | Request::Threads { .. }
    | Request::Transcript { .. }
    | Request::InFlight { .. }
    | Request::Models { .. }
    | Request::EffectiveModel { .. }
    | Request::Runners
    | Request::RunsOn { .. }
    | Request::Search { .. }
    | Request::Live { .. }
    | Request::Artefacts { .. }
    | Request::Touched { .. }
    | Request::Jobs
    | Request::Apps
    | Request::AppThreads { .. }
    | Request::Dashboard
    | Request::Client
    | Request::RoomInfo { .. }
    | Request::EventStatus { .. }
    | Request::ScreenTargets { .. }
    | Request::ScreenHandoffs
    | Request::MemoryNotes
    | Request::Memory { .. }
    | Request::GuestStatus
    | Request::GuestInfo
    | Request::WebSessions { .. } => true,
    Request::Digest { update, .. } => !update.unwrap_or(false),
    Request::DigestStatus { sweep } => !sweep.unwrap_or(false),
    Request::Mode { mode, .. } => mode.is_none(),
    Request::Instructions { set, .. } => set.is_none(),
    Request::LooseEnds { check, dismiss } => !check && dismiss.is_none(),
    Request::Toolset { tools, skills, .. } => tools.is_empty() && skills.is_empty(),
    Request::Schedule { input, .. } => serde_json::from_str::<serde_json::Value>(input)
      .ok()
      .and_then(|v| v["action"].as_str().map(str::to_owned))
      .is_some_and(|a| matches!(a.as_str(), "list" | "show" | "next")),
    _ => false,
  }
}

/// Whether a remote browser may make this request at all: it never signs
/// another browser in (a stolen session could otherwise mint new ones).
pub fn remote_allows(r: &Request) -> bool {
  !matches!(
    r,
    Request::WebLoginInspect { .. } | Request::WebLoginApprove { .. }
  )
}

// ---------------------------------------------------------------------------
// The local API and the peer questions (every target).

/// `Request::WebLogin*` and `WebSession*`, from a client of this node.
pub(crate) async fn request(s: &Arc<Shared>, req: Request) -> Result<Reply> {
  let me = s.state().node.to_string();
  match req {
    Request::WebLoginInspect { node, challenge } => {
      let p = inspect_on(s, &node, &challenge).await?;
      Ok(Reply::Lines(vec![to_json(&p)?]))
    }
    Request::WebLoginApprove {
      node,
      challenge,
      ttl_secs,
      label,
      read_only,
    } => match approve_on(s, &node, &challenge, ttl_secs, label, read_only).await? {
      Some(session) => Ok(Reply::Lines(vec![to_json(&session)?])),
      None => Ok(Reply::Ok),
    },
    Request::WebSessions { node } => {
      let all = sessions_on(s, node.as_deref()).await?;
      Ok(Reply::Lines(vec![to_json(&all)?]))
    }
    Request::WebSessionRevoke { node, id } => {
      let n = revoke_on(s, &node, id.as_deref()).await?;
      Ok(Reply::Lines(vec![n.to_string()]))
    }
    other => Err(Error::Config(format!(
      "not a web login request: {other:?} (on {me})"
    ))),
  }
}

fn to_json<T: Serialize>(v: &T) -> Result<String> {
  serde_json::to_string(v).map_err(|e| Error::Protocol(e.to_string()))
}

fn is_me(s: &Arc<Shared>, node: &str) -> bool {
  node.is_empty() || node == s.state().node.as_str()
}

/// A question of the web login kind, answered here for `approved_by` (the
/// node that asked, or this one).
pub(crate) fn answer(s: &Arc<Shared>, approved_by: &str, q: Question) -> Reply {
  #[cfg(mobile)]
  {
    let _ = (s, approved_by, q);
    Reply::Error(NO_WEB_CLIENT.into())
  }
  #[cfg(not(mobile))]
  {
    let auth = &s.apps.remote;
    let me = s.state().node.to_string();
    let json = |v: std::result::Result<String, Error>| match v {
      Ok(l) => Reply::Lines(vec![l]),
      Err(e) => Reply::Error(e.to_string()),
    };
    match q {
      Question::WebLoginInspect { challenge } => {
        json(auth.inspect(&me, &challenge).and_then(|p| to_json(&p)))
      }
      Question::WebLoginApprove {
        challenge,
        ttl_secs,
        label,
        read_only,
      } => match auth.approve(&me, &challenge, ttl_secs, label, read_only, approved_by) {
        Ok(Some(session)) => json(to_json(&session)),
        Ok(None) => Reply::Ok,
        Err(e) => Reply::Error(e.to_string()),
      },
      Question::WebSessions => json(to_json(&auth.sessions(&me))),
      Question::WebSessionRevoke { id } => {
        Reply::Lines(vec![auth.revoke(id.as_deref()).to_string()])
      }
      _ => Reply::Error("not a web login question".into()),
    }
  }
}

/// Asks `node` (this one, or a peer) a web login question.
async fn ask(s: &Arc<Shared>, node: &str, q: Question) -> Result<Reply> {
  if is_me(s, node) {
    let me = s.state().node.to_string();
    return Ok(answer(s, &me, q));
  }
  crate::elsewhere::ask_peer(s, node, &q)
    .await
    .map_err(Error::Config)
}

fn lines_json<T: serde::de::DeserializeOwned>(node: &str, r: Reply) -> Result<T> {
  match r {
    Reply::Lines(l) => l
      .first()
      .and_then(|l| serde_json::from_str(l).ok())
      .ok_or_else(|| Error::Protocol(format!("{node}: an answer this build cannot read"))),
    Reply::Error(e) => Err(Error::Config(e)),
    other => Err(Error::Protocol(format!(
      "{node}: unexpected answer {other:?}"
    ))),
  }
}

/// The browser waiting on `node` with this challenge.
pub(crate) async fn inspect_on(
  s: &Arc<Shared>,
  node: &str,
  challenge: &str,
) -> Result<WebLoginPending> {
  let r = ask(
    s,
    node,
    Question::WebLoginInspect {
      challenge: challenge.to_owned(),
    },
  )
  .await?;
  lines_json(node, r)
}

/// Lets the browser waiting on `node` in (`ttl_secs` 0: denies it).
pub(crate) async fn approve_on(
  s: &Arc<Shared>,
  node: &str,
  challenge: &str,
  ttl_secs: u64,
  label: Option<String>,
  read_only: bool,
) -> Result<Option<WebSessionInfo>> {
  let r = ask(
    s,
    node,
    Question::WebLoginApprove {
      challenge: challenge.to_owned(),
      ttl_secs,
      label,
      read_only,
    },
  )
  .await?;
  match r {
    Reply::Ok => Ok(None),
    r => lines_json(node, r).map(Some),
  }
}

/// The remote browser sessions of `node`, or of this node and every peer
/// that answers within a few seconds (`None`).
pub(crate) async fn sessions_on(
  s: &Arc<Shared>,
  node: Option<&str>,
) -> Result<Vec<WebSessionInfo>> {
  if let Some(node) = node {
    let r = ask(s, node, Question::WebSessions).await?;
    return lines_json(node, r);
  }
  let me = s.state().node.to_string();
  let mut all: Vec<WebSessionInfo> =
    lines_json(&me, ask(s, &me, Question::WebSessions).await?).unwrap_or_default();
  let peers = crate::node::known_peers(s).await;
  let asks = peers.into_iter().map(|p| async move {
    let asked = tokio::time::timeout(
      Duration::from_secs(4),
      crate::elsewhere::ask_peer(s, &p.name, &Question::WebSessions),
    )
    .await;
    match asked {
      Ok(Ok(r)) => lines_json::<Vec<WebSessionInfo>>(&p.name, r).unwrap_or_default(),
      _ => Vec::new(),
    }
  });
  for found in futures_util::future::join_all(asks).await {
    all.extend(found);
  }
  Ok(all)
}

/// Revokes a session of `node` by its ID, or all of them (`None`): how many.
pub(crate) async fn revoke_on(s: &Arc<Shared>, node: &str, id: Option<&str>) -> Result<u32> {
  let r = ask(
    s,
    node,
    Question::WebSessionRevoke {
      id: id.map(str::to_owned),
    },
  )
  .await?;
  match r {
    Reply::Lines(l) => l
      .first()
      .and_then(|n| n.trim().parse().ok())
      .ok_or_else(|| Error::Protocol(format!("{node}: an answer this build cannot read"))),
    Reply::Error(e) => Err(Error::Config(e)),
    other => Err(Error::Protocol(format!(
      "{node}: unexpected answer {other:?}"
    ))),
  }
}

// ---------------------------------------------------------------------------
// The state (desktops).

#[cfg(not(mobile))]
pub(crate) use desktop::*;

#[cfg(not(mobile))]
mod desktop {
  use std::sync::{Arc, Mutex};
  use std::time::{Duration, Instant};

  use tokio::sync::{Notify, watch};

  use super::*;
  use crate::apps::serve::Response;

  /// Most logins waiting, and most sessions, kept at once.
  const MAX_PENDING: usize = 32;
  const MAX_SESSIONS: usize = 64;
  /// The cookies: the login page's claim, and the session.
  pub(crate) const LOGIN_COOKIE: &str = "stitch_login";
  pub(crate) const SESSION_COOKIE: &str = "stitch_remote";
  /// The paths of the remote side.
  pub(crate) const WAIT_PATH: &str = "/_stitch/login/wait";
  pub(crate) const SESSION_PATH: &str = "/_stitch/session";
  pub(crate) const LOGOUT_PATH: &str = "/_stitch/logout";
  /// How long a login page's poll waits at most.
  pub(crate) const WAIT: Duration = Duration::from_secs(25);
  /// What an approved login keeps for its browser to collect it, at least.
  const COLLECT: Duration = Duration::from_secs(30);

  /// What a remote session's WebSocket watches: a revocation, its end, and
  /// whether it may only read.
  pub(crate) struct RemoteGuard {
    pub revoke: watch::Receiver<bool>,
    pub expires_at: Instant,
    pub read_only: bool,
  }

  impl RemoteGuard {
    /// Resolves when the session is revoked (or dropped) or expires.
    pub(crate) async fn ended(&mut self) {
      if *self.revoke.borrow() {
        return;
      }
      let until = tokio::time::Instant::from_std(self.expires_at);
      loop {
        tokio::select! {
          r = self.revoke.changed() => {
            if r.is_err() || *self.revoke.borrow() {
              return;
            }
          }
          _ = tokio::time::sleep_until(until) => return,
        }
      }
    }
  }

  enum Status {
    Pending,
    Approved { token: String, ttl_secs: u64 },
    Denied,
  }

  struct Pending {
    challenge: String,
    claim: String,
    host: String,
    user_agent: String,
    peer_ip: Option<String>,
    #[allow(dead_code)]
    created_at: Instant,
    expires_at: Instant,
    status: Status,
    notify: Arc<Notify>,
  }

  struct Session {
    id: String,
    token: String,
    host: String,
    label: String,
    approved_by: String,
    created_at: jiff::Timestamp,
    expires_at: jiff::Timestamp,
    expires_instant: Instant,
    read_only: bool,
    revoked_tx: watch::Sender<bool>,
  }

  impl Session {
    fn info(&self, node: &str) -> WebSessionInfo {
      WebSessionInfo {
        id: self.id.clone(),
        node: node.to_owned(),
        host: self.host.clone(),
        label: self.label.clone(),
        approved_by: self.approved_by.clone(),
        created_at: self.created_at.to_string(),
        expires_at: self.expires_at.to_string(),
        read_only: self.read_only,
      }
    }

    fn revoke(&self) {
      self.revoked_tx.send_replace(true);
    }
  }

  #[derive(Default)]
  struct Inner {
    /// Oldest first.
    pending: Vec<Pending>,
    /// Oldest first.
    sessions: Vec<Session>,
  }

  impl Inner {
    fn prune(&mut self, now: Instant) {
      // An approved login has `COLLECT` more to be collected, then goes.
      self.pending.retain(|p| p.expires_at > now);
      self.sessions.retain(|s| {
        let live = s.expires_instant > now && !*s.revoked_tx.borrow();
        if !live {
          s.revoke();
        }
        live
      });
    }
  }

  /// The remote browsers: logins waiting and sessions, in memory.
  #[derive(Default)]
  pub(crate) struct RemoteAuth {
    inner: Mutex<Inner>,
  }

  /// A login page's two secrets.
  pub(crate) struct NewLogin {
    pub challenge: String,
    pub claim: String,
  }

  /// What a login page's poll heard.
  #[derive(Debug, PartialEq)]
  pub(crate) enum Waited {
    /// The claim is not this login's.
    Forbidden,
    Pending,
    Approved {
      token: String,
      ttl_secs: u64,
    },
    Denied,
    Expired,
  }

  /// A session a cookie names.
  pub(crate) struct Current {
    pub id: String,
    pub label: String,
    pub expires_at: jiff::Timestamp,
    pub read_only: bool,
    pub token: String,
    revoke: watch::Receiver<bool>,
    expires_instant: Instant,
  }

  impl Current {
    pub(crate) fn guard(&self) -> RemoteGuard {
      RemoteGuard {
        revoke: self.revoke.clone(),
        expires_at: self.expires_instant,
        read_only: self.read_only,
      }
    }
  }

  fn random_hex(bytes: usize) -> crate::Result<String> {
    let mut b = vec![0u8; bytes];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut b)
      .map_err(|_| Error::Config("no randomness for a remote login".into()))?;
    Ok(b.iter().map(|b| format!("{b:02x}")).collect())
  }

  /// Equal secrets, compared in constant time.
  #[allow(deprecated)]
  pub(crate) fn same_secret(a: &str, b: &str) -> bool {
    ring::constant_time::verify_slices_are_equal(a.as_bytes(), b.as_bytes()).is_ok()
  }

  impl RemoteAuth {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
      self.inner.lock().expect("remote auth lock")
    }

    /// A new login for a browser at `host`.
    pub(crate) fn begin(
      &self,
      host: &str,
      user_agent: &str,
      peer_ip: Option<String>,
    ) -> crate::Result<NewLogin> {
      let challenge = random_hex(16)?;
      let claim = random_hex(16)?;
      let now = Instant::now();
      let mut g = self.lock();
      g.prune(now);
      while g.pending.len() >= MAX_PENDING {
        g.pending.remove(0);
      }
      g.pending.push(Pending {
        challenge: challenge.clone(),
        claim: claim.clone(),
        host: host.to_owned(),
        user_agent: user_agent.to_owned(),
        peer_ip,
        created_at: now,
        expires_at: now + Duration::from_secs(LOGIN_TTL_SECS),
        status: Status::Pending,
        notify: Arc::new(Notify::new()),
      });
      Ok(NewLogin { challenge, claim })
    }

    /// The login waiting with this challenge.
    pub(crate) fn inspect(&self, node: &str, challenge: &str) -> crate::Result<WebLoginPending> {
      let now = Instant::now();
      let mut g = self.lock();
      g.prune(now);
      let p = g
        .pending
        .iter()
        .find(|p| p.challenge == challenge && matches!(p.status, Status::Pending))
        .ok_or_else(|| no_login(challenge))?;
      Ok(WebLoginPending {
        node: node.to_owned(),
        host: p.host.clone(),
        challenge: p.challenge.clone(),
        user_agent: p.user_agent.clone(),
        peer_ip: p.peer_ip.clone(),
        expires_in_secs: p.expires_at.saturating_duration_since(now).as_secs(),
      })
    }

    /// Approves (a session, for `ttl_secs` clamped) or denies (`ttl_secs`
    /// 0) the login waiting with this challenge.
    pub(crate) fn approve(
      &self,
      node: &str,
      challenge: &str,
      ttl_secs: u64,
      label: Option<String>,
      read_only: bool,
      approved_by: &str,
    ) -> crate::Result<Option<WebSessionInfo>> {
      let now = Instant::now();
      let ttl = clamp_ttl(ttl_secs);
      let (token, id) = (random_hex(32)?, random_hex(4)?);
      let mut g = self.lock();
      g.prune(now);
      let p = g
        .pending
        .iter_mut()
        .find(|p| p.challenge == challenge)
        .ok_or_else(|| no_login(challenge))?;
      if !matches!(p.status, Status::Pending) {
        return Err(Error::Config(
          "this browser's sign-in was answered already".into(),
        ));
      }
      let Some(ttl) = ttl else {
        p.status = Status::Denied;
        p.notify.notify_waiters();
        return Ok(None);
      };
      p.status = Status::Approved {
        token: token.clone(),
        ttl_secs: ttl,
      };
      p.expires_at = p.expires_at.max(now + COLLECT);
      p.notify.notify_waiters();
      let label = label
        .map(|l| clean(&l, 80))
        .filter(|l| !l.is_empty())
        .unwrap_or_else(|| p.user_agent.clone());
      let host = p.host.clone();
      let created = jiff::Timestamp::now();
      let session = Session {
        id: format!("rs-{id}"),
        token,
        host,
        label,
        approved_by: clean(approved_by, 80),
        created_at: created,
        expires_at: created
          .checked_add(jiff::SignedDuration::from_secs(ttl as i64))
          .unwrap_or(created),
        expires_instant: now + Duration::from_secs(ttl),
        read_only,
        revoked_tx: watch::channel(false).0,
      };
      let info = session.info(node);
      while g.sessions.len() >= MAX_SESSIONS {
        let old = g.sessions.remove(0);
        old.revoke();
      }
      g.sessions.push(session);
      Ok(Some(info))
    }

    /// Waits up to `limit` for the login with this challenge to be
    /// answered, for the page holding `claim`. An answer is taken once.
    pub(crate) async fn wait(&self, challenge: &str, claim: &str, limit: Duration) -> Waited {
      let deadline = tokio::time::Instant::now() + limit;
      loop {
        let (notify, expires) = match self.answered(challenge, claim) {
          Ok(w) => return w,
          Err(waiting) => waiting,
        };
        if tokio::time::Instant::now() >= deadline {
          return Waited::Pending;
        }
        let notified = notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        // Looked at again once listening: an answer in between is seen.
        if let Ok(w) = self.answered(challenge, claim) {
          return w;
        }
        let until = deadline.min(tokio::time::Instant::from_std(expires));
        let _ = tokio::time::timeout_at(until, notified).await;
      }
    }

    /// The login's answer, taken (once); or what to wait on.
    fn answered(
      &self,
      challenge: &str,
      claim: &str,
    ) -> std::result::Result<Waited, (Arc<Notify>, Instant)> {
      let now = Instant::now();
      let mut g = self.lock();
      let Some(i) = g.pending.iter().position(|p| p.challenge == challenge) else {
        return Ok(Waited::Expired);
      };
      if !same_secret(&g.pending[i].claim, claim) {
        return Ok(Waited::Forbidden);
      }
      match g.pending[i].status {
        Status::Approved { .. } => match g.pending.remove(i).status {
          Status::Approved { token, ttl_secs } => Ok(Waited::Approved { token, ttl_secs }),
          _ => Ok(Waited::Expired),
        },
        Status::Denied => {
          g.pending.remove(i);
          Ok(Waited::Denied)
        }
        Status::Pending if g.pending[i].expires_at <= now => {
          g.pending.remove(i);
          Ok(Waited::Expired)
        }
        Status::Pending => Err((g.pending[i].notify.clone(), g.pending[i].expires_at)),
      }
    }

    /// The live session this token is, if any.
    pub(crate) fn session(&self, token: &str) -> Option<Current> {
      let mut g = self.lock();
      g.prune(Instant::now());
      // Every session compared, so the time says nothing of which.
      let mut found = None;
      for (i, s) in g.sessions.iter().enumerate() {
        if same_secret(&s.token, token) {
          found = Some(i);
        }
      }
      let s = &g.sessions[found?];
      Some(Current {
        id: s.id.clone(),
        label: s.label.clone(),
        expires_at: s.expires_at,
        read_only: s.read_only,
        token: s.token.clone(),
        revoke: s.revoked_tx.subscribe(),
        expires_instant: s.expires_instant,
      })
    }

    /// The live sessions.
    pub(crate) fn sessions(&self, node: &str) -> Vec<WebSessionInfo> {
      let mut g = self.lock();
      g.prune(Instant::now());
      g.sessions.iter().map(|s| s.info(node)).collect()
    }

    /// Revokes the session with this ID, or every one (`None`): how many.
    pub(crate) fn revoke(&self, id: Option<&str>) -> u32 {
      let mut g = self.lock();
      let mut n = 0;
      g.sessions.retain(|s| {
        let hit = id.is_none_or(|id| s.id == id);
        if hit {
          s.revoke();
          n += 1;
        }
        !hit
      });
      n
    }

    /// Revokes the session this token is (a browser signing out).
    pub(crate) fn revoke_token(&self, token: &str) -> bool {
      let mut g = self.lock();
      let before = g.sessions.len();
      g.sessions.retain(|s| {
        let hit = same_secret(&s.token, token);
        if hit {
          s.revoke();
        }
        !hit
      });
      g.sessions.len() != before
    }
  }

  fn no_login(challenge: &str) -> Error {
    let short: String = challenge.chars().take(8).collect();
    Error::Config(format!(
      "no browser waits to sign in with {short}… (expired, or answered already)"
    ))
  }

  /// `text` without control characters, at most `max` characters.
  fn clean(text: &str, max: usize) -> String {
    text
      .chars()
      .filter(|c| !c.is_control())
      .take(max)
      .collect::<String>()
      .trim()
      .to_owned()
  }

  /// A short description of a browser from its `User-Agent`: "Chrome on
  /// macOS".
  pub(crate) fn user_agent_summary(ua: Option<&str>) -> String {
    let Some(ua) = ua.map(str::trim).filter(|u| !u.is_empty()) else {
      return "Unknown browser".into();
    };
    let browser = if ua.contains("Edg/") || ua.contains("EdgiOS/") || ua.contains("EdgA/") {
      Some("Edge")
    } else if ua.contains("OPR/") || ua.contains("Opera") {
      Some("Opera")
    } else if ua.contains("Firefox/") || ua.contains("FxiOS/") {
      Some("Firefox")
    } else if ua.contains("Chrome/") || ua.contains("CriOS/") || ua.contains("Chromium/") {
      Some("Chrome")
    } else if ua.contains("Safari/") || ua.contains("AppleWebKit/") {
      Some("Safari")
    } else {
      None
    };
    let os = if ua.contains("iPhone") {
      Some("iOS")
    } else if ua.contains("iPad") {
      Some("iPadOS")
    } else if ua.contains("Android") {
      Some("Android")
    } else if ua.contains("CrOS") {
      Some("ChromeOS")
    } else if ua.contains("Mac OS X") || ua.contains("Macintosh") {
      Some("macOS")
    } else if ua.contains("Windows") {
      Some("Windows")
    } else if ua.contains("Linux") {
      Some("Linux")
    } else {
      None
    };
    match (browser, os) {
      (Some(b), Some(o)) => format!("{b} on {o}"),
      (Some(b), None) => b.to_owned(),
      (None, Some(o)) => format!("A browser on {o}"),
      (None, None) => {
        let c = clean(ua, 80);
        if c.is_empty() {
          "Unknown browser".into()
        } else {
          c
        }
      }
    }
  }

  /// The browser's address as the proxy says it (`CF-Connecting-IP`, or
  /// the first hop of `X-Forwarded-For`): informative only.
  pub(crate) fn peer_ip(cf: Option<&str>, xff: Option<&str>) -> Option<String> {
    let raw = cf.or_else(|| xff.and_then(|x| x.split(',').next()))?;
    let ip: String = raw
      .trim()
      .chars()
      .filter(|c| c.is_ascii_hexdigit() || *c == '.' || *c == ':')
      .take(64)
      .collect();
    (!ip.is_empty()).then_some(ip)
  }

  /// A cookie's value in a `Cookie` header.
  pub(crate) fn cookie<'a>(header: Option<&'a str>, name: &str) -> Option<&'a str> {
    header?
      .split(';')
      .filter_map(|kv| kv.trim().split_once('='))
      .find(|(k, _)| *k == name)
      .map(|(_, v)| v.trim())
  }

  /// Whether a request's `Host` is the remote host.
  pub(crate) fn host_matches(remote: &str, host: &str) -> bool {
    host == remote || (!remote.contains(':') && host == format!("{remote}:443"))
  }

  /// The QR code of `text`, as an SVG: a 4-module quiet zone, white
  /// behind, one path of the dark modules.
  pub(crate) fn qr_svg(text: &str) -> crate::Result<String> {
    use qrcode::{Color, EcLevel, QrCode};
    let code = QrCode::with_error_correction_level(text.as_bytes(), EcLevel::M)
      .map_err(|e| Error::Config(format!("the login's QR code: {e}")))?;
    let w = code.width();
    let colors = code.to_colors();
    let size = w + 8;
    let mut path = String::new();
    for y in 0..w {
      let mut x = 0;
      while x < w {
        if colors[y * w + x] == Color::Dark {
          let start = x;
          while x < w && colors[y * w + x] == Color::Dark {
            x += 1;
          }
          path.push_str(&format!(
            "M{} {}h{}v1h-{}z",
            start + 4,
            y + 4,
            x - start,
            x - start
          ));
        } else {
          x += 1;
        }
      }
    }
    Ok(format!(
      "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 {size} {size}\" \
       shape-rendering=\"crispEdges\" role=\"img\" aria-label=\"QR code to sign in\">\
       <rect width=\"{size}\" height=\"{size}\" fill=\"#fff\"/>\
       <path fill=\"#000\" d=\"{path}\"/></svg>"
    ))
  }

  fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
      .replace('<', "&lt;")
      .replace('>', "&gt;")
      .replace('"', "&quot;")
      .replace('\'', "&#39;")
  }

  const LOGIN_CSP: &str = "default-src 'none'; style-src 'unsafe-inline'; \
    script-src 'unsafe-inline'; connect-src 'self'; frame-ancestors 'none'; \
    base-uri 'none'; form-action 'none'";

  /// A plain refusal, never kept.
  pub(crate) fn unauthorized() -> Response {
    Response::text(401, "sign in first").header("Cache-Control", "no-store")
  }

  /// The login page: a new login for this browser, its QR code, and the
  /// claim as a cookie only this page's poll sends.
  pub(crate) fn login_page(
    auth: &RemoteAuth,
    node: &str,
    host: &str,
    user_agent: Option<&str>,
    peer_ip: Option<String>,
  ) -> Response {
    let login = match auth.begin(host, &user_agent_summary(user_agent), peer_ip) {
      Ok(l) => l,
      Err(e) => return Response::text(500, e.to_string()),
    };
    let url = login_url(node, &login.challenge, host);
    let qr = match qr_svg(&url) {
      Ok(q) => q,
      Err(e) => return Response::text(500, e.to_string()),
    };
    let html = LOGIN_PAGE
      .replace("__NODE__", &esc(node))
      .replace("__QR__", &qr)
      .replace("__CHALLENGE__", &login.challenge)
      .replace("__TTL__", &LOGIN_TTL_SECS.to_string());
    Response::new(200, "text/html; charset=utf-8", html)
      .header("Cache-Control", "no-store")
      .header("Content-Security-Policy", LOGIN_CSP)
      .header("Referrer-Policy", "no-referrer")
      .header(
        "Set-Cookie",
        format!(
          "{LOGIN_COOKIE}={}; Path=/_stitch/login; HttpOnly; Secure; SameSite=Strict; \
           Max-Age={LOGIN_TTL_SECS}",
          login.claim
        ),
      )
  }

  /// `GET /_stitch/login/wait?c=<challenge>`: the login page's poll.
  pub(crate) async fn wait(auth: &RemoteAuth, query: &str, cookies: Option<&str>) -> Response {
    let challenge = url::form_urlencoded::parse(query.as_bytes())
      .find(|(k, _)| k == "c")
      .map(|(_, v)| v.into_owned())
      .unwrap_or_default();
    let Some(claim) = cookie(cookies, LOGIN_COOKIE) else {
      return Response::text(403, "not this browser's sign-in").header("Cache-Control", "no-store");
    };
    if !good_challenge(&challenge) {
      return Response::text(403, "not this browser's sign-in").header("Cache-Control", "no-store");
    }
    let status = |s: &str| Response::json(&serde_json::json!({ "status": s }));
    match auth.wait(&challenge, claim, WAIT).await {
      Waited::Forbidden => {
        Response::text(403, "not this browser's sign-in").header("Cache-Control", "no-store")
      }
      Waited::Pending => status("pending"),
      Waited::Denied => status("denied").header("Set-Cookie", clear_login()),
      Waited::Expired => status("expired").header("Set-Cookie", clear_login()),
      Waited::Approved { token, ttl_secs } => status("approved")
        .header("Set-Cookie", session_cookie(&token, ttl_secs))
        .header("Set-Cookie", clear_login()),
    }
  }

  fn clear_login() -> String {
    format!("{LOGIN_COOKIE}=; Path=/_stitch/login; HttpOnly; Secure; SameSite=Strict; Max-Age=0")
  }

  /// The session's cookie: this host's alone (no `Domain`).
  pub(crate) fn session_cookie(token: &str, ttl_secs: u64) -> String {
    format!("{SESSION_COOKIE}={token}; Path=/; HttpOnly; Secure; SameSite=Lax; Max-Age={ttl_secs}")
  }

  pub(crate) fn clear_session() -> String {
    format!("{SESSION_COOKIE}=; Path=/; HttpOnly; Secure; SameSite=Lax; Max-Age=0")
  }

  /// `GET /_stitch/session`, for a remote browser signed in.
  pub(crate) fn session_info(c: &Current) -> Response {
    Response::json(&serde_json::json!({
      "remote": true,
      "id": c.id,
      "label": c.label,
      "expires_at": c.expires_at.to_string(),
      "read_only": c.read_only,
    }))
  }

  /// `POST /_stitch/logout`: from the page itself, its session revoked.
  pub(crate) fn logout(
    auth: &RemoteAuth,
    c: &Current,
    method: &str,
    expected_origin: &str,
    origin: Option<&str>,
    site: Option<&str>,
  ) -> Response {
    if method != "POST" {
      return Response::text(405, "POST /_stitch/logout");
    }
    if origin != Some(expected_origin) || site != Some("same-origin") {
      return Response::text(403, "not from this app");
    }
    auth.revoke_token(&c.token);
    Response::json(&serde_json::json!({"ok": true})).header("Set-Cookie", clear_session())
  }

  const LOGIN_PAGE: &str = r##"<!doctype html>
<html lang="en"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<meta name="color-scheme" content="dark">
<title>Sign in · Stitch</title>
<style>
*{box-sizing:border-box}
html,body{margin:0;height:100%;background:#0e0f12;color:#e8e8ea;font:15px/1.45 -apple-system,BlinkMacSystemFont,"Segoe UI",Roboto,Helvetica,Arial,sans-serif}
main{min-height:100%;display:flex;align-items:center;justify-content:center;padding:24px}
.box{width:100%;max-width:380px;text-align:center}
h1{font-size:22px;font-weight:600;margin:0 0 4px}
.node{color:#9a9ca5;margin:0 0 22px;word-break:break-all}
.card{background:#fff;border-radius:16px;padding:14px;margin:0 auto;width:min(300px,78vw);box-shadow:0 8px 30px rgba(0,0,0,.4)}
.card svg{display:block;width:100%;height:auto}
.card.dim svg{opacity:.12}
p.hint{margin:20px 0 6px;color:#c9cad1}
.timer{color:#9a9ca5;font-variant-numeric:tabular-nums;margin:0 0 18px}
.state{min-height:22px;margin:0 0 14px;color:#f0b36b}
button{background:#2a2c33;color:#e8e8ea;border:1px solid #3a3d46;border-radius:10px;padding:9px 18px;font:inherit;cursor:pointer}
button:hover{background:#33363e}
</style></head>
<body><main><div class="box">
<h1>Stitch</h1>
<p class="node">__NODE__</p>
<div class="card" id="card">__QR__</div>
<p class="hint">Scan with your phone's Camera or the Stitch app to sign in</p>
<p class="timer" id="timer"></p>
<p class="state" id="state" role="status"></p>
<button id="refresh" type="button">Refresh</button>
</div></main>
<script>
(function(){
  var c = "__CHALLENGE__", left = __TTL__, done = false;
  var timer = document.getElementById("timer"), state = document.getElementById("state");
  var card = document.getElementById("card");
  document.getElementById("refresh").onclick = function(){ location.reload(); };
  function fmt(s){ var m = Math.floor(s/60), r = s%60; return m + ":" + (r < 10 ? "0" : "") + r; }
  function end(msg){ done = true; card.className = "card dim"; state.textContent = msg; timer.textContent = ""; }
  function tick(){
    if (done) return;
    if (left <= 0) { end("This code expired. Refresh for a new one."); return; }
    timer.textContent = "Expires in " + fmt(left);
    left--;
  }
  tick(); var t = setInterval(function(){ tick(); if (done) clearInterval(t); }, 1000);
  function sleep(ms){ return new Promise(function(r){ setTimeout(r, ms); }); }
  async function poll(){
    while (!done) {
      var r;
      try {
        r = await fetch("/_stitch/login/wait?c=" + c, {credentials: "same-origin", cache: "no-store"});
      } catch (e) { await sleep(2000); continue; }
      if (r.status === 403) { end("This sign-in was replaced (another tab?). Refresh to try again."); return; }
      if (!r.ok) { await sleep(2000); continue; }
      var j; try { j = await r.json(); } catch (e) { await sleep(2000); continue; }
      if (j.status === "approved") { done = true; state.textContent = "Signed in."; location.reload(); return; }
      if (j.status === "denied") { end("Sign-in denied."); return; }
      if (j.status === "expired") { end("This code expired. Refresh for a new one."); return; }
    }
  }
  poll();
})();
</script></body></html>
"##;
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn ttls_clamp_and_zero_denies() {
    assert_eq!(clamp_ttl(0), None);
    assert_eq!(clamp_ttl(1), Some(MIN_TTL_SECS));
    assert_eq!(clamp_ttl(3600), Some(3600));
    assert_eq!(clamp_ttl(u64::MAX), Some(MAX_TTL_SECS));
  }

  #[test]
  fn login_urls_round_trip() {
    let c = "0123456789abcdef0123456789abcdef";
    let u = login_url("my node", c, "stitch.example.com");
    assert_eq!(
      u,
      format!("stitch://web-login?node=my+node&c={c}&host=stitch.example.com")
    );
    assert_eq!(
      parse_login_url(&u),
      Some((
        "my node".into(),
        c.into(),
        Some("stitch.example.com".into())
      ))
    );
    assert_eq!(parse_login_url("https://web-login?node=a&c=x"), None);
    assert_eq!(parse_login_url("stitch://web-login?node=a&c=short"), None);
    assert_eq!(
      parse_login_url(&format!("stitch://web-login?c={c}")),
      None,
      "a node is needed"
    );
  }

  #[test]
  fn read_only_reads_only() {
    assert!(read_only_allows(&Request::Status));
    assert!(read_only_allows(&Request::Digest {
      thread: "t".into(),
      update: None
    }));
    assert!(!read_only_allows(&Request::Digest {
      thread: "t".into(),
      update: Some(true)
    }));
    assert!(read_only_allows(&Request::Schedule {
      input: r#"{"action":"list"}"#.into(),
      cwd: None
    }));
    assert!(!read_only_allows(&Request::Schedule {
      input: r#"{"action":"delete","schedule":"x"}"#.into(),
      cwd: None
    }));
    assert!(!read_only_allows(&Request::Interrupt));
    assert!(!read_only_allows(&Request::Cancel { thread: "t".into() }));
    assert!(!read_only_allows(&Request::WebSessionRevoke {
      node: "n".into(),
      id: None
    }));
    assert!(!remote_allows(&Request::WebLoginApprove {
      node: "n".into(),
      challenge: "c".into(),
      ttl_secs: 60,
      label: None,
      read_only: false
    }));
  }

  #[cfg(not(mobile))]
  #[test]
  fn user_agents_are_summed_up() {
    let mac = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like \
               Gecko) Chrome/131.0.0.0 Safari/537.36";
    assert_eq!(user_agent_summary(Some(mac)), "Chrome on macOS");
    let iphone = "Mozilla/5.0 (iPhone; CPU iPhone OS 18_1 like Mac OS X) AppleWebKit/605.1.15 \
                  (KHTML, like Gecko) Version/18.1 Mobile/15E148 Safari/604.1";
    assert_eq!(user_agent_summary(Some(iphone)), "Safari on iOS");
    let ff = "Mozilla/5.0 (X11; Linux x86_64; rv:133.0) Gecko/20100101 Firefox/133.0";
    assert_eq!(user_agent_summary(Some(ff)), "Firefox on Linux");
    assert_eq!(user_agent_summary(None), "Unknown browser");
    let odd = format!("curl\u{7}/8 {}", "x".repeat(200));
    let s = user_agent_summary(Some(&odd));
    assert!(s.len() <= 80 && !s.chars().any(char::is_control), "{s}");
    assert_eq!(
      peer_ip(None, Some("203.0.113.9, 10.0.0.1")).as_deref(),
      Some("203.0.113.9")
    );
    assert_eq!(peer_ip(Some("<script>"), None).as_deref(), Some("c"));
    assert_eq!(peer_ip(None, None), None);
  }

  #[cfg(not(mobile))]
  #[test]
  fn the_qr_code_is_an_svg_of_the_url() {
    let svg =
      qr_svg("stitch://web-login?node=n&c=0123456789abcdef0123456789abcdef&host=h").unwrap();
    assert!(svg.starts_with("<svg"));
    assert!(svg.contains("viewBox=\"0 0 "));
    assert_eq!(svg.matches("<path").count(), 1);
    assert!(svg.contains("fill=\"#fff\""));
  }

  #[cfg(not(mobile))]
  #[tokio::test]
  async fn a_login_is_answered_once_to_its_claim() {
    let auth = RemoteAuth::default();
    let l = auth
      .begin("h.example.com", "Chrome on macOS", None)
      .unwrap();
    assert!(good_challenge(&l.challenge) && l.claim.len() == 32);
    let p = auth.inspect("n", &l.challenge).unwrap();
    assert_eq!(p.user_agent, "Chrome on macOS");
    assert!(p.expires_in_secs <= LOGIN_TTL_SECS && p.expires_in_secs > 170);
    // Not the claim: refused.
    assert_eq!(
      auth
        .wait(&l.challenge, "nope", Duration::from_millis(10))
        .await,
      Waited::Forbidden
    );
    assert_eq!(
      auth
        .wait(&l.challenge, &l.claim, Duration::from_millis(10))
        .await,
      Waited::Pending
    );
    let info = auth
      .approve("n", &l.challenge, 30, None, true, "phone")
      .unwrap()
      .unwrap();
    assert!(info.id.starts_with("rs-") && info.id.len() == 11);
    assert!(info.read_only);
    assert_eq!(info.label, "Chrome on macOS");
    // Answered once.
    assert!(
      auth
        .approve("n", &l.challenge, 30, None, true, "phone")
        .is_err()
    );
    let Waited::Approved { token, ttl_secs } = auth
      .wait(&l.challenge, &l.claim, Duration::from_secs(1))
      .await
    else {
      panic!("approved")
    };
    assert_eq!(ttl_secs, MIN_TTL_SECS);
    assert_eq!(token.len(), 64);
    assert_eq!(
      auth
        .wait(&l.challenge, &l.claim, Duration::from_millis(10))
        .await,
      Waited::Expired,
      "taken once"
    );
    let c = auth.session(&token).unwrap();
    assert_eq!(c.id, info.id);
    assert!(auth.session(&"0".repeat(64)).is_none());
    assert_eq!(auth.sessions("n").len(), 1);
    let mut g = c.guard();
    assert_eq!(auth.revoke(Some(&info.id)), 1);
    tokio::time::timeout(Duration::from_secs(1), g.ended())
      .await
      .expect("revoked");
    assert!(auth.session(&token).is_none());
  }

  #[cfg(not(mobile))]
  #[tokio::test]
  async fn a_waiting_poll_hears_a_denial_at_once() {
    let auth = Arc::new(RemoteAuth::default());
    let l = auth.begin("h", "x", None).unwrap();
    let (a, c, k) = (auth.clone(), l.challenge.clone(), l.claim.clone());
    let waiting = tokio::spawn(async move { a.wait(&c, &k, Duration::from_secs(20)).await });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
      auth
        .approve("n", &l.challenge, 0, None, false, "p")
        .unwrap(),
      None
    );
    let w = tokio::time::timeout(Duration::from_secs(2), waiting)
      .await
      .unwrap()
      .unwrap();
    assert_eq!(w, Waited::Denied);
    assert!(auth.sessions("n").is_empty());
  }

  #[cfg(not(mobile))]
  #[test]
  fn logins_and_sessions_are_bounded() {
    let auth = RemoteAuth::default();
    let first = auth.begin("h", "x", None).unwrap();
    let mut last = None;
    for _ in 0..40 {
      last = Some(auth.begin("h", "x", None).unwrap());
    }
    assert!(
      auth.inspect("n", &first.challenge).is_err(),
      "the oldest went"
    );
    let last = last.unwrap();
    assert!(auth.inspect("n", &last.challenge).is_ok());
    for _ in 0..70 {
      let l = auth.begin("h", "x", None).unwrap();
      auth
        .approve("n", &l.challenge, 60, None, false, "p")
        .unwrap();
    }
    assert_eq!(auth.sessions("n").len(), 64);
  }
}
