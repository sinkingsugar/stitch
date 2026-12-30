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
/// How long a question to another node waits for its answer, in all.
const PEER_TIMEOUT: Duration = Duration::from_secs(12);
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
/// that writes, runs, answers or attaches is refused. Every variant is
/// named, so a new request needs a decision here.
pub fn read_only_allows(r: &Request) -> bool {
  match r {
    Request::Hello { .. }
    | Request::Status
    | Request::Threads { .. }
    | Request::Transcript { .. }
    | Request::InFlight { .. }
    | Request::Models { .. }
    | Request::Runners
    | Request::RunsOn { .. }
    | Request::SearchWords { .. }
    | Request::Search { .. }
    | Request::Live { .. }
    | Request::Artefacts { .. }
    | Request::Touched { .. }
    | Request::Jobs
    | Request::Apps
    | Request::RoomInfo { .. }
    | Request::EventStatus { .. }
    | Request::ScreenTargets { .. }
    | Request::ScreenHandoffs
    | Request::MemoryNotes
    | Request::MemoryRecall { .. }
    | Request::MemoryGists { .. }
    | Request::MemoryShow { .. }
    | Request::Memory { .. }
    | Request::GuestStatus
    | Request::GuestInfo => true,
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
    // A thread's model may be written as it is resolved: not a pure read.
    Request::EffectiveModel { .. }
    // The client's and the dashboard's addresses, and app threads: never
    // to a remote browser.
    | Request::Client
    | Request::Dashboard
    // The node's identity (made on first use) and its peers: the CLI's.
    | Request::Trust { .. }
    // Starts the node's MCP servers.
    | Request::McpCheck { .. }
    | Request::OpenInBrowser { .. }
    | Request::AppThreads { .. }
    | Request::WebSessions { .. }
    | Request::Chat { .. }
    | Request::Yolo { .. }
    | Request::Sync { .. }
    | Request::FetchBlobs { .. }
    | Request::FolderSync { .. }
    | Request::Transfer { .. }
    | Request::ProjectFetch { .. }
    | Request::ProjectCloneQuestion { .. }
    | Request::ProjectClone { .. }
    | Request::ProjectSwitch { .. }
    | Request::ProjectDiscard { .. }
    | Request::ProjectCommit { .. }
    | Request::RegisterDevice { .. }
    | Request::RegisterVoip { .. }
    | Request::RingOutcome { .. }
    | Request::ApnsTest
    | Request::Notify { .. }
    | Request::Issue { .. }
    | Request::Invite { .. }
    | Request::FleetInvite { .. }
    | Request::Restart { .. }
    | Request::MemoryAudit
    | Request::MemoryForget { .. }
    | Request::MemoryPenalize { .. }
    | Request::GuestRemove
    | Request::GuestReset { .. }
    | Request::GuestSet { .. }
    | Request::GuestInstall
    | Request::Guest { .. }
    | Request::Remember { .. }
    | Request::Stop
    | Request::Detach { .. }
    | Request::Send { .. }
    | Request::Scope { .. }
    | Request::Answer { .. }
    | Request::Fork { .. }
    | Request::Rename { .. }
    | Request::Pin { .. }
    | Request::SetExpiry { .. }
    | Request::SetAvailability { .. }
    | Request::Press { .. }
    | Request::Read { .. }
    | Request::ReadAll { .. }
    | Request::Opened { .. }
    | Request::LooseEndsAuto { .. }
    | Request::ReadOnly { .. }
    | Request::Quote { .. }
    | Request::Split { .. }
    | Request::Rebind { .. }
    | Request::DeleteThreads { .. }
    | Request::Rewind { .. }
    | Request::Cancel { .. }
    | Request::Interject { .. }
    | Request::Retract { .. }
    | Request::Interrupt
    | Request::ShellAttach { .. }
    | Request::ShellInput(_)
    | Request::StopJob { .. }
    | Request::Approval { .. }
    | Request::AppOpen { .. }
    | Request::AppPin { .. }
    | Request::AppUnpin { .. }
    | Request::AppLive { .. }
    | Request::AppContainer { .. }
    | Request::AppServices { .. }
    | Request::AppStorage { .. }
    | Request::Resume { .. }
    | Request::Suspend
    | Request::BrowserLink { .. }
    | Request::BrowserMsg(_)
    | Request::BrowserCall { .. }
    | Request::BrowserProfiles { .. }
    | Request::Secret { .. }
    | Request::Gmail { .. }
    | Request::Ssh { .. }
    | Request::RunOn { .. }
    | Request::ModelSettings { .. }
    | Request::Decide { .. }
    | Request::AppExport { .. }
    | Request::AppPublish { .. }
    | Request::RoomCreate { .. }
    | Request::RoomUpdate { .. }
    | Request::Event { .. }
    | Request::Storage { .. }
    | Request::Events { .. }
    | Request::Share { .. }
    | Request::Import { .. }
    | Request::Space { .. }
    | Request::SyncRepo { .. }
    | Request::ScreenAttach { .. }
    | Request::ScreenInput(_)
    | Request::ScreenHandBack { .. }
    | Request::ScreenSelect { .. }
    | Request::ScreenTune { .. }
    | Request::ScreenDetach
    | Request::WebLoginInspect { .. }
    | Request::WebLoginApprove { .. }
    | Request::WebRelayConnect { .. }
    | Request::WebSessionRevoke { .. } => false,
  }
}

/// Whether a remote browser may make this request at all, read-only or
/// not: never what changes who or what is trusted (pairing, secrets, SSH,
/// signing browsers in or out, the approval mode, the node's lifecycle),
/// what hands out local addresses with the node's token (the client, the
/// dashboard, apps), the node's own browser, or bundles in and out. The
/// user's conversations (chat, approvals, cancel, fork, run on) stay.
pub fn remote_allows(r: &Request) -> bool {
  !matches!(
    r,
    Request::Invite { .. }
      | Request::FleetInvite { .. }
      | Request::Secret { .. }
      | Request::Gmail { .. }
      | Request::Ssh { .. }
      | Request::WebLoginInspect { .. }
      | Request::WebLoginApprove { .. }
      | Request::WebRelayConnect { .. }
      | Request::WebSessions { .. }
      | Request::WebSessionRevoke { .. }
      | Request::Client
      | Request::Dashboard
      | Request::AppOpen { .. }
      | Request::AppPin { .. }
      | Request::AppUnpin { .. }
      | Request::AppThreads { .. }
      | Request::AppLive { .. }
      | Request::AppContainer { .. }
      | Request::AppServices { .. }
      | Request::AppExport { .. }
      | Request::AppPublish { .. }
      | Request::BrowserLink { .. }
      | Request::BrowserMsg(_)
      | Request::BrowserCall { .. }
      | Request::BrowserProfiles { .. }
      | Request::Share { .. }
      | Request::Import { .. }
      | Request::Space { .. }
      | Request::Transfer { .. }
      | Request::Yolo { .. }
      | Request::Restart { .. }
      | Request::Stop
      | Request::RegisterDevice { .. }
      | Request::RegisterVoip { .. }
      | Request::GuestInstall
      | Request::GuestRemove
      | Request::GuestReset { .. }
      | Request::GuestSet { .. }
      | Request::ModelSettings { .. }
      | Request::Issue { .. }
      // The node's identity (made on first use) and its peers, and its
      // MCP servers started: a terminal's, not a remote browser's.
      | Request::Trust { .. }
      | Request::McpCheck { .. }
      // The node's own machine's browser.
      | Request::OpenInBrowser { .. }
  ) && !matches!(r, Request::Mode { mode: Some(_), .. })
}

/// Whether every attachment is a blob the browser uploaded
/// (`blake3:<hex>`, with an optional `#name`): never a path, which the
/// node would read from its own disk.
pub fn blob_attachments_only(r: &Request) -> bool {
  let attachments = match r {
    Request::Chat { attachments, .. } | Request::Interject { attachments, .. } => attachments,
    _ => return true,
  };
  attachments.iter().all(|a| {
    let hash = a.split_once('#').map_or(a.as_str(), |(h, _)| h);
    hash.starts_with("blake3:") && hash.parse::<stitch_records::BlobHash>().is_ok()
  })
}

/// What a remote browser's request is refused with, if it is.
pub fn remote_refusal(r: &Request, read_only: bool) -> Option<&'static str> {
  if !remote_allows(r) {
    Some(REMOTE_REFUSED)
  } else if !blob_attachments_only(r) {
    Some(REMOTE_ATTACHMENTS)
  } else if read_only && !read_only_allows(r) {
    Some(READ_ONLY)
  } else {
    None
  }
}

/// Why a remote browser is refused an attachment that is not a blob.
pub const REMOTE_ATTACHMENTS: &str =
  "a remote browser attaches only files it uploaded (blake3:…), never a path on the node";

/// Why a remote browser is refused an administrative request.
pub const REMOTE_REFUSED: &str = "not from a remote browser: pairing, secrets, sign-ins, apps and the node's settings are \
   for the user's own devices";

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
  // `ask_within` bounds the connection only: the whole question, here.
  match tokio::time::timeout(PEER_TIMEOUT, crate::elsewhere::ask_peer(s, node, &q)).await {
    Ok(r) => r.map_err(Error::Config),
    Err(_) => Err(Error::Config(format!("{node} did not answer in time"))),
  }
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
  use std::sync::atomic::{AtomicUsize, Ordering};
  use std::sync::{Arc, Mutex};
  use std::time::{Duration, Instant};

  use tokio::sync::{Notify, watch};

  use super::*;
  use crate::apps::serve::Response;

  /// Most logins waiting, and most sessions, kept at once. A full table of
  /// logins refuses new ones (429) rather than evict a live one.
  const MAX_PENDING: usize = 32;
  const MAX_SESSIONS: usize = 64;
  /// Polls waiting at once: on one login, and in all.
  const MAX_WAITERS_PER_LOGIN: usize = 2;
  const MAX_WAITERS: usize = 64;
  /// New logins: a burst, then this many a minute.
  const LOGIN_BURST: f64 = 10.0;
  const LOGINS_PER_MINUTE: f64 = 20.0;
  /// The cookies: the login page's claim, and the session (`__Host-`:
  /// `Secure`, `Path=/`, no `Domain`, so this host's alone).
  pub(crate) const LOGIN_COOKIE: &str = "__Host-stitch_login";
  pub(crate) const SESSION_COOKIE: &str = "__Host-stitch_remote";
  /// The paths of the remote side.
  pub(crate) const LOGIN_PATH: &str = "/_stitch/login";
  pub(crate) const WAIT_PATH: &str = "/_stitch/login/wait";
  pub(crate) const SESSION_PATH: &str = "/_stitch/session";
  pub(crate) const LOGOUT_PATH: &str = "/_stitch/logout";
  /// How long a login page's poll waits at most.
  pub(crate) const WAIT: Duration = Duration::from_secs(25);
  /// What an approved login keeps for its browser to collect it, at least.
  const COLLECT: Duration = Duration::from_secs(30);
  /// How often a session's socket looks at the wall clock (a machine that
  /// slept: `Instant` does not count the sleep everywhere).
  const WALL_CHECK: Duration = Duration::from_secs(30);

  /// What a remote session's WebSocket watches: a revocation, its end, and
  /// whether it may only read.
  #[derive(Clone)]
  pub(crate) struct RemoteGuard {
    pub revoke: watch::Receiver<bool>,
    pub expires_at: Instant,
    pub expires_wall: jiff::Timestamp,
    pub read_only: bool,
  }

  impl RemoteGuard {
    fn over(&self) -> bool {
      *self.revoke.borrow()
        || Instant::now() >= self.expires_at
        || jiff::Timestamp::now() >= self.expires_wall
    }

    /// Resolves when the session is revoked (or dropped) or ends, by the
    /// monotonic clock or the wall clock.
    pub(crate) async fn ended(&mut self) {
      if self.over() {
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
          _ = tokio::time::sleep(WALL_CHECK) => {
            if self.over() {
              return;
            }
          }
        }
      }
    }
  }

  /// A login approved, its session made when the browser collects it.
  struct Approved {
    id: String,
    /// The session's end, fixed when approved: collected later, it ends
    /// no later than what the approver was shown.
    expires_at: jiff::Timestamp,
    expires_instant: Instant,
    label: String,
    approved_by: String,
    read_only: bool,
  }

  enum Status {
    Pending,
    Approved(Approved),
    Denied,
  }

  struct Pending {
    challenge: String,
    claim: String,
    host: String,
    user_agent: String,
    peer_ip: Option<String>,
    expires_at: Instant,
    status: Status,
    notify: Arc<Notify>,
    /// Polls waiting on it now.
    waiters: usize,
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

    fn live(&self, now: Instant, wall: jiff::Timestamp) -> bool {
      self.expires_instant > now && self.expires_at > wall && !*self.revoked_tx.borrow()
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
      // An approved login has `COLLECT` more to be collected, then goes
      // with what it approved (no session was made).
      self.pending.retain(|p| p.expires_at > now);
      let wall = jiff::Timestamp::now();
      self.sessions.retain(|s| {
        let live = s.live(now, wall);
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
    /// Polls waiting, in all.
    waiting: AtomicUsize,
    /// New logins' token bucket: tokens and when it was filled (`None`:
    /// full).
    bucket: Mutex<Option<(f64, Instant)>>,
  }

  /// A relay session made and not yet in the table (`prepare_relay`).
  pub(crate) struct PreparedRelay {
    pub info: WebSessionInfo,
    session: Session,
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
    /// Too many polls waiting.
    Busy,
    /// No such login (answered, expired, or never): whose it was is not
    /// known, so the page's cookie is left alone.
    Gone,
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
        expires_wall: self.expires_at,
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

  /// A poll counted while it waits.
  struct Waiter<'a> {
    auth: &'a RemoteAuth,
    challenge: String,
  }

  impl Drop for Waiter<'_> {
    fn drop(&mut self) {
      self.auth.waiting.fetch_sub(1, Ordering::SeqCst);
      let mut g = self.auth.lock();
      if let Some(p) = g.pending.iter_mut().find(|p| p.challenge == self.challenge) {
        p.waiters = p.waiters.saturating_sub(1);
      }
    }
  }

  impl RemoteAuth {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
      self.inner.lock().expect("remote auth lock")
    }

    /// Whether one more login may be made now (a token bucket).
    pub(crate) fn admit(&self) -> bool {
      let now = Instant::now();
      let mut b = self.bucket.lock().expect("bucket lock");
      let (tokens, at) = b.unwrap_or((LOGIN_BURST, now));
      let tokens =
        (tokens + now.duration_since(at).as_secs_f64() * LOGINS_PER_MINUTE / 60.0).min(LOGIN_BURST);
      if tokens < 1.0 {
        *b = Some((tokens, now));
        return false;
      }
      *b = Some((tokens - 1.0, now));
      true
    }

    /// A new login for a browser at `host`; `None` while the table is
    /// full of live ones.
    pub(crate) fn begin(
      &self,
      host: &str,
      user_agent: &str,
      peer_ip: Option<String>,
    ) -> crate::Result<Option<NewLogin>> {
      let challenge = random_hex(16)?;
      let claim = random_hex(16)?;
      let now = Instant::now();
      let mut g = self.lock();
      g.prune(now);
      if g.pending.len() >= MAX_PENDING {
        return Ok(None);
      }
      g.pending.push(Pending {
        challenge: challenge.clone(),
        claim: claim.clone(),
        host: host.to_owned(),
        user_agent: user_agent.to_owned(),
        peer_ip,
        expires_at: now + Duration::from_secs(LOGIN_TTL_SECS),
        status: Status::Pending,
        notify: Arc::new(Notify::new()),
        waiters: 0,
      });
      Ok(Some(NewLogin { challenge, claim }))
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

    /// Approves (for `ttl_secs` clamped) or denies (`ttl_secs` 0) the
    /// login waiting with this challenge. The session is made when the
    /// browser collects it; what is answered is what it will be.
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
      let id = format!("rs-{}", random_hex(4)?);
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
      let label = label
        .map(|l| clean(&l, 80))
        .filter(|l| !l.is_empty())
        .unwrap_or_else(|| p.user_agent.clone());
      let approved_by = clean(approved_by, 80);
      let created = jiff::Timestamp::now();
      let expires_at = created
        .checked_add(jiff::SignedDuration::from_secs(ttl as i64))
        .unwrap_or(created);
      let info = WebSessionInfo {
        id: id.clone(),
        node: node.to_owned(),
        host: p.host.clone(),
        label: label.clone(),
        approved_by: approved_by.clone(),
        created_at: created.to_string(),
        expires_at: expires_at.to_string(),
        read_only,
      };
      p.status = Status::Approved(Approved {
        id,
        expires_at,
        expires_instant: now + Duration::from_secs(ttl),
        label,
        approved_by,
        read_only,
      });
      p.expires_at = p.expires_at.max(now + COLLECT);
      p.notify.notify_waiters();
      Ok(Some(info))
    }

    /// Waits up to `limit` for the login with this challenge to be
    /// answered, for the page holding `claim`. An approval is collected
    /// once: its session is made then, with `token`.
    pub(crate) async fn wait(
      &self,
      challenge: &str,
      claim: &str,
      token: &str,
      limit: Duration,
    ) -> Waited {
      // Counted first, refused past the bounds.
      {
        let mut g = self.lock();
        let Some(p) = g.pending.iter_mut().find(|p| p.challenge == challenge) else {
          return Waited::Gone;
        };
        if !same_secret(&p.claim, claim) {
          return Waited::Forbidden;
        }
        if p.waiters >= MAX_WAITERS_PER_LOGIN {
          return Waited::Busy;
        }
        if self.waiting.fetch_add(1, Ordering::SeqCst) >= MAX_WAITERS {
          self.waiting.fetch_sub(1, Ordering::SeqCst);
          return Waited::Busy;
        }
        p.waiters += 1;
      }
      let _counted = Waiter {
        auth: self,
        challenge: challenge.to_owned(),
      };
      let deadline = tokio::time::Instant::now() + limit;
      loop {
        let (notify, expires) = match self.answered(challenge, claim, token) {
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
        if let Ok(w) = self.answered(challenge, claim, token) {
          return w;
        }
        let until = deadline.min(tokio::time::Instant::from_std(expires));
        let _ = tokio::time::timeout_at(until, notified).await;
      }
    }

    /// The login's answer, taken (once), its session made; or what to wait
    /// on.
    fn answered(
      &self,
      challenge: &str,
      claim: &str,
      token: &str,
    ) -> std::result::Result<Waited, (Arc<Notify>, Instant)> {
      let now = Instant::now();
      let mut g = self.lock();
      let Some(i) = g.pending.iter().position(|p| p.challenge == challenge) else {
        return Ok(Waited::Gone);
      };
      if !same_secret(&g.pending[i].claim, claim) {
        return Ok(Waited::Forbidden);
      }
      if g.pending[i].expires_at <= now {
        g.pending.remove(i);
        return Ok(Waited::Expired);
      }
      match g.pending[i].status {
        Status::Pending => Err((g.pending[i].notify.clone(), g.pending[i].expires_at)),
        Status::Denied => {
          g.pending.remove(i);
          Ok(Waited::Denied)
        }
        Status::Approved(_) => {
          let p = g.pending.remove(i);
          let Status::Approved(a) = p.status else {
            return Ok(Waited::Expired);
          };
          // What is left of the time approved: the cookie lasts no longer.
          let left = a.expires_instant.saturating_duration_since(now).as_secs();
          if left == 0 || a.expires_at <= jiff::Timestamp::now() {
            return Ok(Waited::Expired);
          }
          let session = Session {
            id: a.id,
            token: token.to_owned(),
            host: p.host,
            label: a.label,
            approved_by: a.approved_by,
            created_at: jiff::Timestamp::now(),
            expires_at: a.expires_at,
            expires_instant: a.expires_instant,
            read_only: a.read_only,
            revoked_tx: watch::channel(false).0,
          };
          g.prune(now);
          while g.sessions.len() >= MAX_SESSIONS {
            let old = g.sessions.remove(0);
            old.revoke();
          }
          g.sessions.push(session);
          Ok(Waited::Approved {
            token: token.to_owned(),
            ttl_secs: left,
          })
        }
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

    /// Revokes the session with this ID, or every one (`None`), approvals
    /// not collected yet included: how many.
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
      for p in &mut g.pending {
        if let Status::Approved(a) = &p.status
          && id.is_none_or(|id| a.id == id)
        {
          p.status = Status::Denied;
          p.notify.notify_waiters();
          n += 1;
        }
      }
      n
    }

    /// A session for a browser through a web gateway at `host` (design
    /// §2.24, "Through a web gateway", `apps::relay`), prepared: its ID and
    /// what the approver will hear, nothing in the table yet. It goes in
    /// with `commit_relay`, once the browser confirmed the keys: a handshake
    /// that fails or is dropped leaves nothing behind. Its token is never
    /// handed out (the relay's keys are its credential), so no cookie can
    /// name it.
    pub(crate) fn prepare_relay(
      &self,
      node: &str,
      host: &str,
      ttl_secs: u64,
      label: Option<String>,
      read_only: bool,
      approved_by: &str,
    ) -> crate::Result<PreparedRelay> {
      let ttl = clamp_ttl(ttl_secs).ok_or_else(|| Error::Config("a session of no time".into()))?;
      let now = Instant::now();
      let created = jiff::Timestamp::now();
      let expires_at = created
        .checked_add(jiff::SignedDuration::from_secs(ttl as i64))
        .unwrap_or(created);
      let label = label
        .map(|l| clean(&l, 80))
        .filter(|l| !l.is_empty())
        .unwrap_or_else(|| clean(&format!("A browser through {host}"), 80));
      let session = Session {
        id: format!("rs-{}", random_hex(4)?),
        token: random_hex(32)?,
        host: clean(host, 260),
        label,
        approved_by: clean(approved_by, 80),
        created_at: created,
        expires_at,
        expires_instant: now + Duration::from_secs(ttl),
        read_only,
        revoked_tx: watch::channel(false).0,
      };
      Ok(PreparedRelay {
        info: session.info(node),
        session,
      })
    }

    /// Puts a prepared relay session in the table (the oldest out past
    /// `MAX_SESSIONS`), unless it ended meanwhile or its ID is taken: what
    /// its connection watches.
    pub(crate) fn commit_relay(&self, p: PreparedRelay) -> crate::Result<Current> {
      let now = Instant::now();
      let s = p.session;
      if !s.live(now, jiff::Timestamp::now()) {
        return Err(Error::Config("the session ended before it began".into()));
      }
      let current = Current {
        id: s.id.clone(),
        label: s.label.clone(),
        expires_at: s.expires_at,
        read_only: s.read_only,
        token: s.token.clone(),
        revoke: s.revoked_tx.subscribe(),
        expires_instant: s.expires_instant,
      };
      let mut g = self.lock();
      g.prune(now);
      if g.sessions.iter().any(|o| o.id == s.id) {
        return Err(Error::Config("a session of that ID is live already".into()));
      }
      while g.sessions.len() >= MAX_SESSIONS {
        let old = g.sessions.remove(0);
        old.revoke();
      }
      g.sessions.push(s);
      Ok(current)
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

  /// The browser's address as the proxy says it: `CF-Connecting-IP`, else
  /// the last (proxy-appended) hop of `X-Forwarded-For`; an IP address
  /// or nothing. Informative only.
  pub(crate) fn peer_ip(cf: Option<&str>, xff: Option<&str>) -> Option<String> {
    let ip = |s: &str| s.trim().parse::<std::net::IpAddr>().ok();
    cf.and_then(ip)
      .or_else(|| xff.and_then(|x| x.rsplit(',').next()).and_then(ip))
      .map(|a| a.to_string())
  }

  /// A cookie's value in a `Cookie` header: `Err` when it is there more
  /// than once (which one the browser meant cannot be told).
  pub(crate) fn cookie<'a>(
    header: Option<&'a str>,
    name: &str,
  ) -> std::result::Result<Option<&'a str>, ()> {
    let mut found = None;
    for (k, v) in header
      .unwrap_or("")
      .split(';')
      .filter_map(|kv| kv.trim().split_once('='))
    {
      if k == name {
        if found.is_some() {
          return Err(());
        }
        found = Some(v.trim());
      }
    }
    Ok(found)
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

  fn no_store(r: Response) -> Response {
    r.header("Cache-Control", "no-store")
  }

  /// A refusal for want of a session; a session cookie that came with it
  /// (revoked, expired) is cleared, with what the page kept.
  pub(crate) fn unauthorized(cookie_presented: bool) -> Response {
    let r = no_store(Response::text(401, "sign in first"));
    if cookie_presented {
      r.header("Set-Cookie", clear_session())
        .header("Clear-Site-Data", "\"cache\", \"storage\"")
    } else {
      r
    }
  }

  /// The login page: static, no state made. Its script asks for a login
  /// (`POST /_stitch/login`), so crawlers, link previews and prefetches
  /// make none.
  pub(crate) fn login_shell(node: &str) -> Response {
    no_store(Response::new(
      200,
      "text/html; charset=utf-8",
      LOGIN_PAGE.replace("__NODE__", &esc(node)),
    ))
    .header("Content-Security-Policy", LOGIN_CSP)
    .header("Referrer-Policy", "no-referrer")
  }

  /// `POST /_stitch/login`, from the login page itself: a new login, its
  /// QR code, and the claim as a cookie only this browser holds.
  #[allow(clippy::too_many_arguments)]
  pub(crate) fn login(
    auth: &RemoteAuth,
    node: &str,
    host: &str,
    method: &str,
    origin: Option<&str>,
    site: Option<&str>,
    user_agent: Option<&str>,
    peer_ip: Option<String>,
  ) -> Response {
    if method != "POST" {
      return no_store(Response::text(405, "POST /_stitch/login"));
    }
    if origin != Some(format!("https://{host}").as_str())
      || site.is_some_and(|f| f != "same-origin")
    {
      return no_store(Response::text(403, "not from this page"));
    }
    let busy = || {
      no_store(Response::text(
        429,
        "too many sign-ins waiting: try again in a minute",
      ))
      .header("Retry-After", "60")
    };
    if !auth.admit() {
      return busy();
    }
    let login = match auth.begin(host, &user_agent_summary(user_agent), peer_ip) {
      Ok(Some(l)) => l,
      Ok(None) => return busy(),
      Err(e) => return no_store(Response::text(500, e.to_string())),
    };
    let url = login_url(node, &login.challenge, host);
    let svg = match qr_svg(&url) {
      Ok(q) => q,
      Err(e) => return no_store(Response::text(500, e.to_string())),
    };
    Response::json(&serde_json::json!({
      "challenge": login.challenge,
      "svg": svg,
      "expires_in": LOGIN_TTL_SECS,
    }))
    .header(
      "Set-Cookie",
      format!(
        "{LOGIN_COOKIE}={}; Path=/; HttpOnly; Secure; SameSite=Strict; Max-Age={LOGIN_TTL_SECS}",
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
    let forbidden = || no_store(Response::text(403, "not this browser's sign-in"));
    let claim = match cookie(cookies, LOGIN_COOKIE) {
      Ok(Some(c)) => c,
      Ok(None) => return forbidden(),
      Err(()) => return no_store(Response::text(400, "a cookie twice")),
    };
    if !good_challenge(&challenge) {
      return forbidden();
    }
    let token = match random_hex(32) {
      Ok(t) => t,
      Err(e) => return no_store(Response::text(500, e.to_string())),
    };
    let status = |s: &str| Response::json(&serde_json::json!({ "status": s }));
    match auth.wait(&challenge, claim, &token, WAIT).await {
      Waited::Forbidden => forbidden(),
      Waited::Busy => no_store(Response::text(429, "already waiting")),
      // Not known to be this browser's: its cookie stays.
      Waited::Gone => status("expired"),
      Waited::Pending => status("pending"),
      // The claim's cookie is left to expire by itself: a newer tab's may
      // be the one this browser holds by now.
      Waited::Denied => status("denied"),
      Waited::Expired => status("expired"),
      // Leave the short-lived login cookie to expire on its own so an
      // approved poll from an older tab cannot clear a newer tab's claim;
      // the consumed challenge is already unusable server-side.
      Waited::Approved { token, ttl_secs } => {
        status("approved").header("Set-Cookie", session_cookie(&token, ttl_secs))
      }
    }
  }

  /// The session's cookie: this host's alone.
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

  /// `POST /_stitch/logout`: from the page itself, its session revoked,
  /// what it kept cleared.
  pub(crate) fn logout(
    auth: &RemoteAuth,
    c: &Current,
    method: &str,
    expected_origin: &str,
    origin: Option<&str>,
    site: Option<&str>,
  ) -> Response {
    if method != "POST" {
      return no_store(Response::text(405, "POST /_stitch/logout"));
    }
    if origin != Some(expected_origin) || site.is_some_and(|f| f != "same-origin") {
      return no_store(Response::text(403, "not from this app"));
    }
    auth.revoke_token(&c.token);
    Response::json(&serde_json::json!({"ok": true}))
      .header("Set-Cookie", clear_session())
      .header("Clear-Site-Data", "\"cache\", \"storage\"")
  }

  const LOGIN_PAGE: &str = r##"<!doctype html>
<html lang="en"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<meta name="color-scheme" content="dark">
<meta name="robots" content="noindex">
<title>Sign in · Stitch</title>
<style>
*{box-sizing:border-box}
html,body{margin:0;height:100%;background:#0e0f12;color:#e8e8ea;font:15px/1.45 -apple-system,BlinkMacSystemFont,"Segoe UI",Roboto,Helvetica,Arial,sans-serif}
main{min-height:100%;display:flex;align-items:center;justify-content:center;padding:24px}
.box{width:100%;max-width:380px;text-align:center}
h1{font-size:22px;font-weight:600;margin:0 0 4px}
.node{color:#9a9ca5;margin:0 0 22px;word-break:break-all}
.card{background:#fff;border-radius:16px;padding:14px;margin:0 auto;width:min(300px,78vw);aspect-ratio:1;box-shadow:0 8px 30px rgba(0,0,0,.4)}
.card svg{display:block;width:100%;height:auto}
.card.dim svg{opacity:.12}
p.hint{margin:20px 0 6px;color:#c9cad1}
.timer{color:#9a9ca5;font-variant-numeric:tabular-nums;margin:0 0 18px;min-height:22px}
.state{min-height:22px;margin:0 0 14px;color:#f0b36b}
button{background:#2a2c33;color:#e8e8ea;border:1px solid #3a3d46;border-radius:10px;padding:9px 18px;font:inherit;cursor:pointer}
button:hover{background:#33363e}
</style></head>
<body><main><div class="box">
<h1>Stitch</h1>
<p class="node">__NODE__</p>
<div class="card" id="card"></div>
<p class="hint">Scan with your phone's Camera or the Stitch app to sign in</p>
<p class="timer" id="timer"></p>
<p class="state" id="state" role="status"></p>
<button id="refresh" type="button">Refresh</button>
</div></main>
<script>
(function(){
  var timer = document.getElementById("timer"), state = document.getElementById("state");
  var card = document.getElementById("card"), run = 0, tick = null;
  function fmt(s){ var m = Math.floor(s/60), r = s%60; return m + ":" + (r < 10 ? "0" : "") + r; }
  function sleep(ms){ return new Promise(function(r){ setTimeout(r, ms); }); }
  function end(id, msg){ if (id !== run) return; run++; clearInterval(tick); card.className = "card dim"; state.textContent = msg; timer.textContent = ""; }
  async function start(){
    var id = ++run; clearInterval(tick);
    card.className = "card"; card.innerHTML = ""; state.textContent = ""; timer.textContent = "";
    var r;
    try { r = await fetch("/_stitch/login", {method: "POST", credentials: "same-origin", cache: "no-store"}); }
    catch (e) { end(id, "The node could not be reached. Refresh to try again."); return; }
    if (id !== run) return;
    if (r.status === 429) { end(id, "Too many sign-ins waiting. Try again in a minute."); return; }
    if (!r.ok) { end(id, "Sign-in is not available (" + r.status + ")."); return; }
    var j = await r.json();
    card.innerHTML = j.svg;
    var left = j.expires_in;
    var show = function(){
      if (id !== run) return;
      if (left <= 0) { end(id, "This code expired. Refresh for a new one."); return; }
      timer.textContent = "Expires in " + fmt(left); left--;
    };
    show(); tick = setInterval(show, 1000);
    while (id === run) {
      var w;
      try { w = await fetch("/_stitch/login/wait?c=" + j.challenge, {credentials: "same-origin", cache: "no-store"}); }
      catch (e) { await sleep(2000); continue; }
      if (id !== run) return;
      if (w.status === 403) { end(id, "This sign-in was replaced (another tab?). Refresh to try again."); return; }
      if (!w.ok) { await sleep(2000); continue; }
      var s; try { s = await w.json(); } catch (e) { await sleep(2000); continue; }
      if (s.status === "approved") { run++; clearInterval(tick); state.textContent = "Signed in."; location.reload(); return; }
      if (s.status === "denied") { end(id, "Sign-in denied."); return; }
      if (s.status === "expired") { end(id, "This code expired. Refresh for a new one."); return; }
    }
  }
  document.getElementById("refresh").onclick = function(){ start(); };
  start();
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
  fn read_only_reads_only_and_remote_browsers_administer_nothing() {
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
    for r in [
      Request::Interrupt,
      Request::Client,
      Request::Dashboard,
      Request::WebSessions { node: None },
      Request::EffectiveModel {
        thread: None,
        place: None,
        cwd: None,
        model: None,
        node: None,
      },
      Request::Cancel { thread: "t".into() },
    ] {
      assert!(!read_only_allows(&r), "{r:?}");
    }
    // The node's identity and its MCP servers are no remote browser's,
    // read-only or not.
    for r in [
      Request::Trust { what: "id".into() },
      Request::McpCheck { cwd: None },
    ] {
      assert!(!remote_allows(&r) && !read_only_allows(&r), "{r:?}");
    }
    for r in [
      Request::Client,
      Request::Stop,
      Request::WebSessions { node: None },
      Request::WebLoginApprove {
        node: "n".into(),
        challenge: "c".into(),
        ttl_secs: 60,
        label: None,
        read_only: false,
      },
      Request::Mode {
        mode: Some("yolo".into()),
        cwd: None,
      },
    ] {
      assert_eq!(remote_refusal(&r, false), Some(REMOTE_REFUSED), "{r:?}");
    }
    // The user's conversations stay.
    assert_eq!(
      remote_refusal(&Request::Cancel { thread: "t".into() }, false),
      None
    );
    assert_eq!(
      remote_refusal(&Request::Cancel { thread: "t".into() }, true),
      Some(READ_ONLY)
    );
  }

  #[cfg(not(mobile))]
  #[test]
  fn user_agents_and_addresses_are_summed_up() {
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
    // The proxy's own hop is the last one.
    assert_eq!(
      peer_ip(None, Some("10.9.9.9, 203.0.113.9")).as_deref(),
      Some("203.0.113.9")
    );
    assert_eq!(
      peer_ip(Some("2001:db8::1"), Some("1.1.1.1")).as_deref(),
      Some("2001:db8::1")
    );
    assert_eq!(
      peer_ip(Some("<script>"), Some("x, 198.51.100.4")).as_deref(),
      Some("198.51.100.4")
    );
    assert_eq!(peer_ip(Some("nope"), Some("1.2.3.4, junk")), None);
    assert_eq!(peer_ip(None, None), None);
    assert_eq!(cookie(Some("a=1; b=2"), "b"), Ok(Some("2")));
    assert_eq!(cookie(Some("a=1"), "b"), Ok(None));
    assert_eq!(cookie(Some("b=1; b=2"), "b"), Err(()));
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
  async fn a_login_is_collected_once_to_its_claim() {
    let auth = RemoteAuth::default();
    let l = auth
      .begin("h.example.com", "Chrome on macOS", None)
      .unwrap()
      .unwrap();
    assert!(good_challenge(&l.challenge) && l.claim.len() == 32);
    let p = auth.inspect("n", &l.challenge).unwrap();
    assert_eq!(p.user_agent, "Chrome on macOS");
    assert!(p.expires_in_secs <= LOGIN_TTL_SECS && p.expires_in_secs > 170);
    let t = "a".repeat(64);
    let short = Duration::from_millis(10);
    assert_eq!(
      auth.wait(&l.challenge, "nope", &t, short).await,
      Waited::Forbidden
    );
    assert_eq!(
      auth.wait(&l.challenge, &l.claim, &t, short).await,
      Waited::Pending
    );
    let info = auth
      .approve("n", &l.challenge, 30, None, true, "phone")
      .unwrap()
      .unwrap();
    assert!(info.id.starts_with("rs-") && info.id.len() == 11);
    assert!(info.read_only);
    assert_eq!(info.label, "Chrome on macOS");
    // No session before it is collected.
    assert!(auth.sessions("n").is_empty());
    assert!(
      auth
        .approve("n", &l.challenge, 30, None, true, "phone")
        .is_err()
    );
    // The cookie lasts what is left of the time approved, no more.
    let Waited::Approved { token, ttl_secs } = auth
      .wait(&l.challenge, &l.claim, &t, Duration::from_secs(1))
      .await
    else {
      panic!("approved")
    };
    assert_eq!(token, t);
    assert!(
      (MIN_TTL_SECS - 2..MIN_TTL_SECS).contains(&ttl_secs),
      "{ttl_secs}"
    );
    assert_eq!(
      auth.wait(&l.challenge, &l.claim, &t, short).await,
      Waited::Gone,
      "taken once"
    );
    let c = auth.session(&t).unwrap();
    assert_eq!(c.id, info.id);
    assert!(auth.session(&"0".repeat(64)).is_none());
    assert_eq!(auth.sessions("n").len(), 1);
    let mut g = c.guard();
    assert_eq!(auth.revoke(Some(&info.id)), 1);
    tokio::time::timeout(Duration::from_secs(1), g.ended())
      .await
      .expect("revoked");
    assert!(auth.session(&t).is_none());
  }

  #[cfg(not(mobile))]
  #[tokio::test]
  async fn an_approval_revoked_before_collection_makes_no_session() {
    let auth = RemoteAuth::default();
    let l = auth.begin("h", "x", None).unwrap().unwrap();
    let info = auth
      .approve("n", &l.challenge, 600, None, false, "p")
      .unwrap()
      .unwrap();
    assert_eq!(auth.revoke(Some(&info.id)), 1);
    assert_eq!(
      auth
        .wait(
          &l.challenge,
          &l.claim,
          &"b".repeat(64),
          Duration::from_secs(1)
        )
        .await,
      Waited::Denied
    );
    assert!(auth.sessions("n").is_empty());
  }

  #[cfg(not(mobile))]
  #[tokio::test]
  async fn a_waiting_poll_hears_a_denial_at_once_and_polls_are_bounded() {
    let auth = Arc::new(RemoteAuth::default());
    let l = auth.begin("h", "x", None).unwrap().unwrap();
    let t = "c".repeat(64);
    let spawn = || {
      let (a, c, k, t) = (
        auth.clone(),
        l.challenge.clone(),
        l.claim.clone(),
        t.clone(),
      );
      tokio::spawn(async move { a.wait(&c, &k, &t, Duration::from_secs(20)).await })
    };
    let (one, two) = (spawn(), spawn());
    tokio::time::sleep(Duration::from_millis(50)).await;
    // A third poll of the same login is refused.
    assert_eq!(
      auth
        .wait(&l.challenge, &l.claim, &t, Duration::from_secs(1))
        .await,
      Waited::Busy
    );
    assert_eq!(
      auth
        .approve("n", &l.challenge, 0, None, false, "p")
        .unwrap(),
      None
    );
    let first = tokio::time::timeout(Duration::from_secs(2), one)
      .await
      .unwrap()
      .unwrap();
    let second = tokio::time::timeout(Duration::from_secs(2), two)
      .await
      .unwrap()
      .unwrap();
    let mut got = [first, second];
    got.sort_by_key(|w| format!("{w:?}"));
    assert_eq!(got, [Waited::Denied, Waited::Gone]);
    assert!(auth.sessions("n").is_empty());
  }

  #[cfg(not(mobile))]
  #[test]
  fn a_full_table_refuses_new_logins_and_keeps_the_live_ones() {
    let auth = RemoteAuth::default();
    let first = auth.begin("h", "x", None).unwrap().unwrap();
    for _ in 1..32 {
      assert!(auth.begin("h", "x", None).unwrap().is_some());
    }
    assert!(auth.begin("h", "x", None).unwrap().is_none(), "full: 429");
    assert!(
      auth.inspect("n", &first.challenge).is_ok(),
      "the oldest stays"
    );
    // New logins: a burst of ten, then refused.
    let fresh = RemoteAuth::default();
    let admitted = (0..30).filter(|_| fresh.admit()).count();
    assert_eq!(admitted, 10);
  }

  #[cfg(not(mobile))]
  #[tokio::test]
  async fn a_session_ends_by_either_clock() {
    let (tx, rx) = tokio::sync::watch::channel(false);
    let mut by_instant = RemoteGuard {
      revoke: rx.clone(),
      expires_at: std::time::Instant::now() + Duration::from_millis(50),
      expires_wall: jiff::Timestamp::now() + jiff::SignedDuration::from_secs(3600),
      read_only: false,
    };
    tokio::time::timeout(Duration::from_secs(2), by_instant.ended())
      .await
      .expect("ended by the monotonic clock");
    // The wall clock past its end (a machine that slept): ended at once.
    let mut by_wall = RemoteGuard {
      revoke: rx,
      expires_at: std::time::Instant::now() + Duration::from_secs(3600),
      expires_wall: jiff::Timestamp::now() - jiff::SignedDuration::from_secs(1),
      read_only: false,
    };
    tokio::time::timeout(Duration::from_millis(100), by_wall.ended())
      .await
      .expect("ended by the wall clock");
    drop(tx);
  }
}
