//! The web client's WebSocket (design §2.24): `/_stitch/ws` on the apps
//! server, for the built-in client's origin alone.
//!
//! **Gate.** The upgrade passes what every request here passes (the Host
//! check and the cookie, in `http`), and a browser applies no CORS to a
//! WebSocket, so this adds the checks that protect it: an `Origin` that is
//! exactly the page's own, `Sec-Fetch-Site: same-origin` when sent, and
//! that origin must be the pin of the built-in client (`builtin =
//! "client"`): a page `show_app` made, or any other app, is refused.
//!
//! **Protocol.** JSON text frames. The node's own connection handler
//! (`node::serve`, the Unix socket's) serves the other end of an in-process
//! pipe, so a request is handled by the same code; this module only turns
//! JSON into the socket's postcard frames and back.
//!
//! Client to node:
//! - `{"id": N, "request": <api::Request>}`: the first must be
//!   `{"Hello": {"version": VERSION}}`, an exact match as on the socket;
//! - `{"follow": {"thread": T, "after": N|null}}` and `{"unfollow":
//!   {"thread": T}}`: stream the live events of a thread's turns here.
//!
//! Node to client:
//! - `{"id": N, "reply": <api::Reply>}`: a reply of request N;
//! - `{"id": N|null, "error": "…"}`: a frame the node could not use (`id`
//!   null when the frame had none);
//! - `{"event": {"thread": T, "event": <live::LiveEvent>}}`: one event a
//!   followed thread's turn streamed (`"Started"`, `{"Text": "…"}`,
//!   `{"ToolCall": "$ ls"}`, `{"ToolResult": {"ok", "output"}}`, `"Ended"`,
//!   …; consecutive text is joined); `{"event": {"thread": T, "gap":
//!   true}}`: some of what happened was not kept, read the transcript
//!   again; `{"event": {"thread": T, "turn": {"running": bool, "queued":
//!   N}}}`: where the thread's turns stand here (`Live::status`), sent when
//!   the follow starts and on each change: a loop running, and `N` turns
//!   accepted whose loop has not begun (a message sent starts one at once,
//!   before its preamble, or waits for the loop running). Following starts
//!   from now; read the transcript (`Request::Transcript`) for before. A
//!   thread compacted into another is followed as its newest (design
//!   §2.15): events are said under the thread asked for; a compaction while
//!   followed comes as `{"Compacted": {from, to, model, window, tokens,
//!   kept, summary}}` (`api::Compaction`), then the new thread's turn
//!   streams on (the client is expected to switch to `to`);
//! - `{"changed": true}`: threads, jobs, approvals or schedules changed on
//!   the node; list again (`Request::Threads`). At most one per
//!   `CHANGED_EVERY` on a connection: changes in between come as one push
//!   after it (a trailing edge, so the last change is never lost).
//!
//! **Backpressure.** A connection runs at most `RUNNING` of its `One`-reply
//! reads at once (`gated`: lists, transcripts, live data; what the user
//! does, a `Send`, an `Answer`, a `Cancel`, runs at once, never behind a
//! burst of refreshes, bounded on its own by `ACTIONS`); up to `QUEUED`
//! more reads wait for a slot (as futures, not threads), and one past that
//! is refused at once with
//! `{"id": N, "error": "busy: …"}`: the client is expected to coalesce its
//! refreshes (the web client does), so a refusal means a client that
//! floods. Chats and shell attachments are long-lived and not counted. The
//! node also bounds the list reads of all connections together
//! (`Shared::list_read`).
//!
//! **Replies.** Each request that has replies coming runs on a lane of its
//! own: a connection to the node's handler with its own pipe, so every frame
//! it produces carries that request's `id` by construction, however many are
//! in flight. One reply for most requests; a `Chat`/`Resume` streams `Reply`s
//! of its own (`Thread`, `Text`, … `Approve`, …) until `ChatDone` (or the
//! `Error` that ends it); a `ShellAttach` streams `ShellOutput` until
//! `ShellEnded`. The requests the socket answers with nothing (`Interject`,
//! `Retract`, `Interrupt`, `Suspend`, `ShellInput`, `Approval`,
//! `BrowserLink`) produce nothing: they are written to the lane they act on
//! (an `Approval` to the chat that asked it; the others to the chat named by
//! an optional `"to": <its request id>` beside `request`, else the newest
//! chat running here; `ShellInput` to the newest shell attached).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use futures_util::{SinkExt, StreamExt};
use hyper_util::rt::TokioIo;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Error as WsError;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::{Role, WebSocketConfig};

use super::Host;
use super::live::is_client;
use super::remote::RemoteGuard;
use super::serve::Response;
use crate::api::{self, Reply, Request};
use crate::live::LiveEvent;
use crate::node::Shared;

/// The path the upgrade is at.
pub(crate) const PATH: &str = "/_stitch/ws";
/// Requests with one reply a connection runs at once.
const RUNNING: usize = 8;
/// More of them that may wait for a slot; past this they are refused.
const QUEUED: usize = 64;
/// The user's actions (requests not `gated`) a connection runs at once;
/// past this they are refused.
const ACTIONS: usize = 32;
/// The least time between two `changed` pushes on a connection.
pub(crate) const CHANGED_EVERY: std::time::Duration = std::time::Duration::from_millis(500);
/// Largest message taken or sent.
const MAX_MESSAGE: usize = 32 << 20;

fn refused(why: &str) -> Response {
  Response::text(403, why)
}

/// Why the upgrade is not let through, if it is not: `name` is the app's
/// host (the Host header without its port, or the client's pin for the
/// remote web client), `expected_origin` the page's own origin
/// (`http://<host>`, or `https://<remote host>`); `origin` and `site` are
/// the `Origin` and `Sec-Fetch-Site` headers.
pub(crate) fn refusal(
  s: &Arc<Shared>,
  name: &str,
  expected_origin: &str,
  origin: Option<&str>,
  site: Option<&str>,
) -> Option<Response> {
  // A browser always sends Origin on a WebSocket; one that does not is no
  // browser page, and a cookie alone is not enough.
  if origin != Some(expected_origin) {
    return Some(refused("not from this app"));
  }
  if site.is_some_and(|f| f != "same-origin") {
    return Some(refused("not from this app"));
  }
  let Some(Host::Pinned(p)) = Host::parse(name) else {
    return Some(refused("the node's WebSocket is for the web client alone"));
  };
  let pinned = super::pinned_all(&s.state().index.lock().expect("index lock")).unwrap_or_default();
  if !pinned.iter().any(|a| a.host == p && is_client(a)) {
    return Some(refused("the node's WebSocket is for the web client alone"));
  }
  None
}

/// Whether `name` (a Host without its port) is the pin of the built-in
/// client: the one origin that may use the node's client-only endpoints.
pub(crate) fn is_client_host(s: &Arc<Shared>, name: &str) -> bool {
  let Some(Host::Pinned(p)) = Host::parse(name) else {
    return false;
  };
  super::pinned_all(&s.state().index.lock().expect("index lock"))
    .unwrap_or_default()
    .iter()
    .any(|a| a.host == p && is_client(a))
}

/// Answers the upgrade (the checks already passed) and serves the
/// connection once it is upgraded. `remote`: a remote browser's session
/// (design §2.24, "Remote browser login"), whose revocation or end closes
/// the socket, and which may be read-only.
pub(crate) fn upgrade(
  s: &Arc<Shared>,
  req: &mut hyper::Request<hyper::body::Incoming>,
  remote: Option<RemoteGuard>,
) -> Response {
  let h = |n: &str| req.headers().get(n).and_then(|v| v.to_str().ok());
  let wants = req.method() == hyper::Method::GET
    && h("upgrade").is_some_and(|u| u.eq_ignore_ascii_case("websocket"))
    && h("connection").is_some_and(|c| c.to_ascii_lowercase().contains("upgrade"))
    && h("sec-websocket-version") == Some("13");
  let Some(key) = h("sec-websocket-key").filter(|_| wants).map(str::to_owned) else {
    return Response::text(400, "a WebSocket upgrade, version 13");
  };
  let on = hyper::upgrade::on(&mut *req);
  let s = s.clone();
  tokio::spawn(async move {
    if let Ok(upgraded) = on.await {
      let config = WebSocketConfig::default()
        .max_message_size(Some(MAX_MESSAGE))
        .max_frame_size(Some(MAX_MESSAGE));
      let ws =
        WebSocketStream::from_raw_socket(TokioIo::new(upgraded), Role::Server, Some(config)).await;
      session(&s, ws, remote, None).await;
    }
  });
  Response {
    status: 101,
    headers: vec![
      ("Upgrade".into(), "websocket".into()),
      ("Connection".into(), "Upgrade".into()),
      (
        "Sec-WebSocket-Accept".into(),
        derive_accept_key(key.as_bytes()),
      ),
    ],
    body: Vec::new(),
  }
}

#[derive(Deserialize)]
struct In {
  id: Option<u64>,
  request: Option<Request>,
  follow: Option<Follow>,
  unfollow: Option<Follow>,
  /// Deltas in place of `changed` (`feed`): the list, the live sections.
  watch: Option<Watch>,
  /// The threads whose running calls this connection hears.
  calls: Option<Calls>,
  /// For a request that answers nothing and acts on a running chat
  /// (`Interject`, `Retract`, `Interrupt`, `Suspend`): the `id` of the
  /// chat's request. Without it, the newest chat running here.
  to: Option<u64>,
  /// A relay session's (`apps::relay`): a blob read, through the socket.
  blob_get: Option<BlobGet>,
  /// A relay session's: a file the user attached, stored.
  blob_put: Option<BlobPut>,
  /// A relay session's: sign this browser out, now.
  logout: Option<bool>,
  /// A relay session's: a request of an app's page (`relay_app`).
  app_fetch: Option<super::relay_app::AppFetch>,
}

#[derive(Deserialize)]
struct BlobGet {
  req: u64,
  hash: String,
}

#[derive(Deserialize)]
struct BlobPut {
  req: u64,
  #[serde(default)]
  name: Option<String>,
  data: String,
}

#[derive(Deserialize)]
struct Follow {
  thread: String,
  #[serde(default)]
  after: Option<u64>,
}

#[derive(Deserialize)]
struct Watch {
  /// The list's window (`Request::Threads`' `limit`).
  #[serde(default)]
  limit: Option<u32>,
}

#[derive(Deserialize)]
struct Calls {
  threads: Vec<String>,
}

/// What the socket does with a request.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
  /// One reply.
  One,
  /// None: it acts on a lane that is running.
  Silent,
  /// A chat's stream, to `ChatDone` (or the error that ends it).
  Chat,
  /// A shell's output, to `ShellEnded`.
  Shell,
  /// A desktop screen stream, to `ScreenEnded`.
  Screen,
}

fn kind(r: &Request) -> Kind {
  match r {
    Request::Chat { .. } | Request::Resume { .. } => Kind::Chat,
    Request::ShellAttach { .. } => Kind::Shell,
    Request::ScreenAttach { .. } => Kind::Screen,
    Request::Interject { .. }
    | Request::Retract { .. }
    | Request::Interrupt
    | Request::Suspend
    | Request::ShellInput(_)
    | Request::ScreenInput(_)
    | Request::ScreenHandBack { .. }
    | Request::ScreenSelect { .. }
    | Request::ScreenTune { .. }
    | Request::ScreenDetach
    | Request::Approval { .. }
    | Request::BrowserLink { .. } => Kind::Silent,
    _ => Kind::One,
  }
}

/// The lanes running: each request that has replies coming has a lane of
/// its own, a connection to the node's handler (`node::serve`) with its own
/// pipe, so every frame it sends is tagged with that request's `id` by
/// construction, whatever else is in flight. The requests that answer
/// nothing are written to the lane they act on.
#[derive(Default)]
struct Lanes {
  /// Chats, oldest first: request id and what to write to them.
  chats: Vec<(u64, mpsc::UnboundedSender<Request>)>,
  /// Shell attachments, oldest first.
  shells: Vec<(u64, mpsc::UnboundedSender<Request>)>,
  /// Desktop screen attachments, oldest first.
  screens: Vec<(u64, mpsc::UnboundedSender<Request>)>,
  /// The approvals asked and not answered: approval id, its lane.
  approvals: HashMap<u64, (u64, mpsc::UnboundedSender<Request>)>,
}

impl Lanes {
  fn end(&mut self, lane: u64) {
    self.chats.retain(|(i, _)| *i != lane);
    self.shells.retain(|(i, _)| *i != lane);
    self.screens.retain(|(i, _)| *i != lane);
    self.approvals.retain(|_, (i, _)| *i != lane);
  }

  /// Where a request that answers nothing goes, if anywhere.
  fn target(&self, r: &Request, to: Option<u64>) -> Option<mpsc::UnboundedSender<Request>> {
    let newest = |v: &Vec<(u64, mpsc::UnboundedSender<Request>)>| {
      match to {
        Some(t) => v.iter().find(|(i, _)| *i == t),
        None => v.last(),
      }
      .map(|(_, tx)| tx.clone())
    };
    match r {
      Request::Approval { id, .. } => self
        .approvals
        .get(id)
        .map(|(_, tx)| tx.clone())
        .or_else(|| newest(&self.chats)),
      Request::ShellInput(_) => newest(&self.shells),
      Request::ScreenInput(_)
      | Request::ScreenHandBack { .. }
      | Request::ScreenSelect { .. }
      | Request::ScreenTune { .. }
      | Request::ScreenDetach => newest(&self.screens),
      Request::BrowserLink { .. } => None,
      _ => newest(&self.chats),
    }
  }
}

/// What a connection sends, in order. Unbounded for the local client; a
/// remote browser's queue is bounded, in frames (`REMOTE_QUEUE`) and in
/// bytes (`REMOTE_QUEUE_BYTES`): one that falls that far behind is cut off
/// (`overflow`) rather than buffered without end.
#[derive(Clone)]
pub(crate) struct Out {
  tx: mpsc::UnboundedSender<Message>,
  queued: Arc<std::sync::atomic::AtomicUsize>,
  cap: usize,
  bytes: Arc<std::sync::atomic::AtomicUsize>,
  byte_cap: usize,
  overflow: Arc<tokio::sync::Notify>,
  /// Told each time the writer sends a frame (what is queued went down).
  drained: Arc<tokio::sync::Notify>,
}

/// The bytes a frame holds in the queue.
fn frame_len(m: &Message) -> usize {
  m.len()
}

impl Out {
  fn new(tx: mpsc::UnboundedSender<Message>, cap: usize, byte_cap: usize) -> Out {
    Out {
      tx,
      queued: Arc::default(),
      cap,
      bytes: Arc::default(),
      byte_cap,
      overflow: Arc::default(),
      drained: Arc::default(),
    }
  }

  /// The bytes queued and not yet sent.
  pub(crate) fn queued_bytes(&self) -> usize {
    self.bytes.load(std::sync::atomic::Ordering::SeqCst)
  }

  /// Resolves once fewer than `mark` bytes are queued (at once when they
  /// are already, or when the socket closed).
  pub(crate) async fn drained_below(&self, mark: usize) {
    loop {
      let told = self.drained.notified();
      tokio::pin!(told);
      told.as_mut().enable();
      if self.queued_bytes() < mark || self.is_closed() {
        return;
      }
      told.await;
    }
  }

  pub(crate) fn send(&self, m: Message) -> Result<(), ()> {
    use std::sync::atomic::Ordering::SeqCst;
    let n = frame_len(&m);
    if self.queued.fetch_add(1, SeqCst) >= self.cap {
      self.queued.fetch_sub(1, SeqCst);
      self.overflow.notify_one();
      return Err(());
    }
    if self.bytes.fetch_add(n, SeqCst).saturating_add(n) > self.byte_cap {
      self.bytes.fetch_sub(n, SeqCst);
      self.queued.fetch_sub(1, SeqCst);
      self.overflow.notify_one();
      return Err(());
    }
    self.tx.send(m).map_err(|_| {
      self.queued.fetch_sub(1, SeqCst);
      self.bytes.fetch_sub(n, SeqCst);
    })
  }

  pub(crate) fn is_closed(&self) -> bool {
    self.tx.is_closed()
  }
}

impl From<mpsc::UnboundedSender<Message>> for Out {
  fn from(tx: mpsc::UnboundedSender<Message>) -> Out {
    Out::new(tx, usize::MAX, usize::MAX)
  }
}

/// Frames a remote browser's connection may have queued before it is cut
/// off, and their bytes.
const REMOTE_QUEUE: usize = 1024;
const REMOTE_QUEUE_BYTES: usize = 64 << 20;
/// Relay blob reads and writes a connection runs at once (each holds up to
/// a blob and its base64 in memory).
const RELAY_BLOBS: usize = 3;
/// How long a socket that ends is given to send what it queued.
const DRAIN: std::time::Duration = std::time::Duration::from_secs(5);
/// A relay session's app requests served at once (`relay_app`), and its
/// apps' long polls (`/_stitch/events`, up to 25 s each) in a lane apart,
/// so open apps waiting for changes never hold back their files.
const RELAY_APP_FETCHES: usize = 6;
const RELAY_APP_POLLS: usize = 4;

/// A relay blob read waits while this much is queued on its socket.
const BLOB_WATERMARK: usize = 16 << 20;

/// What a remote browser never gets: an address with the node's token
/// (`Desktop::url`), from any reply.
fn scrub(reply: &mut Reply) {
  match reply {
    Reply::App { url, .. } => *url = None,
    Reply::Apps { apps, launcher } => {
      *launcher = None;
      for a in apps {
        a.url = None;
      }
    }
    _ => {}
  }
}
/// Single-slot latest-frame channel for `Reply::ScreenFrame` so a slow
/// WebSocket viewer never accumulates unbounded frames, while control and
/// termination frames keep ordered delivery on `Out`.
type ScreenFrameOut = tokio::sync::watch::Sender<Option<Message>>;

/// Serves one request on a lane of its own: a connection to the node's
/// handler, greeted, the request written, every reply tagged `id`. Ends
/// with the request's last reply; the connection closes with it.
/// `remote`: a remote browser's lane, with the token kept out of it.
#[allow(clippy::too_many_arguments)]
async fn lane(
  s: Arc<Shared>,
  id: u64,
  first: Request,
  out: Out,
  screen_frame: ScreenFrameOut,
  lanes: Arc<Mutex<Lanes>>,
  mut more: mpsc::UnboundedReceiver<Request>,
  remote: Option<Arc<String>>,
) {
  let kind = kind(&first);
  let say_error = |why: String| {
    let _ = out.send(text(&json!({"id": id, "error": why})));
  };
  let (ours, theirs) = tokio::io::duplex(if kind == Kind::Screen {
    1 << 18
  } else {
    1 << 16
  });
  {
    let s = s.clone();
    let peer = if remote.is_some() {
      crate::peer::Peer::RemoteWeb
    } else {
      crate::peer::Peer::Web
    };
    tokio::spawn(async move {
      let (r, w) = tokio::io::split(theirs);
      if let Err(e) = crate::node::serve(&s, r, w, peer).await {
        eprintln!("web client: {e}");
      }
    });
  }
  let (mut from_node, mut to_node) = tokio::io::split(ours);
  let is_hello = matches!(first, Request::Hello { .. });
  if !is_hello {
    let hello = Request::Hello {
      version: crate::VERSION.into(),
    };
    let greeted = api::write(&mut to_node, &hello).await.is_ok()
      && matches!(
        api::read::<Reply, _>(&mut from_node).await,
        Ok(Some(Reply::Hello { .. }))
      );
    if !greeted {
      say_error("the node did not greet".into());
      lanes.lock().expect("lanes lock").end(id);
      return;
    }
  }
  if api::write(&mut to_node, &first).await.is_err() {
    say_error("the node closed the connection".into());
    lanes.lock().expect("lanes lock").end(id);
    return;
  }
  let mut shell_output = false;
  let mut screen_started = false;
  loop {
    let reply = tokio::select! {
      r = api::read::<Reply, _>(&mut from_node) => match r {
        Ok(Some(r)) => r,
        _ => {
          // The node closed this connection (a stop): a request waiting
          // on a reply hears it.
          if kind != Kind::Shell && kind != Kind::Screen {
            say_error("the node closed the connection".into());
          }
          break;
        }
      },
      Some(r) = more.recv() => {
        if api::write(&mut to_node, &r).await.is_err() {
          break;
        }
        continue;
      }
    };
    if let Reply::Approve { id: a, .. } = &reply {
      let mut l = lanes.lock().expect("lanes lock");
      let tx = l
        .chats
        .iter()
        .find(|(i, _)| *i == id)
        .map(|(_, tx)| tx.clone());
      if let Some(tx) = tx {
        l.approvals.insert(*a, (id, tx));
      }
    }
    if let Reply::Answered { id: a } = &reply {
      lanes.lock().expect("lanes lock").approvals.remove(a);
    }
    let mut reply = reply;
    if remote.is_some() {
      scrub(&mut reply);
    }
    match serde_json::to_value(&reply) {
      Ok(r) => {
        // (The token is redacted again from every frame at the socket's
        // one way out, `session`'s writer.)
        let msg = text(&json!({"id": id, "reply": r}));
        if kind == Kind::Screen && matches!(&reply, Reply::ScreenFrame { .. }) {
          screen_frame.send_replace(Some(msg));
        } else {
          let _ = out.send(msg);
        }
      }
      Err(e) => say_error(e.to_string()),
    }
    let done = match (&reply, kind) {
      (Reply::ChatDone { .. } | Reply::Error(_), Kind::Chat) => true,
      (Reply::ShellEnded, Kind::Shell) => true,
      (Reply::ShellOutput(_), Kind::Shell) => {
        shell_output = true;
        false
      }
      // An attach that failed answers once and nothing follows.
      (Reply::Error(_), Kind::Shell) => !shell_output,
      (Reply::ScreenEnded(_), Kind::Screen) => true,
      (
        Reply::ScreenWelcome { .. } | Reply::ScreenFrame { .. } | Reply::ScreenNotice(_),
        Kind::Screen,
      ) => {
        screen_started = true;
        false
      }
      (Reply::Error(_), Kind::Screen) => !screen_started,
      (_, Kind::One) => true,
      _ => false,
    };
    if done {
      break;
    }
  }
  lanes.lock().expect("lanes lock").end(id);
  if matches!(&first, Request::Hello { version } if version != crate::VERSION) {
    // A Hello of another version ends the connection with the node's
    // answer; the socket ends with it.
    let _ = out.send(Message::Close(None));
  }
}

/// A task that ends with the one holding it (a follow's status watch,
/// with the follow).
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
  fn drop(&mut self) {
    self.0.abort();
  }
}

/// Whether a request with one reply waits for one of the connection's
/// `RUNNING` slots: the reads a client refreshes (lists, transcripts,
/// what runs), which can be slow and come in bursts. What the user does
/// (a message sent, an approval answered, a cancel, a rename…) runs at
/// once, never behind them; it still counts toward the `QUEUED` bound.
fn gated(r: &Request) -> bool {
  matches!(
    r,
    Request::Threads { .. }
      | Request::Transcript { .. }
      | Request::Artefacts { .. }
      | Request::Digest {
        update: None | Some(false),
        ..
      }
      | Request::Touched { .. }
      | Request::Live { .. }
      | Request::InFlight { .. }
      | Request::SearchWords { .. }
      | Request::Search { .. }
      | Request::Status
      | Request::Jobs
      | Request::Apps
      | Request::AppThreads { .. }
      | Request::AppLive { .. }
      | Request::Dashboard
      | Request::RunsOn { .. }
      | Request::Runners
      | Request::Models { .. }
      | Request::EffectiveModel { .. }
      | Request::Instructions { .. }
      | Request::MemoryNotes
      | Request::MemoryRecall { .. }
      | Request::MemoryGists { .. }
      | Request::MemoryShow { .. }
      | Request::LooseEnds { .. }
      // A room read; making or changing one (`RoomCreate`, `RoomUpdate`)
      // is the user's doing and runs at once.
      | Request::RoomInfo { .. }
  )
}

fn text(v: &Value) -> Message {
  Message::text(v.to_string())
}

/// Pushes `{"changed": true}` to `out` when the node's live state moves,
/// at most once per `every`: while it sleeps after a push, further changes
/// wait and come as one push after it. Ends when `out` closes.
#[cfg(test)]
pub(crate) async fn push_changes(s: Arc<Shared>, out: Out, every: std::time::Duration) {
  push_changes_unless(s, out, every, Arc::default()).await;
}

/// `push_changes`, silent while `watching` (the connection has deltas).
async fn push_changes_unless(
  s: Arc<Shared>,
  out: Out,
  every: std::time::Duration,
  watching: Arc<std::sync::atomic::AtomicBool>,
) {
  let _listening = super::live::Live::listen(&s);
  let mut seen = s.apps.live.generation();
  loop {
    s.apps
      .live
      .wait(seen, std::time::Duration::from_secs(25))
      .await;
    let now = s.apps.live.generation();
    if now != seen {
      seen = now;
      if watching.load(std::sync::atomic::Ordering::SeqCst) {
        continue;
      }
      if out.send(text(&json!({"changed": true}))).is_err() {
        break;
      }
      tokio::time::sleep(every).await;
    } else if out.is_closed() {
      break;
    }
  }
}

/// A connection's deltas (`watch`): the list whole, numbered 1, then each
/// change numbered on; the live sections whole as they move; the calls of
/// the threads it named (`calls`). A push it fell behind on (the channel
/// lagged) or one no delta says (`Reset`) is the list whole again.
async fn deltas(
  s: Arc<Shared>,
  out: Out,
  limit: Option<u32>,
  calls: Arc<Mutex<std::collections::HashSet<String>>>,
) {
  use super::feed::{Feed, Push};
  use tokio::sync::broadcast::error::RecvError;
  // Heard from before the list is read: a change meanwhile comes after it
  // again, and rows are put whole, so applying it twice is the same.
  let _listening = super::live::Live::listen(&s);
  let (mut rx, _subscribed) = Feed::subscribe(&s);
  let query = format!("all=1&every=1&limit={}", limit.unwrap_or(300));
  let snapshot = |s: &Arc<Shared>| {
    let (s, query) = (s.clone(), query.clone());
    async move {
      s.remote_working
        .refresh_if_stale(&s, std::time::Duration::from_millis(400))
        .await;
      s.list_read(move |s| super::live::threads(&s, None, &query))
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or(Value::Null)
    }
  };
  let mut v: u64 = 1;
  if out
    .send(text(
      &json!({"list": {"v": v, "reset": snapshot(&s).await}}),
    ))
    .is_err()
  {
    return;
  }
  loop {
    let frame = match rx.recv().await {
      Ok(p) => match &*p {
        Push::Rows {
          upsert,
          remove,
          places,
        } => {
          v += 1;
          let mut list = json!({"v": v, "upsert": upsert, "remove": remove});
          if let Some(p) = places {
            list["places"] = p.clone();
          }
          json!({ "list": list })
        }
        Push::Reset => {
          v += 1;
          json!({"list": {"v": v, "reset": snapshot(&s).await}})
        }
        Push::Section { what, value } => json!({"live": {"what": what, "value": value}}),
        Push::Call { thread, in_flight } => {
          if !calls.lock().expect("calls lock").contains(thread) {
            continue;
          }
          json!({"call": {"thread": thread, "in_flight": in_flight}})
        }
      },
      Err(RecvError::Lagged(_)) => {
        v += 1;
        json!({"list": {"v": v, "reset": snapshot(&s).await}})
      }
      Err(RecvError::Closed) => return,
    };
    if out.send(text(&frame)).is_err() {
      return;
    }
  }
}

/// A browser's session through a web gateway (`apps::relay`), once its
/// handshake passed: `ws` is the relay's connection, sealed (text in and
/// out), `id` its session in `RemoteAuth`.
pub(crate) async fn relay_session<T>(
  s: &Arc<Shared>,
  ws: T,
  guard: RemoteGuard,
  id: String,
  gateway: String,
) where
  T: futures_util::Stream<Item = Result<Message, WsError>>
    + futures_util::Sink<Message, Error = WsError>
    + Unpin
    + Send
    + 'static,
{
  session(
    s,
    ws,
    Some(guard),
    Some(Relay {
      id: id.clone(),
      gateway,
    }),
  )
  .await;
  // A relay's session lives with its connection: nothing can take it up
  // again (no cookie, the keys gone), so it goes from the list.
  s.apps.remote.revoke(Some(&id));
}

/// A relay session's: its ID, and the gateway it came through (whose page
/// alone may frame its apps, `relay_app`).
struct Relay {
  id: String,
  gateway: String,
}

/// Serves one connection: the direct WebSocket (`upgrade`) or a relay's
/// sealed one (`relay_session`), alike: what either carries is text frames
/// of this protocol.
async fn session<T>(s: &Arc<Shared>, ws: T, mut remote: Option<RemoteGuard>, relay: Option<Relay>)
where
  T: futures_util::Stream<Item = Result<Message, WsError>>
    + futures_util::Sink<Message, Error = WsError>
    + Unpin
    + Send
    + 'static,
{
  let (mut sink, mut incoming) = ws.split();
  let (tx, mut queue) = mpsc::unbounded_channel::<Message>();
  let out = if remote.is_some() {
    Out::new(tx, REMOTE_QUEUE, REMOTE_QUEUE_BYTES)
  } else {
    Out::new(tx, usize::MAX, usize::MAX)
  };
  let (queued, queued_bytes, overflow, drained) = (
    out.queued.clone(),
    out.bytes.clone(),
    out.overflow.clone(),
    out.drained.clone(),
  );
  // A remote lane's token to keep out of its frames.
  let redact: Option<Arc<String>> = remote.as_ref().map(|_| Arc::new(apps_token(s)));
  let (screen_frame, mut screen_frame_rx) = tokio::sync::watch::channel::<Option<Message>>(None);
  // The one way out of a remote socket: whatever a frame is (a reply, a
  // followed event, a list delta, a call, a screen frame), the node's
  // token never leaves in it.
  let egress = redact.clone().filter(|t| !t.is_empty());
  let redacted = move |m: Message| match (&egress, m) {
    (Some(t), Message::Text(body)) if body.as_str().contains(t.as_str()) => {
      Message::text(body.as_str().replace(t.as_str(), "[redacted]"))
    }
    (_, m) => m,
  };
  let writer = tokio::spawn(async move {
    loop {
      tokio::select! {
        biased;
        m = queue.recv() => {
          let Some(m) = m else { break };
          queued.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
          queued_bytes.fetch_sub(frame_len(&m), std::sync::atomic::Ordering::SeqCst);
          drained.notify_waiters();
          let m = redacted(m);
          let close = matches!(m, Message::Close(_));
          if sink.send(m).await.is_err() || close {
            break;
          }
        }
        res = screen_frame_rx.changed() => {
          if res.is_err() {
            continue;
          }
          let m = screen_frame_rx.borrow_and_update().clone().map(&redacted);
          if let Some(m) = m && sink.send(m).await.is_err() {
            break;
          }
        }
      }
    }
    let _ = sink.close().await;
  });
  let lanes = Arc::new(Mutex::new(Lanes::default()));
  let mut running = tokio::task::JoinSet::new();
  // A relay session's blob transfers at once.
  let blob_gate = Arc::new(tokio::sync::Semaphore::new(RELAY_BLOBS));
  // Its apps' requests at once, and their long polls apart (`relay_app`).
  let app_gate = Arc::new(tokio::sync::Semaphore::new(RELAY_APP_FETCHES));
  let poll_gate = Arc::new(tokio::sync::Semaphore::new(RELAY_APP_POLLS));
  // The threads, jobs or approvals changed: the client lists again.
  let watching: Arc<std::sync::atomic::AtomicBool> = Arc::default();
  let changes = tokio::spawn(push_changes_unless(
    s.clone(),
    out.clone(),
    CHANGED_EVERY,
    watching.clone(),
  ));
  let calls: Arc<Mutex<std::collections::HashSet<String>>> = Arc::default();
  let mut watch: Option<tokio::task::JoinHandle<()>> = None;
  let gate = Arc::new(tokio::sync::Semaphore::new(RUNNING));
  let waiting = Arc::new(std::sync::atomic::AtomicUsize::new(0));
  let acting = Arc::new(std::sync::atomic::AtomicUsize::new(0));
  let mut following: HashMap<String, tokio::task::JoinHandle<()>> = HashMap::new();
  let mut greeted = false;
  let read_only = remote.as_ref().is_some_and(|g| g.read_only);
  // Cut off (a remote session revoked or ended, or too far behind): the
  // socket goes at once, what was queued with it.
  let mut cut = false;
  loop {
    let m = tokio::select! {
      biased;
      () = async {
        match remote.as_mut() {
          Some(g) => g.ended().await,
          None => std::future::pending().await,
        }
      } => {
        cut = true;
        break;
      }
      () = overflow.notified() => {
        cut = true;
        break;
      }
      m = incoming.next() => match m {
        Some(Ok(m)) => m,
        // A relay frame that does not open (forged, replayed, out of
        // order): nothing more goes out.
        Some(Err(_)) if relay.is_some() => {
          cut = true;
          break;
        }
        _ => break,
      },
    };
    // What finished is reaped as it goes: a long session keeps no handles.
    while running.try_join_next().is_some() {}
    let frame = match m {
      Message::Text(t) => t,
      Message::Close(_) => break,
      Message::Binary(_) => {
        let _ = out.send(text(&json!({"id": null, "error": "text frames only"})));
        continue;
      }
      _ => continue,
    };
    let say = |id: Option<u64>, why: String| {
      let _ = out.send(text(&json!({"id": id, "error": why})));
    };
    let raw: Value = serde_json::from_str(frame.as_str()).unwrap_or(Value::Null);
    let m: In = match serde_json::from_value(raw.clone()) {
      Ok(m) => m,
      Err(e) => {
        say(
          raw["id"].as_u64(),
          format!("not a message of the protocol: {e}"),
        );
        continue;
      }
    };
    if let (Some(true), Some(r)) = (m.logout, relay.as_ref()) {
      // Signed out from the page: revoked here (its listing goes), and
      // the connection cut at once.
      s.apps.remote.revoke(Some(&r.id));
      cut = true;
      break;
    }
    if let (Some(f), Some(r)) = (m.app_fetch, relay.as_ref()) {
      if !greeted {
        say(None, "the first message is `Hello`".into());
        break;
      }
      use std::sync::atomic::Ordering::SeqCst;
      let poll = super::relay_app::is_poll(&f);
      // Checked here, before anything waits: refusals answer at once.
      let c = match super::relay_app::check(f, read_only) {
        Ok(c) => c,
        Err(frame) => {
          let _ = out.send(text(&json!({"app_fetched": frame})));
          continue;
        }
      };
      let busy = |why: String| json!({"app_fetched": {"req": c.req, "ok": false, "error": why}});
      if acting.fetch_add(1, SeqCst) >= ACTIONS {
        acting.fetch_sub(1, SeqCst);
        let _ = out.send(text(&busy(format!(
          "busy: {ACTIONS} actions running on this connection"
        ))));
        continue;
      }
      let gate = if poll { &poll_gate } else { &app_gate };
      // A large body is held already: refused when busy, never queued; a
      // small request waits for its turn.
      let permit = if c.request.body.len() > super::relay_app::WAITS_UP_TO {
        match gate.clone().try_acquire_owned() {
          Ok(p) => Some(p),
          Err(_) => {
            acting.fetch_sub(1, SeqCst);
            let _ = out.send(text(&busy(format!(
              "busy: {RELAY_APP_FETCHES} app requests running on this connection"
            ))));
            continue;
          }
        }
      } else {
        None
      };
      let (s, out, count, gate) = (s.clone(), out.clone(), acting.clone(), gate.clone());
      let (gateway, token) = (r.gateway.clone(), redact.clone());
      let ended = remote.clone();
      running.spawn(async move {
        let over = async {
          match ended {
            Some(mut g) => g.ended().await,
            None => std::future::pending().await,
          }
        };
        // Its turn, then (backpressure, as a blob read) the socket drained
        // below the mark, unless the session ends meanwhile.
        let ready = async {
          let p = match permit {
            Some(p) => Some(p),
            None => gate.acquire_owned().await.ok(),
          };
          out.drained_below(BLOB_WATERMARK).await;
          p
        };
        let _permit = tokio::select! {
          biased;
          () = over => {
            count.fetch_sub(1, SeqCst);
            return;
          }
          p = ready => p,
        };
        let token = token.as_deref().map_or("", String::as_str);
        let frame = super::relay_app::fetch(&s, c, &gateway, token).await;
        let _ = out.send(text(&json!({"app_fetched": frame})));
        count.fetch_sub(1, SeqCst);
      });
      continue;
    }
    if relay.is_some() && (m.blob_get.is_some() || m.blob_put.is_some()) {
      if !greeted {
        say(None, "the first message is `Hello`".into());
        break;
      }
      use std::sync::atomic::Ordering::SeqCst;
      // A read's hash is checked here, before anything waits: a task holds
      // a `BlobHash`, never the frame's text.
      let get = match &m.blob_get {
        Some(g) => match blob_hash(&g.hash) {
          Some(h) => Some((g.req, h)),
          None => {
            let _ = out.send(text(&json!({"blob": {"req": g.req, "ok": false,
              "error": "no such file"}})));
            continue;
          }
        },
        None => None,
      };
      if acting.fetch_add(1, SeqCst) >= ACTIONS {
        acting.fetch_sub(1, SeqCst);
        let req = m
          .blob_get
          .as_ref()
          .map(|b| b.req)
          .or(m.blob_put.as_ref().map(|b| b.req));
        let key = if m.blob_get.is_some() {
          "blob"
        } else {
          "blob_stored"
        };
        let _ = out.send(text(&json!({key: {"req": req, "ok": false,
          "error": format!("busy: {ACTIONS} actions running on this connection")}})));
        continue;
      }
      // A write holds its file already: refused when the transfers are
      // busy, never queued. A read waits for one (it holds nothing yet).
      let permit = if let Some(p) = &m.blob_put {
        match blob_gate.clone().try_acquire_owned() {
          Ok(permit) => Some(permit),
          Err(_) => {
            acting.fetch_sub(1, SeqCst);
            let _ = out.send(text(&json!({"blob_stored": {"req": p.req, "ok": false,
              "error": format!("busy: {RELAY_BLOBS} transfers running on this connection")}})));
            continue;
          }
        }
      } else {
        None
      };
      let (s, out, count, gate) = (s.clone(), out.clone(), acting.clone(), blob_gate.clone());
      let put = if get.is_some() { None } else { m.blob_put };
      let ended = remote.clone();
      running.spawn(async move {
        let _permit = match permit {
          Some(p) => Some(p),
          None => gate.acquire_owned().await.ok(),
        };
        if get.is_some() {
          // Backpressure: a read waits, before it reads anything, while the
          // socket has more than `BLOB_WATERMARK` queued, so a thread of
          // many images loads at the network's pace instead of filling the
          // queue up to its cutoff.
          let drained = out.drained_below(BLOB_WATERMARK);
          let over = async {
            match ended {
              Some(mut g) => g.ended().await,
              None => std::future::pending().await,
            }
          };
          tokio::select! {
            biased;
            () = over => {
              count.fetch_sub(1, SeqCst);
              return;
            }
            () = drained => {}
          }
        }
        let frame = match (get, put) {
          (Some((req, hash)), _) => json!({"blob": relay_blob_get(&s, req, hash).await}),
          (_, Some(p)) => json!({"blob_stored": relay_blob_put(&s, p, read_only).await}),
          _ => Value::Null,
        };
        let _ = out.send(text(&frame));
        count.fetch_sub(1, SeqCst);
      });
      continue;
    }
    if let Some(request) = m.request {
      let Some(id) = m.id else {
        say(None, "a request needs an `id`".into());
        continue;
      };
      if !greeted && !matches!(request, Request::Hello { .. }) {
        say(Some(id), "the first message is `Hello`".into());
        break;
      }
      let reply_now = |r: Reply| {
        let r = serde_json::to_value(r).unwrap_or(Value::Null);
        let _ = out.send(text(&json!({"id": id, "reply": r})));
      };
      if remote.is_some() {
        // A remote browser's Hello is answered here: it never reaches the
        // node's handler, whose Hello of another version may restart or
        // stop the node.
        if let Request::Hello { version } = &request {
          if greeted {
            reply_now(Reply::Error("greeted already".into()));
            continue;
          }
          if version != crate::VERSION {
            reply_now(Reply::Error(format!(
              "version mismatch: this node speaks {}",
              crate::VERSION
            )));
            break;
          }
          greeted = true;
          reply_now(Reply::Hello {
            version: crate::VERSION.into(),
            node: s.state().node.to_string(),
            busy: Vec::new(),
            restarting: false,
          });
          continue;
        }
        if let Some(why) = super::remote::remote_refusal(&request, read_only) {
          reply_now(Reply::Error(why.into()));
          continue;
        }
      }
      greeted = true;
      if kind(&request) == Kind::Silent {
        // Nothing comes back: it goes to the chat or shell it acts on.
        let target = lanes.lock().expect("lanes lock").target(&request, m.to);
        if let Some(tx) = target {
          let _ = tx.send(request);
        }
        continue;
      }
      let (tx, rx) = mpsc::unbounded_channel();
      {
        let mut l = lanes.lock().expect("lanes lock");
        match kind(&request) {
          Kind::Chat => l.chats.push((id, tx)),
          Kind::Shell => l.shells.push((id, tx)),
          Kind::Screen => l.screens.push((id, tx)),
          _ => {}
        }
      }
      if kind(&request) == Kind::One {
        use std::sync::atomic::Ordering::SeqCst;
        // Reads and the user's actions are bounded apart: a flood of
        // refreshes neither delays nor refuses a message sent.
        let gated = gated(&request);
        let (count, bound) = if gated {
          (&waiting, RUNNING + QUEUED)
        } else {
          (&acting, ACTIONS)
        };
        if count.fetch_add(1, SeqCst) >= bound {
          count.fetch_sub(1, SeqCst);
          say(
            Some(id),
            if gated {
              format!("busy: {RUNNING} requests running and {QUEUED} waiting on this connection")
            } else {
              format!("busy: {ACTIONS} actions running on this connection")
            },
          );
          continue;
        }
        let (s, out, sf, lanes) = (s.clone(), out.clone(), screen_frame.clone(), lanes.clone());
        let redact = redact.clone();
        let (gate, count) = (gate.clone(), count.clone());
        running.spawn(async move {
          let permit = if gated {
            Some(gate.acquire().await)
          } else {
            None
          };
          lane(s, id, request, out, sf, lanes, rx, redact).await;
          drop(permit);
          count.fetch_sub(1, SeqCst);
        });
      } else {
        running.spawn(lane(
          s.clone(),
          id,
          request,
          out.clone(),
          screen_frame.clone(),
          lanes.clone(),
          rx,
          redact.clone(),
        ));
      }
    } else if let Some(f) = m.follow {
      if !greeted {
        say(None, "the first message is `Hello`".into());
        break;
      }
      let (s, out, thread) = (s.clone(), out.clone(), f.thread.clone());
      let after = f.after;
      let task = tokio::spawn(async move {
        let mut after = after;
        // A thread compacted into another is that one now (design §2.15,
        // "One conversation"): its feed is followed, said as the thread
        // asked for, so a client open on an old ID (a link, a
        // notification) sees the turn running.
        let mut feed = match thread.parse::<stitch_records::RecordId>() {
          Ok(t) => crate::fork::current(&s, &t).to_string(),
          Err(_) => thread.clone(),
        };
        if feed != thread {
          after = None;
        }
        let (feed_tx, mut status_feed_rx) = tokio::sync::watch::channel(feed.clone());
        // Where its turns stand, at once and on each change (local or on a peer).
        let status = {
          let (s, out, thread) = (s.clone(), out.clone(), thread.clone());
          async move {
            let status_of = |s: &Shared, feed: &str, local: crate::live::TurnStatus| {
              if local.running || local.queued > 0 {
                return local;
              }
              if let Some((_, e)) = crate::elsewhere::effective_remote_working(s, feed) {
                return crate::live::TurnStatus {
                  running: e.running || e.room || e.starting,
                  queued: e.queued,
                };
              }
              local
            };
            let cur_feed = status_feed_rx.borrow().clone();
            let mut seen = status_of(&s, &cur_feed, s.live.status(&cur_feed));
            loop {
              let said = json!({"event": {"thread": thread, "turn": seen}});
              if out.send(text(&said)).is_err() {
                return;
              }
              seen = loop {
                let remote_changed = s.remote_working.notified();
                tokio::pin!(remote_changed);
                remote_changed.as_mut().enable();
                s.remote_working.evict_stale(&s);
                let cur_feed = status_feed_rx.borrow_and_update().clone();
                let local_seen = s.live.status(&cur_feed);
                let now = status_of(&s, &cur_feed, local_seen);
                if now != seen {
                  break now;
                }
                let wait = if seen.running && !local_seen.running {
                  std::time::Duration::from_secs(5)
                } else {
                  std::time::Duration::from_secs(25)
                };
                let now = tokio::select! {
                  local_next = s.live.status_change(&cur_feed, local_seen, wait) => {
                    s.remote_working.evict_stale(&s);
                    status_of(&s, &cur_feed, local_next)
                  }
                  () = remote_changed => {
                    s.remote_working.evict_stale(&s);
                    status_of(&s, &cur_feed, s.live.status(&cur_feed))
                  }
                  res = status_feed_rx.changed() => {
                    if res.is_err() {
                      return;
                    }
                    let next_feed = status_feed_rx.borrow_and_update().clone();
                    status_of(&s, &next_feed, s.live.status(&next_feed))
                  }
                };
                if now != seen {
                  break now;
                }
                if out.is_closed() {
                  return;
                }
              };
            }
          }
        };
        let _status = AbortOnDrop(tokio::spawn(status));
        // Follow a turn running on another node while `remote_working` says one is.
        s.remote_working.poll_background(&s, false);
        let remote = {
          let (s, out, thread, mut feed, feed_tx) = (
            s.clone(),
            out.clone(),
            thread.clone(),
            feed.clone(),
            feed_tx.clone(),
          );
          async move {
            async fn sync_from_peer(s: &Arc<Shared>, peer: &str, thread_id: &str) {
              let Ok(tid) = thread_id.parse::<stitch_records::RecordId>() else {
                return;
              };
              let Ok((root, _)) = s.thread_place(&tid) else {
                return;
              };
              let _ = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                crate::weave::reach(s, peer, root.repo()),
              )
              .await;
              let state = s.state().clone();
              let _ = tokio::task::spawn_blocking(move || {
                let _ = state.index.lock().expect("index lock").refresh(&root);
              })
              .await;
            }

            async fn wait_local_running(s: &Shared, feed: &str) {
              loop {
                let st = s.live.status(feed);
                if st.running {
                  return;
                }
                s.live
                  .status_change(feed, st, std::time::Duration::from_secs(60))
                  .await;
              }
            }

            let mut mirrored_open = false;
            let mut last_peer: Option<String> = None;
            let mut cursors: std::collections::HashMap<(String, String), u64> =
              std::collections::HashMap::new();
            // `(peer, feed, turn_start)` whose turn already ended: do not
            // replay it while the cached working sample still reports the same
            // turn, waiting until the sample clears or a newer turn starts.
            let mut completed: Option<(String, String, Option<u64>)> = None;
            loop {
              let notified = s.remote_working.notified();
              tokio::pin!(notified);
              notified.as_mut().enable();
              s.remote_working.evict_stale(&s);
              let Some((peer, entry)) = crate::elsewhere::effective_remote_working(&s, &feed)
              else {
                completed = None;
                if mirrored_open && !s.live.status(&feed).running {
                  if let Some(p) = last_peer.take() {
                    sync_from_peer(&s, &p, &feed).await;
                  }
                  if !s.live.status(&feed).running
                    && out
                      .send(text(
                        &json!({"event": {"thread": thread, "event": LiveEvent::Ended, "remote": true}}),
                      ))
                      .is_err()
                  {
                    return;
                  }
                  mirrored_open = false;
                }
                tokio::select! {
                  () = notified => {}
                  () = tokio::time::sleep(std::time::Duration::from_secs(25)) => {
                    if out.is_closed() {
                      return;
                    }
                  }
                }
                continue;
              };
              if s.live.status(&feed).running {
                mirrored_open = false;
                last_peer = None;
                tokio::select! {
                  () = notified => {}
                  () = tokio::time::sleep(std::time::Duration::from_secs(25)) => {
                    if out.is_closed() {
                      return;
                    }
                  }
                }
                continue;
              }
              // Host-only entry (e.g. a room host advertising a participant
              // whose loop runs on a third node): wait for the executor sample
              // instead of polling a host that has no feed for this thread.
              if !entry.loop_here {
                tokio::select! {
                  () = notified => {}
                  () = tokio::time::sleep(std::time::Duration::from_secs(25)) => {
                    if out.is_closed() {
                      return;
                    }
                  }
                }
                continue;
              }
              // Do not re-attach to the exact turn that just ended while the
              // cached peer sample is still catching up.
              if completed
                .as_ref()
                .is_some_and(|(p, f, ts)| p == &peer && f == &feed && *ts == entry.turn_start)
              {
                tokio::select! {
                  () = notified => {}
                  () = wait_local_running(&s, &feed) => {}
                  () = tokio::time::sleep(std::time::Duration::from_secs(2)) => {
                    if out.is_closed() {
                      return;
                    }
                  }
                }
                continue;
              }
              let Ok(tid) = feed.parse::<stitch_records::RecordId>() else {
                return;
              };
              let key = (peer.clone(), feed.clone());
              let prev_cursor = cursors.get(&key).copied();
              let mut remote_after = if let Some(prev) = prev_cursor {
                Some(prev.max(entry.turn_start.unwrap_or(0)))
              } else if let Some(start) = entry.turn_start {
                Some(start)
              } else {
                let init = tokio::select! {
                  biased;
                  () = wait_local_running(&s, &feed) => {
                    mirrored_open = false;
                    last_peer = None;
                    continue;
                  }
                  res = crate::elsewhere::follow_peer(&s, &peer, &tid, None) => res,
                };
                let Some(init) = init else {
                  tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                  if out.is_closed() {
                    return;
                  }
                  continue;
                };
                if !init.running {
                  if mirrored_open && !s.live.status(&feed).running {
                    sync_from_peer(&s, &peer, &feed).await;
                    if !s.live.status(&feed).running
                      && out
                        .send(text(
                          &json!({"event": {"thread": thread, "event": LiveEvent::Ended, "remote": true}}),
                        ))
                        .is_err()
                    {
                      return;
                    }
                    mirrored_open = false;
                  }
                  cursors.insert(key.clone(), init.next);
                  completed = Some((peer.clone(), feed.clone(), entry.turn_start));
                  last_peer = None;
                  s.remote_working.poll_peer_now(&s, &peer);
                  tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                  if out.is_closed() {
                    return;
                  }
                  continue;
                }
                Some(init.next)
              };
              if let Some(next) = remote_after {
                cursors.insert(key.clone(), next);
              }
              last_peer = Some(peer.clone());
              let mut sent_ended = false;
              loop {
                if out.is_closed() {
                  return;
                }
                if s.live.status(&feed).running {
                  mirrored_open = false;
                  last_peer = None;
                  break;
                }
                let Ok(tid) = feed.parse::<stitch_records::RecordId>() else {
                  return;
                };
                let followed = tokio::select! {
                  biased;
                  () = wait_local_running(&s, &feed) => {
                    mirrored_open = false;
                    last_peer = None;
                    break;
                  }
                  res = crate::elsewhere::follow_peer(&s, &peer, &tid, remote_after) => res,
                };
                let Some(f) = followed else {
                  // Transient error: keep cursor and do not send `gap`, which
                  // would reload an unsynced transcript and erase streamed text.
                  s.remote_working.poll_peer_now(&s, &peer);
                  tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                  break;
                };
                if s.live.status(&feed).running {
                  mirrored_open = false;
                  last_peer = None;
                  break;
                }
                remote_after = Some(f.next);
                cursors.insert((peer.clone(), feed.clone()), f.next);
                let mut moved = None;
                let mut local_took_over = false;
                for event in f.events {
                  match &event {
                    LiveEvent::Ended => {
                      sync_from_peer(&s, &peer, &feed).await;
                      if s.live.status(&feed).running {
                        mirrored_open = false;
                        last_peer = None;
                        local_took_over = true;
                        break;
                      }
                      sent_ended = true;
                      mirrored_open = false;
                    }
                    LiveEvent::Compacted(c) => {
                      if c.to == feed {
                        continue;
                      }
                      sync_from_peer(&s, &peer, &feed).await;
                      if s.live.status(&feed).running {
                        mirrored_open = false;
                        last_peer = None;
                        local_took_over = true;
                        break;
                      }
                      moved = Some(c.to.clone());
                    }
                    _ => {
                      mirrored_open = true;
                    }
                  }
                  if out
                    .send(text(
                      &json!({"event": {"thread": thread, "event": event, "remote": true}}),
                    ))
                    .is_err()
                  {
                    return;
                  }
                }
                if local_took_over {
                  break;
                }
                if let Some(to) = moved {
                  feed = to.clone();
                  let _ = feed_tx.send(to);
                  remote_after = Some(0);
                  cursors.insert((peer.clone(), feed.clone()), 0);
                  completed = None;
                  continue;
                }
                if f.gap
                  && out
                    .send(text(
                      &json!({"event": {"thread": thread, "gap": true, "remote": true}}),
                    ))
                    .is_err()
                {
                  return;
                }
                if !f.running {
                  if mirrored_open && !sent_ended && !s.live.status(&feed).running {
                    sync_from_peer(&s, &peer, &feed).await;
                    if !s.live.status(&feed).running {
                      let _ = out.send(text(
                        &json!({"event": {"thread": thread, "event": LiveEvent::Ended, "remote": true}}),
                      ));
                    }
                    mirrored_open = false;
                  }
                  completed = Some((peer.clone(), feed.clone(), entry.turn_start));
                  last_peer = None;
                  s.remote_working.poll_peer_now(&s, &peer);
                  break;
                }
              }
            }
          }
        };
        let _remote = AbortOnDrop(tokio::spawn(remote));
        loop {
          let f = crate::elsewhere::follow_here(&s, &feed, after, None).await;
          after = Some(f.next);
          // Compacted meanwhile: said (the client switches to the new
          // thread), then the new thread's feed is followed from its
          // start, which holds the same `Compacted` first (not said again).
          let mut moved = None;
          // The first answer (`after` none) only says where the feed stands.
          for event in f.events {
            if let LiveEvent::Compacted(c) = &event {
              if c.to == feed {
                continue;
              }
              moved = Some(c.to.clone());
            }
            let sent = out.send(text(&json!({"event": {"thread": thread, "event": event}})));
            if sent.is_err() {
              return;
            }
          }
          if let Some(to) = moved {
            feed = to.clone();
            let _ = feed_tx.send(to);
            after = Some(0);
            continue;
          }
          if f.gap {
            let sent = out.send(text(&json!({"event": {"thread": thread, "gap": true}})));
            if sent.is_err() {
              return;
            }
          }
        }
      });
      if let Some(old) = following.insert(f.thread, task) {
        old.abort();
      }
    } else if let Some(f) = m.unfollow {
      if let Some(old) = following.remove(&f.thread) {
        old.abort();
      }
    } else if let Some(w) = m.watch {
      if !greeted {
        say(None, "the first message is `Hello`".into());
        break;
      }
      // Again: a resync, from a snapshot numbered 1.
      watching.store(true, std::sync::atomic::Ordering::SeqCst);
      if let Some(old) = watch.replace(tokio::spawn(deltas(
        s.clone(),
        out.clone(),
        w.limit,
        calls.clone(),
      ))) {
        old.abort();
      }
    } else if let Some(c) = m.calls {
      if !greeted {
        say(None, "the first message is `Hello`".into());
        break;
      }
      let added: Vec<String> = {
        let mut set = calls.lock().expect("calls lock");
        let added = c
          .threads
          .iter()
          .filter(|t| !set.contains(*t))
          .cloned()
          .collect();
        *set = c.threads.into_iter().collect();
        added
      };
      for (thread, in_flight) in s.apps.live.feed.calls_of(&added) {
        let _ = out.send(text(
          &json!({"call": {"thread": thread, "in_flight": in_flight}}),
        ));
      }
    } else {
      say(
        m.id,
        if relay.is_some() {
          "nothing to do: `request`, `follow`, `unfollow`, `watch`, `calls`, `blob_get`, \
           `blob_put`, `app_fetch` or `logout`"
            .into()
        } else {
          "nothing to do: `request`, `follow`, `unfollow`, `watch` or `calls`".into()
        },
      );
    }
  }
  for (_, t) in following {
    t.abort();
  }
  changes.abort();
  if let Some(w) = watch {
    w.abort();
  }
  // Its lanes close their connections to the node's handler; chats there
  // go on to their end, as when a socket's client leaves.
  running.abort_all();
  if cut {
    // Nothing more goes out: queued frames are dropped with the writer,
    // and the socket closes as its halves drop.
    writer.abort();
    return;
  }
  let _ = out.send(Message::Close(None));
  drop(out);
  // What was queued goes, for a while: a writer that stalls (a peer that
  // reads nothing) is dropped with the socket.
  let mut writer = writer;
  if tokio::time::timeout(DRAIN, &mut writer).await.is_err() {
    writer.abort();
  }
}

/// A `blob_get`'s hash: `blake3:<hex>`, or the hex alone.
pub(crate) fn blob_hash(text: &str) -> Option<stitch_records::BlobHash> {
  if text.len() > 71 {
    return None;
  }
  match text.strip_prefix("blake3:") {
    Some(_) => text.parse().ok(),
    None => format!("blake3:{text}").parse().ok(),
  }
}

/// The node's apps token (`apps.token`): the running server's, else the
/// file's; empty when there is none.
pub(crate) fn apps_token(s: &Arc<Shared>) -> String {
  if let Some(d) = s.apps.desktop.get() {
    return d.secret().to_owned();
  }
  std::fs::read_to_string(s.data.join("apps.token"))
    .map(|t| t.trim().to_owned())
    .unwrap_or_default()
}

/// Whether `bytes` hold the token (as written, or upper-cased).
pub(crate) fn contains_token(bytes: &[u8], token: &str) -> bool {
  if token.len() < 16 {
    return false;
  }
  let lower = token.as_bytes();
  let upper = token.to_ascii_uppercase();
  bytes
    .windows(lower.len())
    .any(|w| w == lower || w == upper.as_bytes())
}

/// `blob_get` through a relay: the blob (fetched from a peer when this node
/// does not hold it), its type by its bytes (an image's, else
/// `application/octet-stream`), base64; at most `relay::MAX_BLOB`.
async fn relay_blob_get(s: &Arc<Shared>, req: u64, hash: stitch_records::BlobHash) -> Value {
  use base64::Engine;
  let fail = |why: &str| json!({"req": req, "ok": false, "error": why});
  if !s.state().blobs.contains(&hash) {
    // From a peer, refused there if it is larger than the relay takes.
    crate::node::fetch_blob_capped(s, &hash, super::relay::MAX_BLOB as u64).await;
  }
  let path = s.state().blobs.path(&hash);
  match tokio::fs::metadata(&path).await {
    Ok(m) if m.len() > super::relay::MAX_BLOB as u64 => {
      return fail("too large for the relay (14 MB at most)");
    }
    Ok(_) => {}
    Err(_) => return fail("no such file"),
  }
  let Ok(bytes) = tokio::fs::read(&path).await else {
    return fail("no such file");
  };
  if bytes.len() > super::relay::MAX_BLOB {
    return fail("too large for the relay (14 MB at most)");
  }
  // The node's token never leaves, not even inside a file: frames are
  // redacted at the socket's way out, base64 hides it from that.
  let token = apps_token(s);
  let Ok((bytes, holds)) = tokio::task::spawn_blocking(move || {
    let holds = contains_token(&bytes, &token);
    (bytes, holds)
  })
  .await
  else {
    return fail("the file could not be checked");
  };
  if holds {
    return fail("this file holds the node's apps token: not sent to a remote browser");
  }
  let mime = stitch_providers::media::sniff_image(&bytes).unwrap_or("application/octet-stream");
  json!({
    "req": req,
    "ok": true,
    "mime": mime,
    "data": base64::engine::general_purpose::STANDARD.encode(&bytes),
  })
}

/// `blob_put` through a relay: a file the user attached, stored; its hash
/// (`blake3:…`), which `Request::Chat` takes.
async fn relay_blob_put(s: &Arc<Shared>, p: BlobPut, read_only: bool) -> Value {
  use base64::Engine;
  let fail = |why: &str| json!({"req": p.req, "ok": false, "error": why});
  if read_only {
    return fail(super::remote::READ_ONLY);
  }
  if p.data.len() > super::relay::MAX_BLOB.div_ceil(3) * 4 + 4 {
    return fail("a file of at most 14 MB through the relay");
  }
  let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(p.data.as_bytes()) else {
    return fail("not base64");
  };
  if bytes.is_empty() {
    return fail("an empty file");
  }
  if bytes.len() > super::relay::MAX_BLOB {
    return fail("a file of at most 14 MB through the relay");
  }
  let kind = match stitch_providers::media::sniff_image(&bytes) {
    Some(k) => k.to_owned(),
    None => crate::node::file_type(p.name.as_deref(), &bytes),
  };
  let n = bytes.len();
  let state = s.state().clone();
  match tokio::task::spawn_blocking(move || state.blobs.put_bytes(&bytes)).await {
    Ok(Ok(hash)) => json!({
      "req": p.req,
      "ok": true,
      "hash": hash.to_string(),
      "type": kind,
      "bytes": n,
    }),
    Ok(Err(e)) => fail(&e.to_string()),
    Err(_) => fail("the store did not answer"),
  }
}

#[cfg(test)]
mod tests {
  use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
  use std::time::Duration;

  use super::*;

  async fn node(dir: &std::path::Path) -> crate::node::NodeHandle {
    let c = crate::config::Config {
      node: Some("mbp".into()),
      discovery: Some("local".into()),
      sync_interval_secs: Some(0),
      // A test node never takes the fixed port 7177.
      apps: Some(crate::config::AppsSettings {
        port: Some(0),
        ..Default::default()
      }),
      ..Default::default()
    };
    c.save(dir).unwrap();
    crate::start(dir).await.unwrap()
  }

  /// The next frame of `rx` that is a `list` push, within `wait`.
  async fn next_list(rx: &mut mpsc::UnboundedReceiver<Message>, wait: Duration) -> Option<Value> {
    let end = tokio::time::Instant::now() + wait;
    loop {
      let m = tokio::time::timeout_at(end, rx.recv()).await.ok()??;
      if let Message::Text(t) = m {
        let v: Value = serde_json::from_str(t.as_str()).unwrap();
        if v.get("list").is_some() {
          return Some(v["list"].clone());
        }
      }
    }
  }

  /// Deltas (`watch`): a call starting in a running thread pushes nothing to
  /// the list (only to who watches that thread's calls), and a change of a
  /// row is one delta with that row alone.
  #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
  async fn a_running_call_is_no_list_traffic_and_a_row_change_is_one_delta() {
    use stitch_records::{Author, Draft};
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    let root = stitch_store::RecordRoot::init(
      &dir.path().join("home"),
      "home".parse().unwrap(),
      stitch_store::Role::Home,
    )
    .unwrap();
    stitch_store::Index::open(&data.join("index.sqlite"))
      .unwrap()
      .refresh(&root)
      .unwrap();
    let node = node(&data).await;
    let s = node.shared().clone();
    let me = s.state().node.clone();
    let home = s.state().home().unwrap();
    let mut ids = Vec::new();
    for title in ["one", "two"] {
      let r = home
        .publish(
          &me,
          Draft::new("thread", Author::user(me.clone()))
            .unwrap()
            .body(format!("# {title}\n")),
        )
        .unwrap();
      ids.push(r.id);
    }
    s.state().index.lock().unwrap().refresh(&home).unwrap();
    let thread = ids[0].clone();
    // Its loop runs here (a turn starting): a row change, said once.
    s.detached
      .starting
      .lock()
      .unwrap()
      .insert(thread.to_string(), String::new());

    let (out, mut rx) = mpsc::unbounded_channel::<Message>();
    let calls: Arc<Mutex<std::collections::HashSet<String>>> = Arc::default();
    let task = tokio::spawn(deltas(s.clone(), out.into(), Some(300), calls.clone()));
    let first = next_list(&mut rx, Duration::from_secs(10))
      .await
      .expect("the list");
    assert_eq!(first["v"], 1);
    let rows = first["reset"]["threads"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "{first}");
    // Settle: what the first passes see (the loop starting) comes now.
    let mut last = 1;
    while let Some(l) = next_list(&mut rx, Duration::from_millis(2500)).await {
      assert_eq!(l["v"].as_u64(), Some(last + 1), "numbered on: {l}");
      last += 1;
    }

    // A call starts and ends, several times: no list traffic.
    let call = |n: u32| {
      let ev = stitch_records::Event::ToolCall(stitch_records::ToolCall {
        id: format!("c{n}"),
        at: jiff::Timestamp::now(),
        name: "shell_run".into(),
        input: json!({"command": format!("sleep {n}")}),
      });
      json!({
        "pid": std::process::id(), "prev": null, "msg_n": 0,
        "events": [ev.to_value()],
        "running": {"id": format!("c{n}"), "since": jiff::Timestamp::now().to_string()},
      })
      .to_string()
    };
    let key = format!("pending-step:{thread}");
    for n in 0..3 {
      s.state()
        .index
        .lock()
        .unwrap()
        .set_local(&key, Some(&call(n)))
        .unwrap();
      tokio::time::sleep(Duration::from_millis(1200)).await;
    }
    assert_eq!(
      next_list(&mut rx, Duration::from_millis(1500)).await,
      None,
      "a running call is not a list change"
    );
    // Watched, the thread's call is heard.
    calls.lock().unwrap().insert(thread.to_string());
    s.state()
      .index
      .lock()
      .unwrap()
      .set_local(&key, Some(&call(9)))
      .unwrap();
    let mut heard = false;
    let end = tokio::time::Instant::now() + Duration::from_secs(5);
    while let Ok(Some(Message::Text(t))) = tokio::time::timeout_at(end, rx.recv()).await {
      let v: Value = serde_json::from_str(t.as_str()).unwrap();
      assert!(v.get("list").is_none(), "{v}");
      if v["call"]["thread"] == thread.to_string() {
        assert_eq!(v["call"]["in_flight"]["name"], "shell_run", "{v}");
        heard = true;
        break;
      }
    }
    assert!(heard, "the watched thread's call");

    // The other thread renamed: one delta, its row alone.
    crate::meta::set(
      &s,
      &ids[1],
      "title",
      "renamed".into(),
      Author::user(me.clone()),
    )
    .unwrap();
    let d = next_list(&mut rx, Duration::from_secs(5))
      .await
      .expect("a delta");
    assert_eq!(d["v"].as_u64(), Some(last + 1), "{d}");
    let up = d["upsert"].as_array().unwrap();
    assert_eq!(up.len(), 1, "{d}");
    assert_eq!(up[0]["id"], ids[1].to_string());
    assert_eq!(up[0]["title"], "renamed");
    assert!(d.get("reset").is_none());
    assert_eq!(
      next_list(&mut rx, Duration::from_millis(2500)).await,
      None,
      "one delta"
    );
    task.abort();
    node.stop().await.unwrap();
  }

  /// Before and after deltas, on a copy of a node's data
  /// (`STITCH_PROFILE_DATA`, as `tests/list_profile.rs` makes it): a client
  /// on the home view while a thread works (a call starting every 1.5 s, a
  /// row change every 5 s), re-listing on `changed` as the client did
  /// (debounced 500 ms to 2 s: `Threads` 300 and the four live sections),
  /// then on deltas. Prints the process's CPU and the bytes pushed.
  /// `cargo test --release -p stitch-node --lib bench_home_view -- --ignored --nocapture`
  #[cfg(target_os = "linux")]
  #[ignore]
  #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
  async fn bench_home_view_while_a_thread_works() {
    use stitch_records::Author;
    let Ok(src) = std::env::var("STITCH_PROFILE_DATA") else {
      return;
    };
    let secs: u64 = std::env::var("STITCH_BENCH_SECS")
      .ok()
      .and_then(|v| v.parse().ok())
      .unwrap_or(40);
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::copy(
      std::path::Path::new(&src).join("index.sqlite"),
      data.join("index.sqlite"),
    )
    .unwrap();
    let node = node(&data).await;
    let s = node.shared().clone();
    let me = s.state().node.clone();
    let thread = s.state().index.lock().unwrap().listed_threads().unwrap()[0]
      .0
      .id
      .clone();
    s.detached
      .starting
      .lock()
      .unwrap()
      .insert(thread.to_string(), String::new());
    let cpu = || {
      let f: Vec<u64> = std::fs::read_to_string("/proc/self/stat")
        .unwrap()
        .rsplit(')')
        .next()
        .unwrap()
        .split_whitespace()
        .map(|v| v.parse().unwrap_or(0))
        .collect();
      f[11] + f[12]
    };
    let work = |s: Arc<Shared>, until: tokio::time::Instant| {
      let (thread, me) = (thread.clone(), me.clone());
      tokio::spawn(async move {
        let key = format!("pending-step:{thread}");
        let mut n = 0u32;
        while tokio::time::Instant::now() < until {
          n += 1;
          let ev = stitch_records::Event::ToolCall(stitch_records::ToolCall {
            id: format!("c{n}"),
            at: jiff::Timestamp::now(),
            name: "shell_run".into(),
            input: json!({"command": format!("step {n}")}),
          });
          let v = json!({"pid": std::process::id(), "prev": null, "msg_n": 0, "events": [ev.to_value()],
            "running": {"id": format!("c{n}"), "since": jiff::Timestamp::now().to_string()}});
          s.state()
            .index
            .lock()
            .unwrap()
            .set_local(&key, Some(&v.to_string()))
            .unwrap();
          if n.is_multiple_of(3) {
            let s2 = s.clone();
            let (t, me) = (thread.clone(), me.clone());
            let _ = tokio::task::spawn_blocking(move || {
              crate::meta::set(
                &s2,
                &t,
                "note",
                format!("step {n}").into(),
                Author::user(me),
              )
            })
            .await;
          }
          tokio::time::sleep(Duration::from_millis(1500)).await;
        }
      })
    };
    // Settle after the start (schedules, resumes).
    tokio::time::sleep(Duration::from_secs(10)).await;
    for mode in ["changed", "deltas"] {
      let (out, mut rx) = mpsc::unbounded_channel::<Message>();
      let until = tokio::time::Instant::now() + Duration::from_secs(secs);
      let bytes = Arc::new(AtomicUsize::new(0));
      let client = if mode == "changed" {
        let (s, bytes) = (s.clone(), bytes.clone());
        tokio::spawn(async move {
          let pushes = tokio::spawn(push_changes(s.clone(), out.into(), CHANGED_EVERY));
          loop {
            // The client's debounce: 500 ms after the last, 2 s at most.
            let Some(_) = rx.recv().await else { break };
            let first = tokio::time::Instant::now();
            loop {
              match tokio::time::timeout(Duration::from_millis(500), rx.recv()).await {
                Ok(Some(_)) if first.elapsed() < Duration::from_secs(2) => continue,
                _ => break,
              }
            }
            let q = "all=1&every=1&limit=300".to_owned();
            let mut n = s
              .list_read(move |s| crate::apps::live::threads(&s, None, &q))
              .await
              .unwrap()
              .unwrap()
              .to_string()
              .len();
            n += s
              .list_read(|s| crate::apps::live::attention(&s))
              .await
              .unwrap()
              .to_string()
              .len();
            n += crate::apps::live::jobs(&s).await.to_string().len();
            n += s
              .list_read(|s| crate::apps::live::schedules(&s, ""))
              .await
              .unwrap()
              .to_string()
              .len();
            n += s
              .list_read(|s| crate::loose::live(&s))
              .await
              .unwrap()
              .to_string()
              .len();
            bytes.fetch_add(n, SeqCst);
          }
          pushes.abort();
        })
      } else {
        let calls: Arc<Mutex<std::collections::HashSet<String>>> = Arc::default();
        calls.lock().unwrap().insert(thread.to_string());
        let task = tokio::spawn(deltas(s.clone(), out.into(), Some(300), calls));
        let bytes = bytes.clone();
        tokio::spawn(async move {
          let mut first = true;
          while let Some(m) = rx.recv().await {
            if let Message::Text(t) = m {
              if first {
                first = false;
                continue;
              } // the snapshot, on connecting
              bytes.fetch_add(t.len(), SeqCst);
            }
          }
          task.abort();
        })
      };
      tokio::time::sleep(Duration::from_secs(3)).await;
      let (c0, t0) = (cpu(), std::time::Instant::now());
      bytes.store(0, SeqCst);
      let w = work(s.clone(), until);
      let _ = w.await;
      let dt = t0.elapsed().as_secs_f64();
      let ticks = (cpu() - c0) as f64;
      println!(
        "{mode:8}: {:5.1}% of a core, {:8.0} B/s to the client",
        ticks / dt,
        bytes.load(SeqCst) as f64 / dt
      );
      client.abort();
      tokio::time::sleep(Duration::from_secs(3)).await;
    }
    node.stop().await.unwrap();
  }

  /// A remote queue is bounded in bytes as in frames: past either, the
  /// frame is refused and the connection told to cut off.
  #[tokio::test]
  async fn the_remote_queue_is_bounded_in_bytes() {
    let (tx, mut rx) = mpsc::unbounded_channel::<Message>();
    let out = Out::new(tx, 10, 100);
    let cut = out.overflow.clone();
    let told = cut.notified();
    tokio::pin!(told);
    told.as_mut().enable();
    assert!(out.send(Message::text("x".repeat(60))).is_ok());
    assert!(
      out.send(Message::text("y".repeat(60))).is_err(),
      "over 100 bytes"
    );
    tokio::time::timeout(Duration::from_secs(1), told)
      .await
      .expect("cut off");
    // What the writer took no longer counts.
    let m = rx.recv().await.unwrap();
    out.bytes.fetch_sub(frame_len(&m), SeqCst);
    out.queued.fetch_sub(1, SeqCst);
    assert!(out.send(Message::text("z".repeat(60))).is_ok());
  }

  /// A blob read waits while the socket has too much queued, and goes on
  /// as the writer sends it.
  #[tokio::test]
  async fn a_blob_read_waits_for_the_queue_to_drain() {
    let (tx, mut rx) = mpsc::unbounded_channel::<Message>();
    let out = Out::new(tx, 10, 1000);
    out.send(Message::text("x".repeat(300))).unwrap();
    out.send(Message::text("y".repeat(300))).unwrap();
    // Under the mark at once.
    tokio::time::timeout(Duration::from_millis(100), out.drained_below(700))
      .await
      .expect("under the mark");
    let waiting = {
      let out = out.clone();
      tokio::spawn(async move { out.drained_below(500).await })
    };
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!waiting.is_finished(), "600 bytes queued: it waits");
    // The writer sends one frame (as `session`'s does).
    let m = rx.recv().await.unwrap();
    out.bytes.fetch_sub(frame_len(&m), SeqCst);
    out.queued.fetch_sub(1, SeqCst);
    out.drained.notify_waiters();
    tokio::time::timeout(Duration::from_secs(1), waiting)
      .await
      .expect("drained")
      .unwrap();
  }

  #[test]
  fn blob_reads_name_a_hash_or_nothing() {
    let hex = "ab".repeat(32);
    assert!(blob_hash(&hex).is_some());
    assert_eq!(blob_hash(&format!("blake3:{hex}")), blob_hash(&hex));
    for bad in [
      "",
      "nothex",
      "../etc/passwd",
      &"AB".repeat(32),
      &format!("{hex}0"),
    ] {
      assert!(blob_hash(bad).is_none(), "{bad}");
    }
    assert!(blob_hash(&"a".repeat(10_000)).is_none());
  }

  #[test]
  fn the_token_is_found_inside_a_file() {
    let t = "0123456789abcdef0123456789abcdef";
    assert!(contains_token(format!("a={t}\n").as_bytes(), t));
    assert!(contains_token(t.to_uppercase().as_bytes(), t));
    assert!(!contains_token(&t.as_bytes()[1..], t));
    assert!(
      !contains_token(b"anything", ""),
      "no token: nothing to find"
    );
  }

  /// A burst of changes comes as a push at once and one more after the
  /// quiet interval, never one per change; the last change is not lost.
  #[tokio::test]
  async fn changed_pushes_are_coalesced() {
    let dir = tempfile::tempdir().unwrap();
    let node = node(&dir.path().join("data")).await;
    let s = node.shared().clone();
    let (out, mut rx) = mpsc::unbounded_channel::<Message>();
    let every = Duration::from_millis(300);
    let task = tokio::spawn(push_changes(s.clone(), out.into(), every));
    tokio::time::sleep(Duration::from_millis(100)).await;
    // 100 changes in about 200 ms.
    for _ in 0..100 {
      s.apps.live.bump(&["threads"]);
      tokio::time::sleep(Duration::from_millis(2)).await;
    }
    tokio::time::sleep(every * 3).await;
    let mut got = 0;
    while rx.try_recv().is_ok() {
      got += 1;
    }
    assert!(
      (2..=3).contains(&got),
      "100 changes in 200 ms with a 300 ms interval: a push now and one after, got {got}"
    );
    // Quiet: nothing more; then one change is one push, at once.
    s.apps.live.bump(&["jobs"]);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(rx.try_recv().is_ok());
    assert!(rx.try_recv().is_err());
    task.abort();
    node.stop().await.unwrap();
  }

  /// List reads of the node run on the blocking pool a few at a time: the
  /// rest wait as futures, so a flood cannot fill the pool.
  #[tokio::test]
  async fn list_reads_are_bounded() {
    let dir = tempfile::tempdir().unwrap();
    let node = node(&dir.path().join("data")).await;
    let s = node.shared().clone();
    let (now, peak) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let mut all = Vec::new();
    for _ in 0..200 {
      let (s, now, peak) = (s.clone(), now.clone(), peak.clone());
      all.push(tokio::spawn(async move {
        s.list_read(move |_| {
          let n = now.fetch_add(1, SeqCst) + 1;
          peak.fetch_max(n, SeqCst);
          std::thread::sleep(Duration::from_millis(5));
          now.fetch_sub(1, SeqCst);
        })
        .await
        .unwrap();
      }));
    }
    for t in all {
      t.await.unwrap();
    }
    let peak = peak.load(SeqCst);
    assert!(
      (1..=crate::node::LIST_READS).contains(&peak),
      "at most {} at once, saw {peak}",
      crate::node::LIST_READS
    );
    node.stop().await.unwrap();
  }

  /// Remote non-detached rooms, room participants and 1:1 chats reported via
  /// `PeerWorking` show as working in `state_of`, `rooms::info`, the
  /// dashboard's `live::threads(all=1)` list (with remote `in_flight`), and
  /// WebSocket `deltas` when they start and stop.
  #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
  async fn remote_working_surfaces_rooms_and_non_detached_threads_in_dashboard_and_deltas() {
    use crate::elsewhere::{WorkingCall, WorkingEntry};
    use stitch_records::{Author, Draft, Ref};

    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    let root = stitch_store::RecordRoot::init(
      &dir.path().join("home"),
      "home".parse().unwrap(),
      stitch_store::Role::Home,
    )
    .unwrap();
    stitch_store::Index::open(&data.join("index.sqlite"))
      .unwrap()
      .refresh(&root)
      .unwrap();
    let node = node(&data).await;
    let s = node.shared().clone();
    let me = s.state().node.clone();
    let home = s.state().home().unwrap();

    // Non-detached room, non-detached participant, 1:1 chat, and a detached thread that reported done.
    let room = home
      .publish(
        &me,
        Draft::new("thread", Author::user(me.clone()))
          .unwrap()
          .field("room", true)
          .unwrap()
          .body("# Review room\n"),
      )
      .unwrap()
      .id;
    let part = home
      .publish(
        &me,
        Draft::new("thread", Author::user(me.clone()))
          .unwrap()
          .field("in_room", room.to_string())
          .unwrap()
          .reference("spawned-by", Ref::to(room.clone()))
          .unwrap()
          .body("# Opus · Review room\n"),
      )
      .unwrap()
      .id;
    let chat = home
      .publish(
        &me,
        Draft::new("thread", Author::user(me.clone()))
          .unwrap()
          .body("# Direct chat\n"),
      )
      .unwrap()
      .id;
    let detached_done = home
      .publish(
        &me,
        Draft::new("thread", Author::user(me.clone()))
          .unwrap()
          .field("detached", true)
          .unwrap()
          .field("goal", "Finished worker")
          .unwrap()
          .body("# Finished worker\n"),
      )
      .unwrap()
      .id;
    home
      .publish(
        &me,
        Draft::new(stitch_records::kinds::REPORT, Author::node(me.clone()))
          .unwrap()
          .field("final", true)
          .unwrap()
          .field("outcome", "done")
          .unwrap()
          .reference("thread", Ref::to(detached_done.clone()))
          .unwrap()
          .body("# done\n"),
      )
      .unwrap();
    s.state().index.lock().unwrap().refresh(&home).unwrap();

    // Before remote_working is populated: non-detached threads are idle and absent from dashboard.
    assert_eq!(crate::weave::state_of(&s, &room).1, "idle");
    assert_eq!(crate::weave::state_of(&s, &part).1, "idle");
    assert_eq!(crate::weave::state_of(&s, &chat).1, "idle");
    assert_eq!(crate::rooms::info(&s, &room).unwrap()["running"], false);

    let call = WorkingCall {
      id: "call-1".into(),
      name: "shell_run".into(),
      headline: "$ cargo test".into(),
      summary: "cargo test".into(),
      since: Some("2026-12-30T15:00:00Z".into()),
    };
    let stale_call = WorkingCall {
      id: "call-stale".into(),
      name: "shell_run".into(),
      headline: "$ echo stale".into(),
      summary: "echo stale".into(),
      since: None,
    };
    s.remote_working.test_set(
      "peer-a",
      vec![
        WorkingEntry {
          thread: room.to_string(),
          running: true,
          starting: false,
          queued: 0,
          room: true,
          room_turn: false,
          loop_here: true,
          turn_start: Some(0),
          in_flight: None,
        },
        WorkingEntry {
          thread: part.to_string(),
          running: true,
          starting: false,
          queued: 0,
          room: false,
          room_turn: true,
          loop_here: true,
          turn_start: Some(0),
          in_flight: Some(call.clone()),
        },
        WorkingEntry {
          thread: chat.to_string(),
          running: true,
          starting: false,
          queued: 0,
          room: false,
          room_turn: false,
          loop_here: true,
          turn_start: Some(0),
          in_flight: None,
        },
        // A stale non-room entry for an already-reported detached thread must
        // not override its report, call, or effective working state.
        WorkingEntry {
          thread: detached_done.to_string(),
          running: true,
          starting: false,
          queued: 0,
          room: false,
          room_turn: false,
          loop_here: true,
          turn_start: None,
          in_flight: Some(stale_call),
        },
      ],
    );

    assert_eq!(crate::weave::state_of(&s, &room).1, "working");
    assert_eq!(crate::weave::state_of(&s, &part).1, "working");
    assert_eq!(crate::weave::state_of(&s, &chat).1, "working");
    assert_eq!(crate::weave::state_of(&s, &detached_done).1, "idle");
    assert!(crate::apps::live::running_call(&s, detached_done.as_str()).is_none());
    assert_eq!(crate::rooms::info(&s, &room).unwrap()["running"], true);

    // Dashboard query (`all=1`, without `every=1`) includes remote working room/participant/chat.
    let dash = crate::apps::live::threads(&s, None, "all=1&limit=100").unwrap();
    let rows = dash["threads"].as_array().unwrap();
    let find =
      |id: &stitch_records::RecordId| rows.iter().find(|r| r["id"] == id.as_str()).cloned();
    assert_eq!(find(&room).expect("room in dashboard")["state"], "working");
    let part_row = find(&part).expect("participant in dashboard");
    assert_eq!(part_row["state"], "working");
    assert_eq!(part_row["in_flight"]["headline"], "$ cargo test");
    assert_eq!(find(&chat).expect("chat in dashboard")["state"], "working");
    let done_row = find(&detached_done).expect("detached thread in dashboard");
    assert_eq!(done_row["state"], "idle");
    assert!(done_row["in_flight"].is_null());

    // WebSocket deltas push rows when a flag changes (e.g. detached_done joins
    // a room round with `room_turn: true`) and when remote_working clears them.
    let (out, mut rx) = mpsc::unbounded_channel::<Message>();
    let calls: Arc<Mutex<std::collections::HashSet<String>>> = Arc::default();
    let task = tokio::spawn(deltas(s.clone(), out.into(), Some(300), calls));
    let first = next_list(&mut rx, Duration::from_secs(10))
      .await
      .expect("initial snapshot");
    assert_eq!(
      first["reset"]["threads"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == room.as_str())
        .unwrap()["state"],
      "working"
    );
    // Flip detached_done from non-room to room_turn while ID stays in the set.
    s.remote_working.test_set(
      "peer-a",
      vec![
        WorkingEntry {
          thread: room.to_string(),
          running: true,
          starting: false,
          queued: 0,
          room: true,
          room_turn: false,
          loop_here: true,
          turn_start: Some(0),
          in_flight: None,
        },
        WorkingEntry {
          thread: part.to_string(),
          running: true,
          starting: false,
          queued: 0,
          room: false,
          room_turn: true,
          loop_here: true,
          turn_start: Some(0),
          in_flight: Some(call.clone()),
        },
        WorkingEntry {
          thread: detached_done.to_string(),
          running: true,
          starting: false,
          queued: 0,
          room: false,
          room_turn: true,
          loop_here: true,
          turn_start: None,
          in_flight: None,
        },
      ],
    );
    s.apps.live.bump(&["threads"]);
    let mut saw_detached_working = false;
    for _ in 0..4 {
      let Some(delta) = next_list(&mut rx, Duration::from_secs(5)).await else {
        break;
      };
      if let Some(up) = delta["upsert"].as_array()
        && up
          .iter()
          .any(|r| r["id"] == detached_done.as_str() && r["state"] == "working")
      {
        saw_detached_working = true;
        break;
      }
    }
    assert!(
      saw_detached_working,
      "flag flip to room_turn must dirty detached_done even while ID stays active"
    );

    s.remote_working.test_set("peer-a", Vec::new());
    s.apps.live.bump(&["threads"]);
    let mut saw_idle = false;
    for _ in 0..4 {
      let Some(delta) = next_list(&mut rx, Duration::from_secs(5)).await else {
        break;
      };
      if let Some(up) = delta["upsert"].as_array()
        && up
          .iter()
          .any(|r| r["id"] == room.as_str() && r["state"] == "idle")
        && up
          .iter()
          .any(|r| r["id"] == part.as_str() && r["state"] == "idle")
      {
        saw_idle = true;
        break;
      }
    }
    assert!(
      saw_idle,
      "clearing remote_working must upsert room & part to idle"
    );
    task.abort();
    node.stop().await.unwrap();
  }
}
