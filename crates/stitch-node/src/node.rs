//! The running node: the lock, the iroh endpoint, the sync loop and the
//! local socket.

use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use stitch_net::{BlobPolicy, Discovery, Net, NodeState, Peers, Policy, bind, load_or_create_key};
use stitch_providers::StopReason;
use stitch_records::{Attachment, BlobHash, RecordId, RepoId};
use stitch_store::{BlobStore, Index, RecordRoot, Role};
use tokio::net::UnixListener;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use crate::api::{self, Reply, Request};
use crate::chat::{self, ChatContext, ChatEvent, ChatInput, call_summary};
use crate::config::Config;
use crate::place::{self, Place};
use crate::tools::{ApprovalRequest, Approver, Decision, NodeTools, Rules, ShellTools, Shells};
use crate::toolset::{Entry, Selection};
use crate::{Error, Result, VERSION};

/// Unix socket paths are limited to about 104 bytes on macOS.
const MAX_SOCKET_PATH: usize = 100;

/// Threads' working folders in the data directory, one per thread with
/// no place (design §2.17).
pub const THREAD_FOLDERS: &str = "workdirs";

/// How a turn is told of the home directory: on a phone, the app's
/// container, which cannot be written.
/// What a turn is told of the thread it is: its ID, whose node is where
/// it started (a thread runs where it was continued last), and that
/// `threads` marks it. Said in every thread's context, so the same each
/// turn.
pub(crate) fn who_said(thread: &RecordId) -> String {
  format!(
    "\nThis thread is {thread}: that ID is you (the node in an ID is where a thread started, \
     not where it runs). `threads` marks it \"(you)\"; a report or a list naming it names \
     you, not another thread.\n"
  )
}

pub(crate) fn home_label(home: &Path) -> String {
  if stitch_shell::CAN_SPAWN {
    format!("home directory {}", home.display())
  } else {
    format!(
      "app container {} (not writable: not a place to write files)",
      home.display()
    )
  }
}

/// The node's socket: `node.sock` in the data directory, or where that
/// path is too long for a Unix socket, `/tmp/stitch-<uid>/<hash>.sock`, the
/// hash of the data directory's path. That directory must belong to this
/// user and be private to it, so no other user can stand in for the node.
pub fn socket_path(data: &Path) -> Result<PathBuf> {
  let inside = data.join("node.sock");
  if inside.as_os_str().len() <= MAX_SOCKET_PATH {
    return Ok(inside);
  }
  #[cfg(unix)]
  {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    std::fs::create_dir_all(data).map_err(Error::io(data.display()))?;
    let uid = std::fs::metadata(data)
      .map_err(Error::io(data.display()))?
      .uid();
    let dir = PathBuf::from(format!("/tmp/stitch-{uid}"));
    match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
      Ok(()) => {}
      Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
      Err(e) => return Err(Error::io(dir.display())(e)),
    }
    let meta = std::fs::symlink_metadata(&dir).map_err(Error::io(dir.display()))?;
    if !meta.is_dir() || meta.uid() != uid || meta.permissions().mode() & 0o077 != 0 {
      return Err(Error::Config(format!(
        "{} is not a private directory of this user; remove it, or use a shorter data directory path",
        dir.display()
      )));
    }
    let canonical = std::fs::canonicalize(data).map_err(Error::io(data.display()))?;
    let hash = blake3::hash(canonical.as_os_str().as_encoded_bytes()).to_hex();
    Ok(dir.join(format!("{}.sock", &hash[..16])))
  }
  #[cfg(not(unix))]
  Err(Error::Config(format!(
    "{}: path too long for a socket",
    inside.display()
  )))
}

/// The longest a stop or restart someone asked for waits for the node to
/// be idle (docs/self-improve.md §2.1, the drain): then it stops what
/// runs. 30 minutes; `STITCH_DRAIN_SECS` for tests. For a new build's
/// restart, which nobody asked for, it bounds two things: how long
/// commands in shells hold it, and, past [`restart_notice`], how long
/// threads are held at a step boundary before what still runs is cut. A
/// newer client's waits for idle.
pub(crate) fn drain() -> Duration {
  let secs = std::env::var("STITCH_DRAIN_SECS")
    .ok()
    .and_then(|s| s.parse().ok())
    .unwrap_or(30 * 60);
  Duration::from_secs(secs)
}

/// How long a new build's restart waits for idle. Then the user is told
/// (once: which build, what keeps the node busy, how to restart now), and
/// detached threads are held at their next step boundary, for the node to
/// come to idle, at most [`drain`]: then it stops what runs. 60 minutes;
/// `STITCH_RESTART_NOTICE_SECS` for tests.
pub fn restart_notice() -> Duration {
  let secs = std::env::var("STITCH_RESTART_NOTICE_SECS")
    .ok()
    .and_then(|s| s.parse().ok())
    .unwrap_or(60 * 60);
  Duration::from_secs(secs)
}

/// What a stopped node's process does next: start its successor.
#[derive(Clone, Debug)]
pub struct Restart {
  /// Why, for the log.
  pub why: String,
}

/// `<data>/restarting`: a node stopped to be started again (by its process
/// or its service) writes it before it lets go of the lock, so a client
/// finding no node waits for the successor rather than starting a node of
/// its own (with its own environment and sandbox). It counts for
/// [`RESTARTING_FOR`]; the successor removes it once it serves.
pub fn restarting_marker(data: &Path) -> PathBuf {
  data.join("restarting")
}

/// How long a `restarting` marker holds clients back.
pub const RESTARTING_FOR: Duration = Duration::from_secs(60);

/// Whether a restart's successor is due: the marker, fresh.
pub fn restart_due(data: &Path) -> bool {
  std::fs::metadata(restarting_marker(data))
    .and_then(|m| m.modified())
    .is_ok_and(|t| t.elapsed().is_ok_and(|e| e < RESTARTING_FOR))
}

/// `<data>/cut-shells.json`: what a stopping node cut in threads' shells
/// (design §2.2, issue nqxw), by thread, the note each is told at the next
/// start (then removed: told once).
fn cut_shells_file(data: &Path) -> PathBuf {
  data.join("cut-shells.json")
}

/// Before the shells close as the node stops: each thread whose shells
/// run something gets a note kept for the next start.
async fn keep_cut_shells(s: &Arc<Shared>) {
  let running = s.shells.running_by_thread().await;
  if running.is_empty() {
    return;
  }
  let restart = s.restart.lock().expect("restart lock").clone();
  let pending = s.pending();
  let (verb, why) = match (restart, pending) {
    (Some(r), _) => ("restarted", Some(r.why)),
    (None, why) => ("stopped", why),
  };
  let at = jiff::Zoned::now().strftime("%Y-%m-%d %H:%M").to_string();
  let why = why.map(|w| format!(" ({w})")).unwrap_or_default();
  let notes: Vec<serde_json::Value> = running
    .into_iter()
    .map(|(thread, what)| {
      let text = format!(
        "[Stitch: the node {verb}{why} at {at} and cut what ran in your shells: {}; the \
         sessions are gone: start again what you still need.]",
        what.join("; ")
      );
      serde_json::json!({"thread": thread.to_string(), "text": s.vault.redact(&text)})
    })
    .collect();
  let file = cut_shells_file(&s.data);
  // Notes an earlier stop left untold (none started since) are kept too.
  let mut all: Vec<serde_json::Value> = std::fs::read(&file)
    .ok()
    .and_then(|b| serde_json::from_slice(&b).ok())
    .unwrap_or_default();
  all.extend(notes);
  match serde_json::to_vec(&all) {
    Ok(b) => {
      if let Err(e) = std::fs::write(&file, b) {
        eprintln!("{}: {e}", file.display());
      }
    }
    Err(e) => eprintln!("{}: {e}", file.display()),
  }
}

/// At start, once threads resume: the notes `keep_cut_shells` left, told
/// as a job's end is (woven, or waking the thread), once.
fn tell_cut_shells(s: &Arc<Shared>) {
  let file = cut_shells_file(&s.data);
  let Ok(bytes) = std::fs::read(&file) else {
    return;
  };
  if let Err(e) = std::fs::remove_file(&file) {
    eprintln!("{}: {e}", file.display());
    return;
  }
  let notes: Vec<serde_json::Value> = serde_json::from_slice(&bytes).unwrap_or_default();
  for n in notes {
    let (Some(thread), Some(text)) = (
      n.get("thread")
        .and_then(serde_json::Value::as_str)
        .and_then(|t| t.parse::<RecordId>().ok()),
      n.get("text").and_then(serde_json::Value::as_str),
    ) else {
      continue;
    };
    eprintln!("thread {thread}: told what the last stop cut in its shells");
    crate::detached::notify(s, &thread, text.to_owned(), Vec::new());
  }
}

/// What the process running the node says of itself
/// (docs/self-improve.md §2.1), set once before the node starts.
#[derive(Clone, Copy, Debug, Default)]
pub struct Supervision {
  /// A service (its systemd unit, its LaunchAgent) runs it and starts it
  /// again when it exits with status 75.
  pub supervised: bool,
}

static SUPERVISION: std::sync::OnceLock<Supervision> = std::sync::OnceLock::new();
type InstalledCheck = Box<dyn Fn() -> bool + Send + Sync>;
static INSTALLED_DIFFERS: std::sync::OnceLock<InstalledCheck> = std::sync::OnceLock::new();

/// Says how this process runs, once (the binary that runs the node).
pub fn set_supervision(s: Supervision) {
  let _ = SUPERVISION.set(s);
}

fn supervision() -> Supervision {
  SUPERVISION.get().copied().unwrap_or_default()
}

/// Says how to tell that another build is installed where this process's
/// binary is (a newer client is then handed over to by a restart into it).
pub fn set_installed_check(f: impl Fn() -> bool + Send + Sync + 'static) {
  let _ = INSTALLED_DIFFERS.set(Box::new(f));
}

fn installed_differs() -> bool {
  INSTALLED_DIFFERS.get().is_some_and(|f| f())
}

pub struct NodeHandle {
  shutdown: watch::Sender<bool>,
  task: JoinHandle<Result<()>>,
  shared: Arc<Shared>,
  /// None on iOS and visionOS: no other process can reach it there.
  pub socket: Option<PathBuf>,
  pub endpoint: String,
}

impl NodeHandle {
  /// For tests in the crate (`apps::ws`'s, `detached`'s) and the relay's
  /// test entry (`apps::relay`).
  #[cfg_attr(mobile, allow(dead_code))]
  pub(crate) fn shared(&self) -> &Arc<Shared> {
    &self.shared
  }

  /// Runs the ephemeral-thread expiry sweep as of `now` (for tests).
  #[doc(hidden)]
  pub async fn expire_at(&self, now: jiff::Timestamp) -> usize {
    crate::delete::expire_at(&self.shared, now).await
  }

  /// A client connected in process (the app), served as one on the
  /// socket is. Run on the node's runtime: the connection's task goes
  /// there.
  pub fn client(
    &self,
  ) -> impl std::future::Future<Output = Result<crate::client::Client>> + Send + 'static {
    let s = self.shared.clone();
    async move {
      let (ours, theirs) = tokio::io::duplex(1 << 16);
      tokio::spawn(async move {
        let (r, w) = tokio::io::split(theirs);
        if let Err(e) = serve(&s, r, w, crate::peer::Peer::App).await {
          eprintln!("client: {e}");
        }
      });
      let (r, w) = tokio::io::split(ours);
      crate::client::Client::greet(Box::new(r), Box::new(w)).await
    }
  }

  /// What an app's origin answers the phone's web view (its URL scheme
  /// handler, `apps::serve`). Run on the node's runtime.
  pub fn serve_app(
    &self,
    req: crate::apps::serve::Request,
  ) -> impl std::future::Future<Output = crate::apps::serve::Response> + Send + 'static {
    let s = self.shared.clone();
    async move { crate::apps::serve::serve(&s, req, crate::apps::serve::Client::App).await }
  }

  /// The notices this node's threads sent since last asked (`notify`):
  /// the phone's app shows them, since a phone cannot push to itself.
  pub fn take_notices(&self) -> Vec<crate::notices::Notice> {
    self.shared.notices.take()
  }

  /// Stops the node and waits for it.
  pub async fn stop(self) -> Result<()> {
    let _ = self.shutdown.send(true);
    self.wait().await
  }

  /// Waits until the node stops (a `Stop` request, or `stop`).
  pub async fn wait(self) -> Result<()> {
    self
      .task
      .await
      .map_err(|e| Error::Protocol(format!("node task: {e}")))?
  }

  /// `wait`, then whether its process should start its successor (a
  /// restart was asked, or a new build installed), and why.
  pub async fn wait_restart(self) -> Result<Option<Restart>> {
    let s = self.shared.clone();
    self.wait().await?;
    Ok(s.restart.lock().expect("restart lock").clone())
  }

  /// What restarts the node once nothing runs, for the reason it is
  /// given: its process then starts its successor (`wait_restart`), as
  /// when its binary was replaced by another build.
  /// Commands left in shells (a server, a watch) hold it at most
  /// [`drain`], then they are cut (issue ubbm: a dev server kept a node
  /// on its old build for hours). Threads at work, chats and calls for
  /// other nodes hold it until [`restart_notice`]; then the user is told
  /// once, and detached threads are held at their next step (they resume
  /// from it in the new build). What still runs [`drain`] later is cut
  /// (issue 3nsr: threads never all idle kept a node on its old build for
  /// half a day).
  pub fn restart_when_idle_fn(&self) -> impl Fn(String) + Send + Sync + 'static {
    self.restart_when_idle_noticing(drain(), restart_notice())
  }

  /// `restart_when_idle_fn`, with `drain` for [`drain`].
  pub fn restart_when_idle_within(
    &self,
    drain: Duration,
  ) -> impl Fn(String) + Send + Sync + 'static {
    self.restart_when_idle_noticing(drain, restart_notice())
  }

  /// `restart_when_idle_within`, with `notice` for [`restart_notice`].
  pub fn restart_when_idle_noticing(
    &self,
    drain: Duration,
    notice: Duration,
  ) -> impl Fn(String) + Send + Sync + 'static {
    let s = self.shared.clone();
    move |why: String| {
      let r = Restart { why: why.clone() };
      s.shells_hold
        .lock()
        .expect("shells hold lock")
        .get_or_insert_with(|| std::time::Instant::now() + drain);
      s.restart_notice
        .lock()
        .expect("restart notice lock")
        .get_or_insert((notice, drain));
      s.stop_when_idle(why, Some(r), false);
    }
  }

  /// A sender that stops the node, for signal handlers.
  pub fn stopper(&self) -> watch::Sender<bool> {
    self.shutdown.clone()
  }

  /// The app went to the background (`false`) or came back, its `seq`-th
  /// change (see `Memory::foreground`: a stale one does nothing): memory's
  /// encoder refuses at once while in the background (iOS lets no app
  /// there use the GPU), and a sleep due waits for the foreground
  /// (memory's hourly tick, which fires again as the app resumes). Its
  /// model is freed after `RELEASE_AFTER` in the background, unless the
  /// app came back first. Whether the change was applied. Run on the
  /// node's runtime.
  pub fn foreground(
    &self,
    on: bool,
    seq: Option<u64>,
  ) -> impl std::future::Future<Output = bool> + Send + 'static {
    let memory = self.shared.memory.clone();
    let state = self.shared.state().clone();
    async move {
      let Some(epoch) = memory.foreground(on, seq) else {
        return false;
      };
      // A local chat model (design §2.36): leaving the foreground closes
      // its admission at once, stops a generation and ends its engine
      // (in the app's process: no work may reach Metal in the
      // background); coming back admits again, loading nothing.
      crate::local::set_foreground(on).await;
      if !on {
        // Drop rebuildable caches immediately before the OS suspends the app.
        let mem = memory.clone();
        let _ = tokio::task::spawn_blocking(move || {
          mem.release_caches();
          state.index.lock().expect("index lock").shrink_memory();
        })
        .await;
        if let Some(epoch) = epoch {
          tokio::spawn(async move {
            tokio::time::sleep(crate::memory::RELEASE_AFTER).await;
            let _ = tokio::task::spawn_blocking(move || memory.release(Some(epoch))).await;
          });
        }
      }
      true
    }
  }

  /// Frees memory's encoder and rebuildable caches now (the app's time in
  /// the background running out before `RELEASE_AFTER`, or an OS memory
  /// warning); whether the encoder was loaded. Run on the node's runtime.
  pub fn release_memory(&self) -> impl std::future::Future<Output = bool> + Send + 'static {
    let memory = self.shared.memory.clone();
    let state = self.shared.state().clone();
    async move {
      crate::local::release().await;
      tokio::task::spawn_blocking(move || {
        let freed = memory.release(None);
        memory.release_caches();
        state.index.lock().expect("index lock").shrink_memory();
        freed
      })
      .await
      .unwrap_or(false)
    }
  }

  /// Tells iroh the network may have changed: the app back in front after
  /// being suspended (its relay connection and paths perhaps gone dead
  /// meanwhile, which iroh does not notice on its own: no link changed),
  /// or a network change iOS told of. Harmless when nothing changed. Run
  /// on the node's runtime.
  pub fn network_change(&self) -> impl std::future::Future<Output = ()> + Send + 'static {
    let shared = self.shared.clone();
    async move {
      // Connections kept from before may be dead: dialed afresh.
      if let Some(net) = shared.net() {
        net.forget_connections();
        net.endpoint().network_change().await
      }
    }
  }

  /// What runs that the process going to sleep would cut short (chats,
  /// loops at work, commands, calls for other nodes; not a detached thread
  /// waiting on an approval or a report): an app keeps itself awake for
  /// it. Run on the node's runtime.
  pub fn busy(&self) -> impl std::future::Future<Output = Vec<String>> + Send + 'static {
    let s = self.shared.clone();
    async move { s.busy().await }
  }
}

/// By MCP server, its tools allowed in a place.
type McpGrants = std::collections::BTreeMap<String, Vec<String>>;

pub(crate) struct Shared {
  pub(crate) data: PathBuf,
  pub(crate) config: Config,
  /// The peer-to-peer link (`Shared::net`): `None` on an embedded node
  /// (`crate::embedded`), which has no endpoint and no peers.
  net: Option<Net>,
  /// Its records, index and peers (the link's, on a node that has one).
  node_state: Arc<NodeState>,
  /// What an embedded node was started with (`crate::embedded`): its
  /// provider, its host's tools and prompt. `None` on every other node.
  pub(crate) embedded: Option<Arc<crate::embedded::Embedding>>,
  pub(crate) shutdown: watch::Sender<bool>,
  pub(crate) shells: Arc<Shells>,
  pub(crate) detached: crate::detached::Detachments,
  /// Where projects are checked out here.
  checkouts: Mutex<place::Checkouts>,
  /// The web tools and their browser.
  web: Arc<crate::web::Web>,
  /// The user's browsers, linked through Stitch's extension (§2.18).
  pub(crate) browsers: Arc<crate::browser::Browsers>,
  /// Desktop screen streaming, agent desktop tools and handoffs (`stitch/screen/1`).
  pub(crate) desktop: Arc<crate::desktop::DesktopEngine>,
  /// The iPhones plugged into this machine (`phone`).
  pub(crate) phones: Arc<crate::phone::Phones>,
  /// The tools each thread's reading of a skill put in its tool list
  /// (`SkillGroup::on_read`), kept for its next turns while the node runs.
  pub(crate) activated: Mutex<HashMap<String, crate::tools::Activated>>,
  pub(crate) memory: Arc<crate::memory::Memory>,
  /// The MCP servers, started on first use.
  pub(crate) mcp: Arc<crate::mcp::Mcp>,
  /// Tools written in Otter, compiled once (`crate::otter`).
  pub(crate) scripts: crate::otter::Scripts,
  /// Held while this node's `capabilities` are worked out (`remote`).
  pub(crate) publishing: tokio::sync::Mutex<()>,
  /// Serialises ephemeral-thread expiry checks + tombstone publishing against
  /// turn admission (`Steering::new`, `QueuedTurn::new`, room runs, claims),
  /// `SetExpiry` and `Pin` so a concurrent Keep, pin or message is never
  /// acknowledged and then purged. Lock order: always acquired outermost
  /// (before `index`, `moves`, `runs`, `steers`, `claiming`), never held across
  /// `.await`; `rooms.runs` and `index` are never held together.
  pub(crate) expiry_gate: Mutex<()>,
  /// Serializes mode switches and taint merges with successor publication.
  /// Take before `index`; release before awaiting or handling clone failure.
  pub(crate) mode_gate: Mutex<()>,
  /// Told that a sync brought records (`Shared::brought`).
  arrivals: mpsc::UnboundedSender<()>,
  /// Backoff deadline for the 60 s expiry tick after an offline peer sync
  /// reached no fresh repositories, so isolated nodes do not retry every minute.
  pub(crate) expire_backoff_until: Mutex<Option<std::time::Instant>>,
  /// The shell's approval mode (`ask`, `allow`: yolo, `off`), switched at
  /// run time and saved.
  approval: Mutex<String>,
  /// Shell prefixes allowed per place (`[shell.places]`), grown by
  /// "always" answers at run time and saved.
  grants: Mutex<std::collections::BTreeMap<String, Vec<String>>>,
  /// MCP tools allowed per place, by server (`[mcp.places]`), grown and
  /// saved likewise.
  mcp_grants: Mutex<std::collections::BTreeMap<String, McpGrants>>,
  /// Otter tools allowed per place (`[otter.places]`), grown and saved
  /// likewise.
  otter_grants: Mutex<std::collections::BTreeMap<String, Vec<String>>>,
  /// Each provider's model list, and when it was asked (`models`).
  pub(crate) models:
    tokio::sync::Mutex<std::collections::HashMap<String, (std::time::Instant, Vec<String>)>>,
  /// The models' context windows, as their providers said.
  pub(crate) windows: crate::window::Windows,
  /// Chats running for clients.
  chats: AtomicUsize,
  /// Calls run here for other nodes: asked (`remote::answer`) or queued
  /// (`remote::take`).
  pub(crate) remote_calls: AtomicUsize,
  /// A newer client came while busy, a new build was installed, or a
  /// restart was asked: the node stops once idle.
  upgrading: AtomicBool,
  /// Why it waits to stop, for `stitch node status`.
  pending: Mutex<Option<String>>,
  /// Since when it waits to stop (the stop's first `stop_when_idle`).
  pending_since: Mutex<Option<jiff::Timestamp>>,
  /// After how long a new build's restart still waiting for idle is told
  /// to the user, once ([`restart_notice`]), and threads are held; and for
  /// how long at most ([`drain`]). `None`: never (a restart for a newer
  /// client, a stop asked).
  restart_notice: Mutex<Option<(Duration, Duration)>>,
  /// Threads are held at their next step (`Detachments::holding`): when
  /// the node stops at the latest.
  held_until: Mutex<Option<std::time::Instant>>,
  /// Since when a stop someone asked for waits: past [`drain`], it cuts
  /// what runs.
  cut: Mutex<Option<std::time::Instant>>,
  /// Until when commands in shells hold a stop that waits for idle (a new
  /// build's restart): past it, only the rest of `busy` does.
  shells_hold: Mutex<Option<std::time::Instant>>,
  /// Whether its process, once stopped, starts its successor (a restart)
  /// or only ends (a newer client starts its own; a service takes over).
  restart: Mutex<Option<Restart>>,
  /// Folder sync's locks and the turns it waits for.
  pub(crate) folder_sync: crate::folders::FolderSync,
  /// Isolated transient blob store for direct node-to-node transfers
  /// (`<data>/transfers`, owner-only `0600`, wiped on startup).
  pub(crate) transfer_blobs: BlobStore,
  /// Refcounted transient blobs in `transfer_blobs`, eligible for cleanup.
  pub(crate) transfer_staged: crate::transfer::TransferStaged,
  /// Resumable receiver-side partial transfer artifacts, locked per destination
  /// and swept after their idle TTL so dropped transfers never leak until restart.
  pub(crate) transfer_partials: crate::transfer::TransferPartials,
  /// Transfers the user allowed here for threads of other nodes, so one
  /// that is retried is not asked again.
  pub(crate) transfer_allowed: crate::transfer::TransferAllowed,
  /// A phone's clones of projects, one fetch at a time each.
  pub(crate) clones: crate::clones::Clones,
  /// Push notifications to the user's phones, when this node has a key.
  pub(crate) pusher: crate::apns::Pusher,
  /// What it pushes, shown on this machine's desktop too.
  #[cfg(not(any(target_os = "ios", target_os = "visionos")))]
  pub(crate) toasts: crate::toasts::Toasts,
  /// Apps' state gathered and changed, and the desktop's server of them.
  pub(crate) apps: crate::apps::Apps,
  /// The timer of the schedules pinned here (design §2.3).
  pub(crate) schedules: crate::schedules::Schedules,
  /// Events from outside programs, their asks and the wakes gathering
  /// (docs/events.md).
  pub(crate) events: crate::events::Events,
  pub(crate) storage_busy: Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
  /// Loose ends: whether their pass runs (design §2.10).
  pub(crate) loose_ends: crate::loose::LooseEnds,
  /// Decisions: the service's cache (design §2.29).
  pub(crate) decide: crate::decide::Service,
  /// Digests: what runs, what waits, what was tried (design §2.25).
  pub(crate) digests: crate::digests::Digests,
  /// Rooms' rounds running here (design §2.27).
  pub(crate) rooms: crate::rooms::Rooms,
  /// Who had a program started by Otter since the node did (`held_to`).
  held_programs: Mutex<HeldPrograms>,
  /// The permits of the list reads (`Shared::list_read`).
  list_reads: tokio::sync::Semaphore,
  /// Notices for the user (`notify`), and those waiting for this node's
  /// own app.
  pub(crate) notices: crate::notices::Notices,
  /// Calls this node rang that wait for the phone's word, and their limits
  /// (`call_user`).
  pub(crate) rings: std::sync::Arc<crate::rings::Rings>,
  /// The secrets' values this node holds and the variables (design
  /// §2.19): for redaction and for shells' environments.
  pub(crate) vault: Arc<crate::secrets::Vault>,
  /// Spaces open here (design §2.38).
  pub(crate) spaces: Arc<crate::spaces::Spaces>,
  /// Gmail OAuth token cache and account resolver (design §2.17).
  pub(crate) gmail: Arc<crate::gmail::GmailStore>,
  /// SSH: connections, remote sessions' far ends, this device's key
  /// (design §2.20).
  pub(crate) ssh: crate::ssh::Ssh,
  /// Serialises and coalesces concurrent `weave::after_sync` passes.
  pub(crate) after_sync: crate::weave::AfterSync,
  /// What the loops running here stream, for other nodes to follow
  /// (design §2.6, §2.7 "Continue on another node").
  pub(crate) live: crate::live::Live,
  /// Threads and rooms currently active on peer nodes, polled on demand and
  /// while live listeners watch (`Question::Working`), so remote rooms,
  /// participants and 1:1 chats show as working across nodes.
  pub(crate) remote_working: crate::elsewhere::PeerWorking,
}

/// How many list reads (`Threads`, `Live`, `Transcript`: each walks the
/// index under its lock) run on the blocking pool at once. The rest wait as
/// plain futures, not as threads: a flood of them (a client refreshing on
/// every change while the machine swaps) once filled the pool's 512 threads
/// with waiters on the index lock and starved every tool.
pub(crate) const LIST_READS: usize = 4;

impl Shared {
  /// A sync this node made for one thing (a repository, a thread to
  /// catch up) brought `received` records: whatever else they hold for this
  /// node (an assignment, a report, an answer) is looked at too, in the
  /// background (`weave::after_sync`), not at some later sync.
  pub(crate) fn brought(&self, received: usize) {
    if received > 0 {
      let _ = self.arrivals.send(());
    }
  }

  /// Runs a list read on the blocking pool, at most `LIST_READS` at a time.
  pub(crate) async fn list_read<T: Send + 'static>(
    self: &Arc<Self>,
    f: impl FnOnce(Arc<Shared>) -> T + Send + 'static,
  ) -> Result<T> {
    let _permit = self
      .list_reads
      .acquire()
      .await
      .map_err(|e| Error::Config(e.to_string()))?;
    let s = self.clone();
    tokio::task::spawn_blocking(move || f(s))
      .await
      .map_err(|e| Error::Config(e.to_string()))
  }

  pub(crate) fn state(&self) -> &Arc<NodeState> {
    &self.node_state
  }

  /// The peer-to-peer link; `None` on an embedded node, which reaches no
  /// peer (`crate::embedded`).
  pub(crate) fn net(&self) -> Option<&Net> {
    self.net.as_ref()
  }

  /// `net`, or the error an embedded node answers what needs a peer with.
  pub(crate) fn need_net(&self) -> Result<&Net> {
    self
      .net()
      .ok_or_else(|| Error::Config(crate::embedded::NO_NETWORK.into()))
  }

  /// A receiver that changes when the node stops.
  pub(crate) fn stopping(&self) -> watch::Receiver<bool> {
    self.shutdown.subscribe()
  }

  /// What runs that stopping the node would cut short: chats, loops at
  /// work, commands in shells, tool calls run for other nodes. A detached
  /// thread waiting on an approval or on `wait`, or held at a step
  /// boundary, is not: it resumes when the node starts again.
  pub(crate) async fn busy(&self) -> Vec<String> {
    let (mut out, shells) = self.busy_parts().await;
    out.extend(shells);
    out
  }

  /// `busy`, as what runs in the node (threads, chats, calls) and the
  /// commands running in shells.
  async fn busy_parts(&self) -> (Vec<String>, Vec<String>) {
    let mut out = Vec::new();
    if !self.storage_busy.lock().expect("storage busy").is_empty() {
      out.push("managed storage in use".into());
    }
    // Chats waiting on a held loop that has their message: written, and
    // answered once the loop resumes. They would wait for nothing.
    let followers = {
      let following = self.detached.following.lock().expect("following lock");
      following
        .iter()
        .filter(|c| c.relayed_first() && c.relaying_to().is_some_and(|to| to.held()))
        .count()
    };
    let loops: Vec<String> = {
      let steers = self.detached.steers.lock().expect("steers lock");
      let waiting = self.detached.waiting.lock().expect("waiting lock");
      let asking = self.detached.asking.lock().expect("asking lock");
      let index = self.state().index.lock().expect("index lock");
      steers
        .iter()
        // Held only when it resumes (`detached::Steering::holdable`).
        .filter(|(_, steer)| !steer.held())
        .map(|(t, _)| t)
        .filter(|t| {
          let id = t.parse::<RecordId>().ok();
          let in_wait = waiting.contains_key(*t)
            || id.as_ref().is_some_and(|id| {
              let root = index
                .compaction_lineage(id)
                .into_iter()
                .next()
                .unwrap_or_else(|| id.clone());
              waiting.contains_key(root.as_str())
            });
          let resumes = (in_wait || asking.contains_key(*t))
            && id.is_some_and(|id| {
              index.record(&id).ok().flatten().is_some_and(|r| {
                r.fields
                  .get("detached")
                  .and_then(serde_json::Value::as_bool)
                  == Some(true)
              })
            });
          !resumes
        })
        .cloned()
        .collect()
    };
    match loops.len() {
      0 if self.chats.load(Ordering::SeqCst) > followers => out.push("a chat starting".into()),
      0 => {}
      1 => out.push(format!("thread {} working", loops[0])),
      n => out.push(format!("{n} threads working")),
    }
    match self.remote_calls.load(Ordering::SeqCst) {
      0 => {}
      1 => out.push("a tool call for another node".into()),
      n => out.push(format!("{n} tool calls for other nodes")),
    }
    let shells = self
      .shells
      .listing()
      .await
      .into_iter()
      .filter_map(|r| match r.kind {
        "shell" => Some(format!("`{}` running in a shell", r.what)),
        "work" => Some(format!("`{}` running", r.what)),
        _ => None,
      })
      .collect();
    (out, shells)
  }

  /// Whether commands in shells no longer hold the stop waiting (past
  /// `shells_hold`), and else for how long they still do.
  fn shells_held(&self) -> Option<Duration> {
    let until = (*self.shells_hold.lock().expect("shells hold lock"))?;
    Some(until.saturating_duration_since(std::time::Instant::now()))
  }

  /// While threads are held for a new build: how many wait at a step
  /// boundary, and in how many minutes the node restarts at the latest.
  fn holding(&self) -> Option<(usize, u64)> {
    let until = (*self.held_until.lock().expect("held lock"))?;
    let left = until.saturating_duration_since(std::time::Instant::now());
    let steers = self.detached.steers.lock().expect("steers lock");
    let held = steers.values().filter(|s| s.held()).count();
    Some((held, left.as_secs().div_ceil(60)))
  }

  /// Stops the node now. When its process is to start it again (a
  /// restart), clients are told to wait for the successor first
  /// (`<data>/restarting`), before the lock is let go.
  pub(crate) fn shut_down(&self) {
    if self.restart.lock().expect("restart lock").is_some() {
      let marker = restarting_marker(&self.data);
      if let Err(e) = std::fs::write(&marker, std::process::id().to_string()) {
        eprintln!("{}: {e}", marker.display());
      }
    }
    let _ = self.shutdown.send(true);
  }

  /// Stops the node once nothing runs, for `why`; with `restart`, its
  /// process then starts its successor (`NodeHandle::restart`). With
  /// `cut` (a stop or restart someone asked for), it waits at most
  /// [`drain`], then stops what runs; without, it waits for idle: a newer
  /// client's as long as it takes, a new build's until its notice, then
  /// with detached threads held at their next step, at most [`drain`]
  /// more ([`restart_notice`]). A second call while one waits changes only
  /// what follows the stop (a restart asked wins over a plain stop) and
  /// whether it may cut.
  pub(crate) fn stop_when_idle(self: &Arc<Self>, why: String, restart: Option<Restart>, cut: bool) {
    if let Some(r) = restart {
      self.restart.lock().expect("restart lock").get_or_insert(r);
    }
    if cut {
      self
        .cut
        .lock()
        .expect("cut lock")
        .get_or_insert_with(std::time::Instant::now);
    }
    if self.upgrading.swap(true, Ordering::SeqCst) {
      return;
    }
    eprintln!("{why} is waiting: stopping once idle");
    *self.pending.lock().expect("pending lock") = Some(why.clone());
    let started = std::time::Instant::now();
    *self.pending_since.lock().expect("pending lock") = Some(jiff::Timestamp::now());
    let s = self.clone();
    let mut stopped = self.shutdown.subscribe();
    let drain = drain();
    tokio::spawn(async move {
      let mut told = false;
      loop {
        tokio::select! {
          _ = tokio::time::sleep(Duration::from_secs(2)) => {}
          _ = stopped.changed() => return,
        }
        let (others, shells) = s.busy_parts().await;
        if others.is_empty() && shells.is_empty() {
          eprintln!("idle: stopping for {why}");
          s.shut_down();
          return;
        }
        // Only commands in shells left, held long enough: a server never
        // ends, and the build waits no longer for it.
        if others.is_empty() && s.shells_held().is_some_and(|d| d.is_zero()) {
          eprintln!(
            "{why}: only commands in shells run, waited for long enough: stopping now, cutting {}",
            shells.join("; ")
          );
          s.shut_down();
          return;
        }
        let busy: Vec<String> = others.into_iter().chain(shells).collect();
        // Asked for, and never idle (threads at work all along, schedules
        // firing): it stops anyway, and detached threads resume where
        // they were.
        let since = *s.cut.lock().expect("cut lock");
        if since.is_some_and(|t| t.elapsed() >= drain) {
          eprintln!(
            "{why} waited {} s: stopping now ({})",
            drain.as_secs(),
            busy.join("; ")
          );
          s.shut_down();
          return;
        }
        // Threads held long enough: what still runs (a long command) is
        // cut. A call cut is not run again, its thread is told.
        let held_until = *s.held_until.lock().expect("held lock");
        if held_until.is_some_and(|t| std::time::Instant::now() >= t) {
          eprintln!(
            "{why}: threads were held for it long enough: stopping now, cutting {}",
            busy.join("; ")
          );
          s.shut_down();
          return;
        }
        // A new build's restart past its notice: the user is told once,
        // and detached threads are held at their next step, so the node
        // comes to idle however many work (issue 3nsr).
        let notice = *s.restart_notice.lock().expect("restart notice lock");
        if !told
          && since.is_none()
          && let Some((_, hold)) = notice.filter(|(n, _)| started.elapsed() >= *n)
        {
          told = true;
          *s.held_until.lock().expect("held lock") = Some(std::time::Instant::now() + hold);
          s.detached.holding.store(true, Ordering::SeqCst);
          let restart = s.restart.lock().expect("restart lock").clone();
          let what = restart.map_or_else(|| why.clone(), |r| r.why);
          let body = format!(
            "{what}: the node waits to restart into it since {}, busy: {}. Threads are now held \
             at their next step, and it restarts once nothing else runs, at the latest in {} min \
             (what still runs then is cut); running turns resume. `stitch node restart --now` \
             restarts it now.",
            s.pending_since().unwrap_or_default(),
            busy.join("; "),
            hold.as_secs().div_ceil(60)
          );
          eprintln!("{what}: still waiting, told the user ({})", busy.join("; "));
          let s2 = s.clone();
          tokio::spawn(async move {
            let title = format!("Stitch on {}: restart waiting", s2.state().node);
            if let Err(e) = crate::notices::send(&s2, None, Some(&title), &body).await {
              eprintln!("restart notice not sent: {e}");
            }
          });
        }
      }
    });
  }

  /// Since when the node waits to stop, in local time.
  fn pending_since(&self) -> Option<String> {
    let t = (*self.pending_since.lock().expect("pending lock"))?;
    Some(
      t.to_zoned(jiff::tz::TimeZone::system())
        .strftime("%Y-%m-%d %H:%M")
        .to_string(),
    )
  }

  /// What `stitch node status` says of a stop it waits to make.
  fn pending(&self) -> Option<String> {
    self.pending.lock().expect("pending lock").clone()
  }

  /// The shell tools for a loop on `root`, starting in `cwd` when given.
  /// The tools for a loop; `client_env`, the environment of the client
  /// it runs for (its PATH, SSH agent, credential helpers), is the
  /// environment of the shell sessions it starts, instead of the node's.
  /// `place` decides what is granted there; a `read_only` thread is
  /// refused what the rules do not allow, never asked.
  #[allow(clippy::too_many_arguments)]
  pub(crate) fn shell_tools(
    self: &Arc<Self>,
    root: &RecordRoot,
    place: &Place,
    read_only: bool,
    thread: Option<&RecordId>,
    cwd: Option<&Path>,
    approver: Approver,
    client_env: Option<&[(String, String)]>,
    selection: &Selection,
  ) -> NodeTools {
    self.shell_tools_with(
      root, place, read_only, thread, cwd, approver, client_env, selection, None,
    )
  }

  /// `shell_tools`, for a read-only room participant in its room's turn
  /// when `room_ask` is given (design §2.27): what the read-only mode
  /// refuses asks the user instead. Its tools are made writable, kept
  /// read-only by `live` until an answer lifts it.
  #[allow(clippy::too_many_arguments)]
  pub(crate) fn shell_tools_with(
    self: &Arc<Self>,
    root: &RecordRoot,
    place: &Place,
    read_only: bool,
    thread: Option<&RecordId>,
    cwd: Option<&Path>,
    approver: Approver,
    client_env: Option<&[(String, String)]>,
    selection: &Selection,
    room_ask: Option<crate::rules::RoomAsk>,
  ) -> NodeTools {
    let room_ask = room_ask.filter(|_| read_only && thread.is_some());
    let read_only = read_only && room_ask.is_none();
    let settings = self.config.shell.clone().unwrap_or_default();
    // An app's thread (design §2.22): every call passes its guard, built
    // below; never yolo, none of the user's own allowances.
    let app = thread.and_then(|t| crate::apps::threads::owner_of(self, t));
    // Read at each check: switched to read-only during the turn, the next
    // call is (switched the other way, the next turn).
    let live = self.live_for(place, thread);
    let live = match &room_ask {
      Some(r) => r.live(live),
      None => live,
    };
    let live = match &app {
      Some(_) => {
        let user = live;
        crate::rules::Live::new(move || crate::rules::Granted {
          read_only: user.get().read_only,
          ..Default::default()
        })
      }
      None => live,
    };
    // A fixer of Stitch (docs/self-improve.md §4): sandboxed where the
    // system has a sandbox, else asked, whatever the node's mode; never
    // yolo; what could take the user's powers always asks (`Rules::fixer`).
    // The harness-issues schedule's triage thread too: a fixer's report
    // wakes it, so it is held as a fixer is.
    let fixer = app.is_none() && thread.is_some_and(|t| crate::selfimprove::in_fixer_mode(self, t));
    let live = crate::fixer::live(fixer, live);
    // A fixer's own worktree and branches, beside its checkout
    // (`fixer::own_worktree`): its children's too, who do its hands-on
    // work there.
    let own_issue = thread
      .filter(|_| fixer)
      .and_then(|t| crate::selfimprove::own_issue(self, t));
    // Its issue's other repositories' checkouts (an app's fix: the core's),
    // whose worktrees pair with its own (docs/self-improve.md §6).
    let paired: Vec<PathBuf> = own_issue
      .as_ref()
      .map(|i| crate::selfimprove::paired_checkouts(self, i, self.place_dir(place).as_deref()))
      .unwrap_or_default();
    let mut rules = Rules {
      // An app's thread has no shell: its mode only keeps it from yolo.
      mode: match &app {
        Some(_) => "ask".into(),
        None if fixer => crate::fixer::mode(),
        None => self.approval_in(place),
      },
      fixer,
      own_issue: own_issue.as_ref().map(|i| i.to_string()),
      room_ask: room_ask.clone(),
      read_only,
      read_only_allow: settings.read_only_allow.clone(),
      live: live.clone(),
      ..Rules::default()
    };
    if app.is_none() {
      rules.allow.extend(settings.allow);
    }
    crate::fixer::confine_rules(fixer, &mut rules);
    let base: Vec<(String, String)> = client_env.map(<[_]>::to_vec).unwrap_or_default();
    let path_of = |env: &[(String, String)]| {
      env
        .iter()
        .find(|(k, _)| k == "PATH")
        .map(|(_, v)| v.clone())
    };
    // Commands in the shell reach this node, with this binary first on PATH.
    let mut env: Vec<(String, String)> = base
      .iter()
      .filter(|(k, _)| k != "PATH" && k != "STITCH_DATA")
      .cloned()
      .collect();
    env.push(("STITCH_DATA".to_owned(), self.data.display().to_string()));
    let path = path_of(&base).unwrap_or_else(|| std::env::var("PATH").unwrap_or_default());
    match std::env::current_exe()
      .ok()
      .and_then(|e| e.parent().map(Path::to_owned))
    {
      Some(dir) => env.push(("PATH".into(), format!("{}:{path}", dir.display()))),
      None => env.push(("PATH".into(), path)),
    }
    // Variables, and what `[env]` maps (config.toml's, then the place's):
    // secrets given by reference, never shown (design §2.19). Read again
    // as each session starts (`place_env`); this reading is the sandbox's.
    let base = env.clone();
    for (k, v) in self.place_env(place, false) {
      env.retain(|(e, _)| *e != k);
      env.push((k, v));
    }
    let place_env = {
      let node = Arc::downgrade(self);
      let place = place.clone();
      crate::tools::PlaceEnv(Arc::new(move || {
        node
          .upgrade()
          .map(|s| s.place_env(&place, true))
          .unwrap_or_default()
      }))
    };
    let yolo = crate::rules::runs_unasked(&rules.mode) && !rules.read_only;
    // An app's thread: where it reads and writes (its place, or a global
    // thread's own folder, never a directory holding the node's data),
    // and its guard, which every call passes.
    let start_dir = cwd
      .map(Path::to_owned)
      .filter(|p| p.is_dir())
      .or_else(|| self.fallback_dir())
      .unwrap_or_else(|| root.dir().to_owned());
    // For non-fixer threads, resolve the place's checkout from `start_dir`
    // (its own worktree/checkout if Stitch knows it for this project on this
    // node). Fixers keep plain `self.place_dir(place)` so worktree derivation
    // (`<main>-fix-<id>`) stays untouched.
    let place_dir = if fixer {
      self.place_dir(place)
    } else {
      self.place_dir_at(place, Some(&start_dir))
    };
    let guard = match (&app, thread) {
      (Some(owner), Some(t)) => {
        let roots: Vec<PathBuf> = match &place_dir {
          Some(d) if !crate::apps::threads::holds_data(&self.data, d) => vec![d.clone()],
          Some(_) => Vec::new(),
          None if *place == Place::Global && start_dir.starts_with(self.thread_folder(t)) => {
            vec![start_dir.clone()]
          }
          None => Vec::new(),
        };
        let aliases = match (place, &place_dir) {
          (Place::Folder(key), Some(dir)) if crate::folders::keeps_copies() => {
            place::Aliases::new(self.places().folders.paths(key), dir)
          }
          _ => place::Aliases::default(),
        };
        Some(Arc::new(crate::apps::guard::Guard::new(
          self,
          owner.clone(),
          t.clone(),
          place.clone(),
          roots,
          selection
            .bound
            .iter()
            .flat_map(|b| {
              b.files
                .iter()
                .filter_map(|f| f.parent().map(Path::to_owned))
            })
            .collect(),
          start_dir.clone(),
          aliases,
        )))
      }
      _ => None,
    };
    let approver = match &guard {
      Some(g) => crate::apps::threads::approver(g.clone(), approver),
      None => approver,
    };
    // The hazard guard (design §2.28): the user's own threads, not an
    // app's or a family's (their guard is their own). A fixer's (and the
    // triage's) is the fixers' role, on its shell only: it judges what
    // would ask there (`ShellTools::approve`).
    // What it reads of the files a command runs: the thread's place (or
    // its own folder), never what is outside (design §2.28).
    let guard_roots: Vec<PathBuf> = place_dir
      .clone()
      .map_or_else(|| vec![start_dir.clone()], |d| vec![d]);
    let hazard = match thread {
      Some(t) if app.is_none() && !fixer && selection.bound.is_none() => {
        let mut g = crate::hazard::Guard::for_thread(self, t, crate::hazard::Role::User);
        g.roots = guard_roots.clone();
        Some(Arc::new(g))
      }
      _ => None,
    };
    let fixers_guard = match thread {
      Some(t) if fixer => {
        let mut g = crate::hazard::Guard::for_thread(self, t, crate::hazard::Role::Fixers);
        let worktree_of = |main: &Path, i: &RecordId| {
          let base = main.file_name()?.to_string_lossy().into_owned();
          Some(main.with_file_name(format!(
            "{base}-{}",
            crate::mirror::branch_prefix(i.as_str())
          )))
        };
        let worktree = own_issue
          .as_ref()
          .and_then(|i| worktree_of(&self.place_dir(place)?, i));
        let pairs: Vec<PathBuf> = own_issue
          .as_ref()
          .map(|i| paired.iter().filter_map(|p| worktree_of(p, i)).collect())
          .unwrap_or_default();
        g.agent = Some(crate::hazard::fixer_agent(
          own_issue.as_ref().map(RecordId::as_str),
          worktree.as_deref(),
          own_issue.is_none() && crate::selfimprove::is_triage(self, t),
        ));
        g.roots = guard_roots
          .iter()
          .cloned()
          .chain(worktree)
          .chain(pairs)
          .collect();
        Some(Arc::new(g))
      }
      _ => None,
    };
    let mut mcp = self.mcp_tools(root, selection, approver.clone(), yolo, app.is_none());
    mcp.read_only = rules.read_only;
    mcp.live = live.clone();
    mcp.hazard = hazard.clone();
    // A thread with no place has its working folder (`start_dir`); with
    // nothing known, the home directory, except on a phone, where it is the
    // app's container, which cannot be written: a shared working folder.
    let start = start_dir;
    let sandbox_for = |read_only: bool| {
      (rules.mode == "sandbox").then(|| {
        let mut sandbox = crate::sandbox::sandbox(
          place_dir.as_deref(),
          &start,
          &self.data,
          &settings.writable,
          &env,
          read_only,
        );
        crate::fixer::confine_sandbox(fixer, &mut sandbox, &self.data, &env);
        if !read_only {
          for p in &paired {
            crate::sandbox::add_checkout(&mut sandbox, p);
          }
        }
        if let Some(issue) = &own_issue {
          crate::fixer::own_worktree(&mut sandbox, issue.as_str(), &self.data);
        }
        sandbox
      })
    };
    let sandbox = sandbox_for(read_only);
    // For sessions started after a switch to read-only during the turn.
    let read_only_sandbox = if read_only {
      sandbox.clone()
    } else {
      sandbox_for(true)
    };
    if let Some(sandbox) = &sandbox {
      rules.protected = sandbox.writable.clone();
      rules.protected.push(self.data.clone());
      rules.signals_confined = stitch_shell::Sandbox::confines_signals();
      rules.place = place_dir.clone();
    }
    // On a phone, a folder's paths on the other nodes name its copy.
    let aliases = match (place, &place_dir) {
      (Place::Folder(key), Some(dir)) if crate::folders::keeps_copies() => {
        place::Aliases::new(self.places().folders.paths(key), dir)
      }
      _ => place::Aliases::default(),
    };
    // A thread with no place has its working folder for one: written
    // without asking, sandbox or not (a phone has none).
    let own = (place == &Place::Global && start.starts_with(self.data.join(THREAD_FOLDERS)))
      .then(|| start.clone());
    // What the Linux guest mounts at /work (design §2.32): the thread's
    // place, else its own folder; never the client's directory (a home).
    // Its own folder is made when a session first mounts it.
    let guest_work = place_dir
      .clone()
      .or_else(|| own.clone())
      .map(|d| (d, false))
      .or_else(|| thread.map(|t| (self.thread_folder(t), true)));
    // The turn's capability profiles, and its thread's taint read at each
    // call (docs/events.md, "Capability profiles"); the user's own turn is
    // not held by the taint.
    let ceiling = crate::profile::Ceiling::new(
      selection.profiles.clone(),
      self,
      thread,
      selection.user.clone(),
    );
    let edits = crate::edits::Editing {
      cwd: start.clone(),
      place: place_dir.or(own),
      clone_of: match place {
        Place::Project(repo) if crate::clones::keeps_clones() => Some(repo.clone()),
        _ => None,
      },
      read_only: rules.read_only,
      room_ask: rules.room_ask.clone(),
      yolo,
      live: rules.live.clone(),
      approver: Some(approver.clone()),
      // An app's thread writes its place (and own folder) only: the
      // sandbox's other directories (temporary ones, toolchains, the
      // node's records) are not an app's.
      sandbox: if app.is_some() { None } else { sandbox.clone() },
      aliases,
      hazard: hazard.clone(),
      ceiling: ceiling.clone(),
      kept: crate::kept::Kept::of(sandbox.as_ref(), fixer, &env),
    };
    let mut otter = self.otter_tools(place, selection);
    otter.kept = edits.kept.clone();
    if app.is_some() {
      // No code of its own (the language's tools).
      otter.language = false;
      otter.edge_talk = None;
      otter.gmail = None;
    } else if let Some(g) = &mut otter.gmail {
      g.shared = Some(self.clone());
    }
    otter.yolo = yolo;
    otter.read_only = rules.read_only;
    otter.live = live;
    otter.approver = Some(approver.clone());
    otter.cwd = start.clone();
    otter.scratch = self.data.join("downloads");
    otter.ceiling = Some(ceiling.clone());
    let shell = ShellTools {
      shells: self.shells.clone(),
      rules,
      approver: Some(approver),
      cwd: start,
      env: base,
      clean_env: client_env.is_some(),
      place_env: Some(place_env),
      kind: if settings.user_shell == Some(true) {
        stitch_shell::ShellKind::User
      } else {
        stitch_shell::ShellKind::Bash
      },
      sandbox,
      read_only_sandbox,
      redact: {
        let vault = self.vault.clone();
        Some(stitch_shell::Redact(Arc::new(move |t: &str| {
          vault.redact(t)
        })))
      },
      // A fixer reaches no SSH host (the node's keys, other machines'
      // credentials).
      ssh: (!fixer).then(|| Arc::downgrade(self)),
      notes: Default::default(),
      hazard: hazard.or(fixers_guard),
      // The Linux guest (design §2.32): where no programs run, in the web
      // view the app lent (the default local shell); on a desktop, in
      // headless Chrome (`host: "linux"`), not for a fixer nor an app's
      // thread. Offered once its plugin is installed.
      guest: if self.embedded.is_some()
        || stitch_shell::CAN_SPAWN && (fixer || app.is_some() || thread.is_none())
      {
        None
      } else {
        crate::guest::for_node(&self.data, &self.config)
      },
      // On a desktop, the thread has it only once the user turned its
      // Linux sandbox on (read at each call).
      guest_switch: match thread {
        Some(t) if stitch_shell::CAN_SPAWN => {
          let (node, t) = (Arc::downgrade(self), t.clone());
          Some(crate::tools::GuestSwitch(Arc::new(move || {
            node.upgrade().is_some_and(|s| s.guest_on(&t))
          })))
        }
        _ => None,
      },
      guest_work,
      fresh_opened: Default::default(),
      ceiling: ceiling.clone(),
    };
    if app.is_none() {
      otter.process = Some(crate::otter::ProcessConfig {
        rules: shell.rules.clone(),
        approver: shell.approver.clone(),
        hazard: shell.hazard.clone(),
        sandbox: shell.sandbox.clone(),
        read_only_sandbox: shell.read_only_sandbox.clone(),
        cwd: shell.cwd.clone(),
        place_env: shell.place_env.clone(),
        redact: shell.redact.clone(),
        guest: shell.guest.clone(),
        guest_switch: shell.guest_switch.clone(),
        guest_work: shell.guest_work.clone(),
        // A program run from a script is `shell_run`'s, whichever others of
        // the shell's tools are on.
        enabled: tool_offered(selection, fixer, "shell_run") && shell.rules.mode != "off",
        starts: thread.cloned().map(|t| {
          let node = Arc::downgrade(self);
          crate::otter::Starts(Arc::new(move || match node.upgrade() {
            Some(s) => s.program_starts(&t).map_err(|e| e.to_string()),
            None => Err("the node is stopping".into()),
          }))
        }),
      });
    }
    NodeTools {
      shell,
      memory: self.memory.clone(),
      state: self.state().clone(),
      web: self.web.clone(),
      search_key: self.web.search_key(),
      blobs: self.state().blobs.clone(),
      scratch: self.data.join("downloads"),
      // Always replaced by the caller with the thread's model.
      model: (self.config.default_model.clone())
        .unwrap_or_else(|| crate::config::DEFAULT_MODEL.into()),
      shared: Arc::downgrade(self),
      peers: self
        .state()
        .known_peers()
        .unwrap_or_default()
        .into_iter()
        .map(|p| p.name)
        .filter(|n| n != self.state().node.as_str())
        .collect(),
      mcp,
      otter,
      builtins: crate::toolset::GROUPS
        .iter()
        .flat_map(|(_, tools)| tools.iter().copied())
        .filter(|t| tool_offered(selection, fixer, t))
        .collect(),
      remote_skills: selection.remote_skills.clone(),
      // A thread's: what reading a skill listed stays for its next turns;
      // a call outside a thread starts with nothing.
      activated: match thread {
        Some(t) => self
          .activated
          .lock()
          .expect("activated lock")
          .entry(t.to_string())
          .or_default()
          .clone(),
        None => Default::default(),
      },
      edits,
      started: std::time::Instant::now(),
      attended: client_env.is_some(),
      images: crate::imagegen::catalog(&self.config, &self.data),
      sound: Default::default(),
      asks_more_steps: false,
      guard,
      ceiling,
      host: self.embedded.as_ref().map(|e| e.tools.clone()),
    }
  }

  /// Model calls a turn of a chat the user is in takes before it asks for
  /// as many again (`[chat] max_steps`).
  pub(crate) fn chat_steps(&self) -> u64 {
    self
      .config
      .chat
      .as_ref()
      .and_then(|c| c.max_steps)
      .filter(|n| *n > 0)
      .unwrap_or(chat::CHAT_STEPS)
  }

  /// The Otter tools of the skills `selection` has on in `place`: their
  /// scripts compiled, or taken as compiled when unchanged, and the
  /// language's own with the `otter` skill. `[otter]` is
  /// read as config.toml says now, as `[mcp]` is.
  pub(crate) fn otter_tools(
    &self,
    place: &Place,
    selection: &Selection,
  ) -> crate::otter::OtterTools {
    let family = selection.bound.is_some();
    // An app's thread: none of the user's `[otter]` allowances.
    let settings = match Config::load(&self.data) {
      _ if family => Default::default(),
      Ok(c) => c.otter.unwrap_or_default(),
      Err(_) => self.config.otter.clone().unwrap_or_default(),
    };
    let mut scripts = Vec::new();
    let mut language = false;
    for k in self.skills_for(place, selection) {
      if !selection.skill_on(&k.name) {
        continue;
      }
      // The language's own tools come with the `otter` skill (Stitch's,
      // or one of the same name that replaces it).
      language |= k.name == "otter";
      match k.from.as_deref() {
        None => {
          if let Some(dir) = k.path.parent() {
            scripts.extend(
              crate::otter::scripts_in(&k.name, dir)
                .into_iter()
                .map(|s| crate::otter::Script { lazy: k.lazy, ..s }),
            );
          }
        }
        Some(crate::apps::BUILT_IN) => {
          if let Some(b) = crate::apps::SKILLS.iter().find(|b| b.name == k.name) {
            scripts.extend(crate::otter::built_in_scripts(b));
          }
        }
        // Another node's: its files are not here.
        Some(_) => {}
      }
    }
    let mut tools = crate::otter::OtterTools::new_for(&self.scripts, &scripts, settings, family);
    tools.language = language;
    tools.edge_talk = crate::otter::edge_talk::db();
    tools.vault = Some(self.vault.clone());
    if !family && self.gmail.has_accounts(&self.vault) {
      tools.gmail = Some(crate::otter::GmailHost {
        store: self.gmail.clone(),
        vault: self.vault.clone(),
        api_base: None,
        shared: None,
      });
    }
    tools
  }

  /// `[mcp]` as config.toml says now: read again for each loop, so a
  /// change applies from the next one on.
  pub(crate) fn mcp_settings(&self) -> crate::mcp::McpSettings {
    match Config::load(&self.data) {
      Ok(c) => c.mcp.unwrap_or_default(),
      Err(e) => {
        eprintln!("mcp: {e}; using the configuration the node started with");
        self.config.mcp.clone().unwrap_or_default()
      }
    }
  }

  /// The MCP tools `selection` turns on, this node's and those other nodes
  /// share, for a loop on a thread of `root`. What this node shares is
  /// published again when it changed.
  fn mcp_tools(
    self: &Arc<Self>,
    root: &RecordRoot,
    selection: &Selection,
    approver: Approver,
    yolo: bool,
    others: bool,
  ) -> crate::mcp::McpTools {
    self.mcp.configure(&self.mcp_settings().servers);
    let mut tools =
      crate::mcp::McpTools::new(&self.mcp, &selection.mcp(), self.data.join("downloads"))
        .under(selection.ceilings.tools.clone());
    // An app's thread: this node's servers only (design §2.22).
    if others {
      tools = tools.with_others(crate::remote::others(self, root));
    }
    tools.yolo = yolo;
    tools.approver = Some(approver);
    let s = self.clone();
    tokio::spawn(async move { crate::remote::publish(&s).await });
    tools
  }

  /// Every item of a selection's tool and skill sets and its state, as
  /// `/tools` and `stitch thread tools` show them.
  pub(crate) fn set_items(
    &self,
    place: &Place,
    sel: &Selection,
  ) -> (Vec<api::SetItem>, Vec<api::SetItem>) {
    use crate::toolset::{GROUPS, built_in_name, group_named, group_of, tool_named};
    let mut tools = Vec::new();
    for (g, names) in GROUPS {
      let available = match *g {
        "shell" => self.approval() != "off",
        "web" => !self
          .web
          .definitions(self.web.search_key().is_some())
          .is_empty(),
        "memory" => self.memory.available(),
        // The device's, where the app lends them (iOS, visionOS).
        "calendar" | "maps" => crate::personal::host().is_some(),
        _ => true,
      };
      tools.push(api::SetItem {
        name: (*g).to_owned(),
        kind: "group".into(),
        on: sel.group_on(g),
        available,
        node: None,
        note: match sel.group_tools(g) {
          on if on.is_empty() || on.len() == names.len() => names.join(", "),
          on => format!("only {}, of {}", on.join(", "), names.join(", ")),
        },
      });
    }
    self.mcp.configure(&self.mcp_settings().servers);
    let servers: Vec<String> = self.mcp.servers().iter().map(|s| s.name.clone()).collect();
    // A server is on when an entry for all of it says so; its patterns
    // are listed on their own.
    let server_on = |server: &str| {
      sel.mcp_on(|p| !p.contains("__") && !built_in_name(p) && crate::mcp::glob(p, server))
    };
    for name in &servers {
      tools.push(api::SetItem {
        name: name.clone(),
        kind: "mcp".into(),
        on: server_on(name),
        available: true,
        node: None,
        note: "MCP server".into(),
      });
    }
    // Other nodes': shared ones run there; others are only named.
    let others = crate::remote::listing(self);
    let mut servers = servers;
    for r in &others.shared {
      tools.push(api::SetItem {
        name: r.server.clone(),
        kind: "mcp".into(),
        on: server_on(&r.server),
        available: true,
        node: Some(r.node.clone()),
        note: "MCP server, shared".into(),
      });
      servers.push(r.server.clone());
    }
    for (node, server) in &others.unshared {
      if servers.contains(server) {
        continue;
      }
      tools.push(api::SetItem {
        name: server.clone(),
        kind: "mcp".into(),
        on: server_on(server),
        available: false,
        node: Some(node.clone()),
        note: format!("MCP server, not shared by {node}"),
      });
      servers.push(server.clone());
    }
    let mut seen: Vec<String> = Vec::new();
    for e in sel.tools.iter().rev() {
      let p = &e.pattern;
      if seen.contains(p) || group_named(p).is_some() || servers.contains(p) {
        continue;
      }
      seen.push(p.clone());
      if let Some(t) = tool_named(p) {
        tools.push(api::SetItem {
          name: p.clone(),
          kind: "tool".into(),
          on: sel.builtin_on(t),
          available: true,
          node: None,
          note: format!("one of the {} tools", group_of(t).unwrap_or_default()),
        });
      } else if p.contains("__") || p.contains('*') {
        let server = p.split_once("__").map_or(p.as_str(), |(s, _)| s);
        tools.push(api::SetItem {
          name: p.clone(),
          kind: "pattern".into(),
          on: e.on,
          available: servers.iter().any(|s| crate::mcp::glob(server, s)),
          node: None,
          note: "MCP tools matching".into(),
        });
      } else {
        tools.push(api::SetItem {
          name: p.clone(),
          kind: "mcp".into(),
          on: e.on,
          available: false,
          node: None,
          note: "no MCP server of that name on this node".into(),
        });
      }
    }
    let mut skills: Vec<api::SetItem> = self
      .skills(place)
      .into_iter()
      .map(|k| api::SetItem {
        on: sel.skill_on(&k.name),
        name: k.name,
        kind: "skill".into(),
        available: true,
        node: k.from,
        note: k.description,
      })
      .collect();
    let mut seen: Vec<String> = Vec::new();
    for e in sel.skills.iter().rev() {
      let p = &e.pattern;
      if seen.contains(p) || p.contains('*') || skills.iter().any(|k| &k.name == p) {
        continue;
      }
      seen.push(p.clone());
      skills.push(api::SetItem {
        name: p.clone(),
        kind: "skill".into(),
        on: e.on,
        available: false,
        node: None,
        note: "no skill of that name here".into(),
      });
    }
    (tools, skills)
  }

  /// The skills a thread in `place` can have.
  /// The home workspace's and the place's (the place's winning by name).
  /// The skills a selection may have in `place`: an app's thread's are
  /// those its grant binds, as they were granted, never another of the
  /// same name (design §2.22); everyone else's, `skills`.
  pub(crate) fn skills_for(
    &self,
    place: &Place,
    selection: &Selection,
  ) -> Vec<crate::context::Skill> {
    let Some(bound) = &selection.bound else {
      return self.skills(place);
    };
    let mut out: Vec<crate::context::Skill> = Vec::new();
    for k in self.all_skills(place) {
      let ok = match k.from.as_deref() {
        None => bound.files.contains(&k.path),
        Some(crate::apps::BUILT_IN) => bound.built_in.contains(&k.name),
        Some(_) => false,
      };
      if ok && !out.iter().any(|o| o.name == k.name) {
        out.push(k);
      }
    }
    out
  }

  /// Every skill in `place`, the home's, the place's and Stitch's own, the
  /// same name more than once when they are (home's first).
  pub(crate) fn all_skills(&self, place: &Place) -> Vec<crate::context::Skill> {
    let mut out: Vec<crate::context::Skill> = self
      .state()
      .home()
      .as_ref()
      .map(|h| crate::context::skills(h.dir(), &self.context_kept()))
      .unwrap_or_default();
    out.extend(self.place_files(place).listed());
    for b in crate::apps::SKILLS {
      out.push(crate::context::Skill {
        name: b.name.into(),
        description: b.description.into(),
        path: PathBuf::new(),
        from: Some(crate::apps::BUILT_IN.into()),
        lazy: b.lazy,
        lazy_tools: Vec::new(),
      });
    }
    out
  }

  pub(crate) fn skills(&self, place: &Place) -> Vec<crate::context::Skill> {
    let own = self.place_files(place).listed();
    let mut out: Vec<crate::context::Skill> = self
      .state()
      .home()
      .as_ref()
      .map(|h| crate::context::skills(h.dir(), &self.context_kept()))
      .unwrap_or_default()
      .into_iter()
      .filter(|s| !own.iter().any(|o| o.name == s.name))
      .collect();
    out.extend(own);
    // Stitch's own, unless the user's or the place's takes the name;
    // `edge-talk` only where edge talk's database is, `browser` only while
    // a browser is linked and enabled, `desktop` only where the node's
    // desktop is enabled, `phone` only where an iPhone can be reached (their
    // tools are offered then only).
    let edge_talk = crate::otter::edge_talk::db().is_some();
    let gmail = self.gmail.has_accounts(&self.vault);
    let browser = self.browsers.any_enabled();
    let desktop = self.desktop.enabled();
    let phone = self.phones.offered();
    for b in crate::apps::SKILLS {
      if b.name == crate::otter::edge_talk::SKILL && !edge_talk {
        continue;
      }
      if b.name == crate::gmail::SKILL && !gmail {
        continue;
      }
      if b.name == "browser" && !browser {
        continue;
      }
      if b.name == "desktop" && !desktop {
        continue;
      }
      if b.name == crate::phone::SKILL && !phone {
        continue;
      }
      if !out.iter().any(|s| s.name == b.name) {
        out.push(crate::context::Skill {
          name: b.name.into(),
          description: b.description.into(),
          path: PathBuf::new(),
          from: Some(crate::apps::BUILT_IN.into()),
          lazy: b.lazy,
          lazy_tools: Vec::new(),
        });
      }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
  }

  /// What `place` says of itself (`<place>/.stitch/`): from its files when
  /// it is here, published when they changed; else from its record.
  pub(crate) fn place_files(&self, place: &Place) -> crate::placeset::PlaceFiles {
    if *place == Place::Global {
      return Default::default();
    }
    let state = self.state();
    let dir = self.place_dir(place);
    crate::placeset::of(
      state.home().as_ref(),
      &state.index,
      &state.node,
      &place.key(),
      dir.as_deref(),
      &self.context_kept(),
    )
  }

  /// What no file of a thread's context (an instruction file, a skill's
  /// SKILL.md, a place's settings) is read from, whatever the thread and
  /// its mode: the node's own secrets and the credentials kept from a
  /// fixer. A thread writes these files; none is a link to a key.
  pub(crate) fn context_kept(&self) -> crate::kept::Kept {
    crate::sandbox::kept_unattended(&self.data, true)
  }

  /// What a shell in `place` gets over the node's environment: the
  /// variables and what `[env]` maps (config.toml's, then the place's),
  /// as they are now, the place as it is now (a folder folded into a
  /// project since: the project's). What does not resolve is left out,
  /// said in the node's log when `log`.
  pub(crate) fn place_env(&self, place: &Place, log: bool) -> Vec<(String, String)> {
    let place = self.places().now(place);
    let key = place.key();
    let files = self.place_files(&place);
    let (extra, problems) = self
      .vault
      .env_for(&key, &[&self.config.env, &files.settings.env]);
    if log {
      for p in problems {
        eprintln!("env of {key}: {p}");
      }
    }
    extra
      .into_iter()
      .filter(|(k, _)| k != "PATH" && k != "STITCH_DATA")
      .collect()
  }

  /// Whether a place's settings say `memory = false` (design §2.9).
  pub(crate) fn place_memory_off(&self, place: &Place) -> bool {
    self.place_files(place).settings.memory == Some(false)
  }

  /// Read-only `place_memory_off` reusing already-loaded `places`, pre-indexed
  /// `place` records, and `kept`, so bulk lists never re-lock the index per place.
  pub(crate) fn place_memory_off_in(
    &self,
    place: &Place,
    places: &place::Places,
    recorded: &HashMap<String, bool>,
    kept: &crate::kept::Kept,
  ) -> bool {
    if *place == Place::Global {
      return false;
    }
    let dir = self.place_dir_in(place, places, None);
    crate::placeset::memory_off_in(recorded, &place.key(), dir.as_deref(), kept)
  }

  /// A place whose settings say `memory = false` keeps its threads out of
  /// memory (design §2.9): one whose memory was never switched is taken
  /// out before its turn, so `/memory on` still brings one back for good.
  /// A detached thread is taken out as it starts (`detached::start`).
  pub(crate) fn place_memory(
    &self,
    place: &Place,
    root: &RecordRoot,
    thread: &RecordId,
  ) -> Result<()> {
    if self.place_memory_off(place) && !self.memory.is_switched(thread) {
      self.memory.remember(self.state(), root, thread, false)?;
    }
    Ok(())
  }

  /// Whether `thread` is in memory, counting its place's `memory = false`
  /// before its next turn applies it; without one, whether a new thread in
  /// the place of `cwd` (or global) would be. `None` when asked about
  /// neither (or about no thread ID).
  pub(crate) fn memory_of(
    &self,
    thread: Option<&str>,
    cwd: Option<&str>,
    global: bool,
  ) -> Option<bool> {
    let place_off = |place: &Place| self.place_memory_off(place);
    match thread {
      Some(t) => {
        let t: RecordId = t.parse().ok()?;
        if self.memory.is_off(&t) {
          return Some(false);
        }
        if self.memory.is_switched(&t) {
          return Some(true);
        }
        Some(
          !self
            .thread_place(&t)
            .is_ok_and(|(_, place)| place_off(&place)),
        )
      }
      None if global => Some(true),
      // A checkout no thread was started in yet is not known as its
      // project's directory: seen here, so its settings are read.
      None => cwd.map(|_| {
        let here = self.place_of_dir(cwd);
        self.saw(&here);
        !place_off(&here.0)
      }),
    }
  }

  /// The tool and skill entries of a thread in `place` whose shells start
  /// in `start`, every layer in order (design §2.14): the node's `[mcp]`
  /// lists, the place's settings, then the thread's own changes
  /// (`thread`: none for a new one).
  pub(crate) fn selection(
    &self,
    place: &Place,
    start: Option<&Path>,
    thread: Option<&RecordId>,
  ) -> Selection {
    let files = self.place_files(place);
    let mut sel = Selection {
      tools: self.mcp_settings().enabled(start),
      skills: files.skill_entries(),
      ceilings: Default::default(),
      remote_skills: Vec::new(),
      read_only_switch: thread.and_then(|t| self.read_only_switch(t)),
      bound: None,
      profiles: Vec::new(),
      user: None,
    };
    sel.tools.extend(files.tool_entries());
    if let Some(t) = thread {
      let own =
        crate::toolset::changes_or_closed(&self.state().index.lock().expect("index lock"), t);
      sel.tools.extend(own.tools);
      sel.skills.extend(own.skills);
      sel.ceilings = own.ceilings;
      // An app's thread has what its app was granted, last, whatever came
      // before, and only the skills its grant binds (design §2.22).
      if let Some(scope) = crate::apps::threads::scope_of(self, t, Some(place)) {
        let (tools, skills) = crate::apps::threads::ThreadNeeds::entries(scope.needs.as_ref());
        sel.tools.extend(tools);
        sel.skills.extend(skills);
        sel.bound = Some(match &scope.needs {
          Some(_) => crate::apps::threads::bound_now(&scope.skills),
          None => Default::default(),
        });
      }
    }
    // A place skill whose files are another node's is read from its record
    // (not an app's thread's: nothing of it is bound).
    sel.remote_skills = files
      .skills
      .iter()
      .filter(|k| k.path.is_none() && sel.skill_on(&k.name) && sel.bound.is_none())
      .map(|k| crate::toolset::RemoteSkill {
        name: k.name.clone(),
        node: files.from.clone().unwrap_or_default(),
        text: k.text.clone(),
        files: Vec::new(),
      })
      .collect();
    // Stitch's own skills are read the same way, with their files.
    let listed = self.skills(place);
    for b in crate::apps::SKILLS {
      let built_in = listed
        .iter()
        .any(|k| k.name == b.name && k.from.as_deref() == Some(crate::apps::BUILT_IN))
        && sel
          .bound
          .as_ref()
          .is_none_or(|bd| bd.built_in.iter().any(|n| n == b.name));
      if built_in && sel.skill_on(b.name) {
        sel.remote_skills.push(crate::toolset::RemoteSkill {
          name: b.name.into(),
          node: crate::apps::BUILT_IN.into(),
          text: b.text.into(),
          files: b
            .files
            .iter()
            .map(|(p, t)| ((*p).to_owned(), (*t).to_owned()))
            .collect(),
        });
      }
    }
    sel
  }

  /// The sets of `thread` as its next turn here has them. What cannot be
  /// read is an error, never taken for nothing turned off; a thread not
  /// written yet, or with no sets of its own, is none.
  pub(crate) fn thread_selection(&self, thread: &RecordId) -> Result<Selection> {
    let state = self.state();
    let places = self.places();
    let home = state.home().map(|h| h.repo().clone());
    let (thread, place) = {
      let index = state.index.lock().expect("index lock");
      let thread = index.try_compaction_newest(thread)?;
      crate::toolset::changes(&index, &thread)?;
      let place = index.record(&thread)?.map_or(Place::Global, |r| {
        Place::of_thread(&r, home.as_ref(), &places)
      });
      (thread, place)
    };
    if place != Place::Global {
      crate::placeset::readable(
        &state.index,
        self.place_dir(&place).as_deref(),
        &self.context_kept(),
      )?;
    }
    let cwd = self.thread_local_cwd(&thread);
    let start = self.start_dir(&place, cwd.as_deref(), Some(&thread));
    Ok(self.selection(&place, start.as_deref(), Some(&thread)))
  }

  /// What a thread started by `thread` may not go past (design §2.14).
  pub(crate) fn ceilings_of(&self, thread: &RecordId) -> Result<crate::toolset::Ceilings> {
    Ok(self.thread_selection(thread)?.for_children())
  }

  /// Otter is about to run a program for `thread`, whose process will not
  /// be told from the node's other children: kept when something is off for
  /// it, before the program starts (`held_to`).
  pub(crate) fn program_starts(&self, thread: &RecordId) -> Result<()> {
    if !self.ceilings_of(thread)?.is_empty() {
      let mut held = self.held_programs.lock().expect("held programs lock");
      held.threads.insert(thread.clone());
    }
    Ok(())
  }

  /// The same, for the check of a schedule under `ceilings`.
  pub(crate) fn check_starts(&self, ceilings: &crate::toolset::Ceilings) {
    if !ceilings.is_empty() {
      let mut held = self.held_programs.lock().expect("held programs lock");
      held.checks = std::mem::take(&mut held.checks).and(ceilings.clone());
    }
  }

  /// What a caller on the socket may not go past, in what it starts or
  /// changes, and the thread to ask the user as (design §2.14). A thread's
  /// shell: its thread's ceilings. A child of the node that is no thread's
  /// shell may be a program Otter ran for a thread: those, as they are now,
  /// of every held thread that had one started since the node did. The
  /// user: none.
  pub(crate) fn held_to(&self, caller: &crate::peer::Caller) -> Result<Held> {
    let (threads, mut held) = match caller {
      crate::peer::Caller::User => return Ok(Held::default()),
      crate::peer::Caller::Thread(t) => (vec![t.clone()], Held::default()),
      crate::peer::Caller::Node => {
        let held = self.held_programs.lock().expect("held programs lock");
        (
          held.threads.iter().cloned().collect(),
          Held {
            ceilings: held.checks.clone(),
            by: None,
          },
        )
      }
    };
    for t in threads {
      let c = self.ceilings_of(&t)?;
      if !c.is_empty() {
        held.ceilings = held.ceilings.and(c);
        held.by.get_or_insert(t);
      }
    }
    Ok(held)
  }

  /// Tool entries being written (`spawn`, a schedule, `stitch thread
  /// tools`, a chat's), refused when one names nothing any node has.
  pub(crate) fn tool_entries(&self, list: &[String]) -> Result<Vec<Entry>> {
    let entries = crate::toolset::parse_all(list)?;
    if !entries.is_empty() {
      self.mcp.configure(&self.mcp_settings().servers);
      let mut servers: Vec<String> = self.mcp.servers().iter().map(|s| s.name.clone()).collect();
      let others = crate::remote::listing(self);
      servers.extend(others.shared.into_iter().map(|r| r.server));
      servers.extend(others.unshared.into_iter().map(|(_, s)| s));
      servers.sort();
      servers.dedup();
      crate::toolset::check_known(&entries, &servers)?;
    }
    Ok(entries)
  }

  /// The shell's approval mode now.
  pub(crate) fn approval(&self) -> String {
    self.approval.lock().expect("approval lock").clone()
  }

  /// The approval mode in `place` now: its settings' `approval` when set
  /// (design §2.28, stricter or looser than the node's), else the node's.
  pub(crate) fn approval_in(&self, place: &Place) -> String {
    let node = self.approval();
    match self.place_files(place).settings.approval {
      Some(a) => a.effective(&node, &approval_mode(None)),
      None => node,
    }
  }

  /// The approval mode where `thread` works now (`approval_in`); the
  /// node's when its place is not known.
  pub(crate) fn approval_of_thread(&self, thread: &RecordId) -> String {
    match self.thread_place(thread) {
      Ok((_, place)) => self.approval_in(&place),
      Err(_) => self.approval(),
    }
  }

  /// Sets the shell's approval mode, for the loops that start from now,
  /// and saves it in config.toml; none: the default (`approval_mode`).
  fn set_approval(&self, mode: Option<&str>) -> Result<()> {
    let mut config = Config::load(&self.data)?;
    config.shell.get_or_insert_with(Default::default).approval = mode.map(str::to_owned);
    config.save(&self.data)?;
    *self.approval.lock().expect("approval lock") = approval_mode(mode.map(str::to_owned));
    Ok(())
  }

  /// What is granted in `place` now, read at each check: yolo, and what
  /// "always" answers allowed there.
  pub(crate) fn live(self: &Arc<Self>, place: &Place) -> crate::rules::Live {
    self.live_for(place, None)
  }

  /// What is granted in a place, and whether `thread` is read-only now
  /// (the user may switch it during a turn).
  pub(crate) fn live_for(
    self: &Arc<Self>,
    place: &Place,
    thread: Option<&RecordId>,
  ) -> crate::rules::Live {
    let weak = Arc::downgrade(self);
    let key = place.key();
    let place = place.clone();
    let thread = thread.cloned();
    crate::rules::Live::new(move || match weak.upgrade() {
      Some(s) => crate::rules::Granted {
        read_only: thread.as_ref().is_some_and(|t| {
          // Tools bound before a handoff must also see a later tightening.
          let index = s.state().index.lock().expect("index lock");
          let newest = index.compaction_newest(t);
          crate::meta::read_only(&index, t)
            || (&newest != t && crate::meta::read_only(&index, &newest))
        }),
        yolo: crate::rules::runs_unasked(&s.approval_in(&place)),
        allow: {
          let mut allow = s.granted(&key);
          allow.retain(|g| !crate::transfer::is_grant(g));
          allow
        },
        mcp: s
          .mcp_grants
          .lock()
          .expect("grants lock")
          .get(&key)
          .cloned()
          .unwrap_or_default(),
        otter: s
          .otter_grants
          .lock()
          .expect("grants lock")
          .get(&key)
          .cloned()
          .unwrap_or_default(),
      },
      None => crate::rules::Granted::default(),
    })
  }

  /// Shell prefixes allowed in a place (its key) beyond the node's.
  pub(crate) fn granted(&self, place: &str) -> Vec<String> {
    self
      .grants
      .lock()
      .expect("grants lock")
      .get(place)
      .cloned()
      .unwrap_or_default()
  }

  /// Allows `prefixes` from now on in a place (an "always" answer), and
  /// saves them in config.toml.
  pub(crate) fn grant(&self, place: &str, prefixes: &[String]) -> Result<()> {
    let mut grants = self.grants.lock().expect("grants lock");
    let mut config = Config::load(&self.data)?;
    let saved = &mut config
      .shell
      .get_or_insert_with(Default::default)
      .places
      .entry(place.to_owned())
      .or_default()
      .allow;
    let mut changed = false;
    for p in prefixes {
      if !saved.contains(p) {
        saved.push(p.clone());
        changed = true;
      }
    }
    let now = saved.clone();
    if changed {
      config.save(&self.data)?;
    }
    grants.insert(place.to_owned(), now);
    Ok(())
  }

  /// Allows `server`'s `tools` from now on in a place (an "always"
  /// answer), and saves them in config.toml.
  pub(crate) fn grant_mcp(&self, place: &str, server: &str, tools: &[String]) -> Result<()> {
    let mut grants = self.mcp_grants.lock().expect("grants lock");
    let mut config = Config::load(&self.data)?;
    let allow = &mut config
      .mcp
      .get_or_insert_with(Default::default)
      .places
      .entry(place.to_owned())
      .or_default()
      .allow;
    let saved = allow.entry(server.to_owned()).or_default();
    let mut changed = false;
    for t in tools {
      if !saved.contains(t) {
        saved.push(t.clone());
        changed = true;
      }
    }
    let now = allow.clone();
    if changed {
      config.save(&self.data)?;
    }
    grants.insert(place.to_owned(), now);
    Ok(())
  }

  /// Allows Otter `tools` from now on in a place (an "always" answer),
  /// and saves them in config.toml.
  pub(crate) fn grant_otter(&self, place: &str, tools: &[String]) -> Result<()> {
    let mut grants = self.otter_grants.lock().expect("grants lock");
    let mut config = Config::load(&self.data)?;
    let saved = &mut config
      .otter
      .get_or_insert_with(Default::default)
      .places
      .entry(place.to_owned())
      .or_default()
      .allow;
    let mut changed = false;
    for t in tools {
      if !saved.contains(t) {
        saved.push(t.clone());
        changed = true;
      }
    }
    let now = saved.clone();
    if changed {
      config.save(&self.data)?;
    }
    grants.insert(place.to_owned(), now);
    Ok(())
  }

  /// Allows browser `sites` from now on in a place (an "always" answer to
  /// a question asked in the browser), and saves them in config.toml.
  pub(crate) fn grant_browser(&self, place: &str, sites: &[String]) -> Result<()> {
    let mut config = Config::load(&self.data)?;
    let saved = &mut config
      .browser
      .get_or_insert_with(Default::default)
      .places
      .entry(place.to_owned())
      .or_default()
      .sites;
    let mut changed = false;
    for t in sites {
      if !saved.contains(t) {
        saved.push(t.clone());
        changed = true;
      }
    }
    if changed {
      config.save(&self.data)?;
    }
    self.browsers.engine.grant(place, sites);
    Ok(())
  }

  /// The system prompt for a new thread, with its context.
  pub(crate) fn system_prompt(&self, detached: bool, context: &str) -> String {
    // An embedded node's threads have its host's prompt alone: nothing of
    // Stitch's, the machine's or the user's (`crate::embedded`).
    if let Some(e) = &self.embedded {
      return e.system.clone();
    }
    let state = self.state();
    let mut out = crate::prompt::root(
      state.home().as_ref(),
      state.node.as_str(),
      detached,
      context,
      &self.context_kept(),
    );
    out.push_str(&crate::prompt::ssh_hosts(
      &crate::ssh::hosts(self)
        .into_iter()
        .map(|h| h.name)
        .collect::<Vec<_>>(),
    ));
    out
  }

  /// The instructions and skills of a thread in `place` whose shells start
  /// in `start`, the skills its selection turns on (`crate::context`).
  pub(crate) fn context(
    &self,
    place: &Place,
    start: Option<&Path>,
    selection: &Selection,
    thread: Option<&RecordId>,
  ) -> String {
    self.context_for(place, start, selection, thread, thread)
  }

  /// Like `context`, but checks fixer-mode lineage on `fixer_thread` while
  /// naming `display_thread` in `# Where this turn runs` (used when building
  /// a fresh prompt for a newly minted compacted thread before it is published).
  pub(crate) fn context_for(
    &self,
    place: &Place,
    start: Option<&Path>,
    selection: &Selection,
    fixer_thread: Option<&RecordId>,
    display_thread: Option<&RecordId>,
  ) -> String {
    // An embedded node's threads read no instructions nor skills: its
    // host's prompt says all (`crate::embedded`).
    if self.embedded.is_some() {
      return String::new();
    }
    let home = self.state().home();
    let top = self.place_dir_at(place, start);
    // A skill's lazy tools are named in its line (design §2.17).
    let otter = self.otter_tools(place, selection);
    // Stitch's own skills about a group (`browser`, `desktop`) go with the
    // tools they are about: not listed where the thread is never given
    // them (group off, a fixer for the browser).
    let fixer = selection.bound.is_none()
      && fixer_thread.is_some_and(|t| crate::selfimprove::in_fixer_mode(self, t));
    let skills: Vec<crate::context::Skill> = self
      .skills_for(place, selection)
      .into_iter()
      .filter(|s| selection.skill_on(&s.name))
      .filter(|s| {
        s.from.as_deref() != Some(crate::apps::BUILT_IN)
          || crate::apps::SKILLS
            .iter()
            .find(|b| b.name == s.name)
            .and_then(|b| b.group.as_ref())
            .is_none_or(|g| group_offered(selection, fixer, g.name))
      })
      .map(|mut s| {
        s.lazy_tools = otter
          .lazy_of(&s.name)
          .into_iter()
          .map(|d| d.name.clone())
          .collect();
        // Stitch's own skill with a group's tools lazy behind it, as
        // `NodeTools::lazy_behind` decides (an app's thread has no
        // `otter_run`).
        if otter.language
          && selection.bound.is_none()
          && s.from.as_deref() == Some(crate::apps::BUILT_IN)
          && let Some(b) = crate::apps::SKILLS.iter().find(|b| b.name == s.name)
          && let Some(g) = &b.group
          && group_offered(selection, fixer, g.name)
        {
          s.lazy_tools.extend(
            b.group_lazy()
              .into_iter()
              .filter(|t| tool_offered(selection, fixer, t))
              .map(str::to_owned),
          );
        }
        s
      })
      .collect();
    let yours = crate::instructions::for_place(
      self.state(),
      place,
      &place.label(self.state().node.as_str(), &self.places()),
    );
    // An app's thread (design §2.22): its place's instructions and its
    // skills; nothing of the user's home, nodes or machines.
    if selection.bound.is_some() {
      let mut out = crate::context::render(
        None,
        yours,
        top.as_deref(),
        start,
        &skills,
        &[],
        &self.context_kept(),
      );
      out.push_str(&crate::apps::threads::turn_note(display_thread, start));
      return out;
    }
    let mut out = crate::context::render(
      home.as_ref().map(RecordRoot::dir),
      yours,
      top.as_deref(),
      start,
      &skills,
      &self.tool_notes(selection),
      &self.context_kept(),
    );
    // Said each turn (a change reaches the model as the instructions'
    // do): a thread continued on another node has that node's shells, and
    // its prompt names the node it started on.
    if !out.is_empty() {
      out.push('\n');
    }
    out.push_str(&self.where_note(place, start, display_thread));
    out.push_str(&self.folded_note(place));
    // Said once the user switched the thread's mode: a change reaches the
    // model at its next turn, as the instructions' do.
    if let Some(read_only) = selection.read_only_switch {
      out.push_str(&mode_note(read_only));
    }
    // A checkout taken for a folder for want of git: the agent can install it.
    if matches!(place, Place::Folder(_))
      && let Some(top) = self
        .place_dir(place)
        .and_then(|d| place::unread_checkout(&d))
    {
      out.push_str(&format!(
        "\n# git is missing here\n\n{} Offer to install it.\n",
        place::unread_checkout_note(&top)
      ));
    }
    out
  }

  /// What a turn is told about the node it runs on, each turn: a thread
  /// continued on another node keeps the prompt it started with, whose
  /// "This node" and rules are that node's, and earlier turns' paths.
  fn where_note(&self, place: &Place, start: Option<&Path>, thread: Option<&RecordId>) -> String {
    let me = &self.state().node;
    let home = std::env::var_os("HOME")
      .map(|h| home_label(Path::new(&h)))
      .map(|h| format!(", {h}"))
      .unwrap_or_default();
    let mut out = format!(
      "# Where this turn runs\n\nOn node {me} ({} {}{home}): its shells, files, checkouts and \
       tools are {me}'s, whatever node this thread started on. A thread runs where it is \
       continued: a chat on the node of the client it is typed into; a message or report for \
       it on the node that continued it last. Earlier turns may have run on another node: the \
       paths, shells and tools they used were that node's.\n",
      std::env::consts::OS,
      std::env::consts::ARCH,
    );
    // Who it is, so it knows itself in `threads` and in reports (2026-10-19:
    // a spawned thread saw its own ID listed as working and stopped "to
    // avoid a duplicate", naming itself as the other thread).
    if let Some(t) = thread {
      out.push_str(&who_said(t));
    }
    if place != &Place::Global
      && let Some(dir) = self.place_dir_at(place, start)
    {
      let label = place.label(me.as_str(), &self.places());
      let what = match place {
        Place::Folder(_) if crate::folders::keeps_copies() => {
          ", this device's copy of the folder: its paths on other nodes (`~/…` or absolute, \
           as earlier turns wrote them) name it here too"
        }
        Place::Project(_) if crate::clones::keeps_clones() => {
          ", this device's clone of the project: a path inside its checkout on another node is \
           the same path inside this clone"
        }
        _ => "",
      };
      out.push_str(&format!(
        "\nThis thread's place, {label}, is at {} here{what}.\n",
        dir.display()
      ));
      if let Place::Project(repo) = place
        && let Some(notice) = self.cwd_fallback_note(repo, &dir, thread)
      {
        out.push_str(&notice);
      }
    } else if let Place::Project(_) = place {
      // Said, never left out: a turn that started in the home directory
      // took another repository there for the one the user picked.
      let label = place.label(me.as_str(), &self.places());
      out.push_str(&format!(
        "\nThis thread's place is the project {label}, which has no checkout on {me}: \
         its files are not here. Do not take another repository for it; say so, and offer \
         to clone it.\n"
      ));
    }
    // Its working folder syncs with the other nodes (design §2.3): named
    // even when the client's directory is the start, so files written in
    // it elsewhere are found.
    if place == &Place::Global {
      let own = start.filter(|d| d.starts_with(self.data.join(THREAD_FOLDERS)));
      if let Some(dir) = own {
        let synced = if thread.is_some_and(|t| self.thread_folder(t) == dir) {
          " It syncs with the user's other nodes: what earlier turns wrote in it on any node \
           is here."
        } else {
          ""
        };
        out.push_str(&format!(
          "\nThis thread's working folder: {} (relative paths start here; write files here, \
           not under ~).{synced}\n",
          dir.display()
        ));
      } else if let Some(t) = thread {
        let dir = self.thread_folder(t);
        let used = std::fs::read_dir(&dir).is_ok_and(|mut d| d.next().is_some());
        if used {
          out.push_str(&format!(
            "\nThis thread's working folder is {} here: it syncs with the user's other \
             nodes, so files earlier turns wrote in it on any node (apps, documents) are \
             there, though this turn starts in the client's directory.\n",
            dir.display()
          ));
        }
      }
    }
    if !stitch_shell::CAN_SPAWN {
      if crate::guest::available_here(&self.data, &self.config) {
        out.push_str(crate::prompt::GUEST);
      } else {
        out.push_str(
          "\nNo programs run here: no shells and no browser, whatever earlier turns had. Read \
           files and list directories with view_file, change them with edit_file and write_file; \
           work that needs a machine goes to one of the user's others with `spawn`.\n",
        );
      }
    }
    out
  }

  /// A folder that became a git checkout on another node is a project
  /// since, and stopped syncing (design §2.16): where this node still has
  /// its copy, the turn is told, so the agent here can reconcile the two.
  fn folded_note(&self, place: &Place) -> String {
    let Place::Project(repo) = place else {
      return String::new();
    };
    let places = self.places();
    let me = self.state().node.as_str();
    let mut out = String::new();
    for (key, became) in places.folders.folded_into(repo) {
      let Some(copy) = places.folders.dir(key, me).or_else(|| {
        let d = crate::folders::copy_dir(&self.data, key);
        d.is_dir().then_some(d)
      }) else {
        continue;
      };
      if crate::folders::is_checkout(&copy) {
        continue;
      }
      let (node, path) = became.split_once(':').unwrap_or(("another node", became));
      out.push_str(&format!(
        "\n# A folder that became this project\n\nThe folder {key} became a git checkout on \
         {node} ({path}), so it is this project now and its files no longer sync. This node \
         still has its copy, {}, as it was. If the two differ, reconcile them: compare the copy \
         with a clone of the project, carry edits over, or ask the user.\n",
        copy.display()
      ));
    }
    out
  }

  /// What a thread is told about its tools (design §2.14): those that run
  /// on another node, and entries that are on but name nothing here.
  fn tool_notes(&self, selection: &Selection) -> Vec<String> {
    use crate::toolset::built_in_name;
    let others = crate::remote::listing(self);
    let mut out = Vec::new();
    for r in &others.shared {
      let on = r.tools.iter().any(|t| {
        crate::mcp::exposed_name(&r.server, &t.name)
          .is_some_and(|n| selection.tool_on(&r.server, &n))
      });
      if on {
        out.push(format!(
          "{}__*: MCP server {} on {}: its calls run there, under {}'s rules (an approval may \
           be asked there). When {} cannot be reached, queue_call runs a call once it is back.",
          r.server, r.server, r.node, r.node, r.node
        ));
      }
    }
    let here: Vec<String> = self.mcp.servers().iter().map(|x| x.name.clone()).collect();
    let mut said: Vec<&str> = Vec::new();
    for e in selection.tools.iter().rev() {
      let p = e.pattern.as_str();
      if said.contains(&p) || p.contains('*') || p.contains("__") || built_in_name(p) {
        continue;
      }
      said.push(p);
      if !e.on || here.iter().any(|h| h == p) || others.shared.iter().any(|r| r.server == p) {
        continue;
      }
      match others.unshared.iter().find(|(_, s)| s == p) {
        Some((node, _)) => out.push(format!(
          "{p}: turned on for this thread, but MCP server {p} is on {node}, which does not share it."
        )),
        None => out.push(format!(
          "{p}: turned on for this thread, but no node has an MCP server of that name."
        )),
      }
    }
    out
  }

  /// The projects the home workspace lists.
  fn projects(&self) -> Vec<place::Project> {
    place::projects(&self.state().index.lock().expect("index lock"))
  }

  /// What the home workspace says about places.
  pub(crate) fn places(&self) -> place::Places {
    place::Places::load(&self.state().index.lock().expect("index lock"))
  }

  /// The folder location a new thread in `place` records: where the
  /// client is, home-relative.
  pub(crate) fn folder_of(&self, place: &Place, cwd: Option<&str>) -> Option<chat::FolderAt> {
    let cwd = cwd?;
    matches!(place, Place::Folder(_)).then(|| {
      let dir = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.into());
      (
        self.state().node.to_string(),
        place::home_relative_str(&dir.display().to_string()),
      )
    })
  }

  /// A place named by its key (`Place::key`), for a client with no
  /// directory there (the phone): it and its root, and for a folder where
  /// it is (its `~` path is the same on every node; another path is one
  /// node's).
  pub(crate) fn place_named(
    &self,
    key: &str,
  ) -> Result<(RecordRoot, Place, Option<chat::FolderAt>)> {
    match Place::of_key(key) {
      Some(Place::Folder(f)) => {
        let (root, place) = self.placement(None, false, &(Place::Folder(f.clone()), None))?;
        let at = match f.split_once(':') {
          Some((node, path)) if !f.starts_with('~') => (node.to_owned(), path.to_owned()),
          _ => (self.state().node.to_string(), f),
        };
        Ok((root, place, Some(at)))
      }
      Some(Place::Project(repo)) => {
        let (root, place) = self.placement(Some(repo.as_str()), false, &(Place::Global, None))?;
        Ok((root, place, None))
      }
      Some(Place::Global) => {
        let (root, place) = self.placement(None, true, &(Place::Global, None))?;
        Ok((root, place, None))
      }
      None => Err(Error::Config(format!(
        "{key}: a place is `global`, `project:<repo>` or `folder:<folder>`"
      ))),
    }
  }

  /// The place of the directory a client runs in, with its checkout.
  pub(crate) fn place_of_dir(&self, cwd: Option<&str>) -> (Place, Option<place::Checkout>) {
    let state = self.state();
    let Some(cwd) = cwd else {
      return (Place::Global, None);
    };
    let home = state.home();
    let here = Place::of_dir(
      Path::new(cwd),
      state.node.as_str(),
      home.as_ref().map(RecordRoot::dir),
      &self.places(),
    );
    // A checkout taken for a folder for want of git: said once in the log.
    if matches!(here.0, Place::Folder(_))
      && let Some(top) = place::unread_checkout(Path::new(cwd))
    {
      static SAID: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
      let mut said = SAID.lock().expect("said lock");
      if !said.contains(&top) {
        eprintln!("{}", place::unread_checkout_note(&top));
        said.push(top);
      }
    }
    here
  }

  /// Where a new thread goes: the repository asked for, or the place it
  /// starts in (`global`: none). A project seen for the first time is
  /// listed in the home workspace and gets its record store.
  pub(crate) fn placement(
    &self,
    repo: Option<&str>,
    global: bool,
    here: &(Place, Option<place::Checkout>),
  ) -> Result<(RecordRoot, Place)> {
    let state = self.state();
    let held = |id: &RepoId| {
      state
        .root(id)
        .ok_or_else(|| Error::Config(format!("repository {id} is not held here")))
    };
    if let Some(r) = repo {
      let root = held(&r.parse()?)?;
      let place = match root.config().role {
        Role::Home => Place::Global,
        Role::Project => Place::Project(root.repo().clone()),
        Role::Folder => {
          return Err(Error::Config(format!(
            "{} holds a folder's files, not threads",
            root.repo()
          )));
        }
      };
      return Ok((root, place));
    }
    let home = || {
      state.home().ok_or_else(|| {
        Error::Config("no home workspace here: create one with `stitch setup --name <name>`".into())
      })
    };
    match here {
      _ if global => Ok((home()?, Place::Global)),
      (Place::Project(id), co) => {
        if let Some(co) = co {
          self.list_project(id, co, false)?;
          self.saw(here);
        }
        Ok((held(id)?, here.0.clone()))
      }
      (p, _) => Ok((home()?, p.clone())),
    }
  }

  /// Notes the checkout a client runs in, when it is a project's.
  /// Notes where a project is checked out here (a phone's clone).
  pub(crate) fn saw_checkout(&self, repo: &RepoId, top: &Path) {
    self
      .checkouts
      .lock()
      .expect("checkouts lock")
      .saw(repo, top);
  }

  /// The checkouts noted for `repo`, unchecked.
  pub(crate) fn noted_checkouts(&self, repo: &RepoId) -> Vec<PathBuf> {
    self.checkouts.lock().expect("checkouts lock").noted(repo)
  }

  /// Every checkout of any project this node has seen that is still there.
  pub(crate) fn known_checkouts(&self) -> Vec<PathBuf> {
    self.checkouts.lock().expect("checkouts lock").all()
  }

  pub(crate) fn saw(&self, here: &(Place, Option<place::Checkout>)) {
    if let (Place::Project(id), Some(co)) = here {
      self
        .checkouts
        .lock()
        .expect("checkouts lock")
        .saw(id, &co.top);
    }
  }

  /// Lists a project in the home workspace unless it is, and holds its
  /// record store.
  fn list_project(&self, repo: &RepoId, co: &place::Checkout, split: bool) -> Result<()> {
    self.list_named_project(repo, co, split, &co.name())
  }

  pub(crate) fn list_named_project(
    &self,
    repo: &RepoId,
    co: &place::Checkout,
    split: bool,
    name: &str,
  ) -> Result<()> {
    let state = self.state();
    if state.root(repo).is_some() {
      return Ok(());
    }
    if !self.projects().iter().any(|p| &p.repo == repo) {
      let home = state
        .home()
        .ok_or_else(|| Error::Config("no home workspace here".into()))?;
      let mut draft = stitch_records::Draft::new(
        stitch_records::kinds::PROJECT,
        stitch_records::Author::node(state.node.clone()),
      )?
      .body(format!("# {name}\n"))
      .field("repo", repo.as_str())?
      .field("root", co.root.as_str())?
      .field("name", name)?;
      if let Some(r) = &co.remote {
        draft = draft.field("remote", r.as_str())?;
      }
      if split {
        draft = draft.field("split", true)?;
      }
      home.publish(&state.node, draft)?;
    }
    state.hold_projects()?;
    Ok(())
  }

  /// Folds the folder a checkout was before `git init` into its project,
  /// and lists the project (its name, its store) when its folder is folded
  /// into it, now or before: a thread continued there after `git init`
  /// starts none, which would have listed it.
  pub(crate) fn fold(&self, here: &(Place, Option<place::Checkout>)) -> Result<()> {
    let state = self.state();
    let Some(home) = state.home() else {
      return Ok(());
    };
    let folded_here = {
      let mut index = state.index.lock().expect("index lock");
      place::fold(&mut index, &home, &state.node, &here.0, here.1.as_ref())?;
      match here {
        (Place::Project(id), Some(co)) => {
          let places = place::Places::load(&index);
          let key = places
            .folders
            .key(state.node.as_str(), &co.top.display().to_string());
          places.folders.project(&key) == Some(id)
        }
        _ => false,
      }
    };
    if let (true, Place::Project(id), Some(co)) = (folded_here, &here.0, &here.1) {
      self.list_project(id, co, false)?;
      self.saw(here);
    }
    Ok(())
  }

  /// Splits the checkout `cwd` is in off into a project of its own (a fork
  /// that is its own thing); its name.
  pub(crate) fn split(&self, cwd: &str) -> Result<String> {
    let co = place::Checkout::of(Path::new(cwd))
      .ok_or_else(|| Error::Config(format!("{cwd} is not in a git checkout with commits")))?;
    let remote = co.remote.as_deref().ok_or_else(|| {
      Error::Config("a fork is told apart by its remote: this checkout has no `origin`".into())
    })?;
    let repo = place::project_repo(&co.root, Some(remote));
    self.list_project(&repo, &co, true)?;
    self
      .checkouts
      .lock()
      .expect("checkouts lock")
      .saw(&repo, &co.top);
    Ok(format!("{} ({repo})", co.name()))
  }

  /// A thread's repository and place.
  /// Whether a thread is read-only: what the rules do not allow is
  /// refused, never asked (`spawn`'s `read_only`, inherited by what it
  /// spawns).
  /// The user's switch, when there is one, decides; else the thread's
  /// record as it was created (design §2.2, read-only threads).
  pub(crate) fn read_only(&self, thread: &RecordId) -> bool {
    crate::meta::read_only(&self.state().index.lock().expect("index lock"), thread)
  }

  /// The thread's mode as the user last switched it (`meta::read_only_switch`).
  pub(crate) fn read_only_switch(&self, thread: &RecordId) -> Option<bool> {
    crate::meta::read_only_switch(&self.state().index.lock().expect("index lock"), thread)
  }

  /// Switches a thread between read-only and writable, for the user (the
  /// CLI, the TUI, the app; never a tool). Switched to read-only, its
  /// shells here close (what runs in them ends): the next command starts
  /// one in the read-only sandbox.
  pub(crate) async fn set_read_only(self: &Arc<Self>, thread: &RecordId, on: bool) -> Result<()> {
    let (s, t) = (self.clone(), thread.clone());
    let newest = tokio::task::spawn_blocking(move || {
      let _gate = s.mode_gate.lock().expect("mode gate");
      let t = s
        .state()
        .index
        .lock()
        .expect("index lock")
        .try_compaction_newest(&t)?;
      crate::meta::set(
        &s,
        &t,
        "approval",
        if on { "read-only" } else { "default" }.into(),
        stitch_records::Author::user(s.state().node.clone()),
      )?;
      Ok::<_, Error>(t)
    })
    .await
    .map_err(|e| Error::Config(e.to_string()))??;
    if on {
      self.shells.close_sessions(&newest).await;
      if &newest != thread {
        self.shells.close_sessions(thread).await;
      }
    }
    Ok(())
  }

  /// Whether a thread has the Linux sandbox (`meta::guest_on`).
  pub(crate) fn guest_on(&self, thread: &RecordId) -> bool {
    crate::meta::guest_on(&self.state().index.lock().expect("index lock"), thread)
  }

  /// Turns the Linux sandbox on or off for a thread, for the user (the
  /// CLI, the TUI, the app, the web client; never a tool). Off, its guest
  /// here stops and its sessions there end, saying why.
  pub(crate) async fn set_guest(self: &Arc<Self>, thread: &RecordId, on: bool) -> Result<()> {
    let (s, t) = (self.clone(), thread.clone());
    tokio::task::spawn_blocking(move || {
      crate::meta::set(
        &s,
        &t,
        "guest",
        on.into(),
        stitch_records::Author::user(s.state().node.clone()),
      )
    })
    .await
    .map_err(|e| Error::Config(e.to_string()))??;
    if !on {
      crate::guest::thread_off(&self.data, thread.as_str()).await;
    }
    Ok(())
  }

  /// After a sync: threads switched to read-only on another node have
  /// their writable shells here closed.
  pub(crate) async fn close_switched(self: &Arc<Self>) {
    for thread in self.shells.writable_threads().await {
      if self.read_only(&thread) {
        self.shells.close_sessions(&thread).await;
      }
    }
    // A thread whose Linux sandbox was turned off elsewhere: its guest
    // here stops (its sessions told), as when it is turned off here.
    for thread in crate::guest::thread_guests_up(&self.data) {
      if let Ok(t) = thread.parse::<RecordId>()
        && !self.guest_on(&t)
      {
        crate::guest::thread_off(&self.data, &thread).await;
      }
    }
  }

  pub(crate) fn thread_place(&self, id: &RecordId) -> Result<(RecordRoot, Place)> {
    self.thread_place_in(id, &self.places())
  }

  /// The record store a new thread (or schedule) following `root`'s
  /// record goes in: a project's own, even when that record is a
  /// folder's left in home, the folder since folded into the project.
  /// There it would carry no folder and be global.
  pub(crate) fn root_for(&self, root: RecordRoot, place: &Place) -> Result<RecordRoot> {
    match place {
      Place::Project(repo) if root.repo() != repo => self
        .state()
        .root(repo)
        .ok_or_else(|| Error::Config(format!("repository {repo} is not held here"))),
      _ => Ok(root),
    }
  }

  /// `thread_place` with the places read once by the caller (a list of a
  /// thousand rows read them for each).
  pub(crate) fn thread_place_in(
    &self,
    id: &RecordId,
    places: &place::Places,
  ) -> Result<(RecordRoot, Place)> {
    let state = self.state();
    let record = state
      .index
      .lock()
      .expect("index lock")
      .record(id)?
      .ok_or_else(|| Error::Config(format!("no thread {id} here")))?;
    let root = state
      .root(&record.repo)
      .ok_or_else(|| Error::Config(format!("repository {} is not held here", record.repo)))?;
    let home = state.home().map(|h| h.repo().clone());
    Ok((root, Place::of_thread(&record, home.as_ref(), places)))
  }

  /// The place's directory here: a project's checkout, a folder, or a
  /// phone's copy of a folder (design §2.16).
  pub(crate) fn place_dir(&self, place: &Place) -> Option<PathBuf> {
    self.place_dir_at(place, None)
  }

  /// Like `place_dir`, but for a project prefers the known checkout holding
  /// `at` (already recorded in `checkouts.toml` for this project on this node
  /// and still valid), falling back to `place_dir(place)` otherwise.
  pub(crate) fn place_dir_at(&self, place: &Place, at: Option<&Path>) -> Option<PathBuf> {
    match place {
      Place::Folder(key) => crate::folders::location(self, key).filter(|d| d.is_dir()),
      // An app update can move the data container. Local projects have no
      // origin whose next fetch would refresh the absolute checkout path.
      Place::Project(repo) if crate::clones::keeps_clones() => {
        let dir = crate::clones::dir(&self.data, repo);
        dir.join(".git").is_dir().then_some(dir)
      }
      _ => self.place_dir_in(place, &self.places(), at),
    }
  }

  /// Like `place_dir_at`, reusing an already-loaded `place::Places`.
  pub(crate) fn place_dir_in(
    &self,
    place: &Place,
    places: &place::Places,
    at: Option<&Path>,
  ) -> Option<PathBuf> {
    match place {
      Place::Folder(key) => crate::folders::location_in(self, key, places).filter(|d| d.is_dir()),
      // An app update can move the data container. Local projects have no
      // origin whose next fetch would refresh the absolute checkout path.
      Place::Project(repo) if crate::clones::keeps_clones() => {
        let dir = crate::clones::dir(&self.data, repo);
        dir.join(".git").is_dir().then_some(dir)
      }
      _ => place.dir_at(
        self.state().node.as_str(),
        &mut self.checkouts.lock().expect("checkouts lock"),
        places,
        at,
      ),
    }
  }

  /// A thread's recorded working directory and the node that recorded it
  /// (`cwd_node`, defaulting to the record's own `node` for older records).
  pub(crate) fn thread_cwd(&self, thread: &RecordId) -> Option<(String, String)> {
    let index = self.state().index.lock().expect("index lock");
    let r = index.record(thread).ok().flatten()?;
    let cwd = r
      .fields
      .get("cwd")
      .and_then(serde_json::Value::as_str)?
      .to_owned();
    let node = r
      .fields
      .get("cwd_node")
      .and_then(serde_json::Value::as_str)
      .unwrap_or(r.node.as_str())
      .to_owned();
    Some((cwd, node))
  }

  /// A thread's recorded working directory when it was recorded on this node.
  pub(crate) fn thread_local_cwd(&self, thread: &RecordId) -> Option<PathBuf> {
    let me = self.state().node.as_str();
    let (cwd, node) = self.thread_cwd(thread)?;
    (node == me).then(|| PathBuf::from(cwd))
  }

  /// If a project thread recorded a `cwd` that could not be used here (gone,
  /// belongs to another project / not a known checkout of this project on this
  /// node, or recorded on another node), a note telling the thread so and
  /// naming the checkout it fell back to.
  fn cwd_fallback_note(
    &self,
    repo: &RepoId,
    resolved: &Path,
    thread: Option<&RecordId>,
  ) -> Option<String> {
    if crate::clones::keeps_clones() {
      return None;
    }
    let (recorded, cwd_node) = self.thread_cwd(thread?)?;
    let me = self.state().node.as_str();
    if cwd_node != me {
      return Some(format!(
        "Note: this thread's earlier directory ({recorded}) was recorded on node {cwd_node}, not \
         {me}, so it could not be used here; fell back to {}.\n",
        resolved.display()
      ));
    }
    let path = Path::new(&recorded);
    if !path.is_dir() {
      return Some(format!(
        "Note: this thread's earlier directory ({recorded}) is gone on {me}, so it could not be \
         used here; fell back to {}.\n",
        resolved.display()
      ));
    }
    let places = self.places();
    let known = self
      .checkouts
      .lock()
      .expect("checkouts lock")
      .at(repo, path, &places.projects);
    if known.is_some() {
      return None;
    }
    let why = match place::Checkout::of(path) {
      Some(co) if !place::holds(&co, repo, &places.projects) => "belongs to another project",
      _ => "is not a known checkout of this project on this node",
    };
    Some(format!(
      "Note: this thread's earlier directory ({recorded}) {why}, so it could not be used here; \
       fell back to {}.\n",
      resolved.display()
    ))
  }

  /// `stitch project rebind` in the checkout `cwd` is in: the user's say
  /// that it is the repository of a project re-created from a new first
  /// commit at the same origin (design §2.3), so that project follows it
  /// (`reroot`). Never done by itself: identity is not merged by path or
  /// origin. `project` names it (its name or ID) when several could be.
  pub(crate) fn rebind(&self, cwd: &str, project: Option<&str>) -> Result<String> {
    let co = place::Checkout::of(Path::new(cwd))
      .ok_or_else(|| Error::Config(format!("{cwd} is not in a git checkout with commits")))?;
    let remote = co.remote.clone().ok_or_else(|| {
      Error::Config(
        "a re-created repository is known by its origin: this checkout has no `origin`".into(),
      )
    })?;
    let places = self.places();
    let projects = &places.projects;
    let here = place::project_of(&co, projects);
    let show = |p: &place::Project| format!("{} ({})", p.name, p.repo);
    let same: Vec<&place::Project> = projects
      .iter()
      .filter(|p| !p.split && p.remote.as_deref() == Some(remote.as_str()) && p.root != co.root)
      .collect();
    if let Some(p) = same.iter().find(|p| p.reroots.contains(&co.root)) {
      self.saw_checkout(&p.repo, &co.top);
      return Ok(format!("{} already follows this checkout", show(p)));
    }
    if same.is_empty() {
      return Err(Error::Config(format!(
        "no project listed with origin {remote} has another first commit: nothing to rebind          (this checkout is {here})"
      )));
    }
    let list = |ps: &[&place::Project]| ps.iter().map(|p| show(p)).collect::<Vec<_>>().join(", ");
    let chosen: Vec<&place::Project> = match project {
      Some(n) => same
        .iter()
        .copied()
        .filter(|p| p.name == n || p.repo.as_str() == n)
        .collect(),
      None => same.clone(),
    };
    let p = match chosen.as_slice() {
      [p] => *p,
      [] => {
        return Err(Error::Config(format!(
          "no project named {} has origin {remote}: it is one of {}",
          project.unwrap_or_default(),
          list(&same)
        )));
      }
      _ => {
        return Err(Error::Config(format!(
          "several projects have origin {remote}: {}; name one with --project",
          list(&chosen)
        )));
      }
    };
    if !place::recreates(&co, &p.repo, projects) {
      return Err(Error::Config(format!(
        "{} was listed after the project of this checkout's first commit ({here}): a project \
         follows its repository only forward, to a newer history",
        show(p)
      )));
    }
    self.reroot(&p.repo, &co)?;
    Ok(format!(
      "{} follows this checkout now: its threads find it, new threads here belong to it",
      show(p)
    ))
  }

  /// Has project `repo` follow its repository, re-created from a new first
  /// commit at the same origin, to checkout `co` (`place::recreates`, the
  /// user's `rebind`): a `project` record with `reroot` and no `root`
  /// (which builds before it skip), and the checkout noted.
  pub(crate) fn reroot(&self, repo: &RepoId, co: &place::Checkout) -> Result<()> {
    let state = self.state();
    let places = self.places();
    let label = Place::Project(repo.clone()).label(state.node.as_str(), &places);
    let short: String = co.root.chars().take(12).collect();
    let home = state
      .home()
      .ok_or_else(|| Error::Config("no home workspace here".into()))?;
    let mut draft = stitch_records::Draft::new(
      stitch_records::kinds::PROJECT,
      stitch_records::Author::node(state.node.clone()),
    )?
    .body(format!("# {label} re-created\n"))
    .field("repo", repo.as_str())?
    .field("reroot", co.root.as_str())?;
    if let Some(r) = &co.remote {
      draft = draft.field("remote", r.as_str())?;
    }
    home.publish(&state.node, draft)?;
    state.index.lock().expect("index lock").refresh(&home)?;
    eprintln!(
      "project {label}: its repository was re-created from a new root ({short}): following it to {}",
      co.top.display()
    );
    self.saw_checkout(repo, &co.top);
    Ok(())
  }

  /// Where a thread's shell sessions start, the client being in `cwd`: a
  /// global `thread` with no directory of the client's has its working
  /// folder (`thread_folder`), made here the first time.
  pub(crate) fn start_dir(
    &self,
    place: &Place,
    cwd: Option<&Path>,
    thread: Option<&RecordId>,
  ) -> Option<PathBuf> {
    let start = match place {
      Place::Project(repo) => {
        let places = self.places();
        let caller_co = cwd.and_then(|c| {
          self
            .checkouts
            .lock()
            .expect("checkouts lock")
            .at(repo, c, &places.projects)
        });
        if let Some(co) = caller_co {
          place::start_dir(Some(co), cwd)
        } else {
          let recorded = thread.and_then(|t| self.thread_local_cwd(t));
          let mut checkouts = self.checkouts.lock().expect("checkouts lock");
          let recorded_co = recorded
            .as_deref()
            .and_then(|c| checkouts.at(repo, c, &places.projects));
          match recorded_co {
            Some(co) => place::start_dir(Some(co), recorded.as_deref()),
            None => {
              let fallback_cwd = crate::clones::keeps_clones().then_some(cwd).flatten();
              place::start_dir(checkouts.of(repo, &places.projects), fallback_cwd)
            }
          }
        }
      }
      _ => {
        let recorded = cwd
          .is_none()
          .then(|| thread.and_then(|t| self.thread_local_cwd(t)))
          .flatten();
        let eff = cwd.or(recorded.as_deref());
        place::start_dir(self.place_dir(place), eff)
      }
    };
    let Some(thread) = thread.filter(|_| place == &Place::Global) else {
      return start;
    };
    // On a phone the home directory is the app's container, which cannot
    // be written: never a start, even named (a spawn's `~`).
    let container = |d: &Path| {
      !stitch_shell::CAN_SPAWN
        && std::env::var_os("HOME").is_some_and(|h| {
          let h = PathBuf::from(h);
          d == h || std::fs::canonicalize(&h).is_ok_and(|h| d == h)
        })
    };
    if start
      .as_deref()
      .is_some_and(|d| d.is_dir() && !container(d))
    {
      return start;
    }
    let folder = self.thread_folder(thread);
    match std::fs::create_dir_all(&folder) {
      Ok(()) => Some(folder),
      Err(e) => {
        eprintln!(
          "thread {thread}: no working folder {}: {e}",
          folder.display()
        );
        start
      }
    }
  }

  /// The working folder of a thread with no place (design §2.17), in the
  /// data directory: the thread's conversation's, so its forks and
  /// compactions, which read it, have it too.
  pub(crate) fn thread_folder(&self, thread: &RecordId) -> PathBuf {
    self
      .data
      .join(THREAD_FOLDERS)
      .join(crate::fork::origin(self, thread).as_str())
  }

  /// Where a loop with no directory known starts: the home directory, but
  /// on a phone, whose home is the app's container, which cannot be
  /// written, a working folder shared by such loops.
  fn fallback_dir(&self) -> Option<PathBuf> {
    if stitch_shell::CAN_SPAWN {
      return std::env::var_os("HOME").map(PathBuf::from);
    }
    let dir = self.data.join(THREAD_FOLDERS).join("_");
    std::fs::create_dir_all(&dir).ok().map(|()| dir)
  }

  /// The latest thread of a place, else the latest global one.
  pub(crate) fn last_thread(&self, here: &Place) -> Result<Option<RecordId>> {
    let state = self.state();
    let home = state.home().map(|h| h.repo().clone());
    let threads = state.index.lock().expect("index lock").listed_threads()?;
    Ok(
      place::ordered(threads, home.as_ref(), here, false, &self.places())
        .into_iter()
        .next()
        .map(|(r, ..)| r.id),
    )
  }
}

/// Takes the data directory's lock and writes this process's ID into it,
/// or says which process holds it.
/// `stitch mode` (and `stitch yolo`): the approval mode, changed to `to`
/// (`ask`, `auto`, `yolo`; design §2.28) when given. A thread's shell asks
/// the user first; nothing else of the node's may change it.
/// In a place whose settings set their own mode (`cwd`'s), the lines say
/// that mode first, then the node's.
async fn set_mode(
  s: &Arc<Shared>,
  caller: &crate::peer::Caller,
  to: Option<&str>,
  cwd: Option<&str>,
) -> Result<Reply> {
  if let Some(to) = to {
    let stored = match to.trim() {
      "ask" | "default" => None,
      "auto" => Some(crate::rules::AUTO),
      "yolo" | "allow" => Some("allow"),
      other => {
        return Err(Error::Config(format!("mode `{other}`: ask, auto or yolo")));
      }
    };
    match caller {
      crate::peer::Caller::User => {}
      crate::peer::Caller::Thread(t) => {
        crate::hazard::ask_user(
          s,
          t,
          &format!("stitch mode {to}: the approval mode of every thread here"),
        )
        .await?;
      }
      crate::peer::Caller::Node => {
        return Err(Error::Config(
          "the approval mode is the user's to set: from their terminal or app".into(),
        ));
      }
    }
    s.set_approval(stored)?;
  }
  let node = s.approval();
  let place = s.place_of_dir(cwd).0;
  let own = match &place {
    Place::Global => None,
    p => s.place_files(p).settings.approval,
  };
  Ok(Reply::Lines(match own {
    None => vec![mode_line(&node)],
    Some(a) => {
      let here = a.effective(&node, &approval_mode(None));
      let line = mode_line(&here);
      // Without its hint: `stitch mode` changes the node's, not this.
      let line = match line.rfind(" (stitch mode") {
        Some(i) if line.ends_with(')') => line[..i].to_owned(),
        _ => line,
      };
      let file = s.place_dir(&place).map_or_else(
        || ".stitch/settings.toml".to_owned(),
        |d| d.join(".stitch/settings.toml").display().to_string(),
      );
      vec![
        line,
        format!(
          "this place sets it (approval = \"{}\" in {file}), over the node's mode",
          a.as_str()
        ),
        format!("the node's mode, elsewhere: {}", mode_line(&node)),
      ]
    }
  }))
}

/// What the approval mode is, in a line.
pub(crate) fn mode_line(mode: &str) -> String {
  match mode {
    "allow" => {
      "yolo: every command runs without asking, unjudged (stitch mode ask|auto)".to_owned()
    }
    crate::rules::AUTO => "auto: commands run without asking unless the hazard guard judges they \
      could do severe damage that cannot be undone (then they ask); without its verdict they \
      do not run (stitch mode ask|yolo)"
      .to_owned(),
    "off" => "the shell is off ([shell] approval = \"off\")".to_owned(),
    "sandbox" => {
      "ask: commands run in a sandbox; what reaches beyond it asks first (stitch mode auto|yolo)"
        .to_owned()
    }
    _ => "ask: commands outside the allowed set ask first (stitch mode auto|yolo)".to_owned(),
  }
}

/// The shell's approval mode, `configured` or not: `sandbox` by default
/// where shells can be sandboxed, `ask` elsewhere, and `ask` for a
/// `sandbox` this machine cannot give (said once in the log).
fn approval_mode(configured: Option<String>) -> String {
  let sandbox = crate::tools::sandbox_available();
  match configured {
    Some(mode) if mode == "sandbox" && !sandbox => "ask".into(),
    Some(mode) => mode,
    None if sandbox => "sandbox".into(),
    None => "ask".into(),
  }
}

fn lock(data: &Path) -> Result<std::fs::File> {
  let mut f = probe(data)?;
  let path = data.join("node.lock");
  f.set_len(0).map_err(Error::io(path.display()))?;
  f.rewind().map_err(Error::io(path.display()))?;
  write!(f, "{}", std::process::id()).map_err(Error::io(path.display()))?;
  f.flush().map_err(Error::io(path.display()))?;
  Ok(f)
}

/// Takes the lock without writing anything; it is released on drop.
fn probe(data: &Path) -> Result<std::fs::File> {
  let path = data.join("node.lock");
  let mut f = std::fs::OpenOptions::new()
    .read(true)
    .write(true)
    .create(true)
    .truncate(false)
    .open(&path)
    .map_err(Error::io(path.display()))?;
  match f.try_lock() {
    Ok(()) => Ok(f),
    Err(std::fs::TryLockError::WouldBlock) => {
      let mut pid = String::new();
      let _ = f.read_to_string(&mut pid);
      Err(Error::AlreadyRunning(pid.trim().to_owned()))
    }
    Err(std::fs::TryLockError::Error(e)) => Err(Error::io(path.display())(e)),
  }
}

/// What the node holding the data directory's lock wrote in it (its
/// pid), if one holds it. Only reads: the lock file is opened read-only
/// and never created, so a caller that may not write the data directory
/// (a sandboxed shell: `stitch node builds` in a fixer's) still sees the
/// node; a lock file that is not there means no node.
pub(crate) fn holder(data: &Path) -> Option<String> {
  let mut f = std::fs::File::open(data.join("node.lock")).ok()?;
  match f.try_lock() {
    // Free: no node. Dropping the file releases the lock at once, but
    // for a process forked meanwhile, until it executes: a start right
    // then waits it out (`LOCK_SETTLE`).
    Ok(()) => None,
    Err(std::fs::TryLockError::WouldBlock) => {
      let mut pid = String::new();
      let _ = f.read_to_string(&mut pid);
      Some(pid.trim().to_owned())
    }
    Err(std::fs::TryLockError::Error(_)) => None,
  }
}

/// Whether a node holds the data directory's lock.
pub fn running(data: &Path) -> bool {
  holder(data).is_some()
}

/// The process ID of the node holding the lock, if one does.
pub fn node_pid(data: &Path) -> Option<u32> {
  holder(data)?.parse().ok()
}

/// Raises the process's soft limit on open files to its hard limit (at
/// most 10,240, macOS's `OPEN_MAX`), once. macOS starts programs with 256:
/// a node's shells, peers, MCP servers, SQLite and the browser go past it,
/// as do the tests' nodes running side by side ("Too many open files").
#[allow(unsafe_code)]
fn raise_open_files() {
  #[cfg(unix)]
  {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
      // SAFETY: getrlimit and setrlimit read and write the struct given.
      unsafe {
        let mut lim: libc::rlimit = std::mem::zeroed();
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) != 0 {
          return;
        }
        let want = lim.rlim_max.min(10_240);
        if lim.rlim_cur < want {
          lim.rlim_cur = want;
          libc::setrlimit(libc::RLIMIT_NOFILE, &lim);
        }
      }
    });
  }
}

/// Deterministic tag identifying this node's Linux systemd shell scopes
/// (`stitch-sh-<tag>-*.scope`), derived from its canonical data directory so
/// multiple nodes on one machine never touch each other's scopes.
pub(crate) fn scope_tag(data: &Path) -> String {
  let canon = std::fs::canonicalize(data).unwrap_or_else(|_| data.to_path_buf());
  let hash = blake3::hash(canon.as_os_str().as_encoded_bytes());
  hash.to_hex()[..12].to_owned()
}

/// Starts the node for `data` and returns once it serves its socket.
pub async fn start(data: &Path) -> Result<NodeHandle> {
  std::fs::create_dir_all(data).map_err(Error::io(data.display()))?;
  let lock = lock_settled(data, LOCK_SETTLE).await?;
  start_inner(data, NodeLock(lock), None).await
}

/// How long `start` lets a busy lock come free before it says another
/// node runs. The lock is an `flock` on an open file, and a process forked
/// anywhere in this one (a shell, a server, a build) holds a copy of it
/// until it executes its program: a node started in the process where
/// another just stopped (the tests' restarts) found it held for that
/// moment now and then (CI on 2026-11-04: `AlreadyRunning` with the
/// process's own pid, no holder left to see a moment later).
const LOCK_SETTLE: Duration = Duration::from_secs(1);

/// `lock`, trying again while the lock is held, for at most `settle`.
async fn lock_settled(data: &Path, settle: Duration) -> Result<std::fs::File> {
  let start = std::time::Instant::now();
  loop {
    match lock(data) {
      Err(Error::AlreadyRunning(_)) if start.elapsed() < settle => {
        tokio::time::sleep(Duration::from_millis(20)).await;
      }
      r => return r,
    }
  }
}

/// The data directory's lock, taken for a node about to start: held from
/// before the node's own start (its process checks and keeps its build
/// first), so no client starts another meanwhile.
pub struct NodeLock(std::fs::File);

/// Takes the lock, waiting while another node holds it (at most
/// `timeout`; `None`: as long as it takes).
pub fn lock_wait(data: &Path, timeout: Option<Duration>) -> Result<NodeLock> {
  std::fs::create_dir_all(data).map_err(Error::io(data.display()))?;
  let start = std::time::Instant::now();
  loop {
    match lock(data) {
      Ok(f) => return Ok(NodeLock(f)),
      Err(Error::AlreadyRunning(pid)) if timeout.is_none_or(|t| start.elapsed() < t) => {
        let _ = pid;
        std::thread::sleep(Duration::from_millis(200));
      }
      Err(e) => return Err(e),
    }
  }
}

/// `start`, with the lock already taken (`lock_wait`).
pub async fn start_locked(data: &Path, lock: NodeLock) -> Result<NodeHandle> {
  start_inner(data, lock, None).await
}

/// Starts an embedded node (`crate::embedded::start`, which set up `data`).
pub(crate) async fn start_embedded(
  data: &Path,
  embedding: Arc<crate::embedded::Embedding>,
) -> Result<NodeHandle> {
  let lock = lock_settled(data, LOCK_SETTLE).await?;
  start_inner(data, NodeLock(lock), Some(embedding)).await
}

/// Starts a node: the user's own (`embedded` none), with all it runs, or
/// an embedded one (`crate::embedded`), with only its threads and the
/// services its options name: no socket, endpoint, peers, apps' server,
/// signal handler nor process-wide setting.
async fn start_inner(
  data: &Path,
  NodeLock(lock): NodeLock,
  embedded: Option<Arc<crate::embedded::Embedding>>,
) -> Result<NodeHandle> {
  let personal = embedded.is_none();
  let embedded_services = embedded.as_ref().map(|e| e.services);
  let tag = scope_tag(data);
  let scopes_marker = data.join("scopes-used");
  if personal {
    let _ = crate::selfimprove::NODE_STARTED.set(std::time::Instant::now());
    raise_open_files();
    if stitch_shell::CAN_SPAWN && (scopes_marker.exists() || stitch_shell::has_active_scope(&tag)) {
      let cleanup_tag = tag.clone();
      let cleaned = tokio::task::spawn_blocking(move || stitch_shell::cleanup_scopes(&cleanup_tag))
        .await
        .unwrap_or(0);
      if cleaned > 0 {
        eprintln!("shells: cleaned up {cleaned} leftover scope(s) from a previous run");
      }
    }
  }
  let socket = if cfg!(mobile) || !personal {
    None
  } else {
    Some(socket_path(data)?)
  };
  let config = Config::load(data)?;
  let node = config.node_name()?;

  let mut index = Index::open(&data.join("index.sqlite"))?;
  let mut roots = BTreeMap::new();
  let mut dirs: Vec<PathBuf> = index.roots()?.into_values().map(PathBuf::from).collect();
  // No home workspace where the index has it, but one where `setup` puts
  // it: the data directory moved (an iOS app's container does when the app
  // is updated). Indexing it again records where it is now.
  let home_opens = dirs
    .iter()
    .any(|d| RecordRoot::open(d).is_ok_and(|r| r.config().role == Role::Home));
  if !home_opens {
    dirs.push(crate::setup::default_home(data));
  }
  for dir in dirs {
    if let Ok(root) = RecordRoot::open(&dir) {
      // Turns cut short when the node last stopped: their steps, sealed.
      // A failure (the disk still full) leaves them for a later seal: it
      // never stops the start.
      match root.seal_all() {
        Ok(0) => {}
        Ok(sealed) => eprintln!("{}: {sealed} turn(s) left open sealed", root.repo()),
        Err(e) => eprintln!("{}: open turns not sealed: {e}", root.repo()),
      }
      index.refresh(&root)?;
      roots.insert(root.repo().clone(), root);
    }
  }
  // Segments one per turn: a root from before, migrated once (design §2.5).
  let referenced: std::collections::HashSet<String> = index
    .records(None)?
    .iter()
    .filter_map(|r| {
      r.fields
        .get("continues_at")
        .and_then(serde_json::Value::as_str)
    })
    .map(str::to_owned)
    .collect();
  for root in roots.values() {
    if let Some(m) = crate::migrate::migrate(
      &mut index,
      root,
      &referenced,
      &data.join("migrated-segments"),
    )? {
      eprintln!(
        "{}: segments one per turn: {} threads, {} segments now {} (the files before are in {}){}",
        root.repo(),
        m.threads,
        m.before,
        m.after,
        data.join("migrated-segments").display(),
        if m.kept.is_empty() {
          String::new()
        } else {
          format!("; left as they were: {}", m.kept.join(", "))
        }
      );
    }
  }
  let peers_path = data.join("peers.toml");
  let policy = Policy {
    blobs: match config.blobs.as_deref() {
      Some("lazy") => BlobPolicy::Lazy,
      _ => BlobPolicy::All,
    },
  };
  // An embedded node has no peers, and keeps no list of them.
  let peers = if personal {
    Peers::load(&peers_path)?
  } else {
    Peers::default()
  };
  let transfers_dir = data.join("transfers");
  let _ = std::fs::remove_dir_all(&transfers_dir);
  let transfer_blobs = BlobStore::open_private(&transfers_dir)?;
  let mut state = NodeState::new(
    node,
    roots,
    index,
    BlobStore::open(&data.join("blobs"))?,
    peers,
    personal.then_some(peers_path),
    policy,
  )
  .with_projects(data.join("projects"));
  state.set_transfer_blobs(transfer_blobs.clone());
  if personal {
    // Peer identity v2 only once a fleet is pinned there (design §2.6).
    state = state.with_identity(&data.join("identity"))?;
  }
  // A peer's sync that brought records: answers, cancellations,
  // assignments and memory for this node.
  let (synced, mut arrived) = mpsc::unbounded_channel::<()>();
  let arrivals = synced.clone();
  // What the migration seed tells the user (design §2.6, *Zero-touch
  // migration*): each device it admits, and the end.
  let (migrated, told) = mpsc::unbounded_channel::<crate::fleet_migrate::Told>();
  state.observer = Some(Box::new(move |e| match e {
    stitch_net::Event::Session { result: Ok(r), .. } if !r.received.is_empty() => {
      let _ = synced.send(());
    }
    stitch_net::Event::Migrated {
      name,
      node,
      fingerprint,
      remaining,
    } => {
      let _ = migrated.send(crate::fleet_migrate::Told::Migrated {
        name: name.clone(),
        node: node.clone(),
        fingerprint: fingerprint.clone(),
        remaining: remaining.clone(),
      });
    }
    stitch_net::Event::MigrationComplete { peers } => {
      let _ = migrated.send(crate::fleet_migrate::Told::Complete(peers.clone()));
    }
    _ => {}
  }));
  // What comes into the repositories, pushed to the other nodes
  // (`push_changes`).
  let (changed, changes) = mpsc::unbounded_channel::<stitch_store::Change>();
  state
    .index
    .lock()
    .expect("index lock")
    .changes()
    .subscribe(move |c| {
      let _ = changed.send(c.clone());
    });
  state.hold_projects()?;
  let state = Arc::new(state);
  // An embedded node has no key, no endpoint and no link: it binds nothing.
  let (net, endpoint_id) = if personal {
    let discovery = match config.discovery.as_deref() {
      Some("local") => Discovery::Local,
      _ => Discovery::N0,
    };
    let key = load_or_create_key(&data.join("node.key"))?;
    let endpoint = bind(key, discovery, config.port).await?;
    let endpoint_id = endpoint.id().to_string();
    let own_endpoint = endpoint.id();
    let net = Net::spawn(endpoint, state.clone());
    // Peer identity v2: a pinned node says where to dial it (its route,
    // signed by its bundle), once per new endpoint.
    {
      let st = net.state().clone();
      tokio::task::spawn_blocking(move || {
        if let Err(e) = st.ensure_route(own_endpoint) {
          eprintln!("identity: publishing this node's route: {e}");
        }
      });
    }
    (Some(net), endpoint_id)
  } else {
    (None, String::new())
  };

  let listener = match &socket {
    Some(socket) => {
      let _ = std::fs::remove_file(socket);
      let listener = UnixListener::bind(socket).map_err(Error::io(socket.display()))?;
      #[cfg(unix)]
      {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600))
          .map_err(Error::io(socket.display()))?;
      }
      Some(listener)
    }
    None => None,
  };
  let (shutdown, mut stopped) = watch::channel(false);
  // SIGTERM (`stitch node stop` when the socket cannot be used, launchd,
  // systemd) stops the node as cleanly as a Stop request. An embedded
  // node leaves the process's signals to its application.
  #[cfg(unix)]
  if personal {
    let stop = shutdown.clone();
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
      .map_err(Error::io("SIGTERM handler"))?;
    tokio::spawn(async move {
      if term.recv().await.is_some() {
        let _ = stop.send(true);
      }
    });
  }
  let web = Arc::new(crate::web::Web::new(
    data,
    config.browser.clone().unwrap_or_default(),
    config.search.clone().unwrap_or_default(),
  ));
  let browsers = crate::browser::Browsers::new(data, config.browser.clone().unwrap_or_default());
  let desktop = crate::desktop::DesktopEngine::new(config.desktop.clone().unwrap_or_default());
  let phones = crate::phone::Phones::new(config.phone.clone().unwrap_or_default(), data);
  let memory = Arc::new(crate::memory::Memory::new(
    data,
    &config.memory.clone().unwrap_or_default(),
  ));
  // An embedded node has no shell: no sandbox probed for one.
  let approval = if personal {
    approval_mode(config.shell.as_ref().and_then(|s| s.approval.clone()))
  } else {
    "off".to_owned()
  };
  let grants = config
    .shell
    .as_ref()
    .map(|s| {
      s.places
        .iter()
        .map(|(k, v)| (k.clone(), v.allow.clone()))
        .collect()
    })
    .unwrap_or_default();
  let mcp_grants = config
    .mcp
    .as_ref()
    .map(|m| {
      m.places
        .iter()
        .map(|(k, v)| (k.clone(), v.allow.clone()))
        .collect()
    })
    .unwrap_or_default();
  let otter_grants = config
    .otter
    .as_ref()
    .map(|s| {
      s.places
        .iter()
        .map(|(k, v)| (k.clone(), v.allow.clone()))
        .collect()
    })
    .unwrap_or_default();
  let vault = Arc::new(crate::secrets::Vault::default());
  {
    let index = state.index.lock().expect("index lock");
    vault.reload(data, &config, Some(&index));
  }
  let shared = Arc::new(Shared {
    spaces: Arc::default(),
    data: data.to_owned(),
    config,
    net,
    node_state: state,
    embedded,
    shutdown: shutdown.clone(),
    shells: Arc::new(Shells::with_scope_tag(tag, scopes_marker)),
    detached: Default::default(),
    checkouts: Mutex::new(place::Checkouts::load(data)),
    web,
    browsers,
    desktop,
    phones: Arc::new(phones),
    activated: Default::default(),
    memory,
    mcp: crate::mcp::Mcp::with_vault(data, vault.clone()),
    scripts: Default::default(),
    publishing: tokio::sync::Mutex::new(()),
    expiry_gate: Mutex::new(()),
    mode_gate: Mutex::new(()),
    arrivals,
    expire_backoff_until: Mutex::new(None),
    models: Default::default(),
    windows: Default::default(),
    approval: Mutex::new(approval),
    grants: Mutex::new(grants),
    mcp_grants: Mutex::new(mcp_grants),
    otter_grants: Mutex::new(otter_grants),
    chats: AtomicUsize::new(0),
    remote_calls: AtomicUsize::new(0),
    upgrading: AtomicBool::new(false),
    pending: Mutex::new(None),
    pending_since: Mutex::new(None),
    restart_notice: Mutex::new(None),
    held_until: Mutex::new(None),
    cut: Mutex::new(None),
    shells_hold: Mutex::new(None),
    restart: Mutex::new(None),
    folder_sync: Default::default(),
    transfer_blobs,
    transfer_staged: Default::default(),
    transfer_partials: Default::default(),
    transfer_allowed: Default::default(),
    clones: Default::default(),
    pusher: Default::default(),
    #[cfg(not(any(target_os = "ios", target_os = "visionos")))]
    toasts: Default::default(),
    apps: Default::default(),
    schedules: Default::default(),
    events: Default::default(),
    storage_busy: Default::default(),
    loose_ends: Default::default(),
    decide: Default::default(),
    digests: Default::default(),
    rooms: Default::default(),
    held_programs: Default::default(),
    list_reads: tokio::sync::Semaphore::new(LIST_READS),
    notices: Default::default(),
    rings: Default::default(),
    vault,
    gmail: Arc::new(crate::gmail::GmailStore::default()),
    ssh: Default::default(),
    after_sync: Default::default(),
    live: Default::default(),
    remote_working: Default::default(),
  });
  let _ = shared.detached.since.set(jiff::Timestamp::now());
  // The spaces' own endpoint, when there are any: beside the node's start,
  // which it does not hold up.
  if personal {
    crate::spaces::start(&shared);
  }
  // Apps in a browser on this machine; a node that cannot have its port
  // runs on without. None on an embedded node.
  #[cfg(not(mobile))]
  if personal {
    let port = shared
      .config
      .apps
      .as_ref()
      .and_then(|a| a.port)
      .unwrap_or(crate::apps::http::PORT);
    let remote_host = shared
      .config
      .apps
      .as_ref()
      .and_then(|a| a.remote_host.clone());
    match crate::apps::http::start(&shared, port, remote_host, shutdown.subscribe()).await {
      Ok(Some(d)) => {
        let _ = shared.apps.desktop.set(d);
      }
      Ok(None) => {}
      Err(e) => eprintln!("{e}"),
    }
  }
  if personal {
    // A dashboard pinned from an older built-in moves to this one's.
    match crate::apps::live::upgrade_dashboard(&shared) {
      Ok(true) => crate::apps::sync_home(&shared),
      Ok(false) => {}
      Err(e) => eprintln!("apps: the dashboard not moved to this version: {e}"),
    }
    // The web client (design §2.24) is pinned, or moved to this build's.
    match crate::apps::live::ensure_client(&shared) {
      Ok(true) => crate::apps::sync_home(&shared),
      Ok(false) => {}
      Err(e) => eprintln!("apps: the web client not pinned: {e}"),
    }
  }
  // A background job tells its thread when it ends; a person's typing is
  // woven into a running loop only.
  let weak = Arc::downgrade(&shared);
  shared
    .shells
    .set_notifier(Arc::new(move |thread: RecordId, text: String| {
      if let Some(s) = weak.upgrade() {
        // A job's last lines: no secret in them (design §2.19).
        let text = s.vault.redact(&text);
        crate::detached::notify(&s, &thread, text, Vec::new());
      }
    }));
  let weak = Arc::downgrade(&shared);
  shared.shells.set_weaver(Arc::new(
    move |thread: RecordId, text: String, untold: chat::Untold| {
      weak.upgrade().is_some_and(|s| {
        let text = s.vault.redact(&text);
        crate::detached::weave(&s, &thread, text, untold)
      })
    },
  ));
  let weak = Arc::downgrade(&shared);
  shared.shells.set_acting(Box::new(move |thread| {
    if let Some(s) = weak.upgrade() {
      chat::call_ran_something(&s.state().index, thread);
    }
  }));
  let weak = Arc::downgrade(&shared);
  shared.state().set_answerer(Box::new(move |peer, question| {
    let s = weak.clone();
    Box::pin(async move {
      match s.upgrade() {
        Some(s) => answer(&s, &peer, &question).await,
        None => {
          postcard::to_stdvec(&Reply::Error("the node is stopping".into())).unwrap_or_default()
        }
      }
    })
  }));
  let weak_screen = Arc::downgrade(&shared);
  shared
    .state()
    .set_screen_handler(Box::new(move |_peer, stream| {
      let s = weak_screen.clone();
      Box::pin(async move {
        if let Some(s) = s.upgrade() {
          let node_name = s.state().node.to_string();
          s.desktop.clone().serve_remote(node_name, stream).await;
        }
      })
    }));
  // App services (design §2.10): a peer's tunnel to a service of an app,
  // checked against the grant here, connected on this node's loopback.
  if personal {
    crate::apps::lifecycle::resume(&shared);
  }
  let weak_svc = Arc::downgrade(&shared);
  shared.state().set_svc_handler(Box::new(move |_peer, open| {
    let s = weak_svc.clone();
    Box::pin(async move {
      match s.upgrade() {
        Some(s) => crate::apps::services::connect_here(&s, &open).await,
        None => Err((
          stitch_net::SvcRefusal::Unavailable,
          "the node is stopping".to_owned(),
        )),
      }
    })
  }));
  // Memory folds what the records hold, then sleeps once a day fleet-wide.
  if shared.memory.available() {
    let s = shared.clone();
    let mut stop = shutdown.subscribe();
    tokio::spawn(async move {
      let mut tick = tokio::time::interval(Duration::from_secs(3600));
      loop {
        tokio::select! {
          _ = tick.tick() => {
            let (m, st) = (s.memory.clone(), s.state().clone());
            let _ = tokio::task::spawn_blocking(move || m.refresh(&st)).await;
            sleep_memory(&s).await;
          }
          _ = stop.changed() => break,
        }
      }
    });
  }
  // App containers an earlier run of this node left (conmon keeps them
  // past a crash): removed, this node's only (design §2.23).
  #[cfg(target_os = "linux")]
  if personal {
    let s = shared.clone();
    tokio::spawn(async move {
      let n = crate::apps::containers::storage::clean_at_start(&s).await;
      if n > 0 {
        eprintln!("app containers: {n} left by an earlier run removed");
      }
    });
  }
  // Detached threads this node started and that had not ended resume;
  // assignments for it start.
  {
    let s = shared.clone();
    tokio::spawn(async move {
      crate::detached::resume_all(&s).await;
      // The turns that waited behind a loop as the last run stopped.
      crate::detached::start_kept(&s).await;
      // From here a teammate's message that waits may start one.
      s.spaces.resumed();
      // Threads whose shells the last stop cut are told.
      tell_cut_shells(&s);
      // Questions an earlier run left open that no resumed thread takes up.
      let n = crate::detached::sweep(&s);
      if n > 0 {
        eprintln!("approvals: {n} left open by an earlier run withdrawn");
      }
      crate::weave::claim_all(&s).await;
      crate::remote::claim_calls(&s);
      crate::weave::deliver(&s);
    });
  }
  {
    let s = shared.clone();
    let mut stop = shutdown.subscribe();
    tokio::spawn(async move {
      tokio::select! {
        _ = stop.changed() => (),
        _ = crate::availability::monitor(&s) => (),
      }
    });
  }
  // Questions whose asking ended without withdrawing them, now and then.
  {
    let s = shared.clone();
    let mut stop = shutdown.subscribe();
    tokio::spawn(async move {
      let mut tick = tokio::time::interval(Duration::from_secs(60));
      tick.tick().await;
      loop {
        tokio::select! {
          _ = tick.tick() => {
            let n = crate::detached::sweep(&s);
            if n > 0 {
              eprintln!("approvals: {n} nothing asked any more withdrawn");
            }
            let expired = crate::delete::expire(&s).await;
            if expired > 0 {
              eprintln!("ephemeral: {expired} expired conversation(s) deleted");
            }
            crate::transfer::sweep_stale(&s).await;
          }
          _ = stop.changed() => break,
        }
      }
    });
  }
  // Deletions that arrived while it was stopped, carried out. (Expiry never
  // runs at startup: a stale node waits for the 60 s tick and a fresh peer
  // sync first, design §2.5.)
  {
    let s = shared.clone();
    tokio::spawn(async move {
      crate::delete::honour(&s).await;
    });
  }
  // The schedules pinned here fire as they come due (design §2.3); on an
  // embedded node, when its options name them.
  if embedded_services.is_none_or(|e| e.schedules) {
    tokio::spawn(crate::schedules::run(shared.clone(), shutdown.subscribe()));
    tokio::spawn(crate::selfimprove::disk::run(
      shared.clone(),
      shutdown.subscribe(),
    ));
  }
  // What a node of the user's fleet runs besides: none of it on an
  // embedded node, which has no peers, no apps and no user to tell.
  if personal {
    #[cfg(all(unix, not(any(target_os = "ios", target_os = "visionos"))))]
    tokio::spawn(crate::light::run(
      shared.data.clone(),
      shared.state().node.to_string(),
      Arc::downgrade(&shared),
      shutdown.subscribe(),
    ));
    // Loose ends: the free gate hourly, a model only on what it lets
    // through (design §2.10).
    tokio::spawn(crate::loose::run(shared.clone(), shutdown.subscribe()));
    // Digests' backfill: what has none or a stale one, a few minutes after
    // the start and hourly (design §2.25).
    tokio::spawn(crate::digests::run(shared.clone(), shutdown.subscribe()));
    // Secrets: keys stored before listed, what arrived while stopped opened,
    // what nodes paired since lack sealed for them (design §2.19).
    {
      let s = shared.clone();
      tokio::spawn(async move { crate::secrets::after_sync(&s).await });
    }
    // Replies the rooms here were owed when the node stopped (design
    // §2.27): settled, or kept for the syncs to come.
    {
      let s = shared.clone();
      tokio::spawn(async move { crate::rooms::sweep(&s).await });
    }
    // What this node shares, published: its shared servers start for it;
    // published again as their tools change or a failed one is retried.
    tokio::spawn(crate::remote::follow(shared.clone(), shutdown.subscribe()));
    {
      let s = shared.clone();
      let mut stop = shutdown.subscribe();
      tokio::spawn(async move {
        loop {
          tokio::select! {
            got = arrived.recv() => {
              if got.is_none() {
                break;
              }
              // One pass for a burst of sessions.
              while arrived.try_recv().is_ok() {}
              crate::weave::after_sync(&s).await;
            }
            _ = stop.changed() => break,
          }
        }
      });
    }

    // Zero-touch migration to Peer identity v2, when trusted configuration
    // names a seed (design §2.6): nothing otherwise.
    tokio::spawn(crate::fleet_migrate::run(
      shared.clone(),
      told,
      shutdown.subscribe(),
    ));
    // Every change pushed to the peers within seconds (design §2.6); what
    // another process indexed found by polling.
    tokio::spawn(push_changes(shared.clone(), changes, shutdown.subscribe()));
    {
      let s = shared.clone();
      let mut stop = shutdown.subscribe();
      tokio::spawn(async move {
        let mut tick = tokio::time::interval(POLL_CHANGES);
        loop {
          tokio::select! {
            _ = tick.tick() => {
              let st = s.state().clone();
              let _ = tokio::task::spawn_blocking(move || {
                st.index.lock().expect("index lock").poll_changes()
              })
              .await;
            }
            _ = stop.changed() => break,
          }
        }
      });
    }

    let interval = shared.config.sync_interval_secs.unwrap_or(300);
    if interval > 0 {
      let s = shared.clone();
      let mut stop = shutdown.subscribe();
      tokio::spawn(async move {
        let mut tick = tokio::time::interval_at(
          tokio::time::Instant::now() + Duration::from_secs(10),
          Duration::from_secs(interval),
        );
        loop {
          tokio::select! {
            _ = tick.tick() => { sync_all(&s, None).await; }
            _ = stop.changed() => break,
          }
        }
      });
    }
  }

  let sock = socket.clone();
  let served = shared.clone();
  let task = tokio::spawn(async move {
    let _lock = lock;
    let shared = served;
    let accept = async |l: &Option<UnixListener>| match l {
      Some(l) => l.accept().await,
      None => std::future::pending().await,
    };
    loop {
      tokio::select! {
        accepted = accept(&listener) => {
          if let Ok((stream, _)) = accepted {
            let s = shared.clone();
            // Who connects, from the socket (never from what it says).
            let peer = crate::peer::Peer::Process(
              stream.peer_cred().ok().and_then(|c| c.pid()).map(|p| p as u32),
            );
            tokio::spawn(async move {
              let (r, w) = stream.into_split();
              if let Err(e) = serve(&s, r, w, peer).await {
                eprintln!("client: {e}");
              }
            });
          }
        }
        _ = stopped.changed() => break,
      }
    }
    if let Some(sock) = &sock {
      let _ = std::fs::remove_file(sock);
    }
    // All clean exits, including SIGTERM, meet here. Give turns no start
    // resumes their last write before aborting loops or sealing the store.
    if personal {
      crate::detached::suspend_unresumed(&shared).await;
      // Let clients hear how their chats ended before the runtime goes.
      for _ in 0..20 {
        if shared.chats.load(Ordering::SeqCst) == 0 {
          break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
      }
    }
    shared.detached.abort_all().await;
    // What the loops stopped had written, sealed.
    for root in shared.state().roots() {
      let mut index = shared.state().index.lock().expect("index lock");
      match root.seal_all() {
        Ok(0) => {}
        Ok(_) => {
          let _ = index.refresh(&root);
        }
        Err(e) => eprintln!("{}: open turns not sealed: {e}", root.repo()),
      }
    }
    // What runs in threads' shells is cut: each is told at the next start.
    // Transfers end here, before the network under them does.
    keep_cut_shells(&shared).await;
    shared.shells.end_work();
    // No more questions from other nodes, and those being answered lose
    // their asker (what they run is dropped), before the servers stop,
    // which then start for nothing (`Mcp::stop_all`).
    if let Some(net) = shared.net() {
      net.forget_connections();
      net.endpoint().close().await;
    }
    crate::spaces::net::stop(&shared.spaces).await;
    shared.web.shutdown().await;
    shared.mcp.stop_all().await;
    shared.shells.close_all().await;
    if personal
      && stitch_shell::CAN_SPAWN
      && let Some(tag) = shared.shells.scope_tag().map(str::to_owned)
      && (shared.shells.had_local_spawned() || stitch_shell::has_active_scope(&tag))
    {
      let _ = tokio::task::spawn_blocking(move || stitch_shell::cleanup_scopes(&tag)).await;
    }
    shared.ssh.close_all().await;
    // Local models' engines end cleanly (design §2.36).
    crate::local::shutdown(&shared.data).await;
    Ok(())
  });
  Ok(NodeHandle {
    shutdown,
    task,
    shared,
    socket,
    endpoint: endpoint_id,
  })
}

/// Memory's sleep, when the fleet is due one, and the gist it may bring
/// (edge talk's REM: one model call a cycle at most).
pub(crate) async fn sleep_memory(s: &Arc<Shared>) {
  if !s.memory.available() || s.memory.suspended() {
    return;
  }
  let (m, st) = (s.memory.clone(), s.state().clone());
  let slept = tokio::task::spawn_blocking(move || m.maybe_sleep(&st))
    .await
    .ok()
    .and_then(|r| r.ok())
    .unwrap_or(false);
  if slept {
    let configured = s
      .config
      .memory
      .as_ref()
      .and_then(|m| m.gist_model.as_deref());
    let model = crate::modelset::housekeeping(s, None, configured).await;
    if let Err(e) = s.memory.gist(s.state(), &s.config, &s.data, &model).await {
      eprintln!("memory: no gist: {e}");
    }
  }
}

/// Syncs every held repository with every known peer (or the one named),
/// all peers at once: a summary each (one round trip), then a session for
/// each repository that differs. A line for each repository synced and
/// for each peer, and one line in the log for the whole sync.
pub(crate) async fn sync_all(s: &Arc<Shared>, only: Option<&str>) -> Vec<String> {
  sync_all_with_fresh(s, only).await.0
}

/// Syncs every held repository with every known peer and returns the set of
/// repositories confirmed fresh: listed in `same` or `synced` with `Ok(_)` by
/// at least one peer, or reported `not_held` by every known peer when all
/// known peers were reached (local-only repository).
pub(crate) async fn sync_all_fresh_repos(s: &Arc<Shared>) -> std::collections::HashSet<RepoId> {
  sync_all_with_fresh(s, None).await.1
}

/// Computes the set of repositories confirmed fresh from a `sync_peers` round.
pub(crate) fn fresh_repos(
  peers_len: usize,
  reports: &[std::result::Result<stitch_net::PeerReport, String>],
) -> std::collections::HashSet<RepoId> {
  let mut fresh = std::collections::HashSet::new();
  let mut not_held_counts: std::collections::HashMap<RepoId, usize> =
    std::collections::HashMap::new();
  let mut reached_peers = 0usize;
  for r in reports {
    let Ok(rep) = r else { continue };
    reached_peers += 1;
    for repo in &rep.same {
      fresh.insert(repo.clone());
    }
    for (repo, res) in &rep.synced {
      if res.is_ok() {
        fresh.insert(repo.clone());
      }
    }
    for repo in &rep.not_held {
      *not_held_counts.entry(repo.clone()).or_insert(0) += 1;
    }
  }
  if peers_len > 0 && reached_peers == peers_len {
    for (repo, count) in not_held_counts {
      if count == peers_len {
        fresh.insert(repo);
      }
    }
  }
  fresh
}

async fn sync_all_with_fresh(
  s: &Arc<Shared>,
  only: Option<&str>,
) -> (Vec<String>, std::collections::HashSet<RepoId>) {
  let started = std::time::Instant::now();
  let peers: Vec<_> = known_peers(s)
    .await
    .into_iter()
    .filter(|p| only.is_none_or(|o| p.name == o || p.id == o))
    .collect();
  if let Some(o) = only
    && peers.is_empty()
  {
    return (
      vec![format!("no peer `{o}`")],
      std::collections::HashSet::new(),
    );
  }
  let shared = s.clone();
  let _ = tokio::task::spawn_blocking(move || {
    crate::checkout::backfill_origins(&shared);
    // Indexes what it wrote.
    shared.state().hold_projects()
  })
  .await;
  crate::folders::hold_all(s);
  let repos = held_repos(s);
  let mut lines = Vec::new();
  let mut tally = Tally::default();
  let reports = sync_peers(s, &peers, &repos, true).await;
  // The home workspace may list projects new here: they are held, and
  // synced with the peers that brought them.
  let state = s.state().clone();
  let new = tokio::task::spawn_blocking(move || state.hold_projects())
    .await
    .ok()
    .and_then(|r| r.ok())
    .unwrap_or(0);
  crate::folders::hold_all(s);
  let more: Vec<RepoId> = held_repos(s)
    .into_iter()
    .filter(|r| !repos.contains(r))
    .collect();
  let mut reports = reports;
  if new > 0 || !more.is_empty() {
    let reached: Vec<_> = peers
      .iter()
      .zip(&reports)
      .filter(|(_, r)| r.is_ok())
      .map(|(p, _)| p.clone())
      .collect();
    let again = sync_peers(s, &reached, &more, true).await;
    for (p, r) in reached.iter().zip(again) {
      if let (Some(i), Ok(r)) = (peers.iter().position(|q| q.name == p.name), r)
        && let Ok(first) = &mut reports[i]
      {
        first.synced.extend(r.synced);
        first.same.extend(r.same);
        first.not_held.extend(r.not_held);
        first.elapsed += r.elapsed;
      }
    }
  }
  let fresh = fresh_repos(peers.len(), &reports);
  for (peer, report) in peers.iter().zip(&reports) {
    if report.is_ok() {
      s.remote_working.peer_reached(&peer.name);
    }
    tally.add(peer, report, &mut lines);
  }
  tally.log(s, "sync", started.elapsed());
  // What arrived may hold memory, answers, cancellations, assignments.
  crate::weave::after_sync(s).await;
  (lines, fresh)
}

/// The trusted peers, read off the runtime.
pub(crate) async fn known_peers(s: &Shared) -> Vec<stitch_net::Peer> {
  let state = s.state().clone();
  tokio::task::spawn_blocking(move || state.known_peers())
    .await
    .ok()
    .and_then(|r| r.ok())
    .unwrap_or_default()
}

/// Every repository held here, the home workspace first.
fn held_repos(s: &Shared) -> Vec<RepoId> {
  let mut roots = s.state().roots();
  roots.sort_by_key(|r| r.config().role != Role::Home);
  roots.into_iter().map(|r| r.repo().clone()).collect()
}

async fn screen_peer_addr(s: &Shared, name: &str) -> Result<iroh::EndpointAddr> {
  let peers = known_peers(s).await;
  let peer = peers
    .into_iter()
    .find(|p| p.name == name)
    .ok_or_else(|| Error::Config(format!("no trusted peer named `{name}`")))?;
  peer
    .addr()
    .map_err(|e| Error::Config(format!("peer `{name}` address: {e}")))
}

fn screen_msg_to_reply(msg: stitch_net::ScreenServerMsg) -> Option<Reply> {
  use base64::Engine as _;
  match msg {
    stitch_net::ScreenServerMsg::Welcome {
      node,
      target,
      handoff,
      reason,
      ..
    } => Some(Reply::ScreenWelcome {
      node,
      target: target.into(),
      handoff,
      reason,
    }),
    stitch_net::ScreenServerMsg::Targets(list) => Some(Reply::ScreenTargets(
      list.into_iter().map(Into::into).collect(),
    )),
    stitch_net::ScreenServerMsg::Frame {
      seq,
      width,
      height,
      encoded_width,
      encoded_height,
      codec,
      data,
    } => Some(Reply::ScreenFrame {
      seq,
      width,
      height,
      encoded_width,
      encoded_height,
      mime: codec.mime().into(),
      data_b64: base64::engine::general_purpose::STANDARD.encode(&data),
    }),
    stitch_net::ScreenServerMsg::Notice { message } => Some(Reply::ScreenNotice(message)),
    stitch_net::ScreenServerMsg::Error { message, .. } => Some(Reply::Error(message)),
    stitch_net::ScreenServerMsg::Ended { reason } => Some(Reply::ScreenEnded(reason)),
  }
}

/// Syncs `repos` with each peer, all at once; each peer's report, in the
/// peers' order.
async fn sync_peers(
  s: &Shared,
  peers: &[stitch_net::Peer],
  repos: &[RepoId],
  seal: bool,
) -> Vec<Result<stitch_net::PeerReport, String>> {
  let how = stitch_net::PeerSync {
    seal,
    connect: SYNC_CONNECT,
    parallel: SYNC_PARALLEL,
  };
  futures_util::future::join_all(peers.iter().map(|peer| async move {
    let addr = peer.addr().map_err(|e| e.to_string())?;
    let net = s.net().ok_or(crate::embedded::NO_NETWORK)?;
    match tokio::time::timeout(SYNC_LIMIT, net.sync_peer(&addr, repos, how)).await {
      Err(_) => Err(format!("still syncing after {}s", SYNC_LIMIT.as_secs())),
      Ok(Err(stitch_net::AskError::Unreachable(e))) => Err(e),
      Ok(Err(stitch_net::AskError::Failed(e))) => Err(e.to_string()),
      Ok(Ok(r)) => Ok(r),
    }
  }))
  .await
}

/// What a sync did with each peer, for its line in the log.
#[derive(Default)]
struct Tally {
  peers: Vec<(String, PeerTally)>,
}

#[derive(Default)]
struct PeerTally {
  repos: usize,
  same: usize,
  received: usize,
  sent: usize,
  blobs: usize,
  took: Duration,
  version: u32,
  failed: Option<String>,
  errors: usize,
}

impl Tally {
  /// A peer's report: its lines (each repository synced, then the peer),
  /// and its part of the log line.
  fn add(
    &mut self,
    peer: &stitch_net::Peer,
    report: &Result<stitch_net::PeerReport, String>,
    lines: &mut Vec<String>,
  ) {
    let mut t = PeerTally::default();
    match report {
      Err(why) => {
        lines.push(format!("{}: {why}", peer.name));
        // An offline peer is news on a phone, every interval's noise
        // elsewhere: the log line says it once.
        t.failed = Some(why.clone());
      }
      Ok(r) => {
        t.version = r.version;
        t.same = r.same.len();
        t.took = r.elapsed;
        for (repo, result) in &r.synced {
          t.repos += 1;
          match result {
            Ok(x) => {
              t.received += x.received.len();
              t.sent += x.sent;
              t.blobs += x.blobs_received + x.blobs_sent;
              lines.push(format!(
                "{} {repo}: {} in, {} out, blobs {} in, {} out",
                peer.name,
                x.received.len(),
                x.sent,
                x.blobs_received,
                x.blobs_sent
              ));
            }
            Err(e) => {
              t.errors += 1;
              eprintln!("sync: {} {repo}: {e}", peer.name);
              lines.push(format!("{} {repo}: {e}", peer.name));
            }
          }
        }
        let mut line = format!(
          "{}: {} the same, {} synced in {:.2}s",
          peer.name,
          r.same.len(),
          r.synced.len(),
          r.elapsed.as_secs_f64()
        );
        if !r.not_held.is_empty() {
          line.push_str(&format!(", {} not held there", r.not_held.len()));
        }
        if r.version < 3 {
          line.push_str(" (an older node: every repository synced)");
        }
        lines.push(line);
      }
    }
    self.peers.push((peer.name.clone(), t));
  }

  /// One line: `sync 0.12s: geek 18 same, 2 synced 0.10s (3 in, 1 out),
  /// mbp not reached (not reached within 10s)`; each peer's time and
  /// failure kept for `stitch peer ls`. `quiet`: nothing said when no file
  /// moved and every peer was reached (a push that found all the same).
  fn log(&self, s: &Shared, what: &str, took: Duration) {
    self.log_if(s, what, took, false)
  }

  fn log_if(&self, s: &Shared, what: &str, took: Duration, quiet: bool) {
    let mut parts = Vec::new();
    let mut moved = false;
    for (name, t) in &self.peers {
      match &t.failed {
        Some(why) => {
          // A push says a peer not reached once, not at every change
          // while it stays away (a phone asleep).
          let known = s
            .state()
            .seen()
            .peer
            .get(name)
            .is_some_and(|p| p.failed.is_some());
          s.state().note_failed(name, why);
          if quiet && known {
            continue;
          }
          moved = true;
          parts.push(format!("{name} not reached ({why})"));
        }
        None => {
          s.state().note_synced(name, t.took);
          moved |= t.received + t.sent + t.blobs + t.errors > 0;
          let mut p = format!("{name} {} same", t.same);
          if t.repos > 0 {
            p.push_str(&format!(
              ", {} synced ({} in, {} out",
              t.repos, t.received, t.sent
            ));
            if t.blobs > 0 {
              p.push_str(&format!(", {} blobs", t.blobs));
            }
            if t.errors > 0 {
              p.push_str(&format!(", {} failed", t.errors));
            }
            p.push(')');
          }
          p.push_str(&format!(" {:.2}s", t.took.as_secs_f64()));
          if t.version < 3 {
            p.push_str(" v2");
          }
          parts.push(p);
        }
      }
    }
    if parts.is_empty() || (quiet && !moved) {
      return;
    }
    eprintln!("{what} {:.2}s: {}", took.as_secs_f64(), parts.join(", "));
  }

  fn received(&self) -> usize {
    self.peers.iter().map(|(_, t)| t.received).sum()
  }
}

/// Pushes what comes into the repositories (the index's change feed) to
/// every peer within seconds: changes gathered until a second passes
/// without one (three at most), then each peer gets a summary of the
/// repositories changed and a session for those that differ (design §2.6).
/// What came from a peer goes on to the others, not back. A peer not
/// reached is left to the interval's sync for a minute, unless it comes
/// back meanwhile; one push at a time per peer.
///
/// It holds the node only while it pushes: a node stopped lets go of its
/// endpoint (and its port) at once, not after a push being gathered.
async fn push_changes(
  s: Arc<Shared>,
  mut changes: mpsc::UnboundedReceiver<stitch_store::Change>,
  mut stop: watch::Receiver<bool>,
) {
  let weak = Arc::downgrade(&s);
  drop(s);
  use std::collections::{BTreeMap, BTreeSet};
  let busy: Arc<std::sync::Mutex<BTreeSet<String>>> = Arc::default();
  // Changes waiting for a peer that was busy: its next push takes them.
  let waiting: Arc<std::sync::Mutex<BTreeMap<String, BTreeSet<RepoId>>>> = Arc::default();
  loop {
    let first = tokio::select! {
      c = changes.recv() => match c { Some(c) => c, None => return },
      _ = stop.changed() => return,
    };
    // Repository → the peers its files came from (`None`: this node).
    let mut batch: BTreeMap<RepoId, BTreeSet<Option<String>>> = BTreeMap::new();
    let Some(s) = weak.upgrade() else { return };
    let home = s.state().home().map(|h| h.repo().clone());
    let state = s.state().clone();
    drop(s);
    let mut add = |c: stitch_store::Change| {
      if home.as_ref() == Some(&c.repo) {
        // A `revoke` may have come: a node no longer trusted is cut off.
        let st = state.clone();
        tokio::task::spawn_blocking(move || st.recheck_trust());
      }
      batch.entry(c.repo).or_default().insert(c.origin);
    };
    add(first);
    let until = tokio::time::Instant::now() + PUSH_GATHER_MAX;
    loop {
      let quiet = tokio::time::Instant::now() + PUSH_GATHER;
      tokio::select! {
        got = tokio::time::timeout_at(quiet.min(until), changes.recv()) => match got {
          Ok(Some(c)) => add(c),
          Ok(None) => return,
          Err(_) => break,
        },
        _ = stop.changed() => return,
      }
    }
    drop(state);
    let Some(s) = weak.upgrade() else { return };
    if *stop.borrow() {
      return;
    }
    let peers = known_peers(&s).await;
    for peer in peers {
      let mut repos: BTreeSet<RepoId> = batch
        .iter()
        .filter(|(_, from)| {
          from
            .iter()
            .any(|o| o.as_deref() != Some(peer.name.as_str()))
        })
        .map(|(r, _)| r.clone())
        .collect();
      {
        let mut busy = busy.lock().expect("busy lock");
        if busy.contains(&peer.name) {
          waiting
            .lock()
            .expect("waiting lock")
            .entry(peer.name.clone())
            .or_default()
            .extend(repos);
          continue;
        }
        if let Some(more) = waiting.lock().expect("waiting lock").remove(&peer.name) {
          repos.extend(more);
        }
        if repos.is_empty() {
          continue;
        }
        busy.insert(peer.name.clone());
      }
      let (weak, stop, busy, waiting) = (
        Arc::downgrade(&s),
        stop.clone(),
        busy.clone(),
        waiting.clone(),
      );
      tokio::spawn(push_to(weak, stop, peer, repos, busy, waiting));
    }
  }
}

/// Pushes `repos` to one peer, then what came for it meanwhile
/// (`waiting`), until nothing is left; `busy` holds its name meanwhile.
/// A peer not reached is tried again: first when its last failure is a
/// minute old (or it reaches this node), then after 5 seconds, doubling
/// to a minute, for half an hour; then the interval's sync, the peer
/// reaching this node or the next change takes it from there. So an
/// answer the user gave reaches a node back from a restart or a sleep
/// within seconds, not at the next interval's sync. It holds the node
/// only while it pushes, never while it waits.
async fn push_to(
  weak: std::sync::Weak<Shared>,
  mut stop: watch::Receiver<bool>,
  peer: stitch_net::Peer,
  mut repos: std::collections::BTreeSet<RepoId>,
  busy: Arc<std::sync::Mutex<std::collections::BTreeSet<String>>>,
  waiting: Arc<
    std::sync::Mutex<std::collections::BTreeMap<String, std::collections::BTreeSet<RepoId>>>,
  >,
) {
  if let Some(ago) = weak.upgrade().and_then(|s| failed_since(&s, &peer.name))
    && ago < PUSH_BACKOFF
    && !until_due(&weak, &mut stop, &peer.name, PUSH_BACKOFF - ago).await
  {
    return;
  }
  let mut retry = PUSH_RETRY_FIRST;
  let mut failing: Option<std::time::Instant> = None;
  loop {
    let Some(s) = weak.upgrade() else { return };
    if *stop.borrow() {
      return;
    }
    let started = std::time::Instant::now();
    let list: Vec<RepoId> = repos.iter().cloned().collect();
    let reports = sync_peers(&s, std::slice::from_ref(&peer), &list, false).await;
    let mut tally = Tally::default();
    tally.add(&peer, &reports[0], &mut Vec::new());
    tally.log_if(&s, "push", started.elapsed(), true);
    if reports[0].is_ok() {
      s.remote_working.peer_reached(&peer.name);
    }
    if tally.received() > 0 {
      crate::weave::after_sync(&s).await;
    }
    drop(s);
    let ok = reports[0].is_ok();
    let again = if ok {
      retry = PUSH_RETRY_FIRST;
      failing = None;
      false
    } else {
      failing.get_or_insert(started).elapsed() < PUSH_RETRY_FOR
    };
    if again {
      if !until_due(&weak, &mut stop, &peer.name, retry).await {
        return;
      }
      retry = (retry * 2).min(PUSH_BACKOFF);
    }
    // What came for it meanwhile goes now, with what failed when it is
    // tried again (both locks held: nothing is left waiting with nobody
    // to take it).
    let mut busy = busy.lock().expect("busy lock");
    let more = waiting.lock().expect("waiting lock").remove(&peer.name);
    match (ok, again, more) {
      (true, _, Some(more)) => repos = more,
      (false, true, more) => repos.extend(more.unwrap_or_default()),
      (false, false, Some(more)) => {
        // Given up for now: what came meanwhile waits for the next push.
        waiting
          .lock()
          .expect("waiting lock")
          .insert(peer.name.clone(), more);
        busy.remove(&peer.name);
        return;
      }
      (_, _, None) => {
        busy.remove(&peer.name);
        return;
      }
    }
  }
}

/// How long ago `peer` last failed to be reached (none: reached since).
fn failed_since(s: &Shared, peer: &str) -> Option<Duration> {
  let failed = s.state().seen().peer.get(peer)?.failed?;
  let now = std::time::SystemTime::now()
    .duration_since(std::time::UNIX_EPOCH)
    .map(|d| d.as_secs())
    .unwrap_or(0);
  Some(Duration::from_secs(now.saturating_sub(failed)))
}

/// Waits `wait`, or less when `peer` reaches this node meanwhile (its
/// failure cleared); false when the node stops or is gone.
async fn until_due(
  weak: &std::sync::Weak<Shared>,
  stop: &mut watch::Receiver<bool>,
  peer: &str,
  wait: Duration,
) -> bool {
  let until = tokio::time::Instant::now() + wait;
  loop {
    let now = tokio::time::Instant::now();
    if now >= until {
      return true;
    }
    tokio::select! {
      _ = tokio::time::sleep((until - now).min(Duration::from_secs(1))) => {}
      _ = stop.changed() => return false,
    }
    let Some(s) = weak.upgrade() else {
      return false;
    };
    if *stop.borrow() {
      return false;
    }
    if failed_since(&s, peer).is_none() {
      return true;
    }
  }
}

/// How long a sync waits for more changes before it pushes them.
const PUSH_GATHER: Duration = Duration::from_secs(1);
/// The longest changes are held, however many keep coming.
const PUSH_GATHER_MAX: Duration = Duration::from_secs(3);
/// How long a peer that could not be reached waits for its next push (the
/// longest wait between its retries).
const PUSH_BACKOFF: Duration = Duration::from_secs(60);
/// The first retry of a push that did not reach its peer.
const PUSH_RETRY_FIRST: Duration = Duration::from_secs(5);
/// How long a push that does not reach its peer is tried again.
const PUSH_RETRY_FOR: Duration = Duration::from_secs(1800);
/// How often what another process indexed is looked for.
const POLL_CHANGES: Duration = Duration::from_secs(5);
/// Repositories synced with one peer at once.
const SYNC_PARALLEL: usize = 4;
/// A peer's whole sync is given up after this (sessions are given up on
/// sooner when they stop moving: `stitch_net` gives each 30 seconds idle).
const SYNC_LIMIT: Duration = Duration::from_secs(1800);

/// Pushes to the user's phones (not this node): with this node's APNs key
/// when it has one, else through the relay (`[apns]`, read now so `stitch
/// apns set` applies at once); a line for each. On a desktop it is shown
/// there too (`toasts`), a line saying so first.
pub(crate) async fn push(s: &Arc<Shared>, push: &crate::apns::Push<'_>) -> Vec<String> {
  #[cfg(not(any(target_os = "ios", target_os = "visionos")))]
  let desktop = s.toasts.show(&s.data, s.state().node.as_str(), push).await;
  #[cfg(any(target_os = "ios", target_os = "visionos"))]
  let desktop: Option<String> = None;
  let mut lines: Vec<String> = desktop.into_iter().collect();
  lines.extend(push_to_phones(s, push).await);
  lines
}

/// This node's signed statement of a push key (base64 X25519), on a
/// pinned fleet.
fn device_statement(s: &Shared, key: &str) -> Option<String> {
  use base64::Engine;
  let k = base64::engine::general_purpose::STANDARD.decode(key).ok()?;
  s.state()
    .sign_device_key(&<[u8; 32]>::try_from(k.as_slice()).ok()?)
}

/// The phones whose push key may be used (`NodeState::device_key_ok`).
pub(crate) async fn verified_devices(
  s: &Shared,
  devices: Vec<crate::apns::Device>,
) -> Vec<crate::apns::Device> {
  if s.state().identity().is_none() {
    return devices;
  }
  let st = s.state().clone();
  tokio::task::spawn_blocking(move || {
    devices
      .into_iter()
      .filter(|d| {
        d.key
          .as_deref()
          .is_some_and(|k| st.device_key_ok(&d.node, k, d.statement.as_deref()))
      })
      .collect()
  })
  .await
  .unwrap_or_default()
}

async fn push_to_phones(s: &Arc<Shared>, push: &crate::apns::Push<'_>) -> Vec<String> {
  // No `[apns]`: through the app team's relay.
  let settings = Config::load(&s.data)
    .ok()
    .and_then(|c| c.apns)
    .unwrap_or_default();
  let devices: Vec<_> = crate::apns::devices(&s.state().index.lock().expect("index lock"))
    .into_iter()
    .filter(|d| d.node != s.state().node.as_str())
    .collect();
  // On a pinned fleet, only keys signed by their node's current bundle
  // (unpinned: every key, as before).
  let devices = verified_devices(s, devices).await;
  if devices.is_empty() {
    return vec!["no phone has registered for pushes yet".into()];
  }
  s.pusher.send(&s.data, &settings, &devices, push).await
}

/// Whether a thread with `selection` is offered the tools of `group`: the
/// selection has it on, and a fixer is never given the user's own browser,
/// signed in as them. The tools and the prompt's skills list agree here.
/// A group is, when any of its tools is.
fn group_offered(selection: &Selection, fixer: bool, group: &str) -> bool {
  selection.group_on(group) && !(fixer && matches!(group, "browser" | "phone"))
}

/// The same, of one built-in tool.
fn tool_offered(selection: &Selection, fixer: bool, tool: &str) -> bool {
  selection.builtin_on(tool)
    && crate::toolset::group_of(tool).is_some_and(|g| group_offered(selection, fixer, g))
}

/// What the model is told of its thread's mode once the user switched it.
pub(crate) fn mode_note(read_only: bool) -> String {
  if read_only {
    "\n# This thread's mode\n\nThis thread is now read-only (switched by the user): only the \
     built-in read-only commands run (shell_run's description lists them), its shells write \
     only temporary directories, and write_file and edit_file are refused. Only the user can \
     make it writable again: suggest it in your reply when the work needs it.\n"
      .into()
  } else {
    "\n# This thread's mode\n\nThis thread is now writable (switched by the user): the rules in \
     shell_run's description apply, and write_file and edit_file work.\n"
      .into()
  }
}

/// A thread's mode as the user reads it.
pub(crate) fn mode_word(read_only: bool) -> &'static str {
  if read_only { "read-only" } else { "writable" }
}

/// Syncs one repository with every known peer now (a folder's change, so
/// the others have it at once); a line for each.
pub(crate) async fn sync_one(s: &Arc<Shared>, repo: &RepoId) -> Vec<String> {
  let started = std::time::Instant::now();
  let peers = known_peers(s).await;
  let repos = [repo.clone()];
  let reports = sync_peers(s, &peers, &repos, true).await;
  let mut tally = Tally::default();
  let mut lines = Vec::new();
  for (peer, report) in peers.iter().zip(&reports) {
    tally.add(peer, report, &mut lines);
  }
  tally.log_if(s, &format!("sync {repo}"), started.elapsed(), true);
  s.brought(tally.received());
  lines
}

/// Syncs `repo` with peer `peer` alone (`Request::SyncRepo`: a call
/// answered, its thread from the node that rang, nothing else in front of
/// it); a repository not held here yet is the whole sync with that peer,
/// which holds it.
pub(crate) async fn sync_repo_with(s: &Arc<Shared>, peer: &str, repo: &str) -> Vec<String> {
  let held = repo
    .parse::<RepoId>()
    .ok()
    .filter(|r| s.state().root(r).is_some());
  let Some(repo) = held else {
    return sync_all(s, Some(peer)).await;
  };
  let started = std::time::Instant::now();
  let peers: Vec<_> = known_peers(s)
    .await
    .into_iter()
    .filter(|p| p.name == peer || p.id == peer)
    .collect();
  if peers.is_empty() {
    return vec![format!("no peer `{peer}`")];
  }
  let reports = sync_peers(s, &peers, std::slice::from_ref(&repo), true).await;
  let mut tally = Tally::default();
  let mut lines = Vec::new();
  for (p, report) in peers.iter().zip(&reports) {
    tally.add(p, report, &mut lines);
  }
  tally.log_if(s, &format!("sync {repo}"), started.elapsed(), true);
  s.brought(tally.received());
  lines
}

/// How long a peer has to be reached for a sync: an offline one costs no
/// more than this, once per sync.
const SYNC_CONNECT: Duration = Duration::from_secs(10);

/// Fetches blobs from whichever known peer has them, several at once;
/// how many arrived.
pub(crate) async fn fetch_blobs(s: &Shared, hashes: &[BlobHash]) -> usize {
  use futures_util::stream::{FuturesUnordered, StreamExt};
  let peers: Vec<_> = s
    .state()
    .known_peers()
    .unwrap_or_default()
    .iter()
    .filter_map(|p| p.addr().ok())
    .collect();
  let Some(net) = s.net().filter(|_| !peers.is_empty()) else {
    return 0;
  };
  let (mut got, mut next) = (0, hashes.iter());
  let mut running = FuturesUnordered::new();
  loop {
    while running.len() < BLOB_FETCHES
      && let Some(h) = next.next()
    {
      running.push(net.fetch_blob_any(&peers, h, BLOB_FIND));
    }
    match running.next().await {
      Some(Ok(true)) => got += 1,
      Some(_) => {}
      None => return got,
    }
  }
}

/// One blob from whichever peer holds it, of at most `max_bytes`: a peer
/// that offers a larger one is refused before any of it is taken. Whether
/// it is here now.
#[cfg_attr(mobile, allow(dead_code))]
pub(crate) async fn fetch_blob_capped(s: &Shared, hash: &BlobHash, max_bytes: u64) -> bool {
  let peers: Vec<_> = s
    .state()
    .known_peers()
    .unwrap_or_default()
    .iter()
    .filter_map(|p| p.addr().ok())
    .collect();
  let Some(net) = s.net().filter(|_| !peers.is_empty()) else {
    return false;
  };
  matches!(
    net
      .fetch_blob_any_max(&peers, hash, BLOB_FIND, max_bytes)
      .await,
    Ok(true)
  )
}

/// Blobs fetched at once.
const BLOB_FETCHES: usize = 8;
/// How long a peer has to say it holds a blob.
const BLOB_FIND: Duration = Duration::from_secs(20);

/// A file's media type: an image's from its bytes (a `Photo.jpg` may be
/// PNG, and providers refuse a label its bytes contradict), else from its
/// extension.
pub fn media_type_of(path: &Path) -> &'static str {
  use std::io::Read;
  let mut head = [0u8; 64];
  let n = std::fs::File::open(path)
    .and_then(|f| f.take(head.len() as u64).read(&mut head))
    .unwrap_or(0);
  media_type_from(&head[..n], path)
}

/// `media_type_of`, from bytes already read (the file is not opened
/// again): an image's from how they start, else from the name's extension.
pub(crate) fn media_type_from(bytes: &[u8], path: &Path) -> &'static str {
  stitch_providers::media::sniff_image(&bytes[..bytes.len().min(64)])
    .unwrap_or_else(|| media_type(path))
}

/// A file's media type from its extension (`media_type_of` reads an
/// image's from its bytes).
pub fn media_type(path: &Path) -> &'static str {
  let ext = path
    .extension()
    .and_then(|e| e.to_str())
    .unwrap_or("")
    .to_ascii_lowercase();
  match ext.as_str() {
    "png" => "image/png",
    "jpg" | "jpeg" => "image/jpeg",
    "heic" => "image/heic",
    "gif" => "image/gif",
    "webp" => "image/webp",
    "pdf" => "application/pdf",
    "mp4" | "m4v" => "video/mp4",
    "mov" => "video/quicktime",
    "webm" => "video/webm",
    "mpeg" | "mpg" => "video/mpeg",
    "avi" => "video/x-msvideo",
    "3gp" => "video/3gpp",
    "mp3" => "audio/mpeg",
    "m4a" => "audio/mp4",
    "aac" => "audio/aac",
    "wav" => "audio/wav",
    "aif" | "aiff" => "audio/aiff",
    "ogg" | "oga" => "audio/ogg",
    "flac" => "audio/flac",
    "md" => "text/markdown",
    "txt" | "log" => "text/plain",
    "rs" | "py" | "js" | "ts" | "swift" | "c" | "h" | "cpp" | "go" | "sh" | "shs" | "toml"
    | "yaml" | "yml" => "text/plain",
    "csv" => "text/csv",
    "html" => "text/html",
    "json" => "application/json",
    "usdz" => "model/vnd.usdz+zip",
    _ => "application/octet-stream",
  }
}

/// Every unasked note's memories, each with the note's cue measures, its
/// raw and centered distance, and what came of it: `helped` (credited),
/// `dismissed` (the dismiss marker, or cited unused), `ignored` (neither),
/// `unknown` (no feedback recorded: an exchange cut short, or a note from
/// before this was kept).
fn memory_notes(s: &Arc<Shared>) -> Result<Vec<String>> {
  use serde_json::Value;
  use stitch_records::{Event, Part};
  // The outcomes, by the note they judge.
  let mut outcome: HashMap<String, (Vec<String>, Vec<String>)> = HashMap::new();
  let threads = {
    let index = s.state().index.lock().expect("index lock");
    for r in index.records(Some("memory"))? {
      for f in r.fields["facts"].as_array().into_iter().flatten() {
        let Some(note) = f.get("note").and_then(Value::as_str) else {
          continue;
        };
        let hexes = |k: &str| -> Vec<String> {
          f.get(k)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|h| h.as_str().map(str::to_owned))
            .collect()
        };
        let e = outcome.entry(note.to_owned()).or_default();
        e.0.extend(hexes("credit"));
        e.1.extend(hexes("penalize"));
      }
    }
    index.records(Some(stitch_records::kinds::THREAD))?
  };
  let mut lines = vec![
    "note\thandle\traw\tcentered\tcue_distinctive\tcue_chars\tnovelty\tceiling\twandering\tfresh\toutcome"
      .to_owned(),
  ];
  for t in threads {
    let Ok((root, _)) = s.thread_place(&t.id) else {
      continue;
    };
    let state = s.state();
    let ctx = chat::ChatContext {
      node: &state.node,
      root: &root,
      index: &state.index,
      blobs: &state.blobs,
    };
    let Ok(events) = chat::thread_events(&ctx, &t.id) else {
      continue;
    };
    for e in events {
      let Event::Msg(m) = e else { continue };
      for p in &m.parts {
        let Part::Recalled {
          measures: Some(measures),
          ..
        } = p
        else {
          continue;
        };
        let place = format!("{}:{}#{}", root.repo(), t.id, m.id);
        let cue = &measures["cue"];
        let (helped, dismissed) = outcome.get(&place).cloned().unwrap_or_default();
        let judged = outcome.contains_key(&place);
        for mem in measures["memories"].as_array().into_iter().flatten() {
          let handle = mem["handle"].as_str().unwrap_or("");
          let result = if helped.iter().any(|h| h == handle) {
            "helped"
          } else if dismissed.iter().any(|h| h == handle) {
            "dismissed"
          } else if judged {
            "ignored"
          } else {
            "unknown"
          };
          lines.push(format!(
            "{place}\t{handle}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{result}",
            mem["raw"],
            mem["centered"],
            cue["distinctive"],
            cue["chars"],
            cue["novelty"],
            cue["ceiling"],
            cue["wandering"],
            cue["fresh"],
          ));
        }
      }
    }
  }
  Ok(lines)
}

/// What runs in the background: shell commands here, then detached
/// threads anywhere, oldest first in each.
async fn jobs(s: &Arc<Shared>) -> Result<Vec<crate::api::Job>> {
  let me = s.state().node.to_string();
  let listed = s.shells.listing().await;
  let index = s.state().index.lock().expect("index lock");
  let title = |t: &RecordId| index.title(t).ok().flatten().unwrap_or_default();
  let mut out: Vec<crate::api::Job> = listed
    .into_iter()
    .map(|r| crate::api::Job {
      kind: r.kind.into(),
      id: r.id,
      title: title(&r.thread),
      thread: r.thread.to_string(),
      node: me.clone(),
      what: r.what,
      state: r.state,
      since: r.started.to_string(),
    })
    .collect();
  for t in index.records(Some(stitch_records::kinds::THREAD))? {
    let state = chat::detached_state(&index, &t)?;
    if let Some(state) = state.filter(|st| st == "running" || st == "waiting") {
      out.push(crate::api::Job {
        kind: "thread".into(),
        id: t.id.to_string(),
        title: title(&t.id),
        thread: t.id.to_string(),
        node: t.node.clone(),
        what: t
          .fields
          .get("goal")
          .and_then(serde_json::Value::as_str)
          .unwrap_or("")
          .to_owned(),
        state,
        since: t.created.to_string(),
      });
    }
  }
  Ok(out)
}

/// Stops a job (see `Request::StopJob`).
async fn stop_job(s: &Arc<Shared>, id: &str, peer: crate::peer::Peer) -> Result<String> {
  match id.contains('/') || id.starts_with("job:") {
    true => s.shells.stop(id).await.map_err(Error::Config),
    false => {
      let thread: RecordId = id.parse()?;
      crate::detached::cancel(
        s,
        &thread,
        &format!("StopJob from {}", crate::peer::describe(peer)),
      )?;
      Ok(format!("thread {thread} cancelled"))
    }
  }
}

/// A file on this machine, put in the blob store. `kept`: what is not
/// read for who attaches it (a thread's command: the node's own secrets),
/// judged as the file is opened, by where the open file really is.
pub(crate) fn attachment(s: &Shared, path: &Path, kept: &crate::kept::Kept) -> Result<Attachment> {
  // Its type from the bytes that were read through `kept`, never from
  // the path opened a second time (it may name another file by then).
  let (hash, bytes, media_type) = if kept.is_empty() {
    let (hash, bytes) = s.state().blobs.put_file(path)?;
    (hash, bytes, media_type_of(path))
  } else {
    let data = kept.read(path).map_err(Error::io(path.display()))?;
    (
      s.state().blobs.put_bytes(&data)?,
      data.len() as u64,
      media_type_from(&data, path),
    )
  };
  Ok(Attachment {
    hash,
    media_type: media_type.to_owned(),
    name: path.file_name().map(|n| n.to_string_lossy().into_owned()),
    bytes,
  })
}

/// An attachment as a client names it: a file on this machine, or an
/// image already in the blob store (`blake3:…`, what the web client's
/// `POST /_stitch/blob` answered), which a paste or a drop is.
/// `user`: who attaches is the user (a terminal of theirs, their app);
/// else a thread's command, for which the node reads none of its secrets.
pub(crate) fn attachment_arg(s: &Shared, arg: &str, user: bool) -> Result<Attachment> {
  // `blake3:<hex>#<percent-encoded file name>`: a file the web client
  // uploaded (`POST /_stitch/blob`), with the name it had.
  let (arg, name) = arg.split_once('#').map_or((arg, None), |(a, n)| {
    let n = url::form_urlencoded::parse(format!("n={n}").as_bytes())
      .next()
      .map(|(_, v)| crate::apps::clean_name(&v));
    (a, n)
  });
  if let Ok(hash) = arg.parse::<stitch_records::BlobHash>() {
    let bytes = std::fs::read(s.state().blobs.path(&hash))
      .map_err(|_| Error::Config(format!("no file {arg} here")))?;
    let media_type = match stitch_providers::media::sniff_image(&bytes) {
      Some(t) => t.to_owned(),
      None => file_type(name.as_deref(), &bytes),
    };
    return Ok(Attachment {
      hash,
      media_type,
      name,
      bytes: bytes.len() as u64,
    });
  }
  let kept = if user {
    crate::kept::Kept::default()
  } else {
    crate::kept::Kept::secrets(&s.data)
  };
  attachment(s, Path::new(arg), &kept)
}

/// The media type of an uploaded file that is no image: its name's
/// extension (as for files attached in the TUI), else a PDF's signature,
/// else text if it reads as UTF-8 without NULs, else opaque.
pub(crate) fn file_type(name: Option<&str>, bytes: &[u8]) -> String {
  if let Some(n) = name {
    let t = media_type(Path::new(n));
    if t != "application/octet-stream" {
      return t.to_owned();
    }
  }
  if bytes.starts_with(b"%PDF-") {
    return "application/pdf".into();
  }
  let head = &bytes[..bytes.len().min(8192)];
  // A cut multi-byte character at the end of the head is still text.
  let text = match std::str::from_utf8(head) {
    Ok(_) => true,
    Err(e) => e.error_len().is_none(),
  };
  if text && !head.contains(&0) {
    return "text/plain".into();
  }
  "application/octet-stream".into()
}

fn stop_text(s: &StopReason) -> String {
  match s {
    StopReason::EndTurn => "end_turn".into(),
    StopReason::MaxTokens => "max_tokens".into(),
    StopReason::ToolUse => "tool_use".into(),
    StopReason::Refusal { category } => {
      format!("refusal: {}", category.as_deref().unwrap_or("unspecified"))
    }
    StopReason::Other(o) => o.clone(),
  }
}

#[allow(clippy::too_many_arguments)]
async fn chat(
  s: &Arc<Shared>,
  req: Request,
  tx: &mpsc::UnboundedSender<Reply>,
  approver: Approver,
  steer: chat::Steer,
  owner_default: bool,
  user: bool,
  ceilings: crate::toolset::Ceilings,
) -> Result<Reply> {
  // A turn for someone a client serves (the Discord bridge): its model
  // calls say who, for a key-holding proxy to account by (design §2.21);
  // `chat_steered` adds the thread once it is known.
  let end_user = match &req {
    Request::Chat {
      end_user: Some(u), ..
    } => Some(u.clone()),
    _ => None,
  };
  let reply = match end_user {
    Some(u) => {
      let headers = vec![("x-stitch-end-user".to_owned(), u)];
      stitch_providers::with_attribution(
        headers,
        crate::heap::on_heap(|| {
          chat_steered(s, req, tx, approver, &steer, owner_default, false, ceilings)
        }),
      )
      .await
    }
    None => {
      crate::heap::on_heap(|| {
        chat_steered(s, req, tx, approver, &steer, owner_default, user, ceilings)
      })
      .await
    }
  };
  // What it did not take is the client's to send.
  steer.close();
  reply
}

/// `ceilings`: what a new thread may not go past, from the thread whose
/// shell started it.
#[allow(clippy::too_many_arguments)]
async fn chat_steered(
  s: &Arc<Shared>,
  req: Request,
  tx: &mpsc::UnboundedSender<Reply>,
  approver: Approver,
  steer: &chat::Steer,
  owner_default: bool,
  user: bool,
  ceilings: crate::toolset::Ceilings,
) -> Result<Reply> {
  // Resuming is a chat with no message, on a thread, whose loop goes on
  // from what is written (`chat::resume`).
  let (resuming, req) = match req {
    Request::Resume { thread, model } => (
      true,
      Request::Chat {
        thread: Some(thread),
        text: String::new(),
        attachments: Vec::new(),
        model,
        repo: None,
        cwd: None,
        global: true,
        env: Vec::new(),
        tools: Vec::new(),
        skills: Vec::new(),
        place: None,
        memory: None,
        end_user: None,
        node: None,
        spoken: false,
        scopes: Vec::new(),
        ttl_secs: None,
      },
    ),
    req => (false, req),
  };
  let Request::Chat {
    thread,
    text,
    attachments,
    model,
    repo,
    cwd,
    global,
    env,
    tools: tool_changes,
    skills: skill_changes,
    place: named,
    memory: chosen_memory,
    end_user,
    node: target,
    spoken,
    scopes,
    ttl_secs,
  } = req
  else {
    unreachable!("only chats come here")
  };
  let state = s.state();
  let here = s.place_of_dir(cwd.as_deref());
  s.fold(&here)?;
  let thread: Option<RecordId> = match thread.as_deref() {
    None => None,
    Some("last") => Some(
      s.last_thread(&here.0)?
        .ok_or_else(|| Error::Config("no thread yet".into()))?,
    ),
    Some(id) => Some(id.parse()?),
  };
  // A thread compacted into another goes on there.
  // Its changes, checked before anything is written.
  let mut sets = crate::toolset::Changes {
    tools: s.tool_entries(&tool_changes)?,
    skills: crate::toolset::parse_all(&skill_changes)?,
    ceilings: Default::default(),
  };
  let mut thread = thread.map(|t| crate::fork::current(s, &t));
  if thread.is_none() {
    sets.ceilings = ceilings;
  }
  // A room's message: its participants answer, each in its own thread
  // (design §2.27); the room itself runs no model.
  if let Some(t) = &thread
    && crate::rooms::is_room_here(s, t)
  {
    if resuming {
      return Err(Error::Config(format!(
        "{t} is a room: it has no turn to resume; send it a message"
      )));
    }
    let atts = attachments
      .iter()
      .map(|p| attachment_arg(s, p, user))
      .collect::<Result<Vec<_>>>()?;
    let said = crate::rooms::Said {
      text,
      attachments: atts,
      scope: crate::scopes::scoped(s, &scopes).await?,
      spoken,
      from: end_user.as_ref().map(|u| format!("end user {u}")),
      ..Default::default()
    };
    let not_user = !user || end_user.is_some();
    return crate::heap::on_heap(|| crate::rooms::typed(s, t, said, not_user, tx, steer)).await;
  }
  // Typing into a conversation says the user read what was there (design
  // §2.25); an app's end user is not the user.
  if let Some(t) = &thread
    && !resuming
    && end_user.is_none()
  {
    crate::meta::read_on_send(s, t);
  }
  let (root, place, folder) = match (&thread, named.as_deref()) {
    (Some(t), _) => {
      let (root, place) = s.thread_place(t)?;
      (root, place, None)
    }
    (None, Some(key)) => s.place_named(key)?,
    (None, None) => {
      let (root, place) = s.placement(repo.as_deref(), global, &here)?;
      let folder = s.folder_of(&place, cwd.as_deref());
      (root, place, folder)
    }
  };
  if place == here.0 {
    s.saw(&here);
  }
  // A new chat's idle TTL (ignored for an existing thread: `SetExpiry` changes one).
  let ttl_secs = ttl_secs
    .filter(|&n| n > 0 && thread.is_none())
    .map(crate::meta::validate_ttl_secs)
    .transpose()?;
  // A new chat the client put on another node (design §2.7, "A new chat
  // on another node"): the thread is written here, set to run there, and
  // its first message goes there as below.
  let target = target
    .filter(|n| !n.is_empty() && *n != "here" && *n != state.node.as_str())
    .filter(|_| thread.is_none());
  if let Some(n) = &target {
    let new = crate::elsewhere::NewThread {
      text: &text,
      folder: folder.as_ref(),
      sets: &sets,
      memory: chosen_memory,
      ttl_secs,
    };
    thread = Some(crate::elsewhere::new_thread_on(s, n, &root, &place, new).await?);
  }
  // The user had it run on another node (design §2.7, "Continue on
  // another node"): the message goes there, and its turn streams here.
  // The app's and the web client's chats also go to the thread's owner when
  // the user chose nothing (`weave::owner_elsewhere`); the TUI's run here.
  let elsewhere = match &thread {
    Some(_) if target.is_some() => target,
    Some(t) => match crate::weave::pinned_elsewhere(s, t) {
      Some(n) => Some(n),
      None if owner_default && !resuming => match crate::weave::owner_elsewhere(s, t) {
        Some(n) if crate::elsewhere::runs_programs(s, &n).await.is_ok() => Some(n),
        _ => None,
      },
      None => None,
    },
    None => None,
  };
  if let Some(t) = &thread
    && let Some(node) = elsewhere
  {
    if resuming {
      return Err(Error::Config(format!(
        "thread {t} runs on {node}: its turns are {node}'s to resume (send it a message), or \
         bring it back here first (`/run-on here`, Continue here)"
      )));
    }
    // Its files go with it (their blobs sync there), and the model this
    // client picked, which that node uses if it runs it.
    let atts = attachments
      .iter()
      .map(|p| attachment_arg(s, p, user))
      .collect::<Result<Vec<_>>>()?;
    // Refused here when one names no thread; resolved again there.
    crate::scopes::scoped(s, &scopes).await?;
    let typed = crate::elsewhere::Typed {
      text: &text,
      attachments: &atts,
      model: model.as_deref(),
      spoken,
      scopes: &scopes,
      room_turn: None,
      // Its turn there is the user's only when this one is (the node
      // there cannot tell who typed it).
      not_user: !user || end_user.is_some(),
      patience: None,
      round: None,
    };
    return crate::heap::on_heap(|| crate::elsewhere::chat(s, t, &root, &node, typed, tx, steer))
      .await;
  }
  // Another node's turn: refused before anything is written (compacting
  // it below would start a thread from it); asked again once caught up.
  if !resuming && let Some(t) = &thread {
    refuse_if_held_elsewhere(
      &ChatContext {
        node: &state.node,
        root: &root,
        index: &state.index,
        blobs: &state.blobs,
      },
      t,
    )?;
  }
  let atts = attachments
    .iter()
    .map(|p| attachment_arg(s, p, user))
    .collect::<Result<Vec<_>>>()?;
  // The threads and efforts attached, resolved once: the briefing written
  // with the message (`Part::Scope`).
  let scope = crate::scopes::scoped(s, &scopes).await?;
  // The model the client picked, else the thread's own (design §2.7, "A
  // thread's model"), else the node's default.
  let picked = model.clone();
  // A role draws (design §2.7, "Pools"): the one picked, or the default
  // for a thread with no model of its own yet and none picked. The draw
  // takes the next model of the user's bag in one step, so two chats
  // started at once get two models. A model picked by name is a pick,
  // whatever the bag holds: it draws nothing and moves no bag.
  let role = match (picked.as_deref(), &thread) {
    (Some(role @ ("default" | "quick")), _) => Some(role),
    (Some(_), _) => None,
    (None, None) => Some("default"),
    (None, Some(t)) => crate::modelset::thread_own(s, t)
      .await
      .is_none()
      .then_some("default"),
  };
  let model = match role {
    Some(role) => {
      crate::modelset::draw(s, Some(&place), role, crate::modelset::Lane::Interactive).await
    }
    None => crate::modelset::chat_model(s, thread.as_ref(), &place, model.as_deref()).await,
  };
  let (provider, provider_name, model) = s
    .config
    .resolve_authenticated(&s.data, Some(&model))
    .await?;
  let full_model = format!("{provider_name}/{model}");
  let on_device = crate::mobile::small(provider.kind());
  // The model picked is the thread's from now, kept before it may compact
  // below: its summary, and the thread it continues in, are on it, not on
  // the model it had (a model out of usage the user just switched away
  // from failed the compaction, so the turn never ran on the one picked).
  // A new chat's thread keeps it below, once its ID is chosen.
  if let (Some(t), Some(_)) = (&thread, &picked)
    && let Err(e) = crate::meta::keep_model_in(s, &root, t, &full_model)
  {
    eprintln!("thread {t}: its model not kept: {e}");
  }
  // Past its share of the model's window: it continues in a new thread,
  // from a summary and its last messages.
  // (Not when resuming: its step is sent again as written.) Not while a
  // loop here runs on it either: the new thread's turn would run beside
  // that one (issue 2026-11-04T102014Z-gamer-mfnh); this chat waits for
  // that loop or goes into it, on this thread, as below. Held while it
  // compacts and for the turn: a message for the old one waits for it
  // (`detached::turn_with` takes the old thread's lock, then the new's).
  let mut compaction_locks = Vec::new();
  if let Some(t) = &thread
    && !resuming
    && crate::fork::needs_compacting(s, t, &full_model).await
    && let Ok(held) = s.detached.locks.of(t).try_lock_owned()
  {
    let _ = tx.send(Reply::Note(compacting_note(s, &full_model).await));
    let (new, said) = crate::fork::compact(s, t, &full_model).await?;
    let _ = tx.send(Reply::Compacted(said));
    thread = Some(new);
    compaction_locks.push(held);
  }
  let ctx = ChatContext {
    node: &state.node,
    root: &root,
    index: &state.index,
    blobs: &state.blobs,
  };
  // A new thread's ID is chosen here: its set's changes, and memory,
  // name it before it is written.
  let new_id = thread
    .is_none()
    .then(|| RecordId::random(jiff::Timestamp::now(), &state.node));
  let this = thread.as_ref().or(new_id.as_ref()).expect("a thread");
  if !stitch_providers::attribution().is_empty() {
    stitch_providers::attribute("x-stitch-thread", &this.to_string());
  }
  // Its feed, followed from other nodes too (one that has it run here).
  let live_key = this.to_string();
  // A folder's files as other nodes left them, before the turn reads them;
  // what the turn changes, published when it ends (design §2.16). A
  // phone's project cloned first, so its directory is the place's. A
  // project with no checkout here: found, or cloned once the user says yes
  // (a thread already written asks), else this chat fails saying so.
  crate::checkout::ensure(s, &place, Some(this), thread.as_ref().map(|_| &root)).await?;
  let _folder_turn = crate::folders::turn(s, &place, Some(this)).await;
  let start = s.start_dir(&place, cwd.as_deref().map(Path::new), Some(this));
  // A turn for someone a client serves (the Discord bridge's users):
  // never the groups that are off by default, whatever was asked.
  if end_user.is_some() {
    sets
      .tools
      .retain(|e| crate::toolset::enables_guarded(std::slice::from_ref(e)).is_none());
    let (guarded, _) =
      crate::toolset::thread_changes(&state.index.lock().expect("index lock"), this);
    for g in crate::toolset::OFF_BY_DEFAULT {
      if guarded
        .iter()
        .rev()
        .find(|e| e.pattern == *g)
        .is_none_or(|e| e.on)
      {
        sets.tools.push(crate::toolset::Entry::off(g));
      }
    }
  }
  crate::toolset::write_changes(&root, &state.index, &state.node, this, &sets)?;
  // The model picked is the thread's from now, kept as its turn starts:
  // a turn a restart (or a failure) cuts never reaches its end, and the
  // client forgets a new chat's pick once its stream ends, so the next
  // turn ran on the default.
  if picked.is_some() {
    if let Err(e) = crate::meta::keep_model_in(s, &root, this, &full_model) {
      eprintln!("thread {this}: its model not kept: {e}");
    }
  } else if let Err(e) = crate::meta::keep_ran_on(s, &root, this, &full_model) {
    // None picked: the model it runs on is the thread's, unless one was
    // chosen for it.
    eprintln!("thread {this}: its model not kept: {e}");
  }
  // A new chat says how its model was chosen (`meta::keep_selection`).
  if thread.is_none() {
    crate::meta::keep_selection(s, &root, this, role.unwrap_or("explicit"), &full_model);
  }
  // A new thread's memory, as `/memory` chose before it started, wins
  // over its place's. Ephemeral threads stay out of memory by default
  // (still able to recall unless their place forbids memory).
  match chosen_memory.filter(|_| new_id.is_some() && s.memory.available()) {
    Some(on) => {
      s.memory.remember(state, &root, this, on)?;
    }
    None if new_id.is_some() && ttl_secs.is_some() && s.memory.available() => {
      s.memory
        .switch(state, &root, this, false, !s.place_memory_off(&place))?;
    }
    None => s.place_memory(&place, &root, this)?,
  }
  let mut selection = s.selection(&place, start.as_deref(), Some(this));
  // The user's own message (the node told the peer is the user; not a
  // resumed turn, nor an end user's): its thread's taint does not hold
  // the turn (docs/events.md, "Taint").
  if user && !resuming && end_user.is_none() {
    selection.user = Some(crate::profile::UserTurn::default());
  }
  // The client's environment, for the shells this chat starts.
  let mut tools = s.shell_tools(
    &root,
    &place,
    s.read_only(this),
    Some(this),
    start.as_deref(),
    approver.clone(),
    (!env.is_empty()).then_some(env.as_slice()),
    &selection,
  );
  // The user is in this chat: at its step limit it asks them for more.
  tools.asks_more_steps = true;
  tools.model = full_model.clone();
  let mut context = s.context(&place, start.as_deref(), &selection, Some(this));
  let system = thread.is_none().then(|| s.system_prompt(false, &context));
  // Continued on another node too: caught up first, so this turn does not
  // fork the thread from an older step.
  if let Some(t) = &thread {
    crate::weave::catch_up(s, t, false).await;
    // The user writing in a spawned thread takes it over: its spawn budget
    // is lifted (design §2.7).
    if !resuming {
      match crate::weave::lift_budget(s, t) {
        Ok(true) => eprintln!("thread {t}: the user wrote in it; its spawn budget is lifted"),
        Ok(false) => {}
        Err(e) => eprintln!("thread {t}: its budget was not lifted: {e}"),
      }
    }
  }
  // Resumed only by the node whose turn it was, and not a detached loop
  // at work: another node may be running it now, and two loops on a
  // thread fork it (a client forks it first, `chat::Unfinished`). Asked
  // before waiting for a loop here: a detached one is not waited for (one
  // of this node's chats that answers it meanwhile, `chat::resume` finds
  // answered).
  if resuming && let Some(t) = &thread {
    match chat::unfinished(&ctx, t)? {
      None => {
        return Err(Error::Config(format!(
          "nothing to resume: thread {t}'s last turn ended"
        )));
      }
      Some(chat::Unfinished {
        elsewhere: Some(node),
        ..
      }) => {
        return Err(Error::Config(format!(
          "thread {t}'s turn is {node}'s loop's, which may be running it: fork the thread to resume it here"
        )));
      }
      Some(_) => {}
    }
  }
  // A message typed into a thread whose turn another node's loop has is
  // refused too, for every client: a chat here would be a second loop on
  // it (2026-10-17, `…isev`: the phone chatted beside gamer's loop). It
  // goes to that turn (`send` with `interject`), or the thread is forked.
  // One of this node's own loops is waited for, as before.
  if !resuming && let Some(t) = &thread {
    refuse_if_held_elsewhere(&ctx, t)?;
  }
  // Loops never run twice at once on a thread (a report may be waking it).
  // A new thread's too, under the ID chosen for it: a thread it spawns
  // may send it a message during this first turn (issue …-umbm).
  let lock = Some(s.detached.locks.of(this));
  // One already running: the client is told this waits for it, and an
  // interrupt meanwhile ends this chat with its message unsent; so does
  // the client leaving (a TUI quit or killed while it waited: its message
  // was sent later to no one, 2026-10-21).
  //
  // While it waits, its message and what its client queues go into the
  // loop that runs (when one runs here), woven in between its steps as
  // that loop's own client's typing is (decided 2026-10-21, after four
  // messages queued behind a turn a job's note woke were never seen by
  // it): each taken is said (`Woven`, the message itself as ID 0), and
  // one taken makes this chat end with that turn (stop `woven`), having
  // no turn of its own; what that loop ends without taking stays this
  // chat's, its message then sent as its own turn after it.
  let mut relayed: Option<chat::RelayOutcome> = None;
  let _held = match (&lock, &thread) {
    (Some(l), Some(t)) => Some(match l.try_lock() {
      Ok(held) => held,
      Err(_) => {
        let _ = tx.send(Reply::Waiting(true));
        let first = chat::Interjection {
          id: None,
          from: None,
          text: text.clone(),
          attachments: atts.clone(),
          reports: Vec::new(),
          untold: None,
          asker: None,
          relayed: None,
          scope: scope.clone(),
        };
        let on_taken = {
          let tx = tx.clone();
          move |id: Option<u64>| {
            let _ = tx.send(Reply::Woven(vec![id.unwrap_or(0)]));
          }
        };
        /// Listed while it waits (`Detachments::following`).
        struct Following<'a>(&'a Shared, chat::Steer);
        impl Drop for Following<'_> {
          fn drop(&mut self) {
            let mut following = self.0.detached.following.lock().expect("following lock");
            following.retain(|c| !c.same(&self.1));
          }
        }
        s.detached
          .following
          .lock()
          .expect("following lock")
          .push(steer.clone());
        let _following = Following(s, steer.clone());
        let mut relaying = false;
        let mut look = tokio::time::interval(Duration::from_millis(250));
        let held = loop {
          // A loop may start on it after this began waiting (one being
          // set up holds the lock before it steers).
          if !relaying && let Some(to) = crate::detached::running_steer(s, t) {
            relaying = steer.relay(to, first.clone(), on_taken.clone());
          }
          tokio::select! {
            held = l.lock() => break held,
            () = steer.stopped() => {
              if steer.relayed_first() {
                // Its message is in the turn that runs: the interrupt is
                // for that turn, and this chat ends with it.
                if let Some(to) = steer.relaying_to() {
                  to.interrupt();
                }
                let held = l.lock().await;
                relayed = steer.unrelay();
                break held;
              }
              steer.unrelay();
              return Ok(Reply::Unsent);
            }
            () = steer.left() => {
              // Gone: what that loop took stays in it, the rest is not
              // sent (no one is there to see it go).
              steer.unrelay();
              return Ok(Reply::Unsent);
            }
            _ = look.tick(), if !relaying => {}
          }
        };
        if relaying && relayed.is_none() {
          relayed = steer.unrelay();
        }
        let _ = tx.send(Reply::Waiting(false));
        held
      }
    }),
    // A new thread: nothing else knows its ID yet, so nothing holds it;
    // held from here, what is sent to it waits for this turn.
    (Some(l), None) => Some(l.lock().await),
    (None, _) => None,
  };
  if let Some(outcome) = relayed {
    if outcome.taken.contains(&None) {
      // Its message went into the turn that ran: nothing more to send.
      // What that turn did not take is still the client's (never said
      // woven), which it sends after.
      let t = thread.as_ref().expect("relayed on a thread");
      let segment = chat::history(&ctx, t)?
        .last_segment
        .map(|s| s.to_string())
        .unwrap_or_default();
      let stop = if steer.interrupted() {
        "interrupted"
      } else {
        "woven"
      };
      let thread_usd = crate::detached::spent_by_chain(s, t, None).and_then(|(_, u)| u);
      return Ok(Reply::ChatDone {
        thread: t.to_string(),
        segment,
        model: full_model.clone(),
        stop: stop.into(),
        input_tokens: 0,
        output_tokens: 0,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        usd: None,
        forked: false,
        thread_usd,
      });
    }
    // Not taken: its own turn now, with what was queued behind it.
    for i in outcome.back.into_iter().filter(|i| i.id.is_some()) {
      steer.push(i);
    }
  }
  // When the turn began, for what memory observes after it; and the
  // memories recalled for this message unasked.
  let since = jiff::Timestamp::now();
  // Whether it is in the open, for the whole of it: decided before
  // anything is recalled.
  let turn = if resuming {
    crate::spaces::open::resumed(s, &ctx, this)
  } else {
    crate::spaces::open::turn(s, this, None)
  };
  let note = match thread.as_ref().or(new_id.as_ref()) {
    // Nor in a thread open to a space: what it says goes to others.
    Some(t) if !on_device && s.memory.available() && !resuming && !turn.is_open() => {
      let n = match &thread {
        Some(t) => chat::thread_events(&ctx, t).map_or(0, |e| chat::numbered(&e)),
        None => 0,
      };
      let place = format!("{}:{t}#m{}", root.repo(), n + 1);
      s.memory.before_turn(state, &root, t, &place, &text).await
    }
    _ => None,
  };
  let recalled = note
    .as_ref()
    .map(|n| (n.block.clone(), n.handles.clone(), Some(n.measures.clone())));
  let mut fetched = false;
  let mut compacted = false;
  // Notes for the thread (a background job ended, a report came) are woven
  // into this loop while it runs.
  let mut steering = thread
    .as_ref()
    .or(new_id.as_ref())
    .map(|t| crate::detached::Steering::new(s, t, steer.clone()));
  if let Some(t) = thread.as_ref()
    && state
      .index
      .lock()
      .expect("index lock")
      .is_deleted(t)
      .unwrap_or(false)
  {
    return Err(Error::Config("that thread was deleted".into()));
  }
  let record_cwd =
    (thread.is_none() && matches!(place, Place::Project(_)) && !crate::clones::keeps_clones())
      .then(|| start.as_ref().map(|d| d.display().to_string()))
      .flatten();
  loop {
    let input = ChatInput {
      thread: thread.clone(),
      id: new_id.clone(),
      text: text.clone(),
      attachments: atts.clone(),
      provider: provider.clone(),
      model: model.clone(),
      system: system.clone(),
      from: None,
      detached: None,
      limits: chat::Limits {
        steps: Some(s.chat_steps()),
        ..Default::default()
      },
      recalled: recalled.clone(),
      instruction: None,
      context: (!on_device).then(|| context.clone()),
      folder: folder.clone(),
      cwd: record_cwd.clone(),
      steer: Some(steer.clone()),
      spoken,
      scope: scope.clone(),
      room_turn: None,
      window: crate::window::known(s, &full_model),
      ttl_secs,
      open: turn.open(),
    };
    let mut on_event = |e: ChatEvent| {
      // Followed from other nodes too (a phone that has it run here).
      s.live.event(&live_key, &e);
      let _ = match e {
        ChatEvent::Thread(t) => tx.send(Reply::Thread(t.to_string())),
        ChatEvent::Woven(ids) => tx.send(Reply::Woven(ids)),
        // Its client knows the text by the ID.
        ChatEvent::Typed(_) => Ok(()),
        ChatEvent::Note(text) => tx.send(Reply::Note(text)),
        ChatEvent::Text(t) => tx.send(Reply::Text(t)),
        ChatEvent::Thinking(t) => tx.send(Reply::Thinking(t)),
        ChatEvent::ToolCall { name, input } => {
          tx.send(Reply::ToolCall(call_summary(&name, &input)))
        }
        ChatEvent::ToolResult { ok, output, .. } => tx.send(Reply::ToolResult { ok, output }),
        ChatEvent::App { manifest, name } => tx.send(crate::apps::shown(s, &manifest, name)),
        ChatEvent::Retry(why) => tx.send(Reply::Retry(why)),
        ChatEvent::Status(what) => tx.send(Reply::ModelStatus(what)),
      };
    };
    let sent = match (resuming, &thread) {
      (true, Some(t)) => {
        let _ = tx.send(Reply::Thread(t.to_string()));
        chat::resume(
          &ctx,
          t,
          &provider,
          &model,
          input.limits,
          &tools,
          Some(steer.clone()),
          crate::window::known(s, &full_model),
          turn.open(),
          &mut on_event,
        )
        .await
        .and_then(|o| {
          o.ok_or_else(|| Error::Config(format!("nothing to resume: thread {t}'s last turn ended")))
        })
      }
      // Stopped while the turn was set up (catching up, recalling, a
      // client's Stop a moment after its Send): nothing was written yet,
      // so the message is not sent, as one stopped while it waited for
      // another turn (`Unsent`: its client puts it back). Sent, it would
      // be written with an `interrupted` and nothing after it, a message
      // with no reply and no word why (issue …-4kvb). A suspension still
      // writes it, to be resumed.
      _ if !compacted
        && !steer.suspended()
        && (steer.interrupted() || s.detached.is_stopping()) =>
      {
        return Ok(Reply::Unsent);
      }
      _ => crate::heap::on_heap(|| chat::send(&ctx, input, &tools, &mut on_event)).await,
    };
    // Messages sent to the thread and woven in: their senders hear its
    // reply (a chat writes no report of its own).
    let askers = steer.askers();
    if !askers.is_empty()
      && let Some(t) = thread.as_ref().or(new_id.as_ref())
    {
      crate::detached::answer_askers(s, &root, t, &sent, askers, None);
    }
    match sent {
      Ok(o) => {
        drop(steering.take());
        // The model picked is the thread's from now: the turns nobody
        // types and other nodes continuing it run on it. Kept as the turn
        // started (above); again here for the thread it ended in, when it
        // compacted into a new one (no write when it already is).
        if picked.is_some()
          && let Err(e) = crate::meta::keep_model(s, &o.thread, &full_model)
        {
          eprintln!("thread {}: its model not kept: {e}", o.thread);
        }
        let mut done = o.clone();
        if !on_device && s.memory.available() {
          let shown = note.as_ref().map(|n| n.shown.clone()).unwrap_or_default();
          let answered =
            o.end == chat::End::Answered && !matches!(o.stop, StopReason::Refusal { .. });
          // Not in the open: an afterthought is recalled unasked too.
          if answered
            && !steer.interrupted()
            && !turn.is_open()
            && s.memory.may_follow_up(&o.thread)
          {
            // What the exchange surfaced may be worth an afterthought.
            let fresh = s
              .memory
              .after_turn(state, &root, &o.thread, since, shown, &o.text)
              .await
              .unwrap_or(0);
            if fresh > 0
              && let Some(f) = follow_up(
                s,
                &ctx,
                &root,
                &o.thread,
                &input_of(
                  &provider,
                  &model,
                  &context,
                  crate::window::known(s, &full_model),
                ),
                &tools,
                tx,
              )
              .await
            {
              done.usage.input_tokens += f.usage.input_tokens;
              done.usage.output_tokens += f.usage.output_tokens;
              done.usage.cache_read_tokens += f.usage.cache_read_tokens;
              done.usage.cache_write_tokens += f.usage.cache_write_tokens;
              done.usage.cache_write_1h_tokens += f.usage.cache_write_1h_tokens;
              done.usd = match (done.usd, f.usd) {
                (Some(a), Some(b)) => Some(a + b),
                (a, b) => a.or(b),
              };
              done.segment = f.segment;
            }
          } else {
            // Remembering happens after the answer is out.
            let (m, st, root, t) = (
              s.memory.clone(),
              state.clone(),
              root.clone(),
              o.thread.clone(),
            );
            let answer = o.text.clone();
            tokio::spawn(async move {
              let _ = m.after_turn(&st, &root, &t, since, shown, &answer).await;
            });
          }
          let s = s.clone();
          tokio::spawn(async move { sleep_memory(&s).await });
        }
        // The thread runs here now: reports held for it come to it here.
        crate::weave::deliver(s);
        // Its digest, when it said enough since the last (design §2.25).
        crate::digests::after_turn(s, &o.thread);
        // A new chat gets a title from its first exchange.
        if thread.is_none() && o.end == chat::End::Answered {
          crate::meta::title_later(
            s,
            o.thread.clone(),
            text.clone(),
            o.text.clone(),
            full_model.clone(),
          );
        }
        let thread_usd =
          crate::detached::spent_by_chain(s, &done.thread, None).and_then(|(_, u)| u);
        // Its client watched the turn end: the user saw it (loose ends).
        if let Err(e) = crate::loose::opened(s, &done.thread) {
          eprintln!("thread {}: not marked opened: {e}", done.thread);
        }
        return Ok(Reply::ChatDone {
          thread: done.thread.to_string(),
          segment: done.segment.to_string(),
          model: done.model,
          stop: stop_text(&done.stop),
          input_tokens: done.usage.input_tokens,
          output_tokens: done.usage.output_tokens,
          cache_read_tokens: done.usage.cache_read_tokens,
          cache_write_tokens: done.usage.cache_write_tokens,
          usd: done.usd,
          forked: done.forked,
          thread_usd,
        });
      }
      Err(Error::MissingBlobs(hashes)) if !fetched => {
        fetched = true;
        let n = fetch_blobs(s, &hashes).await;
        let _ = tx.send(Reply::Fetched(n));
      }
      // Too long for the model after all: compacted, and tried again once.
      Err(e)
        if !on_device
          && !compacted
          && !matches!(e, Error::Kept { .. })
          && crate::fork::too_long(&e)
          && thread.is_some() =>
      {
        compacted = true;
        let _ = tx.send(Reply::Note(compacting_note(s, &full_model).await));
        let t = thread.clone().expect("checked");
        let (new, said) = crate::fork::compact(s, &t, &full_model).await?;
        let _ = tx.send(Reply::Compacted(said));
        // Its lock too (newer after older, as everywhere): nothing runs
        // the new thread beside this turn.
        compaction_locks.push(s.detached.locks.of(&new).lock_owned().await);
        // Rebuild tools and context for the compacted successor so its live
        // mode, thread ID, and sandbox follow `new` rather than `t`.
        let start = s.start_dir(&place, cwd.as_deref().map(Path::new), Some(&new));
        let prev_user = selection.user.clone();
        let prev_profiles = selection.profiles.clone();
        selection = s.selection(&place, start.as_deref(), Some(&new));
        selection.user = prev_user;
        selection.profiles = prev_profiles;
        tools = s.shell_tools(
          &root,
          &place,
          s.read_only(&new),
          Some(&new),
          start.as_deref(),
          approver.clone(),
          (!env.is_empty()).then_some(env.as_slice()),
          &selection,
        );
        tools.asks_more_steps = true;
        tools.model = full_model.clone();
        context = s.context(&place, start.as_deref(), &selection, Some(&new));
        turn.moved_to(&new);
        thread = Some(new);
      }
      Err(e) => return Err(e),
    }
  }
}

/// Refuses a message typed into `thread` when another node's loop has its
/// turn (`chat::unfinished` names that node, as for a Resume): a chat here
/// would be a second loop on it, which forks it unsaid. Says which node,
/// and the two ways on: send it to that turn (`interject`), or fork.
/// A turn of this node's own (a detached loop here) is not refused: the
/// chat waits for it.
fn refuse_if_held_elsewhere(ctx: &ChatContext<'_>, thread: &RecordId) -> Result<()> {
  if let Some(chat::Unfinished {
    elsewhere: Some(node),
    ..
  }) = chat::unfinished(ctx, thread)?
    && node != ctx.node.as_str()
  {
    return Err(Error::Config(format!(
      "thread {thread}'s turn is {node}'s: its loop may be running it there, and a chat here \
       would be a second loop on it. Send the message to that turn instead (`stitch send \
       {thread} --interject`; `send` with `interject`), or fork the thread to go on here"
    )));
  }
  Ok(())
}

/// What the client is told when a thread is compacted.
async fn compacting_note(s: &Shared, model: &str) -> String {
  format!(
    "[This thread is near the {}k-token window of {model}: it continues in a new thread, from \
     a summary of it and its last messages. The old one stays as it was.]",
    crate::window::of(s, model).await / 1000
  )
}

/// What a follow-up runs on: the exchange's provider, model and context.
struct Turn {
  provider: stitch_providers::Provider,
  model: String,
  context: String,
  /// The model's window as this node knows it (`ChatInput::window`).
  window: Option<u64>,
}

fn input_of(
  provider: &stitch_providers::Provider,
  model: &str,
  context: &str,
  window: Option<u64>,
) -> Turn {
  Turn {
    provider: provider.clone(),
    model: model.to_owned(),
    context: context.to_owned(),
    window,
  }
}

/// Memory's afterthought: when the exchange surfaced memories that pass
/// the thread's cue, the model gets them with an instruction to add a
/// short afterthought or decline with the invisible marker (a decline is
/// written, never shown). The note is written as memory's message; the
/// instruction is not.
async fn follow_up(
  s: &Arc<Shared>,
  ctx: &ChatContext<'_>,
  root: &RecordRoot,
  thread: &RecordId,
  turn: &Turn,
  tools: &NodeTools,
  tx: &mpsc::UnboundedSender<Reply>,
) -> Option<chat::ChatOutcome> {
  let state = s.state();
  let note = s.memory.follow_up(state, root, thread)?;
  let since = jiff::Timestamp::now();
  let input = ChatInput {
    thread: Some(thread.clone()),
    id: None,
    text: String::new(),
    attachments: Vec::new(),
    provider: turn.provider.clone(),
    model: turn.model.clone(),
    system: None,
    from: Some("memory".into()),
    detached: None,
    limits: Default::default(),
    recalled: Some((
      note.block.clone(),
      note.handles.clone(),
      Some(note.measures.clone()),
    )),
    instruction: Some(crate::memory::follow_up_instruction()),
    context: Some(turn.context.clone()),
    folder: None,
    cwd: None,
    steer: None,
    spoken: false,
    scope: None,
    room_turn: None,
    window: turn.window,
    ttl_secs: None,
    // Only a turn that is not in the open has one.
    open: None,
  };
  let mut on_event = |e: ChatEvent| {
    let _ = match e {
      ChatEvent::ToolCall { name, input } => tx.send(Reply::ToolCall(call_summary(&name, &input))),
      ChatEvent::ToolResult { ok, output, .. } => tx.send(Reply::ToolResult { ok, output }),
      ChatEvent::App { manifest, name } => tx.send(crate::apps::shown(s, &manifest, name)),
      _ => Ok(()),
    };
  };
  let o = chat::send(ctx, input, tools, &mut on_event).await.ok()?;
  if !stitch_memory::marker_only(&o.text) && !o.text.trim().is_empty() {
    let _ = tx.send(Reply::Afterthought(stitch_memory::without_markers(&o.text)));
  }
  let (m, st, root, t, answer) = (
    s.memory.clone(),
    state.clone(),
    root.clone(),
    thread.clone(),
    o.text.clone(),
  );
  tokio::spawn(async move {
    let _ = m
      .after_turn(&st, &root, &t, since, note.shown, &answer)
      .await;
  });
  Some(o)
}

/// The models of `node` (this one when `None` or named): them, why some
/// providers listed none, and its default.
pub(crate) async fn models_of(
  s: &Arc<Shared>,
  node: Option<&str>,
) -> Result<(Vec<String>, Vec<String>, String)> {
  let reply = match node.filter(|n| *n != s.state().node.as_str()) {
    Some(n) => peer_models(s, n).await?,
    None => models(s).await,
  };
  match reply {
    Reply::Models {
      models,
      problems,
      default,
    } => Ok((models, problems, default)),
    Reply::Error(e) => Err(Error::Config(e)),
    other => Err(Error::Protocol(format!("unexpected answer: {other:?}"))),
  }
}

/// Most models a refusal lists.
const LISTED: usize = 40;

/// Whether `node` (this one, or a peer asked over the network) can run
/// `model`; refused with the models it can run and its default when not.
/// A node that cannot be asked (offline, an older build) is not refused:
/// the assignment waits for it, and a model it cannot run fails there.
pub(crate) async fn check_model(s: &Arc<Shared>, node: &str, model: &str) -> Result<()> {
  let reply = if node == s.state().node.as_str() {
    models(s).await
  } else {
    match peer_models(s, node).await {
      Ok(r) => r,
      Err(_) => return Ok(()),
    }
  };
  let Reply::Models {
    models,
    problems,
    default,
  } = reply
  else {
    return Ok(());
  };
  if runs_listed(s, node, &models, model) != Some(false) {
    return Ok(());
  }
  let mut can: Vec<&str> = models.iter().take(LISTED).map(String::as_str).collect();
  if models.len() > LISTED {
    can.push("…");
  }
  Err(Error::Config(format!(
    "{node} cannot run {model}. It runs: {} (its default: {default}).{} Name one of those, or \
     leave the model out for its default.",
    if can.is_empty() {
      "nothing it can list".to_owned()
    } else {
      can.join(", ")
    },
    if problems.is_empty() {
      String::new()
    } else {
      format!(" Not listed: {}.", problems.join("; "))
    }
  )))
}

/// Whether `node` runs `model` by its list: `Some(true)` listed,
/// `Some(false)` not (its provider listed others, or this node has no
/// such provider), `None` when the list cannot say (a provider that
/// could not list its models, a local server without a models endpoint,
/// may still run it).
fn runs_listed(s: &Shared, node: &str, models: &[String], model: &str) -> Option<bool> {
  if models.iter().any(|m| m == model) {
    return Some(true);
  }
  let provider = model.split_once('/').map_or(model, |(p, _)| p);
  // A variant of a listed model (OpenRouter's `…:nitro`, `…:floor`) is
  // run where the model is.
  if provider == "openrouter"
    && let Some((base, _)) = model.rsplit_once(':')
    && models.iter().any(|m| m == base)
  {
    return Some(true);
  }
  let listed = models
    .iter()
    .any(|m| m.split_once('/').is_some_and(|(p, _)| p == provider));
  let unknown = node == s.state().node.as_str() && s.config.provider_config(provider).is_none();
  if listed || unknown { Some(false) } else { None }
}

/// Whether `node` (this one, or a peer asked) runs `model`, by its list
/// (`runs_listed`); `None` also when it cannot be asked.
pub(crate) async fn lists_model(s: &Arc<Shared>, node: &str, model: &str) -> Option<bool> {
  let reply = if node == s.state().node.as_str() {
    models(s).await
  } else {
    peer_models(s, node).await.ok()?
  };
  match reply {
    Reply::Models { models, .. } => runs_listed(s, node, &models, model),
    _ => None,
  }
}

/// How long a model list is reused.
const MODELS_FOR: Duration = Duration::from_secs(600);

/// The models of every configured provider (the built-in ones too), asked
/// at once; a provider without credentials, or that fails, says why.
///
/// Each provider's answer is reused for `MODELS_FOR`, except one without
/// credentials: it is asked again each time, so a key or sign-in added
/// while the node runs (the app's settings, `stitch auth`) shows at once.
async fn models(s: &Arc<Shared>) -> Reply {
  let mut cached = s.models.lock().await;
  let mut names: Vec<String> = s.config.providers.keys().cloned().collect();
  for n in [
    "anthropic",
    "openai",
    "grok",
    "gemini",
    "kimi",
    "deepseek",
    "openrouter",
    crate::config::ANTIGRAVITY,
    crate::local::KIND,
  ] {
    if !names.iter().any(|x| x == n) {
      names.push(n.into());
    }
  }
  if crate::mobile::available(&s.data) && !names.iter().any(|n| n == crate::mobile::KIND) {
    names.push(crate::mobile::KIND.into());
  }
  let fresh = |name: &String| {
    if matches!(name.as_str(), crate::mobile::KIND | crate::local::KIND) {
      return false;
    }
    cached
      .get(name)
      .is_some_and(|(at, _)| at.elapsed() < MODELS_FOR)
  };
  // A task each: finding a provider's credentials may block on the
  // keychain (slow the first time a new build asks), which must not stall
  // the others' requests past their timeouts.
  let asks = names.iter().filter(|n| !fresh(n)).cloned().map(|name| {
    let s = s.clone();
    tokio::spawn(async move {
      let probe = format!("{name}/-");
      let listed = match s.config.resolve_authenticated(&s.data, Some(&probe)).await {
        Ok((provider, _, _)) => {
          match tokio::time::timeout(Duration::from_secs(15), provider.models()).await {
            Ok(r) => r.map_err(|e| e.to_string()),
            Err(_) => Err("timed out".into()),
          }
        }
        Err(e) => Err(e.to_string()),
      };
      (name, listed)
    })
  });
  let mut answers: std::collections::HashMap<String, std::result::Result<Vec<String>, String>> =
    Default::default();
  let mut problems = Vec::new();
  for asked in futures_util::future::join_all(asks).await {
    match asked {
      Ok((name, listed)) => {
        // Only a list is kept: a provider without credentials, or whose
        // listing failed, is asked again next time.
        if let Ok(ids) = &listed
          && !ids.is_empty()
        {
          cached.insert(name.clone(), (std::time::Instant::now(), ids.clone()));
        } else {
          cached.remove(&name);
        }
        answers.insert(name, listed);
      }
      Err(e) => problems.push(format!("a provider's listing failed: {e}")),
    }
  }
  let mut models = Vec::new();
  for name in &names {
    let listed = match answers.remove(name) {
      Some(l) => l,
      None => match cached.get(name) {
        Some((_, ids)) => Ok(ids.clone()),
        None => continue,
      },
    };
    match listed {
      Ok(ids) if ids.is_empty() => problems.push(format!("{name}: no models listed")),
      Ok(ids) => models.extend(ids.into_iter().map(|m| format!("{name}/{m}"))),
      Err(e) => problems.push(format!("{name}: {e}")),
    }
  }
  let default = crate::modelset::default_model(s, None).await;
  Reply::Models {
    models,
    problems,
    default,
  }
}

/// What one node asks another, on the network (new questions go last).
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) enum Question {
  /// Its models, as `Request::Models` answers them.
  Models,
  /// Run a tool of a server it shares (design §2.14): `Reply::ToolDone`.
  CallTool(crate::remote::CallTool),
  /// A directory there as the place of a thread spawned to it
  /// (`weave::resolve_place`): `Reply::Lines` with the `weave::Found` as
  /// JSON, or `Reply::Error`.
  Place(String),
  /// What the loops on a thread here streamed from `after` on, waited for
  /// a while (`live::Live::follow`); `after` `None`: where its feed stands.
  /// `Reply::Lines` with the `live::Followed` as JSON (design §2.7,
  /// "Continue on another node").
  Follow {
    thread: String,
    after: Option<u64>,
    assignment: Option<String>,
  },
  /// Stops the loop running on a thread here: the user stopped the turn
  /// on the node that follows it. For a room, its round; a message of one
  /// this node runs (its assignment) may be named instead. `Reply::Ok`.
  Interrupt(String),
  /// Whether this node runs programs (shells): a thread can be set to run
  /// on it (design §2.7, "Continue on another node"). `Reply::Lines`:
  /// `yes`, or `no` and why; then, since 2026-11-09, `platform: <os>
  /// <arch>` and `default: <model>` (`elsewhere::answer_runs`).
  Runs,
  /// The step a thread's loop here runs the calls of now
  /// (`Request::InFlight`): `Reply::Lines`, it as JSON, or none.
  InFlight(String),
  /// The user pressed an action button this node offered (design §2.30,
  /// `Request::Press`): run here, `Reply::Lines` with the
  /// `actions::Pressed` as JSON, or `Reply::Error`.
  Press {
    thread: String,
    set: String,
    item: u32,
  },
  /// A phone says how a call this node rang went (`call_user`, design
  /// §2.3, "Calls"): `outcome` `answered`, `declined`, `missed` or
  /// `failed`. `Reply::Lines`, or `Reply::Error`.
  Ring { call: String, outcome: String },
  /// A remote browser waiting to sign in on this node (design §2.24,
  /// "Remote browser login"): `Reply::Lines` with the
  /// `apps::remote::WebLoginPending` as JSON, or `Reply::Error`.
  WebLoginInspect { challenge: String },
  /// Lets it in for `ttl_secs` (clamped), or denies it (`ttl_secs` 0), as
  /// the asking node's user: `Reply::Lines` with the
  /// `apps::remote::WebSessionInfo` as JSON; `Reply::Ok` for a denial.
  WebLoginApprove {
    challenge: String,
    ttl_secs: u64,
    label: Option<String>,
    read_only: bool,
  },
  /// This node's remote browser sessions: `Reply::Lines`, one JSON array.
  WebSessions,
  /// Revokes one (by ID) or all: `Reply::Lines`, how many.
  WebSessionRevoke { id: Option<String> },
  /// Lets a browser in through a web gateway (design §2.24, "Through a
  /// web gateway"), as the asking node's user: this node dials the
  /// gateway and runs the end-to-end handshake (`apps::relay`).
  /// `Reply::Lines` with the `apps::remote::WebSessionInfo` as JSON once
  /// the browser confirmed the keys, or `Reply::Error`.
  WebRelayConnect {
    gateway: String,
    room: String,
    ticket: String,
    browser_pk: String,
    psk: String,
    ttl_secs: u64,
    label: Option<String>,
    read_only: bool,
  },
  /// The effective chat model on this node (`Request::EffectiveModel`, design
  /// §2.7, "A thread's model"): `Reply::Lines` with one `provider/model`.
  EffectiveModel {
    thread: Option<String>,
    place: Option<String>,
    model: Option<String>,
  },
  /// A role's pool on this node, or its user's bag moved on (`action`:
  /// `pool` or `reroll`, as `stitch model`'s request takes them; design
  /// §2.7, "Pools"): a client rerolls the bag of the node its chat will
  /// run on. `Reply::Lines`.
  ModelRole {
    action: String,
    role: String,
    place: Option<String>,
  },
  /// Stage a file or directory on this node into its blob store for a direct
  /// transfer (`transfer::answer_stage`): `Reply::Lines` with
  /// `transfer::TransferManifest` as JSON.
  TransferStage {
    path: String,
    caller: Option<crate::transfer::TransferCaller>,
  },
  /// Pull a staged transfer's blobs from `from_peer` (else the asking peer)
  /// and materialize them at `dest` (`transfer::answer_receive`):
  /// `Reply::Lines` with `transfer::TransferResult` as JSON.
  TransferReceive {
    manifest: String,
    dest: String,
    overwrite: bool,
    from_peer: Option<String>,
    caller: Option<crate::transfer::TransferCaller>,
  },
  /// Remove transient blobs that `TransferStage` newly added to this node's
  /// blob store (`transfer::answer_cleanup`): `Reply::Ok`.
  TransferCleanup { hashes: Vec<[u8; 32]> },
  /// Whether this node runs a room's round for another (design §2.27, an
  /// assignment with `room_round`): `Reply::Lines`, `yes`, or `no` and why
  /// (it runs no programs). A node from before the question would leave the
  /// message untaken.
  RoomRounds,
  /// Idempotently release a direct-source transfer lease created by
  /// `TransferStage` (`transfer::answer_release`): `Reply::Ok`.
  TransferRelease { lease: u64 },
  /// Local-only CPU snapshot for a paired dashboard; never fans out.
  Cpu,
  /// The user stopped `assignment`, a message given to this node for
  /// `thread` (`round`: a room, whose record may not be here yet; else a
  /// thread that runs here): it alone, and what it is about to join
  /// (`joins`), so it may be asked again until it is answered
  /// (`elsewhere::answer_stop`). `Reply::Ok`: heard, or over already. A
  /// node from before the question is asked `Interrupt`.
  Stop {
    thread: String,
    assignment: String,
    round: bool,
    joins: bool,
  },
  /// Cached power source and charge for a paired dashboard.
  Power,
  /// Threads, rooms and queued turns currently active in memory on this node
  /// (with any in-flight tool call), for other nodes' lists and dashboards:
  /// `Reply::Lines` with `Vec<elsewhere::WorkingEntry>` as JSON. Never fans
  /// out.
  Working,
}

/// Answers `peer`'s question with a `Reply`, postcard-encoded.
async fn answer(s: &Arc<Shared>, peer: &str, question: &[u8]) -> Vec<u8> {
  let reply = match postcard::from_bytes::<Question>(question) {
    Ok(Question::Follow {
      thread,
      after,
      assignment,
    }) => crate::elsewhere::answer_follow(s, &thread, after, assignment.as_deref()).await,
    Ok(Question::Interrupt(thread)) => crate::elsewhere::answer_interrupt(s, &thread),
    Ok(Question::Runs) => crate::elsewhere::answer_runs(s).await,
    Ok(Question::Cpu) => crate::cpu::answer(s).await,
    Ok(Question::Power) => crate::availability::answer(s),
    Ok(Question::Working) => crate::elsewhere::answer_working(s).await,
    Ok(Question::InFlight(thread)) => crate::elsewhere::answer_in_flight(s, &thread),
    Ok(Question::Press { thread, set, item }) => {
      crate::elsewhere::answer_press(s, &thread, &set, item).await
    }
    Ok(Question::Ring { call, outcome }) => crate::rings::answer(s, &call, &outcome),
    Ok(Question::Models) => models(s).await,
    Ok(Question::CallTool(call)) => crate::remote::answer(s, peer, call).await,
    Ok(Question::Place(path)) => match crate::weave::resolve_place(s, &path) {
      Ok(r) => Reply::Lines(vec![serde_json::to_string(&r.found()).unwrap_or_default()]),
      Err(e) => Reply::Error(e.to_string()),
    },
    Ok(
      q @ (Question::WebLoginInspect { .. }
      | Question::WebLoginApprove { .. }
      | Question::WebSessions
      | Question::WebSessionRevoke { .. }),
    ) => crate::apps::remote::answer(s, peer, q),
    Ok(q @ Question::WebRelayConnect { .. }) => crate::apps::relay::answer(s, peer, q).await,
    Ok(Question::EffectiveModel {
      thread,
      place,
      model,
    }) => {
      crate::elsewhere::answer_effective_model(
        s,
        thread.as_deref(),
        place.as_deref(),
        model.as_deref(),
      )
      .await
    }
    Ok(Question::ModelRole {
      action,
      role,
      place,
    }) => crate::elsewhere::answer_model_role(s, &action, &role, place.as_deref()).await,
    Ok(Question::TransferStage { path, caller }) => {
      crate::transfer::answer_stage(s, peer, &path, caller.as_ref()).await
    }
    Ok(Question::TransferReceive {
      manifest,
      dest,
      overwrite,
      from_peer,
      caller,
    }) => {
      crate::transfer::answer_receive(
        s,
        peer,
        &manifest,
        &dest,
        overwrite,
        from_peer.as_deref(),
        caller.as_ref(),
      )
      .await
    }
    Ok(Question::TransferCleanup { hashes }) => crate::transfer::answer_cleanup(s, &hashes),
    Ok(Question::RoomRounds) => crate::elsewhere::answer_rounds(s),
    Ok(Question::TransferRelease { lease }) => crate::transfer::answer_release(s, lease),
    Ok(Question::Stop {
      thread,
      assignment,
      round,
      joins,
    }) => crate::elsewhere::answer_stop(s, &thread, &assignment, round, joins),
    Err(e) => Reply::Error(format!("a question this node does not know: {e}")),
  };
  postcard::to_stdvec(&reply).unwrap_or_default()
}

/// A directory on the peer `node` as a place (`Question::Place`): `None`
/// when it cannot say (unreachable, or a node from before the question),
/// an error when it is not a directory there.
pub(crate) async fn peer_place(
  s: &Arc<Shared>,
  node: &str,
  path: &str,
) -> Result<Option<crate::weave::Found>> {
  let state = s.state().clone();
  let name = node.to_owned();
  let Ok(Ok(Some(peer))) = tokio::task::spawn_blocking(move || state.find_peer(&name)).await else {
    return Ok(None);
  };
  let (Ok(addr), Some(net)) = (peer.addr(), s.net()) else {
    return Ok(None);
  };
  let question = postcard::to_stdvec(&Question::Place(path.to_owned()))
    .map_err(|e| Error::Protocol(e.to_string()))?;
  let Ok(Ok(asked)) = tokio::time::timeout(Duration::from_secs(15), net.ask(addr, question)).await
  else {
    return Ok(None);
  };
  match postcard::from_bytes::<Reply>(&asked) {
    Ok(Reply::Lines(lines)) => Ok(lines.first().and_then(|l| serde_json::from_str(l).ok())),
    Ok(Reply::Error(e)) if e.starts_with("a question this node does not know") => Ok(None),
    Ok(Reply::Error(e)) => Err(Error::Config(e)),
    _ => Ok(None),
  }
}

/// The models of the peer `node`, asked of it.
async fn peer_models(s: &Arc<Shared>, node: &str) -> Result<Reply> {
  let state = s.state().clone();
  let name = node.to_owned();
  let peer = tokio::task::spawn_blocking(move || state.find_peer(&name))
    .await
    .map_err(|e| Error::Config(e.to_string()))??
    .ok_or_else(|| Error::Config(format!("no peer `{node}`")))?;
  let question =
    postcard::to_stdvec(&Question::Models).map_err(|e| Error::Protocol(e.to_string()))?;
  // The peer asks each of its providers, for 15 seconds at most.
  let asked = tokio::time::timeout(
    Duration::from_secs(30),
    s.need_net()?.ask(peer.addr()?, question),
  )
  .await
  .map_err(|_| Error::Config(format!("{node} did not answer in time")))??;
  postcard::from_bytes(&asked).map_err(|e| Error::Protocol(format!("{node}'s answer: {e}")))
}

/// Takes a thread out of memory or brings it back; a thread brought back
/// is observed in the background.
async fn remember(s: &Arc<Shared>, thread: &str, on: bool, cwd: Option<&str>) -> Result<Reply> {
  if !s.memory.available() {
    return Err(Error::Config(
      "memory is not installed on this node (`stitch memory install`)".into(),
    ));
  }
  let here = s.place_of_dir(cwd);
  let t: RecordId = match thread {
    "last" => s
      .last_thread(&here.0)?
      .ok_or_else(|| Error::Config("no thread yet".into()))?,
    id => id.parse()?,
  };
  let (root, _) = s.thread_place(&t)?;
  let changed = s.memory.remember(s.state(), &root, &t, on)?;
  if on {
    let (m, st, t2) = (s.memory.clone(), s.state().clone(), t.clone());
    tokio::spawn(async move {
      let _ = m.heal(&st, &root, &t2, jiff::Timestamp::now()).await;
    });
  }
  Ok(Reply::Lines(vec![match (on, changed) {
    (true, true) => format!("thread {t} is in memory again; its messages are being remembered"),
    (true, false) => format!("thread {t} is in memory"),
    (false, true) => format!("thread {t} is out of memory: never remembered, never recalled"),
    (false, false) => format!("thread {t} is already out of memory"),
  }]))
}

/// The held threads (something is off for them) Otter ran a program for, and
/// the ceilings of the schedules whose checks ran one (`Shared::held_to`).
#[derive(Default)]
struct HeldPrograms {
  threads: std::collections::BTreeSet<RecordId>,
  checks: crate::toolset::Ceilings,
}

/// What a caller on the socket is held to (`Shared::held_to`).
#[derive(Default)]
pub(crate) struct Held {
  pub(crate) ceilings: crate::toolset::Ceilings,
  /// The thread the user is asked as.
  by: Option<RecordId>,
}

/// The other end of a connection, for what is held to its limits: one that
/// cannot be told may be a held thread's command that exited, so what it
/// asked is refused.
async fn told(s: &Arc<Shared>, peer: crate::peer::Peer) -> Result<crate::peer::Caller> {
  crate::peer::told(s, peer).await.ok_or_else(|| {
    Error::Config(
      "the calling process cannot be told; it must stay until its request is answered".into(),
    )
  })
}

/// `Shared::held_to`, of the other end of a connection.
async fn held(s: &Arc<Shared>, peer: crate::peer::Peer) -> Result<Held> {
  s.held_to(&told(s, peer).await?)
}

/// Refuses entries turning on what only the user may (`self_improve`), from
/// anyone else.
async fn refuse_guarded(s: &Arc<Shared>, peer: crate::peer::Peer, tools: &[String]) -> Result<()> {
  match crate::toolset::enables_guarded(&crate::toolset::parse_all(tools)?) {
    Some(g) if !told(s, peer).await?.is_user() => Err(crate::toolset::not_handed_on(g)),
    _ => Ok(()),
  }
}

/// What a chat started by `peer` may not go past, when it is not the
/// user's; changing an existing thread's sets with it asks the user first.
async fn chat_ceilings(
  s: &Arc<Shared>,
  peer: crate::peer::Peer,
  req: &Request,
) -> Result<crate::toolset::Ceilings> {
  let Request::Chat {
    thread,
    tools,
    skills,
    ..
  } = req
  else {
    return Ok(Default::default());
  };
  refuse_guarded(s, peer, tools).await?;
  if let Some(t) = thread {
    if !(tools.is_empty() && skills.is_empty()) {
      let what = format!("change {t}'s tools and skills");
      asks_beyond(s, peer, &what, tools, skills).await?;
    }
    return Ok(Default::default());
  }
  Ok(held(s, peer).await?.ceilings)
}

/// A thread something was turned off for does not turn it on again from
/// its shell, for itself or another: what would is asked of the user,
/// whatever the approval mode. The user, and a thread nothing holds, are
/// not asked here.
async fn asks_beyond(
  s: &Arc<Shared>,
  peer: crate::peer::Peer,
  what: &str,
  tools: &[String],
  skills: &[String],
) -> Result<()> {
  // Refused as it would be written, before the user is asked.
  s.tool_entries(tools)?;
  let held = held(s, peer).await?;
  if held.ceilings.is_empty() {
    return Ok(());
  }
  let Some(t) = &held.by else {
    // A check's program: there is no thread to ask the user in.
    return Err(Error::Config(format!(
      "{what}: only the user does, not a schedule's check with tools turned off"
    )));
  };
  let said: Vec<String> = (tools.iter().cloned())
    .chain(skills.iter().map(|k| format!("skill {k}")))
    .collect();
  crate::hazard::ask_user(s, t, &format!("{what}: {}", said.join(" "))).await
}

/// A thread's tool and skill sets (`Request::Toolset`): the changes given
/// written first; without a thread, a new one's in the place of `cwd`,
/// the changes applied but not written.
fn toolset(
  s: &Arc<Shared>,
  thread: Option<&str>,
  cwd: Option<&str>,
  global: bool,
  tools: &[String],
  skills: &[String],
) -> Result<Reply> {
  let sets = crate::toolset::Changes {
    tools: s.tool_entries(tools)?,
    skills: crate::toolset::parse_all(skills)?,
    ceilings: Default::default(),
  };
  let here = s.place_of_dir(cwd);
  let thread: Option<RecordId> = match thread {
    None => None,
    Some("last") => Some(
      s.last_thread(&here.0)?
        .ok_or_else(|| Error::Config("no thread yet".into()))?,
    ),
    // Compacted since: the thread it goes on in, whose sets count.
    Some(id) => Some(crate::fork::current(s, &id.parse()?)),
  };
  let state = s.state();
  let (place, selection) = match &thread {
    Some(t) => {
      let (root, place) = s.thread_place(t)?;
      crate::toolset::write_changes(&root, &state.index, &state.node, t, &sets)?;
      let start = s.start_dir(&place, cwd.map(Path::new), Some(t));
      (
        place.clone(),
        s.selection(&place, start.as_deref(), Some(t)),
      )
    }
    None => {
      let place = if global {
        Place::Global
      } else {
        here.0.clone()
      };
      let start = s.start_dir(&place, cwd.map(Path::new), None);
      let mut sel = s.selection(&place, start.as_deref(), None);
      sel.tools.extend(sets.tools);
      sel.skills.extend(sets.skills);
      (place, sel)
    }
  };
  let (tools, skills) = s.set_items(&place, &selection);
  Ok(Reply::Toolset {
    thread: thread.map(|t| t.to_string()),
    tools,
    skills,
  })
}

/// A session's output streaming to an attached client; it stops with the
/// connection, however that ends.
struct Streaming(JoinHandle<()>);

impl Drop for Streaming {
  fn drop(&mut self) {
    self.0.abort();
  }
}

/// Approvals waiting on this connection's client.
pub(crate) type Waiting = Arc<Mutex<HashMap<u64, tokio::sync::oneshot::Sender<Decision>>>>;

/// A chat's approvals: `question` records, as a detached thread's are,
/// asked on the client's connection as well. A client that leaves answers
/// nothing: the question waits on the attention list, so the turn goes on
/// (design §2.3). A question that is the user's alone is asked on the
/// connection only when its `peer` is the user, as `Request::Answer`.
fn approver(
  s: Arc<Shared>,
  tx: mpsc::UnboundedSender<Reply>,
  waiting: Waiting,
  peer: crate::peer::Peer,
) -> Approver {
  let next = Arc::new(AtomicU64::new(1));
  Arc::new(move |req: ApprovalRequest| {
    let inline = crate::detached::Inline {
      peer,
      tx: tx.clone(),
      waiting: waiting.clone(),
      id: next.fetch_add(1, Ordering::Relaxed),
    };
    let s = s.clone();
    Box::pin(async move {
      match s.thread_place(&req.thread) {
        Ok((root, _)) => crate::detached::ask(&s, &root, req, None, Some(inline)).await,
        Err(e) => Decision::decline(Some(format!("the approval could not be recorded: {e}"))),
      }
    })
  })
}

pub(crate) async fn serve<R, W>(
  s: &Arc<Shared>,
  mut r: R,
  w: W,
  peer: crate::peer::Peer,
) -> Result<()>
where
  R: tokio::io::AsyncRead + Unpin + Send + 'static,
  W: tokio::io::AsyncWrite + Unpin + Send + 'static,
{
  let first = api::read::<Request, _>(&mut r).await?;
  // A program speaking the events protocol (docs/events.md): stable JSON
  // frames, whatever this node's version; never a fixer's.
  if let Some(Request::Hello { version }) = &first
    && version == crate::events::PROTOCOL
  {
    let mut w = w;
    if crate::fixer::connection(s, peer).await != crate::fixer::Connection::Free {
      let _ = crate::events::refuse(
        &mut w,
        "the node serves no events to a fixer's commands (docs/self-improve.md §5)",
      )
      .await;
      return Ok(());
    }
    if s.embedded.as_ref().is_some_and(|e| !e.services.schedules) {
      let _ = crate::events::refuse(
        &mut w,
        "this embedded node runs no schedules nor subscriptions (`Services::schedules`)",
      )
      .await;
      return Ok(());
    }
    return crate::events::serve(s, r, w).await;
  }
  // Who connects, told from its process, once: what it is served follows
  // from that (`standing`).
  let who = crate::standing::who(s, peer).await;
  // Never recover a running command from a PID or reconnect: losing this
  // connection leaves its persisted lease protected.
  let mut storage_session = crate::storage::Session::default();
  let standing = who.standing;
  // No address with the apps' token to a connection that is not the
  // user's own: whatever the reply, whatever asked for it.
  let token = match standing {
    crate::standing::Standing::User => None,
    _ => s.apps.desktop.get().map(|d| d.secret().to_owned()),
  };
  let (tx, mut rx) = mpsc::unbounded_channel::<Reply>();
  let (screen_frame_tx, mut screen_frame_rx) = tokio::sync::watch::channel::<Option<Reply>>(None);
  let writer = tokio::spawn(async move {
    let mut w = w;
    loop {
      tokio::select! {
        biased;
        reply = rx.recv() => {
          let Some(reply) = reply else { break };
          let reply = match &token {
            Some(t) => crate::standing::untokened(reply, t),
            None => reply,
          };
          if api::write(&mut w, &reply).await.is_err() {
            break;
          }
        }
        res = screen_frame_rx.changed() => {
          if res.is_err() {
            continue;
          }
          let frame = screen_frame_rx.borrow_and_update().clone();
          if let Some(reply) = frame && api::write(&mut w, &reply).await.is_err() {
            break;
          }
        }
      }
    }
  });
  match first {
    Some(Request::Hello { version }) => {
      let differs = version != VERSION;
      let newer = crate::api::newer(&version, VERSION);
      let mut busy = if differs { s.busy().await } else { Vec::new() };
      // A newer client: when another build is installed where this
      // node's binary is, the node restarts into it (under a service,
      // exiting for it; else starting it itself). Otherwise, a node under
      // a service stays (the service starts only its own binary: the
      // client's is elsewhere), and one outside stops for the client to
      // start its own.
      // Only the user's own client makes the node give way to a newer
      // version: a thread's command saying it is one does not stop it.
      let handover = if !newer || standing != crate::standing::Standing::User {
        None
      } else if tokio::task::spawn_blocking(installed_differs)
        .await
        .unwrap_or(false)
      {
        Some(Some(Restart {
          why: format!("version {version}: the build installed"),
        }))
      } else if supervision().supervised {
        busy.push(format!(
          "nothing: a service runs this node from its installed binary; install the \
           stitch of version {version} there, and it restarts into it"
        ));
        None
      } else {
        Some(None)
      };
      let restarting = handover.is_some() && busy.is_empty();
      let _ = tx.send(Reply::Hello {
        version: VERSION.into(),
        node: s.state().node.to_string(),
        busy,
        restarting,
      });
      if differs {
        // Said before stopping; a client of another version goes no further.
        drop(tx);
        let _ = writer.await;
        if let Some(restart) = handover {
          let why = format!("version {version}");
          if restarting {
            eprintln!("stopping for {why}");
            if let Some(r) = restart {
              s.restart.lock().expect("restart lock").get_or_insert(r);
            }
            s.shut_down();
          } else {
            s.stop_when_idle(why, restart, false);
          }
        }
        return Ok(());
      }
    }
    _ => return Err(Error::Protocol("expected Hello".into())),
  }
  // A fixer's commands (told from their process, not from what they
  // say) are served only what is a fixer's (docs/self-improve.md §5).
  let fixers = crate::fixer::connection(s, peer).await;
  let waiting: Waiting = Arc::default();
  let mut running: Option<JoinHandle<()>> = None;
  // It ended, as its reply says, which its client may answer with the next
  // one before its task is over. Set, and the reply sent, under one lock: the
  // next one is taken after that reply, never before it.
  let mut ended = Arc::new(Mutex::new(true));
  // What the client says to the chat running on this connection.
  let mut steer = chat::Steer::default();
  // The shell session this connection is attached to, and its stream.
  let mut attached: Option<(RecordId, String, stitch_shell::Session, Streaming)> = None;
  // The desktop screen stream this connection is attached to.
  let mut screen_attached: Option<(
    tokio::sync::mpsc::Sender<stitch_net::ScreenClientMsg>,
    Streaming,
  )> = None;
  // The browser profile this connection links, if it is one (`stitch
  // browser-host`).
  let mut browser_link: Option<Arc<crate::browser::Link>> = None;
  // A stopped node serves no one: its connections close.
  let mut stopping = s.shutdown.subscribe();
  loop {
    let req = tokio::select! {
      req = api::read::<Request, _>(&mut r) => match req {
        Ok(Some(req)) => req,
        Ok(None) => break,
        Err(e) => {
          steer.leave();
          return Err(e);
        }
      },
      _ = stopping.wait_for(|stopped| *stopped) => break,
    };
    let refused = crate::fixer::refuses(s, &fixers, &req)
      .or_else(|| crate::embedded::refuses(s, &req))
      .or_else(|| crate::standing::refuses(s, &who, &req));
    // What ends the connection (and the node) now.
    if refused.is_none() {
      match &req {
        Request::Stop => {
          let _ = tx.send(Reply::Ok);
          drop(tx);
          let _ = writer.await;
          s.shut_down();
          return Ok(());
        }
        &Request::Restart {
          now: true,
          successor,
        } => {
          let what = if successor {
            "a restart asked"
          } else {
            "a stop asked"
          };
          if successor {
            s.restart
              .lock()
              .expect("restart lock")
              .get_or_insert(Restart { why: what.into() });
          }
          eprintln!("stopping now: {what}");
          let _ = tx.send(Reply::Lines(vec![if successor {
            "restarting now: detached threads resume".into()
          } else {
            "stopping now".into()
          }]));
          drop(tx);
          let _ = writer.await;
          s.shut_down();
          return Ok(());
        }
        _ => {}
      }
    }
    // A request's handler that fails (`?` in an arm) is answered with its
    // error, `Reply::Error`; it never ends the connection, which only its
    // own I/O does. `Ok(None)`: answered already, or nothing to answer.
    let reply: Result<Option<Reply>> = async {
      let reply = match req {
      _ if refused.is_some() => Err(Error::Config(refused.unwrap_or_default())),
      Request::Hello { .. } => Err(Error::Protocol("Hello twice".into())),
      // A chat runs on its own, so this connection can still answer
      // approvals; it goes on to the end if the client leaves.
      req @ (Request::Chat { .. } | Request::Resume { .. }) => {
        if running.as_ref().is_some_and(|t| !t.is_finished()) && !*ended.lock().expect("ended lock")
        {
          Err(Error::Protocol(
            "a chat already runs on this connection".into(),
          ))
        } else {
          steer = chat::Steer::open();
          let owner_default = peer.owner_default();
          let (s, tx, waiting, steer) = (s.clone(), tx.clone(), waiting.clone(), steer.clone());
          s.chats.fetch_add(1, Ordering::SeqCst);
          ended = Arc::new(Mutex::new(false));
          let ends = ended.clone();
          running = Some(tokio::spawn(async move {
            let approve = approver(s.clone(), tx.clone(), waiting, peer);
            // Told from the connecting process, never from what it says.
            let user = crate::peer::is_the_user(&s, peer).await;
            let reply = async {
              let ceilings = chat_ceilings(&s, peer, &req).await?;
              crate::heap::on_heap(|| {
                chat(&s, req, &tx, approve, steer, owner_default, user, ceilings)
              })
              .await
            }
            .await
              .unwrap_or_else(|e| {
                if matches!(e, Error::Kept { .. }) {
                  let _ = tx.send(Reply::Kept);
                }
                Reply::Error(e.to_string())
              });
            s.chats.fetch_sub(1, Ordering::SeqCst);
            let mut over = ends.lock().expect("ended lock");
            let _ = tx.send(reply);
            *over = true;
          }));
          return Ok(None);
        }
      }
      Request::Detach {
        goal,
        model,
        repo,
        cwd,
        parent,
        budget_usd,
        budget_tokens,
        budget_minutes,
        max_steps,
        global,
        node,
        context,
        no_tools,
        tools,
        skills,
        keep,
        memory,
        read_only,
        scopes,
        ttl_secs,
      } => {
        async {
          let parent: Option<RecordId> = parent.map(|p| p.parse()).transpose()?;
          let spec = crate::weave::Spawn {
            goal,
            node,
            model,
            tools: !no_tools,
            from: crate::weave::parse_from(context.as_deref())?,
            budget: chat::Limits {
              usd: budget_usd,
              tokens: budget_tokens,
              until: budget_minutes
                .map(|m| jiff::Timestamp::now() + jiff::SignedDuration::from_secs(m as i64 * 60)),
              steps: max_steps.filter(|n| *n > 0),
            },
            repo,
            cwd,
            global,
            place: None,
            toolset: s.tool_entries(&tools)?,
            skills: crate::toolset::parse_all(&skills)?,
            wake: !keep,
            // `--memory` remembers it; recalling is every spawned
            // thread's default.
            remember: memory,
            recall: true,
            read_only,
            fix: None,
            own_budget: false,
          };
          refuse_guarded(s, peer, &tools).await?;
          // Told from the process: `parent` is only what it says.
          let under = held(s, peer).await?.ceilings;
          crate::weave::spawn_scoped_ttl(s, parent.as_ref(), None, spec, &scopes, ttl_secs, under)
            .await
            .map(|spawned| Reply::Detached(spawned.id.to_string()))
        }
        .await
      }
      Request::Send {
        thread,
        text,
        from,
        keep,
        interject,
        scopes,
      } => {
        async {
          let thread: RecordId = thread.parse()?;
          let from: Option<RecordId> = from.map(|f| f.parse()).transpose()?;
          let (node, sent) = crate::weave::send_as(
            s,
            from.as_ref(),
            &thread,
            &text,
            !keep,
            interject,
            None,
            &scopes,
            // With no `from`: the user's own, typed in a client (the web
            // client's and the app's message to a thread nothing runs on),
            // when the node tells the peer is the user (a thread's shell
            // that leaves `from` out is not: its turn stays held by a
            // taint, docs/events.md).
            crate::peer::is_the_user(s, peer).await,
          )
          .await?;
          Ok(Reply::Lines(vec![format!(
            "sent to thread {thread}, on {node}{}{}",
            if interject {
              format!(": {}", sent.said())
            } else {
              String::new()
            },
            from
              .map(|f| format!("; its reply is reported to thread {f}"))
              .unwrap_or_default()
          )]))
        }
        .await
      }
      Request::Scope { scopes, query } => async {
        let scoped = crate::scopes::scoped(s, &scopes)
          .await?
          .ok_or_else(|| Error::Config("no scope given".into()))?;
        let mut lines = vec![scoped.briefing];
        if let Some(q) = query.filter(|q| !q.trim().is_empty()) {
          let texts: Vec<String> = scopes.iter().map(crate::scopes::target_text).collect();
          let (s2, q2) = (s.clone(), q.clone());
          let found = tokio::task::spawn_blocking(move || {
            crate::scopes::scope_search(&s2, &texts, &q2)
          })
          .await
          .map_err(|e| Error::Config(e.to_string()))??;
          lines.push(format!(
            "{}{}",
            found.header,
            if found.exact.is_empty() {
              format!("\nNo exact matches for \"{q}\".\n")
            } else {
              found.exact
            }
          ));
        }
        Ok(Reply::Lines(lines))
      }
      .await,
      Request::Answer {
        question,
        allow,
        reason,
        always,
      } => async {
        let q: RecordId = question.parse()?;
        // Written, and read by who answers it, before it is indexed here.
        let known = s.state().index.lock().expect("index lock").record(&q)?;
        if known.is_none() {
          let state = s.state().clone();
          let _ = tokio::task::spawn_blocking(move || {
            for root in state.roots() {
              let _ = state.refresh_root(&root, false, None);
            }
          })
          .await;
        }
        // A question for the user alone (a landing, the fixers'
        // settings): never from a thread's commands, however detached.
        if crate::fixer::user_only(s, &q)
          && let Err(why) = crate::peer::the_user_alone(s, peer).await
        {
          return Err(Error::Config(why));
        }
        Ok(q)
      }
      .await
      .and_then(|q| {
        crate::detached::answer(
          s,
          &q,
          crate::tools::Decision {
            allow: allow || always,
            always,
            reason,
          },
        )
      })
      .map(|()| {
        // The thread may wait on another node.
        let s = s.clone();
        tokio::spawn(async move {
          sync_all(&s, None).await;
        });
        Reply::Ok
      }),
      Request::Split { cwd } => s.split(&cwd).map(Reply::Split),
      Request::Rebind { cwd, project } => s.rebind(&cwd, project.as_deref()).map(Reply::Rebind),
      Request::Rename { thread, title } => thread
        .parse()
        .map_err(Error::from)
        .and_then(|t| crate::meta::rename(s, &t, &title))
        .map(|()| Reply::Ok),
      Request::Instructions {
        place,
        cwd,
        global,
        set,
      } => {
        let place = match place {
          Some(key) => Place::of_key(&key).ok_or_else(|| Error::Config(format!("no place {key}"))),
          None => {
            let here = if global {
              (Place::Global, None)
            } else {
              s.place_of_dir(cwd.as_deref())
            };
            // Written for a checkout seen for the first time: listed as a
            // project.
            match &set {
              Some(_) => s.placement(None, global, &here).map(|(_, p)| p),
              None => Ok(here.0.clone()),
            }
          }
        };
        place.and_then(|place| {
          if let Some(text) = &set {
            crate::instructions::set(s.state(), &place, text)?;
          }
          Ok(Reply::Instructions {
            place: place.label(s.state().node.as_str(), &s.places()),
            text: crate::instructions::current(s.state(), &place),
          })
        })
      }
      Request::RunOn { thread, node } => match thread.parse::<RecordId>() {
        Ok(t) => crate::weave::run_on(s, &t, node.as_deref())
          .await
          .map(|said| Reply::Lines(vec![said])),
        Err(e) => Err(e.into()),
      },
      Request::Runners => Ok(Reply::Lines(
        crate::elsewhere::runners(s)
          .await
          .into_iter()
          .map(|(n, runs)| format!("{n}\t{}", runs.word()))
          .collect(),
      )),
      Request::InFlight { thread } => crate::elsewhere::in_flight(s, &thread).await,
      Request::Threads {
        status,
        since,
        limit,
        thread,
        place,
        forest,
      } => {
        let mut q = vec!["all=1".to_owned(), "every=1".to_owned()];
        if forest == Some(true) {
          q.push("conversations=1".to_owned());
        }
        q.extend(place.map(|v| {
          let enc: String = v
            .bytes()
            .map(|b| {
              if b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.' || b == b'~' || b == b'/' {
                (b as char).to_string()
              } else {
                format!("%{b:02X}")
              }
            })
            .collect();
          format!("place={enc}")
        }));
        q.extend(thread.map(|v| format!("id={v}")));
        q.extend(status.map(|v| format!("status={v}")));
        q.extend(since.map(|v| format!("since={}", v.replace('+', "%2B"))));
        q.extend(limit.map(|v| format!("limit={v}")));
        s.remote_working
          .refresh_if_stale(s, std::time::Duration::from_millis(400))
          .await;
        s.list_read(move |s| crate::apps::live::threads(&s, None, &q.join("&")))
          .await?
          .map(|v| Reply::Lines(vec![v.to_string()]))
          .map_err(Error::Config)
      }
      Request::Live { what, query } => {
        let q = query.unwrap_or_default();
        let v = match what.as_str() {
          "attention" => s.list_read(|s| crate::apps::live::attention(&s)).await?,
          "jobs" => crate::apps::live::jobs(s).await,
          "cpu" => crate::cpu::fleet(s).await,
          "availability" => crate::availability::dashboard(s, None).await?,
          "schedules" => {
            s.list_read(move |s| crate::apps::live::schedules(&s, &q))
              .await?
          }
          "places" => s.list_read(|s| crate::apps::live::places(&s)).await?,
          "loose-ends" => s.list_read(|s| crate::loose::live(&s)).await?,
          "events" => crate::events::live(s, &q),
          other => {
            return Err(Error::Config(format!(
              "live `{other}`: attention, jobs, cpu, availability, schedules, loose-ends, places or events"
            )));
          }
        };
        Ok(Reply::Lines(vec![v.to_string()]))
      }
      Request::Transcript {
        thread,
        after,
        before,
        tail,
      } => {
        let t: RecordId = thread.parse()?;
        let current = crate::fork::current(s, &t);
        if before.is_none()
          && crate::rooms::is_room(&s.state().index.lock().expect("index lock"), &current)
          && let Some(host) = crate::rooms::host_elsewhere(s, &current)
        {
          s.remote_working
            .refresh_peer_if_stale(s, &host, std::time::Duration::from_millis(400))
            .await;
        }
        let window = crate::apps::threads::Window { after, before, tail };
        s.list_read(move |s| crate::apps::threads::transcript(&s, &t, window))
          .await
          .map(|v| Reply::Lines(vec![v.to_string()]))
      }
      Request::RunsOn { thread } => thread.parse::<RecordId>().map_err(Error::from).map(|t| {
        let pinned = crate::meta::runs_on(&s.state().index.lock().expect("index lock"), &t);
        Reply::Lines(pinned.into_iter().collect())
      }),
      Request::SetAvailability { node, mode } => {
        if !crate::peer::is_the_user(s, peer).await {
          Err(Error::Config("only the user can set node availability".into()))
        } else {
          let change = crate::availability::Change::new(node, mode)?;
          let rows = crate::availability::dashboard(s, Some(change)).await?;
          Ok(Reply::Lines(vec![rows.to_string()]))
        }
      }
      Request::Pin { thread, on } => {
        async {
          if !crate::peer::is_the_user(s, peer).await {
            return Err(Error::Config(
              "only the user can pin or unpin threads, never a thread's commands".into(),
            ));
          }
          let t: RecordId = thread.parse()?;
          crate::meta::pin(s, &t, on)?;
          s.apps.live.bump(&["threads"]);
          if let Ok((root, _)) = s.thread_place(&t) {
            let (s, repo) = (s.clone(), root.repo().clone());
            tokio::spawn(async move { sync_one(&s, &repo).await });
          }
          Ok(Reply::Ok)
        }
        .await
      }
      Request::Press { thread, set, item } => {
        let t: RecordId = thread.parse()?;
        let pressed = crate::actions::press(s, &t, &set, item as usize).await?;
        Ok(Reply::Lines(vec![serde_json::json!(pressed).to_string()]))
      }
      Request::Read { thread, upto } => thread
        .parse()
        .map_err(Error::from)
        .and_then(|t| {
          let upto = upto
            .map(|u| {
              u.parse::<jiff::Timestamp>()
                .map_err(|e| Error::Config(format!("upto `{u}`: {e} (an instant, as RFC 3339)")))
            })
            .transpose()?;
          crate::meta::read(s, &t, upto)
        })
        .map(|_| Reply::Ok),
      Request::Artefacts { thread } => s
        .list_read(move |s| crate::artefacts::of_conversation(&s, &thread))
        .await?
        .map(|v| Reply::Lines(vec![v.to_string()])),
      Request::DigestStatus { sweep } => crate::digests::status_request(s, sweep.unwrap_or(false))
        .await
        .map(|v| Reply::Lines(vec![v.to_string()])),
      Request::Digest { thread, update } => crate::digests::request(s, &thread, update.unwrap_or(false))
        .await
        .map(|v| Reply::Lines(vec![v.to_string()])),
      Request::Touched { kind, value } => s
        .list_read(move |s| crate::artefacts::touched(&s, &kind, &value))
        .await?
        .map(|v| Reply::Lines(vec![v.to_string()])),
      Request::ReadAll { place } => s
        .list_read(move |s| crate::meta::read_all(&s, place.as_deref()))
        .await?
        .map(|n| Reply::Lines(vec![n.to_string()])),
      Request::Opened { thread } => thread
        .parse()
        .map_err(Error::from)
        .and_then(|t| crate::loose::opened(s, &t))
        .map(|_| Reply::Ok),
      Request::LooseEnds { check, dismiss } => {
        let mut lines = Vec::new();
        if let Some(t) = dismiss {
          let t: RecordId = t.parse()?;
          crate::loose::dismiss(s, &t)?;
          lines.push(format!("Dismissed {t} until it moves again."));
        }
        lines.extend(crate::loose::on_demand(s, check).await?);
        Ok(Reply::Lines(lines))
      }
      Request::LooseEndsAuto { mode, rules } => {
        async {
          if (mode.is_some() || rules.is_some())
            && let Err(why) = crate::peer::the_user_alone(s, peer).await
          {
            return Err(Error::Config(why.replace(
              "answers this question",
              "sets loose ends' auto-handling",
            )));
          }
          let a = if mode.is_some() || rules.is_some() {
            crate::loose::set_auto(s, mode.as_deref(), rules.as_deref())?
          } else {
            crate::loose::auto(s)
          };
          s.apps.live.bump(&["threads"]);
          Ok(Reply::Lines(crate::loose::auto_lines(&a)))
        }
        .await
      }
      Request::ReadOnly { thread, on } => match thread.parse::<RecordId>() {
        Ok(t) => {
          let set = match on {
            Some(on) => s.set_read_only(&t, on).await,
            None => Ok(()),
          };
          set.map(|()| {
            if let Some(repo) = on.and_then(|_| s.thread_place(&t).ok()) {
              let (s, repo) = (s.clone(), repo.0.repo().clone());
              tokio::spawn(async move { sync_one(&s, &repo).await });
            }
            let index = s.state().index.lock().expect("index lock");
            let on = crate::meta::read_only(&index, &index.compaction_newest(&t));
            Reply::Lines(vec![mode_word(on).to_owned()])
          })
        }
        Err(e) => Err(e.into()),
      },
      Request::SetExpiry {
        thread,
        ttl_secs,
        from_thread,
      } => {
        async {
          if from_thread.is_some() {
            return Err(Error::Config(
              "changing thread expiry is the user's: run `stitch thread keep` or `stitch thread \
               expire` in your own terminal, not from a thread's shell"
                .into(),
            ));
          }
          if !crate::peer::is_the_user(s, peer).await {
            return Err(Error::Config(
              "only the user changes a thread's expiry (the app, browser, or a terminal of \
               theirs), never a thread's commands"
                .into(),
            ));
          }
          let t: RecordId = thread.parse()?;
          crate::meta::set_ttl(s, &t, ttl_secs)?;
          s.apps.live.bump(&["threads"]);
          if let Ok((root, _)) = s.thread_place(&t) {
            let (s, repo) = (s.clone(), root.repo().clone());
            tokio::spawn(async move { sync_one(&s, &repo).await });
          }
          let line = {
            let index = s.state().index.lock().expect("index lock");
            let newest = index.compaction_newest(&t);
            match (
              crate::meta::thread_ttl(&index, &t),
              crate::meta::thread_expires_at(&index, &t),
            ) {
              (Some(ttl), Some(exp)) => format!(
                "ephemeral ({} idle, expires {})",
                crate::meta::format_ttl(ttl),
                exp
              ),
              _ if s.memory.available() && s.memory.is_off(&newest) => {
                "permanent (still out of memory; use /memory on to remember)".to_owned()
              }
              _ => "permanent".to_owned(),
            }
          };
          Ok(Reply::Lines(vec![line]))
        }
        .await
      }
      Request::Share {
        thread,
        effort,
        level,
        preview,
        confirm,
      } => async {
        let t: RecordId = thread.parse()?;
        let t = s
          .state()
          .index
          .lock()
          .expect("index lock")
          .compaction_newest(&t);
        let level = crate::share::Level::parse(&level)?;
        let s2 = s.clone();
        let p = tokio::task::spawn_blocking(move || {
          if preview {
            crate::share::preview(&s2, &t, effort, level)
          } else {
            crate::share::export(&s2, &t, effort, level, confirm.as_deref())
          }
        })
        .await
        .map_err(|e| Error::Config(e.to_string()))??;
        Ok(Reply::Lines(vec![
          serde_json::to_string(&p).expect("a preview serializes"),
        ]))
      }
      .await,
      Request::Import { bundle, preview } => async {
        let s2 = s.clone();
        let i = tokio::task::spawn_blocking(move || crate::share::import(&s2, &bundle, !preview))
          .await
          .map_err(|e| Error::Config(e.to_string()))??;
        Ok(Reply::Lines(vec![
          serde_json::to_string(&i).expect("an import serializes"),
        ]))
      }
      .await,
      // Reading too: a thread that reads a peer's text must be sealed,
      // which is not built (docs/spaces.md §4).
      Request::Space { op } => async {
        crate::peer::the_user_alone(s, peer).await.map_err(|e| {
          Error::Config(format!("spaces are the user's alone in this version: {e}"))
        })?;
        Ok(Reply::Lines(vec![crate::spaces::request(s, op).await?]))
      }
      .await,
      Request::Quote { thread } => thread
        .parse()
        .map_err(Error::from)
        .and_then(|t| crate::meta::quote(s, &t))
        .map(|p| Reply::Lines(vec![p.display().to_string()])),
      Request::SearchWords { query, limit } => Ok(Reply::Hits(
        s.memory.search(s.state(), &query, &|_| true, limit.clamp(1, 200), false).await,
      )),
      Request::Search {
        query,
        here,
        cwd,
        limit,
      } => {
        // Load the place catalog once, not once per thread in a scoped search.
        let scope = here.then(|| (s.place_of_dir(cwd.as_deref()).0, s.places()));
        let keep = |t: &RecordId| scope.as_ref().is_none_or(|(p, places)| {
          s.thread_place_in(t, places).is_ok_and(|(_, tp)| tp == *p)
        });
        Ok(Reply::Hits(
          s.memory
            .search(s.state(), &query, &keep, limit.clamp(1, 200), true)
            .await,
        ))
      }
      Request::Fork {
        thread,
        upto,
        last,
        no_attachments,
        no_tools,
        summarize,
        as_chat,
      } => {
        let r = async {
          let spec = crate::fork::ForkSpec {
            thread: thread.parse()?,
            upto,
            last,
            no_attachments,
            no_tools,
            summarize,
            as_chat,
            // More than what it is a fork of had: what who asks may not.
            ceilings: held(s, peer).await?.ceilings,
          };
          if !as_chat
            && !crate::fork::is_compaction(&spec)
            && crate::rooms::is_room_here(s, &spec.thread)
          {
            asks_beyond(s, peer, "fork a room, its participants with their own tools", &[], &[]).await?;
          }
          // What it reads that is on other nodes only (a summary reads the
          // attachments) is fetched once, and the fork tried again.
          // "Summarize and truncate" at its latest message is a
          // compaction (design §2.15): every client's.
          let forked = match crate::fork::requested(s, spec.clone()).await {
            Err(Error::MissingBlobs(hashes)) => {
              fetch_blobs(s, &hashes).await;
              crate::fork::requested(s, spec).await.map_err(|e| match e {
                Error::MissingBlobs(h) => Error::Config(format!(
                  "the fork needs {} file(s) of the thread that are not on this node, and no \
                   other node reachable now had them",
                  h.len()
                )),
                e => e,
              })
            }
            r => r,
          };
          forked.map(|t| Reply::Forked(t.to_string()))
        }
        .await;
        // Logged: a client may not show it (design §5, milestone 4).
        if let Err(e) = &r {
          eprintln!("fork of thread {thread}: failed: {e}");
        }
        r
      }
      Request::Jobs => jobs(s).await.map(Reply::Jobs),
      Request::StopJob { id } => stop_job(s, &id, peer).await.map(|l| Reply::Lines(vec![l])),
      Request::Event {
        topic,
        payload,
        ask,
        wait,
      } => crate::events::publish_waiting(s, &topic, &payload, ask, wait)
        .await
        .map(Reply::Event),
      Request::EventStatus { id, wait_ms } => crate::events::status(
        s,
        &id,
        std::time::Duration::from_millis(wait_ms.min(3_600_000)),
      )
      .await
      .map(Reply::Event),
      Request::Storage { input } => {
        if !matches!(peer,crate::peer::Peer::Process(Some(_))) {return Err(Error::Config("storage requires a local process".into()));}
        if who.caller().is_user() {crate::peer::the_user_alone(s,peer).await.map_err(Error::Config)?;}
        let output = storage_session.run(s, &who.caller(), standing==crate::standing::Standing::Thread, peer, &input).await
          .map_err(|e| Error::Config(e.to_string()))?;
        Ok(Reply::Lines(vec![output.to_string()]))
      }
      Request::Events { input, cwd: _ } => {
        let input: crate::events::SubscribeInput =
          serde_json::from_str(&input).map_err(|e| Error::Config(e.to_string()))?;
        let text = crate::events::act(s, input).await?;
        Ok(Reply::Lines(text.lines().map(str::to_owned).collect()))
      }
      Request::Schedule { input, cwd } => {
        let mut input: crate::schedules::Input =
          serde_json::from_str(&input).map_err(|e| Error::Config(e.to_string()))?;
        refuse_guarded(s, peer, &input.toolset).await?;
        let caller = told(s, peer).await?;
        if !caller.is_user() {
          input.refuse_guarded_check()?;
        }
        input.ceilings = s.held_to(&caller)?.ceilings;
        let text = crate::schedules::act(s, crate::schedules::Caller::User { cwd }, input).await?;
        Ok(Reply::Lines(text.lines().map(str::to_owned).collect()))
      }
      Request::Secret { op, cwd } => crate::secrets::request(s, op, cwd).await,
      Request::Gmail { op } => crate::gmail::request(s, op).await,
      Request::Decide { input } => {
        let caller = who.caller();
        let input: serde_json::Value =
          serde_json::from_str(&input).map_err(|e| Error::Config(e.to_string()))?;
        crate::decide::request(s, &caller, input)
          .await
          .map(Reply::Lines)
      }
      Request::ModelSettings { input } => {
        let input: crate::modelset::Input =
          serde_json::from_str(&input).map_err(|e| Error::Config(e.to_string()))?;
        crate::modelset::request(s, input).await.map(Reply::Lines)
      }
      Request::Ssh { op } => crate::ssh::request(s, op).await,
      Request::DeleteThreads {
        threads,
        spawned_by,
        dry_run,
        from_thread,
      } => crate::delete::request(s, threads, spawned_by, dry_run, from_thread)
        .await
        .map(Reply::Lines),
      Request::Rewind { thread, upto } => thread
        .parse()
        .map_err(Error::from)
        .and_then(|t| crate::rewind::rewind(s, &t, upto.as_deref()))
        .map(|()| Reply::Ok),
      Request::Cancel { thread } => async {
        let t: RecordId = thread.parse()?;
        // A room's round, or a participant speaking in one, stops here, or
        // on the node that runs the round.
        if s.rooms.cancel(&t) || crate::rooms::cancel_there(s, &t).await {
          return Ok(Reply::Ok);
        }
        if crate::rooms::is_room_here(s, &t) {
          return Err(Error::Config(format!("no round runs in room {t} here")));
        }
        crate::detached::cancel(s, &t, &format!("Cancel from {}", crate::peer::describe(peer)))
          .map(|()| Reply::Ok)
      }
      .await,
      Request::RoomCreate {
        title,
        place,
        from_thread,
        participants,
        scopes,
        mode,
        hop_cap,
        budget_usd,
      } => async {
        // Its participants are threads of their own, with their places'
        // sets: more than a held thread may start from its shell.
        asks_beyond(s, peer, "make a room, its participants with their own tools", &[], &[]).await?;
        crate::rooms::create(
          s,
          crate::rooms::Create {
            title,
            place,
            from_thread,
            participants,
            scopes,
            mode,
            hop_cap,
            budget_usd,
          },
        )
        .await
      }
      .await
      .map(|v| Reply::Lines(vec![v.to_string()])),
      Request::RoomInfo { thread } => async {
        let t: RecordId = thread.parse()?;
        let current = crate::fork::current(s, &t);
        if let Some(host) = crate::rooms::host_elsewhere(s, &current) {
          s.remote_working
            .refresh_peer_if_stale(s, &host, std::time::Duration::from_millis(400))
            .await;
        }
        let v = crate::rooms::info(s, &current)?;
        Ok::<_, Error>(Reply::Lines(vec![v.to_string()]))
      }
      .await,
      Request::RoomUpdate {
        thread,
        add,
        remove,
        mute,
        unmute,
        mode,
        hop_cap,
      } => async {
        if !add.is_empty() {
          asks_beyond(s, peer, "add room participants with their own tools", &[], &[]).await?;
        }
        let t: RecordId = thread.parse()?;
        let t = crate::fork::current(s, &t);
        crate::rooms::update(
          s,
          &t,
          crate::rooms::Update {
            add,
            remove,
            mute,
            unmute,
            mode,
            hop_cap,
          },
        )
        .await
      }
      .await
      .map(|v| Reply::Lines(vec![v.to_string()])),
      Request::Interject {
        id,
        text,
        attachments,
        scopes,
      } => {
        // An attachment that cannot be read, or a scope that names no
        // thread, leaves the message unwoven: the client sends it after,
        // and hears why then.
        let atts: Result<Vec<_>> = attachments
          .iter()
          .map(|p| attachment_arg(s, p, standing == crate::standing::Standing::User))
          .collect();
        let scope = crate::scopes::scoped(s, &scopes).await;
        if let (Ok(attachments), Ok(scope)) = (atts, scope) {
          steer.push(chat::Interjection {
            id: Some(id),
            from: None,
            text,
            attachments,
            reports: Vec::new(),
            untold: None,
            asker: None,
            relayed: None,
            scope,
          });
        }
        return Ok(None);
      }
      Request::Retract { id } => {
        steer.retract(id);
        return Ok(None);
      }
      Request::Interrupt => {
        steer.interrupt();
        return Ok(None);
      }
      Request::Suspend => {
        steer.suspend();
        return Ok(None);
      }
      Request::ShellAttach { id } => match s.shells.session_of(&id).await {
        None => Err(Error::Config(format!("no session {id} here"))),
        Some((thread, name, session)) => {
          // Attached elsewhere before: that stream stops.
          drop(attached.take());
          let mut output = session.subscribe();
          // Shown with the node's secrets hidden, as tools' output is
          // (design §2.19): a value split between two chunks too, what may
          // start one held back until the next chunk, or a moment.
          let mut redactor = s.vault.stream();
          let mut first = redactor.push(&session.screen_drawn());
          first.extend(redactor.flush());
          let _ = tx.send(Reply::ShellOutput(first));
          let tx = tx.clone();
          // Its end is the session's (the shell gone), not the output
          // channel's, which lives as long as anyone holds the session.
          let watched = session.clone();
          let stream = tokio::spawn(async move {
            let hold = Duration::from_millis(100);
            loop {
              tokio::select! {
                got = output.recv() => match got {
                  Ok(bytes) => {
                    let shown = redactor.push(&bytes);
                    if !shown.is_empty() && tx.send(Reply::ShellOutput(shown)).is_err() {
                      return;
                    }
                  }
                  Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                  Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                    let _ = tx.send(Reply::ShellOutput(redactor.flush()));
                    let _ = tx.send(Reply::ShellEnded);
                    return;
                  }
                },
                () = tokio::time::sleep(hold), if redactor.holding() => {
                  let _ = tx.send(Reply::ShellOutput(redactor.flush()));
                }
                () = watched.ended() => {
                  // What it printed last, then the end.
                  while let Ok(bytes) = output.try_recv() {
                    let _ = tx.send(Reply::ShellOutput(redactor.push(&bytes)));
                  }
                  let _ = tx.send(Reply::ShellOutput(redactor.flush()));
                  let _ = tx.send(Reply::ShellEnded);
                  return;
                }
              }
            }
          });
          attached = Some((thread, name, session, Streaming(stream)));
          return Ok(None);
        }
      },
      Request::ShellInput(bytes) => {
        if let Some((thread, name, session, _)) = &attached
          && let Err(e) = s.shells.typed(thread, name, session, &bytes).await
        {
          let _ = tx.send(Reply::Error(e.to_string()));
        }
        return Ok(None);
      }
      Request::ScreenTargets { node } => {
        let local = node.as_deref().is_none_or(|n| n.is_empty() || n == s.state().node.as_str());
        if local {
          s.desktop
            .list_targets()
            .await
            .map(|list| Reply::ScreenTargets(list.into_iter().map(Into::into).collect()))
            .map_err(Error::Config)
        } else {
          let wanted = node.unwrap_or_default();
          match screen_peer_addr(s, &wanted).await {
            Err(e) => Err(e),
            Ok(addr) => match s.need_net()?.open_screen(addr).await {
              Err(e) => Err(Error::Config(format!("cannot reach {wanted} for screen: {e}"))),
              Ok(mut stream) => {
                let res = async {
                  stream
                    .send_client(&stitch_net::ScreenClientMsg::ListTargets)
                    .await
                    .map_err(|e| Error::Config(e.to_string()))?;
                  match stream
                    .recv_server()
                    .await
                    .map_err(|e| Error::Config(e.to_string()))?
                  {
                    stitch_net::ScreenServerMsg::Targets(list) => Ok(Reply::ScreenTargets(
                      list.into_iter().map(Into::into).collect(),
                    )),
                    stitch_net::ScreenServerMsg::Error { message, .. } => Err(Error::Config(message)),
                    _ => Err(Error::Config("unexpected reply from remote screen".into())),
                  }
                }
                .await;
                stream.close();
                res
              }
            },
          }
        }
      }
      Request::ScreenHandoffs => {
        let node = s.state().node.to_string();
        let list = s
          .desktop
          .active_handoffs()
          .into_iter()
          .map(|h| api::ScreenHandoffInfo {
            id: h.id,
            node: node.clone(),
            thread: h.thread,
            target_id: h.target_id,
            target_title: h.target_title,
            reason: h.reason,
          })
          .collect();
        Ok(Reply::ScreenHandoffs(list))
      }
      Request::ScreenAttach {
        node,
        handoff,
        target,
        fps,
        max_width,
        quality,
      } => {
        drop(screen_attached.take());
        let local = node.as_deref().is_none_or(|n| n.is_empty() || n == s.state().node.as_str());
        let fps = fps.unwrap_or(0);
        let max_width = max_width.unwrap_or(0);
        let quality = quality.unwrap_or(0);
        if local {
          let (in_tx, in_rx) = tokio::sync::mpsc::channel(64);
          let (ctrl_tx, mut ctrl_rx) = tokio::sync::mpsc::channel(16);
          let (frame_tx, mut frame_rx) = tokio::sync::watch::channel(None);
          let desktop = s.desktop.clone();
          let node_name = s.state().node.to_string();
          let params = crate::desktop::AttachParams {
            handoff,
            target,
            fps,
            max_width,
            quality,
          };
          let tx_fwd = tx.clone();
          let sf_fwd = screen_frame_tx.clone();
          // Spawn `serve_session` independently of the forwarder task so
          // disconnecting or dropping `screen_attached` closes its channels
          // and lets `serve_session` exit gracefully and run `release_held`
          // instead of being hard-aborted mid-input.
          tokio::spawn(async move {
            desktop
              .serve_session(
                node_name,
                params,
                crate::desktop::ScreenSink {
                  control: ctrl_tx,
                  frame: frame_tx,
                },
                in_rx,
              )
              .await;
          });
          let task = tokio::spawn(async move {
            loop {
              tokio::select! {
                biased;
                ctrl = ctrl_rx.recv() => {
                  let Some(msg) = ctrl else { break };
                  let done = matches!(
                    msg,
                    stitch_net::ScreenServerMsg::Ended { .. }
                      | stitch_net::ScreenServerMsg::Error { fatal: true, .. }
                  );
                  if let Some(reply) = screen_msg_to_reply(msg)
                    && tx_fwd.send(reply).is_err()
                  {
                    break;
                  }
                  if done {
                    break;
                  }
                }
                res = frame_rx.changed() => {
                  if res.is_err() {
                    continue;
                  }
                  let frame = frame_rx.borrow_and_update().clone();
                  if let Some(msg) = frame
                    && let Some(reply) = screen_msg_to_reply(msg)
                  {
                    if tx_fwd.is_closed() {
                      break;
                    }
                    sf_fwd.send_replace(Some(reply));
                  }
                }
              }
            }
          });
          screen_attached = Some((in_tx, Streaming(task)));
          return Ok(None);
        } else {
          let wanted = node.unwrap_or_default();
          match screen_peer_addr(s, &wanted).await {
            Err(e) => Err(e),
            Ok(addr) => match s.need_net()?.open_screen(addr).await {
              Err(e) => Err(Error::Config(format!("cannot reach {wanted} for screen: {e}"))),
              Ok(mut stream) => {
                if let Err(e) = stream
                  .send_client(&stitch_net::ScreenClientMsg::Hello {
                    version: stream.version(),
                    handoff,
                    target,
                    fps,
                    max_width,
                    quality,
                  })
                  .await
                {
                  stream.close();
                  return Ok(Some(Reply::Error(format!("screen handshake failed: {e}"))));
                }
                let (mut sender, mut receiver) = stream.split();
                let (in_tx, mut in_rx) = tokio::sync::mpsc::channel::<stitch_net::ScreenClientMsg>(64);
                let tx_fwd = tx.clone();
                let sf_fwd = screen_frame_tx.clone();
                let task = tokio::spawn(async move {
                  let writer = tokio::spawn(async move {
                    while let Some(msg) = in_rx.recv().await {
                      let bye = matches!(msg, stitch_net::ScreenClientMsg::Bye);
                      if sender.send_client(&msg).await.is_err() || bye {
                        break;
                      }
                    }
                    sender.close();
                  });
                  let mut saw_end = false;
                  while let Ok(msg) = receiver.recv_server().await {
                    let done = matches!(
                      msg,
                      stitch_net::ScreenServerMsg::Ended { .. }
                        | stitch_net::ScreenServerMsg::Error { fatal: true, .. }
                    );
                    let is_frame = matches!(msg, stitch_net::ScreenServerMsg::Frame { .. });
                    if let Some(reply) = screen_msg_to_reply(msg) {
                      if is_frame {
                        if tx_fwd.is_closed() {
                          break;
                        }
                        sf_fwd.send_replace(Some(reply));
                      } else if tx_fwd.send(reply).is_err() {
                        break;
                      }
                    }
                    if done {
                      saw_end = true;
                      break;
                    }
                  }
                  if !saw_end {
                    let _ = tx_fwd.send(Reply::ScreenEnded("remote screen disconnected".into()));
                  }
                  writer.abort();
                });
                screen_attached = Some((in_tx, Streaming(task)));
                return Ok(None);
              }
            },
          }
        }
      }
      Request::ScreenInput(ev) => {
        if let Some((in_tx, _)) = &screen_attached {
          // Coalesce/drop only replaceable pointer motion under backpressure;
          // discrete button, click, scroll, key and text events are never dropped.
          let replaceable = matches!(ev, api::ScreenInputApi::Move { .. });
          let msg = stitch_net::ScreenClientMsg::Input(ev.into());
          if replaceable {
            let _ = in_tx.try_send(msg);
          } else {
            let _ = in_tx.send(msg).await;
          }
        }
        return Ok(None);
      }
      Request::ScreenHandBack { done, note } => {
        if let Some((in_tx, _)) = &screen_attached {
          let _ = in_tx
            .send(stitch_net::ScreenClientMsg::HandBack { done, note })
            .await;
        }
        return Ok(None);
      }
      Request::ScreenSelect { target } => {
        if let Some((in_tx, _)) = &screen_attached {
          let _ = in_tx
            .send(stitch_net::ScreenClientMsg::SelectTarget { target })
            .await;
        }
        return Ok(None);
      }
      Request::ScreenTune {
        fps,
        max_width,
        quality,
      } => {
        if let Some((in_tx, _)) = &screen_attached {
          let _ = in_tx
            .send(stitch_net::ScreenClientMsg::Tune {
              fps,
              max_width,
              quality,
            })
            .await;
        }
        return Ok(None);
      }
      Request::ScreenDetach => {
        if let Some((in_tx, _)) = &screen_attached {
          let _ = in_tx.send(stitch_net::ScreenClientMsg::Bye).await;
        }
        return Ok(None);
      }
      Request::Approval {
        id,
        allow,
        reason,
        always,
      } => {
        if let Some(answer) = waiting.lock().expect("approvals lock").remove(&id) {
          let _ = answer.send(Decision {
            allow: allow || always,
            always,
            reason,
          });
        }
        return Ok(None);
      }
      Request::Sync { peer } => Ok(Reply::Synced(sync_all(s, peer.as_deref()).await)),
      Request::SyncRepo { peer, repo } => Ok(Reply::Synced(sync_repo_with(s, &peer, &repo).await)),
      Request::ProjectFetch { repo } => {
        let repo: RepoId = repo.parse()?;
        Ok(Reply::Lines(vec![
          crate::clones::refresh(s, &repo).await?.said(),
        ]))
      }
      Request::ProjectCloneQuestion { repo, again } => {
        let repo: RepoId = repo.parse()?;
        Ok(Reply::Lines(
          crate::clones::question(s, &repo, again)
            .await
            .into_iter()
            .collect(),
        ))
      }
      Request::ProjectClone { repo, allow } => {
        let repo: RepoId = repo.parse()?;
        Ok(Reply::Lines(vec![
          crate::clones::answer(s, &repo, allow).await?.said(),
        ]))
      }
      Request::ProjectSwitch { repo, branch } => {
        let repo: RepoId = repo.parse()?;
        let n = crate::clones::switch_branch(s, &repo, &branch).await?;
        Ok(Reply::Lines(vec![format!(
          "on {branch}: {n} file(s) changed"
        )]))
      }
      Request::ProjectDiscard { repo, path } => {
        let repo: RepoId = repo.parse()?;
        let n = crate::clones::discard_changes(s, &repo, path.as_deref()).await?;
        Ok(Reply::Lines(vec![format!("{n} file(s) put back")]))
      }
      Request::ProjectCommit {
        repo,
        message,
        new_branch,
        pull_request,
      } => {
        let repo: RepoId = repo.parse()?;
        let target = match new_branch {
          Some(name) => crate::clones::Target::NewBranch { name, pull_request },
          None => crate::clones::Target::Current,
        };
        let pushed = crate::clones::commit_push(s, &repo, &message, target).await?;
        Ok(Reply::Lines(vec![pushed.said()]))
      }
      Request::RegisterDevice { token, env, key } => {
        let home = s
          .state()
          .home()
          .ok_or_else(|| Error::Config("no home workspace here".into()))?;
        let statement = device_statement(s, &key);
        let new = crate::apns::register_signed(
          &home,
          &s.state().index,
          &s.state().node,
          &token,
          &env,
          &key,
          statement.as_deref(),
        )?;
        if new {
          // The nodes that push learn of it now.
          sync_one(s, home.repo()).await;
        }
        Ok(Reply::Ok)
      }
      Request::RegisterVoip { token, env, key } => {
        let home = s
          .state()
          .home()
          .ok_or_else(|| Error::Config("no home workspace here".into()))?;
        let statement = device_statement(s, &key);
        let new = crate::apns::register_voip_signed(
          &home,
          &s.state().index,
          &s.state().node,
          &token,
          &env,
          &key,
          statement.as_deref(),
        )?;
        if new {
          sync_one(s, home.repo()).await;
        }
        Ok(Reply::Ok)
      }
      Request::RingOutcome {
        node,
        call,
        outcome,
      } => {
        crate::rings::tell(s, &node, &call, &outcome).await?;
        Ok(Reply::Ok)
      }
      r @ (Request::Apps
      | Request::AppOpen { .. }
      | Request::AppPin { .. }
      | Request::AppUnpin { .. }
      | Request::AppLive { .. }
      | Request::AppThreads { .. }
      | Request::AppContainer { .. }
      | Request::AppServices { .. }
      | Request::AppStorage { .. }
      | Request::AppExport { .. }
      | Request::Dashboard
      | Request::Client) => crate::apps::request(s, r).await,
      Request::OpenInBrowser { url } => {
        // The user's own terminal alone (`standing`): no thread's command
        // has the node open a browser.
        if standing != crate::standing::Standing::User {
          Err(Error::Config(
            "the node opens a browser for the user's own terminal alone".into(),
          ))
        } else {
          let s2 = s.clone();
          match tokio::task::spawn_blocking(move || crate::apps::open_for_user(&s2, &url)).await {
            Ok(Ok(true)) => Ok(Reply::Ok),
            Ok(Ok(false)) => Ok(Reply::Lines(vec!["no browser is opened here".into()])),
            Ok(Err(e)) => Err(e),
            Err(e) => Err(Error::Config(e.to_string())),
          }
        }
      }
      Request::AppPublish { input } => {
        async {
          // The user's own word, or a thread's asked of them: who asks is
          // the connection's process. One that left its thread but runs in
          // a sandbox is no user's terminal.
          let caller = who.caller();
          if caller.is_user() && let Err(why) = crate::peer::the_user_alone(s, peer).await {
            return Err(Error::Config(
              why.replace("answers this question", "publishes an app"),
            ));
          }
          crate::apps::publish::request(s, &caller, &input).await
        }
        .await
      }
      r @ (Request::WebLoginInspect { .. }
      | Request::WebLoginApprove { .. }
      | Request::WebSessions { .. }
      | Request::WebSessionRevoke { .. }) => {
        async {
          // Letting a browser in is the user's alone: never a thread's
          // commands, however detached.
          if matches!(
            r,
            Request::WebLoginInspect { .. } | Request::WebLoginApprove { .. }
          ) && let Err(why) = crate::peer::the_user_alone(s, peer).await
          {
            return Err(Error::Config(why.replace(
              "answers this question",
              "signs a browser in",
            )));
          }
          crate::apps::remote::request(s, r).await
        }
        .await
      }
      r @ Request::WebRelayConnect { .. } => {
        async {
          // Letting a browser in is the user's alone: never a thread's
          // commands, however detached, nor a remote browser.
          if let Err(why) = crate::peer::the_user_alone(s, peer).await {
            return Err(Error::Config(why.replace(
              "answers this question",
              "signs a browser in",
            )));
          }
          crate::apps::relay::request(s, r).await
        }
        .await
      }
      Request::ApnsTest => Ok(Reply::Lines(
        push(
          s,
          &crate::apns::Push {
            title: "Stitch",
            subtitle: None,
            body: &format!("A test from {}.", s.state().node),
            badge: None,
            question: None,
            node: s.state().node.as_str(),
            answered: false,
            thread: None,
          },
        )
        .await,
      )),
      Request::Notify {
        title,
        body,
        thread,
      } => {
        let thread = thread
          .filter(|t| !t.is_empty())
          .map(|t| {
            t.parse::<RecordId>()
              .map_err(|e| Error::Config(format!("thread {t}: {e}")))
          })
          .transpose()?;
        Ok(Reply::Lines(
          crate::notices::send(s, thread.as_ref(), title.as_deref(), &body).await?,
        ))
      }
      Request::Issue { input, thread: _ } => {
        // Who asks is the connection's process, not what it says
        // (`STITCH_THREAD` is the caller's to set), as it was told once
        // for the connection: the user only from no sandbox.
        let caller = who.caller();
        let input: serde_json::Value =
          serde_json::from_str(&input).map_err(|e| Error::Config(e.to_string()))?;
        crate::selfimprove::request(s, &caller, input)
          .await
          .map(Reply::Lines)
      }
      Request::FolderSync { key } => {
        crate::folders::hold_all(s);
        let p = crate::folders::pass_and_push(s, &key, None).await?;
        Ok(Reply::FolderPass {
          published: p.published,
          applied: p.applied,
          conflicts: p.conflicts,
          skipped: p.skipped,
        })
      }
      Request::Transfer {
        from,
        to,
        cwd,
        overwrite,
      } => {
        if let Err(why) = crate::peer::the_user_alone(s, peer).await {
          return Err(Error::Config(format!(
            "{why}; agents should use the `transfer` tool instead of `stitch cp`"
          )));
        }
        let res = crate::transfer::run(
          s,
          &from,
          &to,
          cwd.as_deref().map(Path::new),
          overwrite,
          None,
          // The user's own `stitch cp` (`the_user_alone`, above).
          &crate::kept::Kept::default(),
        )
        .await?;
        let json = serde_json::to_string(&res).map_err(|e| Error::Protocol(e.to_string()))?;
        Ok(Reply::Lines(vec![json]))
      }
      Request::FetchBlobs { hashes } => {
        let mut wanted = Vec::new();
        for h in hashes {
          let h: BlobHash = h.parse().map_err(|e| Error::Config(format!("{e}")))?;
          if !s.state().blobs.contains(&h) && !wanted.contains(&h) {
            wanted.push(h);
          }
        }
        Ok(Reply::Fetched(fetch_blobs(s, &wanted).await))
      }
      Request::Invite { ttl_secs } => {
        if s.state().home().is_none() {
          Err(Error::Config(
            "no home workspace here: a node that joins would be trusted by this node only, and get nothing to sync".into(),
          ))
        } else {
          let ticket = s.need_net()?.invite(Duration::from_secs(ttl_secs), None);
          Ok(Reply::Ticket(ticket.to_string()))
        }
      }
      Request::FleetInvite { ttl_secs, existing } => {
        // The user's alone (design §2.6, Peer identity v2 §6): never a
        // thread's own process, whatever it says it is.
        if !who.caller().is_user() {
          Err(Error::Config(
            "fleet invitations are the user's alone: refused from a thread's process".into(),
          ))
        } else if s.state().home().is_none() {
          Err(Error::Config("no home workspace here".into()))
        } else {
          let ticket = s
            .need_net()?
            .invite2(Duration::from_secs(ttl_secs), existing, None)?;
          Ok(Reply::Ticket(ticket.to_string()))
        }
      }
      Request::MemoryAudit => Ok(Reply::Lines(s.memory.audit())),
      Request::GuestStatus => {
        let guest = crate::guest::for_node(&s.data, &s.config);
        Ok(Reply::Lines(crate::guest::status(&s.data, guest.as_ref())))
      }
      Request::GuestSet { on } => {
        let mut config = Config::load(&s.data)?;
        config.guest.get_or_insert_with(Default::default).enabled = (!on).then_some(false);
        config.save(&s.data)?;
        crate::guest::for_node(&s.data, &s.config);
        crate::guest::set_enabled(&s.data, on).await;
        Ok(Reply::Lines(vec![
          if on { "the Linux guest is on" } else { "the Linux guest is off" }.to_owned(),
        ]))
      }
      Request::GuestInfo => {
        let guest = crate::guest::for_node(&s.data, &s.config);
        Ok(Reply::Lines(vec![
          crate::guest::info(&s.data, guest.as_ref()).to_string(),
        ]))
      }
      Request::GuestInstall => {
        crate::guest::install(&s.data, |_, _, _| {}).await?;
        Ok(Reply::Lines(vec![
          "installed the Linux guest's plugin".to_owned(),
        ]))
      }
      Request::Guest { thread, on } => {
        let t: RecordId = thread.parse()?;
        if let Some(on) = on {
          s.set_guest(&t, on).await?;
          if let Ok((root, _)) = s.thread_place(&t) {
            let (s, repo) = (s.clone(), root.repo().clone());
            tokio::spawn(async move { sync_one(&s, &repo).await });
          }
        }
        Ok(Reply::Lines(vec![
          if s.guest_on(&t) { "on" } else { "off" }.to_owned(),
        ]))
      }
      Request::GuestReset { thread } => {
        let names = crate::guest::reset(&s.data, thread.as_deref()).await?;
        Ok(Reply::Lines(vec![if names.is_empty() {
          "no Linux guest disk here yet".to_owned()
        } else {
          format!(
            "{} Linux guest disk(s) made again, empty, at their next boot",
            names.len()
          )
        }]))
      }
      Request::GuestRemove => {
        crate::guest::uninstall(&s.data).await?;
        Ok(Reply::Lines(vec!["removed the Linux guest's plugin".into()]))
      }
      // Every transcript parsed: off the runtime's workers.
      Request::MemoryNotes => {
        let s = s.clone();
        tokio::task::spawn_blocking(move || memory_notes(&s))
          .await
          .map_err(|e| Error::Protocol(format!("memory notes: {e}")))
          .and_then(|r| r)
          .map(Reply::Lines)
      }
      Request::MemoryRecall { query, limit } => Ok(Reply::Lines(
        s.memory.inspect_recall(s.state(), &query, limit).await,
      )),
      Request::MemoryGists { all } => Ok(Reply::Lines(s.memory.list_gists(s.state(), all))),
      Request::MemoryShow { target } => Ok(Reply::Lines(s.memory.show_memory(s.state(), &target)?)),
      Request::MemoryForget { targets } => {
        let lines = s.memory.forget_memories(s.state(), &targets)?;
        if let Some(home) = s.state().home() {
          let (s, repo) = (s.clone(), home.repo().clone());
          tokio::spawn(async move { sync_one(&s, &repo).await });
        }
        Ok(Reply::Lines(lines))
      }
      Request::MemoryPenalize { targets } => {
        let lines = s.memory.penalize_memories(s.state(), &targets)?;
        if let Some(home) = s.state().home() {
          let (s, repo) = (s.clone(), home.repo().clone());
          tokio::spawn(async move { sync_one(&s, &repo).await });
        }
        Ok(Reply::Lines(lines))
      }
      Request::Yolo { on } => {
        let to = on.map(|on| if on { "yolo" } else { "ask" });
        set_mode(s, &who.caller(), to, None).await
      }
      Request::Mode { mode, cwd } => {
        set_mode(s, &who.caller(), mode.as_deref(), cwd.as_deref()).await
      }
      Request::Remember { thread, on, cwd } => remember(s, &thread, on, cwd.as_deref()).await,
      Request::Toolset {
        thread,
        cwd,
        global,
        tools,
        skills,
      } => {
        async {
          refuse_guarded(s, peer, &tools).await?;
          if thread.is_some() && !(tools.is_empty() && skills.is_empty()) {
            asks_beyond(s, peer, &format!("change {}'s tools and skills", thread.as_deref().unwrap_or_default()), &tools, &skills).await?;
          }
          toolset(
            s,
            thread.as_deref(),
            cwd.as_deref(),
            global,
            &tools,
            &skills,
          )
        }
        .await
      }
      Request::Memory {
        thread,
        cwd,
        global,
      } => {
        let (facts, episodes) = s.memory.size();
        let thread_on = s
          .memory
          .available()
          .then(|| s.memory_of(thread.as_deref(), cwd.as_deref(), global))
          .flatten();
        Ok(Reply::Memory {
          available: s.memory.available(),
          facts: facts as u64,
          episodes: episodes as u64,
          thread_on,
        })
      }
      Request::EffectiveModel {
        thread,
        place,
        cwd,
        model,
        node,
      } => {
        let thread = thread
          .map(|t| t.parse::<RecordId>())
          .transpose()?
          .map(|t| crate::fork::current(s, &t));
        let place = if let Some(t) = &thread {
          s.thread_place(t)?.1
        } else if let Some(p) = place {
          s.place_named(&p)?.1
        } else {
          let here = s.place_of_dir(cwd.as_deref());
          s.saw(&here);
          here.0
        };
        let me = s.state().node.as_str();
        let target = match node.as_deref().filter(|n| !n.is_empty()) {
          Some("here") => None,
          Some(n) if n == me => None,
          Some(n) => Some(n.to_owned()),
          None => thread
            .as_ref()
            .and_then(|t| crate::weave::pinned_elsewhere(s, t)),
        };
        let resolved = match target.as_deref() {
          Some(peer) => {
            crate::elsewhere::effective_model(s, peer, thread.as_ref(), &place, model.as_deref())
              .await
          }
          None => crate::modelset::chat_model(s, thread.as_ref(), &place, model.as_deref()).await,
        };
        Ok(Reply::Lines(vec![resolved]))
      }
      Request::Models { node } => match node.filter(|n| n != s.state().node.as_str()) {
        Some(node) => peer_models(s, &node).await,
        None => Ok(models(s).await),
      },
      Request::McpCheck { cwd } => Ok(Reply::Lines(
        crate::mcp::check(
          &s.mcp,
          &s.mcp_settings(),
          cwd.as_deref().map(Path::new),
          &s.data,
          // A process in a sandbox starts no server.
          standing != crate::standing::Standing::Confined,
        )
        .await,
      )),
      Request::Trust { what } => {
        let endpoint = s.net().map(|n| n.endpoint().id().to_string());
        Ok(Reply::Lines(crate::trustview::lines(
          &what,
          s.state(),
          &s.data,
          endpoint,
        )?))
      }
      Request::Status => {
        let state = s.state();
        let peers = state.known_peers().unwrap_or_default();
        let pending = match s.pending() {
          Some(why) => {
            let (others, shells) = s.busy_parts().await;
            let hold = match s.shells_held() {
              Some(d) if !shells.is_empty() => format!(
                "; commands in shells hold it {} min more at most",
                d.as_secs().div_ceil(60)
              ),
              _ => String::new(),
            };
            // Past its notice, the last bound is the one that counts.
            let hold = match s.holding() {
              Some((n, min)) => format!(
                "; {n} thread{} held at {} next step, it restarts at the latest in {min} min, \
                 running turns resume",
                if n == 1 { "" } else { "s" },
                if n == 1 { "its" } else { "their" },
              ),
              None => hold,
            };
            let busy: Vec<String> = others.into_iter().chain(shells).collect();
            let since = s
              .pending_since()
              .map(|t| format!(", waiting since {t}"))
              .unwrap_or_default();
            Some(if busy.is_empty() {
              format!("stopping for {why}")
            } else {
              format!(
                "stopping for {why} once idle{since} (now: {}){hold}",
                busy.join("; ")
              )
            })
          }
          None => None,
        };
        Ok(Reply::Status {
          node: state.node.to_string(),
          endpoint: s.net().map(|n| n.endpoint().id().to_string()).unwrap_or_default(),
          repos: state.roots().iter().map(|r| r.repo().to_string()).collect(),
          peers: peers.into_iter().map(|p| p.name).collect(),
          build: crate::build().to_owned(),
          pending,
        })
      }
      Request::Restart { now, successor } => {
        // `now`: served above.
        debug_assert!(!now);
        let restart = successor.then(|| Restart {
          why: "a restart asked".into(),
        });
        let busy = s.busy().await;
        let what = if successor {
          "a restart asked"
        } else {
          "a stop asked"
        };
        s.stop_when_idle(what.into(), restart, true);
        let verb = if successor { "restarts" } else { "stops" };
        Ok(Reply::Lines(vec![if busy.is_empty() {
          format!("the node {verb} now (idle)")
        } else {
          format!("the node {verb} once idle (now: {})", busy.join("; "))
        }]))
      }
      Request::BrowserLink { hello } => match s.browsers.connect(&hello, tx.clone()) {
        Ok(link) => {
          if let Some(old) = browser_link.replace(link) {
            s.browsers.disconnect(&old);
          }
          return Ok(None);
        }
        Err(e) => Err(e),
      },
      Request::BrowserMsg(msg) => {
        if let Some(link) = &browser_link {
          s.browsers.incoming(link, &msg);
        }
        return Ok(None);
      }
      Request::BrowserCall {
        thread,
        tool,
        input,
        cwd,
      } => {
        let input: serde_json::Value = match serde_json::from_str(&input) {
          Ok(v) => v,
          Err(e) => {
            return Err(Error::Config(format!("the input is not JSON: {e}")));
          }
        };
        let thread_id: Option<RecordId> = thread.as_deref().and_then(|t| t.parse().ok());
        let key = thread.unwrap_or_else(|| "cli".into());
        // Outside a turn nothing can be asked: what asks is refused.
        let asker = crate::tools::Asker {
          approver: None,
          read_only: false,
          yolo: false,
        };
        let scratch = s.data.join("downloads");
        let ctx = crate::browser::engine::CallCtx {
          thread: &key,
          title: key.clone(),
          asker: &asker,
          thread_id: thread_id.as_ref(),
          started: std::time::Instant::now(),
          attended: true,
          scratch: &scratch,
          place: None,
          cwd: cwd.map(PathBuf::from),
          // A thread's command uploads none of the node's secrets.
          kept: match standing {
            crate::standing::Standing::User => Default::default(),
            _ => crate::kept::Kept::secrets(&s.data),
          },
        };
        let out = s
          .browsers
          .engine
          .call(&s.browsers, &ctx, &tool, &input)
          .await;
        let images = out
          .images
          .iter()
          .filter_map(|i| Some((i.media_type.clone(), std::fs::read(&i.path).ok()?)))
          .collect();
        Ok(Reply::ToolDone {
          ok: out.ok,
          output: out.output,
          images,
        })
      }
      Request::BrowserProfiles { disable } => s
        .browsers
        .profiles(disable.as_deref())
        .await
        .map(Reply::Lines)
        .map_err(Error::Config),
      Request::Stop => unreachable!("served above"),
      };
      reply.map(Some)
    }
    .await;
    match reply {
      Ok(Some(reply)) => {
        let _ = tx.send(reply);
      }
      Ok(None) => {}
      Err(e) => {
        let _ = tx.send(Reply::Error(e.to_string()));
      }
    }
  }
  // The client left: a chat of its still waiting for another turn is not
  // sent (one that began goes on to its end).
  steer.leave();
  if let Some(link) = browser_link {
    s.browsers.disconnect(&link);
  }
  drop(attached);
  drop(tx);
  let _ = writer.await;
  Ok(())
}

#[cfg(test)]
mod lock_tests {
  use super::*;

  /// A caller that may not write the data directory (a sandboxed shell)
  /// still sees the node holding its lock (issue ajt3): the lock file is
  /// only read, never created.
  #[cfg(unix)]
  #[test]
  fn the_holder_is_seen_without_writing() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();
    assert!(!running(data));
    assert!(!data.join("node.lock").exists(), "a probe creates nothing");
    let held = lock(data).unwrap();
    // Not writable by this caller, as in the sandbox.
    std::fs::set_permissions(
      data.join("node.lock"),
      std::fs::Permissions::from_mode(0o444),
    )
    .unwrap();
    assert!(running(data));
    assert_eq!(node_pid(data), Some(std::process::id()));
    drop(held);
    // A process spawned by a parallel test holds a copy of each open file
    // it was forked with until it executes its program: the lock's, and
    // that of each probe, which takes the lock while it looks when the
    // lock is free. So the lock may be seen held for such a moment after
    // any sight of it free (issue 2026-11-05T124143Z-beast-zet7): wait
    // for it to be seen free, and check that one sight.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let mut seen = holder(data);
    while seen.is_some() && std::time::Instant::now() < deadline {
      std::thread::sleep(std::time::Duration::from_millis(20));
      seen = holder(data);
    }
    assert_eq!(seen, None);
  }

  /// A node stopped, a copy of its lock's open file still held for a
  /// moment (as by a process forked before it stopped, until it executes
  /// its program): a start waits it out instead of finding a node running
  /// (CI on 2026-11-04). A lock held for good still stops it.
  #[tokio::test]
  async fn a_start_waits_out_a_lock_held_for_a_moment() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().to_path_buf();
    let held = lock(&data).unwrap();
    // What a fork shares: the same open file, so the same lock.
    let copy = held.try_clone().unwrap();
    drop(held);
    assert!(matches!(lock(&data), Err(Error::AlreadyRunning(_))));
    let let_go = std::thread::spawn(move || {
      std::thread::sleep(Duration::from_millis(200));
      drop(copy);
    });
    let taken = lock_settled(&data, Duration::from_secs(5)).await.unwrap();
    let_go.join().unwrap();

    let started = std::time::Instant::now();
    assert!(matches!(
      lock_settled(&data, Duration::from_millis(300)).await,
      Err(Error::AlreadyRunning(_))
    ));
    assert!(started.elapsed() >= Duration::from_millis(300));
    drop(taken);
  }
}

/// The built-in `browser` skill is listed only while a browser is linked
/// and enabled, as its tools are (issue 2026-11-10T194410Z-mbp-gcvm).
#[cfg(all(test, not(mobile)))]
mod browser_skill_tests {
  #[cfg(target_os = "linux")]
  #[tokio::test(flavor = "multi_thread")]
  async fn node_startup_and_shutdown_clean_only_its_own_scopes() {
    if !stitch_shell::scope_available() {
      eprintln!("no systemd user manager here: skipped");
      return;
    }
    struct Guard(i32);
    impl Drop for Guard {
      fn drop(&mut self) {
        if self.0 > 0 {
          // SAFETY: best-effort test cleanup of our own spawned sleep process.
          #[allow(unsafe_code)]
          unsafe {
            libc::kill(self.0, libc::SIGKILL);
          }
        }
      }
    }
    let alive = |pid: i32| {
      #[allow(unsafe_code)]
      unsafe {
        libc::kill(pid, 0) == 0
      }
    };
    let spawn_orphan = |tag: String| async move {
      let mut cfg = stitch_shell::Config::new(std::env::temp_dir());
      cfg.scope = stitch_shell::Scope::Auto {
        node_tag: Some(tag),
        limits: None,
      };
      let s = stitch_shell::Session::spawn(cfg).await.unwrap();
      assert!(s.scope_unit().is_some());
      let o = s
        .run(
          "(setsid sleep 60 </dev/null >/dev/null 2>&1 & echo $!)",
          stitch_shell::Wait::prompt(std::time::Duration::from_secs(10)),
        )
        .await
        .unwrap();
      let pid: i32 = o
        .output
        .lines()
        .last()
        .unwrap()
        .trim()
        .parse()
        .unwrap_or_else(|e| panic!("pid parse failed ({e}): {:?}", o.output));
      s.close().await;
      pid
    };

    let dir = tempfile::tempdir().unwrap();
    let data_a = dir.path().join("node-a");
    let data_b = dir.path().join("node-b");
    std::fs::create_dir_all(&data_a).unwrap();
    std::fs::create_dir_all(&data_b).unwrap();
    let tag_a = super::scope_tag(&data_a);
    let tag_b = super::scope_tag(&data_b);
    assert_ne!(tag_a, tag_b);

    crate::config::Config {
      node: Some("nodea".into()),
      discovery: Some("local".into()),
      sync_interval_secs: Some(0),
      apps: Some(crate::config::AppsSettings {
        port: Some(0),
        ..Default::default()
      }),
      ..Default::default()
    }
    .save(&data_a)
    .unwrap();

    // Leftovers before node A starts: one for A (from a prior crash) and one for B.
    let pid_a1 = spawn_orphan(tag_a.clone()).await;
    let _ga1 = Guard(pid_a1);
    let pid_b = spawn_orphan(tag_b.clone()).await;
    let _gb = Guard(pid_b);
    assert!(alive(pid_a1) && alive(pid_b));

    // Starting node A cleans up A's leftover scope, leaving B untouched.
    let node_a = crate::start(&data_a).await.unwrap();
    assert_eq!(node_a.shared().shells.scope_tag(), Some(tag_a.as_str()));
    assert!(
      !alive(pid_a1),
      "startup should clean node A's leftover scope"
    );
    assert!(alive(pid_b), "startup must not touch node B's scope");

    // Another detached scope under node A is cleaned on clean shutdown, still leaving B.
    let pid_a2 = spawn_orphan(tag_a.clone()).await;
    let _ga2 = Guard(pid_a2);
    assert!(alive(pid_a2));

    node_a.stop().await.unwrap();
    assert!(
      !alive(pid_a2),
      "shutdown should clean node A's leftover scope"
    );
    assert!(alive(pid_b), "shutdown must not touch node B's scope");

    assert!(stitch_shell::cleanup_scopes(&tag_b) >= 1);
    assert!(!alive(pid_b));
  }

  #[tokio::test]
  async fn the_browser_skill_is_listed_only_with_a_browser() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    crate::config::Config {
      node: Some("mbp".into()),
      discovery: Some("local".into()),
      sync_interval_secs: Some(0),
      // A test node never takes the fixed port 7177.
      apps: Some(crate::config::AppsSettings {
        port: Some(0),
        ..Default::default()
      }),
      ..Default::default()
    }
    .save(&data)
    .unwrap();
    let node = crate::start(&data).await.unwrap();
    let s = node.shared().clone();
    let place = crate::place::Place::Global;
    let has = |s: &super::Shared| s.skills(&place).iter().any(|k| k.name == "browser");
    assert!(!has(&s), "no browser linked: the skill is not listed");
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let link = s
      .browsers
      .connect(
        r#"{"t":"hello","proto":1,"build":"dev","version":"0.1.0","profile":{"id":"abc","name":"","enabled":true},"browser":{"brand":"Google Chrome 153"}}"#,
        tx,
      )
      .unwrap();
    assert!(has(&s), "an enabled profile is connected: it is listed");

    // The prompt's list follows the thread's tools too: not for a selection
    // with the group off, nor for a fixer (which is never given the tools).
    let listed = |sel: &crate::toolset::Selection, t: Option<&stitch_records::RecordId>| {
      s.context(&place, None, sel, t)
        .contains("- browser: Work in the user's own Chrome")
    };
    let normal = crate::toolset::Selection::default();
    assert!(listed(&normal, None), "a normal selection lists it");
    let off = crate::toolset::Selection {
      tools: vec![crate::toolset::Entry::parse("-browser").unwrap()],
      ..Default::default()
    };
    assert!(!listed(&off, None), "group off: not listed");
    let fixer = stitch_records::RecordId::random(jiff::Timestamp::now(), &"mbp".parse().unwrap());
    s.detached
      .fixers
      .lock()
      .unwrap()
      .insert(fixer.as_str().to_owned(), None);
    assert!(!listed(&normal, Some(&fixer)), "a fixer: not listed");
    let other = stitch_records::RecordId::random(jiff::Timestamp::now(), &"mbp".parse().unwrap());
    assert!(listed(&normal, Some(&other)), "another thread: listed");

    s.browsers.disconnect(&link);
    assert!(!has(&s), "disconnected again: not listed");
    node.stop().await.unwrap();
  }
}

/// Inline approvals on a chat's connection: a question that is the user's
/// alone is offered there only when the peer is the user (issue yrvq).
#[cfg(test)]
mod inline_approval_tests {
  use super::*;
  use crate::peer::Peer;
  use stitch_records::{Author, Draft, Ref, kinds};

  #[tokio::test]
  async fn a_users_alone_question_is_offered_inline_only_to_the_user() {
    let dir = tempfile::tempdir().unwrap();
    let (data, home) = (dir.path().join("data"), dir.path().join("home"));
    crate::config::Config {
      node: Some("laptop".into()),
      discovery: Some("local".into()),
      sync_interval_secs: Some(0),
      apps: Some(crate::config::AppsSettings {
        port: Some(0),
        ..Default::default()
      }),
      ..Default::default()
    }
    .save(&data)
    .unwrap();
    let root =
      stitch_store::RecordRoot::init(&home, "home".parse().unwrap(), stitch_store::Role::Home)
        .unwrap();
    stitch_store::Index::open(&data.join("index.sqlite"))
      .unwrap()
      .refresh(&root)
      .unwrap();
    let node = crate::start(&data).await.unwrap();
    let s = node.shared().clone();
    let me = s.state().node.clone();
    let publish = |d: Draft| {
      let id = root.publish(&me, d).unwrap().id;
      s.state().index.lock().unwrap().refresh(&root).unwrap();
      id
    };
    let thread = publish(Draft::new(kinds::THREAD, Author::user(me.clone())).unwrap());

    // A socket peer that cannot be told is never the user.
    let stranger = Peer::Process(None);
    // (command, peer, user_only on the record, on the request, a review,
    // offered inline)
    for (command, peer, recorded, asked, review, offered) in [
      ("ordinary", stranger, false, false, false, true),
      ("asked", stranger, false, true, false, false),
      ("review", stranger, false, false, true, false),
      ("recorded", stranger, true, false, false, false),
      ("the user's", Peer::App, true, true, false, true),
    ] {
      // The question is there, answered: the asking takes it up and
      // returns once it has offered it inline, or not.
      let mut draft = Draft::new(kinds::QUESTION, Author::node(me.clone()))
        .unwrap()
        .field("approval", true)
        .unwrap()
        .field("command", command)
        .unwrap()
        .reference("thread", Ref::to(thread.clone()))
        .unwrap();
      if recorded {
        draft = draft.field("user_only", true).unwrap();
      }
      let question = publish(draft);
      crate::detached::answer(&s, &question, Decision::allow()).unwrap();
      let (tx, mut replies) = mpsc::unbounded_channel();
      let waiting = Waiting::default();
      let approve = approver(s.clone(), tx, waiting.clone(), peer);
      let mut req = ApprovalRequest::new(thread.clone(), "main".into(), command.into());
      req.user_only = asked;
      req.review = review.then(Default::default);
      assert!(approve(req).await.allow, "{command}");
      let sent = matches!(replies.try_recv(), Ok(Reply::Approve { .. }));
      assert_eq!(sent, offered, "{command}");
      assert!(waiting.lock().unwrap().is_empty(), "{command}");
    }
    node.stop().await.unwrap();
  }

  /// Helper: sends one `Request` through `serve` with a chosen `Peer` and
  /// returns the single `Reply`.
  async fn roundtrip_as(s: &Arc<Shared>, peer: crate::peer::Peer, req: &api::Request) -> Reply {
    let (mut client, server) = tokio::io::duplex(64 * 1024);
    let (sr, sw) = tokio::io::split(server);
    let s2 = s.clone();
    let task = tokio::spawn(async move { serve(&s2, sr, sw, peer).await });
    api::write(
      &mut client,
      &api::Request::Hello {
        version: VERSION.into(),
      },
    )
    .await
    .unwrap();
    let _hello = api::read::<Reply, _>(&mut client).await.unwrap().unwrap();
    api::write(&mut client, req).await.unwrap();
    let reply = api::read::<Reply, _>(&mut client).await.unwrap().unwrap();
    drop(client);
    let _ = task.await;
    reply
  }

  /// A command that writes its request and exits is gone when it is served,
  /// so whose it was cannot be told: nothing a held thread is held in is
  /// done for it (design §2.14).
  #[tokio::test]
  async fn a_caller_gone_before_it_is_told_starts_and_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let home = data.join("home");
    crate::config::Config {
      node: Some("laptop".into()),
      discovery: Some("local".into()),
      sync_interval_secs: Some(0),
      apps: Some(crate::config::AppsSettings {
        port: Some(0),
        ..Default::default()
      }),
      ..Default::default()
    }
    .save(&data)
    .unwrap();
    let root =
      stitch_store::RecordRoot::init(&home, "home".parse().unwrap(), stitch_store::Role::Home)
        .unwrap();
    stitch_store::Index::open(&data.join("index.sqlite"))
      .unwrap()
      .refresh(&root)
      .unwrap();
    let node = crate::start(&data).await.unwrap();
    let s = node.shared().clone();
    let me = s.state().node.clone();
    let t = root
      .publish(
        &me,
        Draft::new(kinds::THREAD, Author::user(me.clone())).unwrap(),
      )
      .unwrap()
      .id
      .to_string();
    s.state().index.lock().unwrap().refresh(&root).unwrap();
    let mut gone = std::process::Command::new("true").spawn().unwrap();
    let pid = gone.id();
    gone.wait().unwrap();
    let count = |kind: &str| {
      let index = s.state().index.lock().unwrap();
      index.records(Some(kind)).unwrap().len()
    };

    let chat = |thread: Option<String>| api::Request::Chat {
      thread,
      text: "go".into(),
      attachments: vec![],
      model: None,
      repo: None,
      cwd: None,
      global: true,
      env: Vec::new(),
      tools: vec!["+web".into()],
      skills: vec![],
      place: None,
      memory: None,
      end_user: None,
      node: None,
      spoken: false,
      scopes: Vec::new(),
      ttl_secs: None,
    };
    let toolset = |tool: &str| api::Request::Toolset {
      thread: Some(t.clone()),
      cwd: None,
      global: false,
      tools: vec![tool.into()],
      skills: vec![],
    };
    for req in [
      toolset("+web"),
      toolset("+self_improve"),
      chat(None),
      chat(Some(t.clone())),
      api::Request::Detach {
        goal: "go".into(),
        model: None,
        repo: None,
        cwd: None,
        parent: None,
        budget_usd: None,
        budget_tokens: None,
        budget_minutes: None,
        max_steps: None,
        global: true,
        node: None,
        context: None,
        no_tools: false,
        tools: vec![],
        skills: vec![],
        keep: true,
        memory: false,
        read_only: false,
        scopes: Vec::new(),
        ttl_secs: None,
      },
      api::Request::Fork {
        thread: t.clone(),
        upto: None,
        last: None,
        no_attachments: false,
        no_tools: false,
        summarize: false,
        as_chat: false,
      },
      api::Request::RoomCreate {
        title: None,
        place: Some("global".into()),
        from_thread: None,
        participants: vec![],
        scopes: vec![],
        mode: None,
        hop_cap: None,
        budget_usd: None,
      },
      api::Request::Schedule {
        input: r#"{"action": "create", "goal": "go", "every": "@daily"}"#.into(),
        cwd: None,
      },
    ] {
      let r = roundtrip_as(&s, crate::peer::Peer::Process(Some(pid)), &req).await;
      let refused = matches!(&r, Reply::Error(e) if e.contains("cannot be told"));
      assert!(refused, "{req:?}: {r:?}");
    }
    assert_eq!(count(kinds::TOOLSET), 0);
    assert_eq!(count(kinds::SCHEDULE), 0);
    assert_eq!(count(kinds::THREAD), 1);
    node.stop().await.unwrap();
  }

  #[tokio::test]
  async fn set_expiry_and_pin_enforce_peer_identity_and_allow_remote_web() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let home = data.join("home");
    crate::config::Config {
      node: Some("laptop".into()),
      discovery: Some("local".into()),
      sync_interval_secs: Some(0),
      apps: Some(crate::config::AppsSettings {
        port: Some(0),
        ..Default::default()
      }),
      ..Default::default()
    }
    .save(&data)
    .unwrap();
    let root =
      stitch_store::RecordRoot::init(&home, "home".parse().unwrap(), stitch_store::Role::Home)
        .unwrap();
    stitch_store::Index::open(&data.join("index.sqlite"))
      .unwrap()
      .refresh(&root)
      .unwrap();
    let node = crate::start(&data).await.unwrap();
    let s = node.shared().clone();
    let me = s.state().node.clone();
    let t = root
      .publish(
        &me,
        Draft::new(kinds::THREAD, Author::user(me.clone()))
          .unwrap()
          .field("ttl_secs", 3600i64)
          .unwrap(),
      )
      .unwrap()
      .id;
    s.state().index.lock().unwrap().refresh(&root).unwrap();

    // Non-user peer (even with from_thread: None) is refused for both SetExpiry and Pin.
    let r = roundtrip_as(
      &s,
      Peer::Process(None),
      &api::Request::SetExpiry {
        thread: t.to_string(),
        ttl_secs: None,
        from_thread: None,
      },
    )
    .await;
    assert!(matches!(r, Reply::Error(_)), "expected refusal: {r:?}");
    let r = roundtrip_as(
      &s,
      Peer::Process(None),
      &api::Request::Pin {
        thread: t.to_string(),
        on: true,
      },
    )
    .await;
    assert!(matches!(r, Reply::Error(_)), "expected refusal: {r:?}");
    assert_eq!(
      crate::meta::thread_ttl(&s.state().index.lock().unwrap(), &t),
      Some(3600)
    );

    // RemoteWeb (user's authenticated remote browser) is allowed for Keep and Pin.
    let r = roundtrip_as(
      &s,
      Peer::RemoteWeb,
      &api::Request::SetExpiry {
        thread: t.to_string(),
        ttl_secs: None,
        from_thread: None,
      },
    )
    .await;
    assert!(
      matches!(r, Reply::Lines(ref ls) if ls[0].starts_with("permanent")),
      "{r:?}"
    );

    // Pinning via RemoteWeb succeeds, and setting a positive TTL on a pinned thread is refused.
    let r = roundtrip_as(
      &s,
      Peer::RemoteWeb,
      &api::Request::Pin {
        thread: t.to_string(),
        on: true,
      },
    )
    .await;
    assert!(matches!(r, Reply::Ok), "{r:?}");
    let r = roundtrip_as(
      &s,
      Peer::RemoteWeb,
      &api::Request::SetExpiry {
        thread: t.to_string(),
        ttl_secs: Some(3600),
        from_thread: None,
      },
    )
    .await;
    assert!(
      matches!(r, Reply::Error(_)),
      "pinned thread must refuse positive TTL: {r:?}"
    );

    node.stop().await.unwrap();
  }

  #[tokio::test]
  async fn ephemeral_reaper_guards_work_schedules_jobs_reports_forks_pins_and_compaction() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let home = data.join("home");
    crate::config::Config {
      node: Some("laptop".into()),
      discovery: Some("local".into()),
      sync_interval_secs: Some(0),
      apps: Some(crate::config::AppsSettings {
        port: Some(0),
        ..Default::default()
      }),
      ..Default::default()
    }
    .save(&data)
    .unwrap();
    let root =
      stitch_store::RecordRoot::init(&home, "home".parse().unwrap(), stitch_store::Role::Home)
        .unwrap();
    stitch_store::Index::open(&data.join("index.sqlite"))
      .unwrap()
      .refresh(&root)
      .unwrap();
    let node = crate::start(&data).await.unwrap();
    let s = node.shared().clone();
    let me = s.state().node.clone();
    let publish = |d: Draft| {
      let id = root.publish(&me, d).unwrap().id;
      s.state().index.lock().unwrap().refresh(&root).unwrap();
      id
    };
    let eph = |ttl: i64| {
      publish(
        Draft::new(kinds::THREAD, Author::user(me.clone()))
          .unwrap()
          .field("ttl_secs", ttl)
          .unwrap(),
      )
    };
    let exists = |id: &RecordId| {
      s.state()
        .index
        .lock()
        .unwrap()
        .record(id)
        .unwrap()
        .is_some()
    };
    let future = jiff::Timestamp::now()
      .checked_add(jiff::SignedDuration::from_hours(4))
      .unwrap();

    // 1. Working thread (Steering active) is skipped until Steering drops.
    let t_work = eph(3600);
    let steering = crate::detached::Steering::new(&s, &t_work, crate::chat::Steer::default());
    assert_eq!(crate::delete::expire_alone_at(&s, future).await, 0);
    assert!(exists(&t_work));
    drop(steering);
    assert_eq!(crate::delete::expire_alone_at(&s, future).await, 1);
    assert!(!exists(&t_work));

    // 2. Open journal segment skips expiry until removed.
    let t_journal = eph(3600);
    let jdir = root.dir().join("journal").join(t_journal.as_str());
    std::fs::create_dir_all(&jdir).unwrap();
    std::fs::write(jdir.join("seg.jsonl"), "").unwrap();
    assert_eq!(crate::delete::expire_alone_at(&s, future).await, 0);
    assert!(exists(&t_journal));
    std::fs::remove_dir_all(&jdir).unwrap();
    assert_eq!(crate::delete::expire_alone_at(&s, future).await, 1);
    assert!(!exists(&t_journal));

    // 3. Blocked thread (open approval) skips expiry until answered.
    let t_blocked = eph(3600);
    let q = publish(
      Draft::new(kinds::QUESTION, Author::node(me.clone()))
        .unwrap()
        .field("approval", true)
        .unwrap()
        .field("command", "rm -rf foo")
        .unwrap()
        .reference("thread", Ref::to(t_blocked.clone()))
        .unwrap(),
    );
    assert_eq!(crate::delete::expire_alone_at(&s, future).await, 0);
    assert!(exists(&t_blocked));
    crate::detached::answer(&s, &q, Decision::decline(None)).unwrap();
    assert_eq!(crate::delete::expire_alone_at(&s, future).await, 1);
    assert!(!exists(&t_blocked));

    // 4. Active schedule (reports-to) and self-wake (thread) protect the thread until ended.
    let t_sched = eph(3600);
    let sch = publish(
      Draft::new(kinds::SCHEDULE, Author::user(me.clone()))
        .unwrap()
        .field("name", "daily")
        .unwrap()
        .field("goal", "check")
        .unwrap()
        .field("every", "@daily")
        .unwrap()
        .field("node", me.as_str())
        .unwrap()
        .reference("reports-to", Ref::to(t_sched.clone()))
        .unwrap(),
    );
    assert_eq!(crate::delete::expire_alone_at(&s, future).await, 0);
    assert!(exists(&t_sched));
    publish(
      Draft::new(kinds::SET, Author::user(me.clone()))
        .unwrap()
        .field("field", "state")
        .unwrap()
        .field("value", "ended")
        .unwrap()
        .reference("target", Ref::to(sch))
        .unwrap(),
    );
    assert_eq!(crate::delete::expire_alone_at(&s, future).await, 1);
    assert!(!exists(&t_sched));

    // 5. Surviving non-compaction fork protects its ephemeral source until deleted.
    let t_src = eph(3600);
    let t_fork = publish(
      Draft::new(kinds::THREAD, Author::user(me.clone()))
        .unwrap()
        .reference("continues", Ref::to(t_src.clone()))
        .unwrap(),
    );
    assert_eq!(crate::delete::expire_alone_at(&s, future).await, 0);
    assert!(exists(&t_src));
    crate::delete::purge_one(&s, &t_fork).await;
    assert_eq!(crate::delete::expire_alone_at(&s, future).await, 1);
    assert!(!exists(&t_src));

    // 6. Undelivered waking report protects ephemeral child until delivered.
    let t_parent = publish(Draft::new(kinds::THREAD, Author::user(me.clone())).unwrap());
    let t_child = publish(
      Draft::new(kinds::THREAD, Author::node(me.clone()))
        .unwrap()
        .field("ttl_secs", 3600i64)
        .unwrap()
        .reference("spawned-by", Ref::to(t_parent.clone()))
        .unwrap(),
    );
    let rep = publish(
      Draft::new(kinds::REPORT, Author::node(me.clone()))
        .unwrap()
        .field("final", true)
        .unwrap()
        .field("outcome", "done")
        .unwrap()
        .reference("thread", Ref::to(t_child.clone()))
        .unwrap()
        .reference("reports-to", Ref::to(t_parent.clone()))
        .unwrap(),
    );
    assert_eq!(crate::delete::expire_alone_at(&s, future).await, 0);
    assert!(exists(&t_child));
    s.detached.delivered.lock().unwrap().insert(rep.to_string());
    assert_eq!(crate::delete::expire_alone_at(&s, future).await, 1);
    assert!(!exists(&t_child));

    // 7. User-pinned thread without ttl_secs=0 (older client pin) is never reaped.
    let t_old_pin = eph(3600);
    publish(
      Draft::new(kinds::SET, Author::user(me.clone()))
        .unwrap()
        .field("field", "pinned")
        .unwrap()
        .field("value", true)
        .unwrap()
        .reference("target", Ref::to(t_old_pin.clone()))
        .unwrap(),
    );
    assert_eq!(crate::delete::expire_alone_at(&s, future).await, 0);
    assert!(exists(&t_old_pin));

    // 8. Compacted ephemeral chain is reaped together (all parts purged).
    let c1 = eph(3600);
    let c2 = publish(
      Draft::new(kinds::THREAD, Author::node(me.clone()))
        .unwrap()
        .field("compacted", true)
        .unwrap()
        .field("ttl_secs", 3600i64)
        .unwrap()
        .reference("continues", Ref::to(c1.clone()))
        .unwrap(),
    );
    assert_eq!(crate::delete::expire_alone_at(&s, future).await, 1);
    assert!(!exists(&c1), "compacted predecessor purged");
    assert!(!exists(&c2), "compacted successor purged");
    assert!(exists(&t_old_pin), "pinned thread still alive");

    // 9. Live background job protects an ephemeral thread until the job ends.
    let t_job = eph(3600);
    let watched = dir.path().join("watched.log");
    std::fs::write(&watched, "").unwrap();
    let _job_id = s.shells.watch(
      &t_job,
      crate::jobs::On::File {
        path: watched,
        until: crate::jobs::FileUntil::default(),
        kept: Default::default(),
      },
      crate::jobs::Limit::default(),
    );
    assert_eq!(crate::delete::expire_alone_at(&s, future).await, 0);
    assert!(exists(&t_job));
    s.shells.end_jobs(&t_job);
    assert_eq!(crate::delete::expire_alone_at(&s, future).await, 1);
    assert!(!exists(&t_job));

    // 10. Running spawned child protects its ephemeral parent until the child ends.
    let t_eph_parent = eph(3600);
    let t_running_child = publish(
      Draft::new(kinds::THREAD, Author::node(me.clone()))
        .unwrap()
        .reference("spawned-by", Ref::to(t_eph_parent.clone()))
        .unwrap(),
    );
    let child_steer =
      crate::detached::Steering::new(&s, &t_running_child, crate::chat::Steer::default());
    assert_eq!(crate::delete::expire_alone_at(&s, future).await, 0);
    assert!(exists(&t_eph_parent));
    drop(child_steer);
    // Child writes its final report so it is no longer outstanding.
    publish(
      Draft::new(kinds::REPORT, Author::node(me.clone()))
        .unwrap()
        .field("final", true)
        .unwrap()
        .field("outcome", "done")
        .unwrap()
        .reference("thread", Ref::to(t_running_child.clone()))
        .unwrap()
        .reference("reports-to", Ref::to(t_eph_parent.clone()))
        .unwrap(),
    );
    assert_eq!(crate::delete::expire_alone_at(&s, future).await, 1);
    assert!(!exists(&t_eph_parent));

    // 11. Room with a registered run (before Working/steers exists) is skipped.
    let t_room = eph(3600);
    s.rooms.test_set_busy(&t_room, true);
    assert_eq!(crate::delete::expire_alone_at(&s, future).await, 0);
    assert!(exists(&t_room));
    s.rooms.test_set_busy(&t_room, false);
    assert_eq!(crate::delete::expire_alone_at(&s, future).await, 1);
    assert!(!exists(&t_room));

    // 12. In-flight `continue = true` claim (before QueuedTurn) protects thread,
    // and a `continue = true` assignment resets `thread_expires_at`.
    let t_claim = eph(3600);
    let claim_guard = crate::detached::begin_claim(&s, &t_claim).expect("live thread");
    assert_eq!(crate::delete::expire_alone_at(&s, future).await, 0);
    assert!(exists(&t_claim));
    drop(claim_guard);
    let a_id = publish(
      Draft::new(kinds::ASSIGNMENT, Author::user(me.clone()))
        .unwrap()
        .field("node", "phone")
        .unwrap()
        .field("thread", t_claim.as_str())
        .unwrap()
        .field("continue", true)
        .unwrap()
        .reference("thread", Ref::to(t_claim.clone()))
        .unwrap(),
    );
    let a_created = s
      .state()
      .index
      .lock()
      .unwrap()
      .record(&a_id)
      .unwrap()
      .unwrap()
      .created;
    let exp = crate::meta::thread_expires_at(&s.state().index.lock().unwrap(), &t_claim).unwrap();
    assert!(
      exp
        >= a_created
          .checked_add(jiff::SignedDuration::from_secs(3600))
          .unwrap(),
      "continue assignment must advance idle TTL"
    );
    assert_eq!(crate::delete::expire_alone_at(&s, future).await, 1);
    assert!(!exists(&t_claim));

    // 13. Concurrent double-compaction siblings outside `compaction_lineage`
    // are safely protected (never deleted underneath recent activity, a pin,
    // or a Keep on the older sibling).
    // (a) Older sibling with recent activity (continue assignment).
    let dc_act0 = eph(3600);
    let dc_act_old = publish(
      Draft::new(kinds::THREAD, Author::node(me.clone()))
        .unwrap()
        .field("compacted", true)
        .unwrap()
        .field("ttl_secs", 3600i64)
        .unwrap()
        .reference("continues", Ref::to(dc_act0.clone()))
        .unwrap(),
    );
    let dc_act_new = publish(
      Draft::new(kinds::THREAD, Author::node(me.clone()))
        .unwrap()
        .field("compacted", true)
        .unwrap()
        .field("ttl_secs", 3600i64)
        .unwrap()
        .reference("continues", Ref::to(dc_act0.clone()))
        .unwrap(),
    );
    publish(
      Draft::new(kinds::ASSIGNMENT, Author::user(me.clone()))
        .unwrap()
        .field("node", "phone")
        .unwrap()
        .field("thread", dc_act_old.as_str())
        .unwrap()
        .field("continue", true)
        .unwrap()
        .reference("thread", Ref::to(dc_act_old.clone()))
        .unwrap(),
    );
    // (b) Older sibling pinned by the user.
    let dc_pin0 = eph(3600);
    let dc_pin_old = publish(
      Draft::new(kinds::THREAD, Author::node(me.clone()))
        .unwrap()
        .field("compacted", true)
        .unwrap()
        .field("ttl_secs", 3600i64)
        .unwrap()
        .reference("continues", Ref::to(dc_pin0.clone()))
        .unwrap(),
    );
    let dc_pin_new = publish(
      Draft::new(kinds::THREAD, Author::node(me.clone()))
        .unwrap()
        .field("compacted", true)
        .unwrap()
        .field("ttl_secs", 3600i64)
        .unwrap()
        .reference("continues", Ref::to(dc_pin0.clone()))
        .unwrap(),
    );
    publish(
      Draft::new(kinds::SET, Author::user(me.clone()))
        .unwrap()
        .field("field", "pinned")
        .unwrap()
        .field("value", true)
        .unwrap()
        .reference("target", Ref::to(dc_pin_old.clone()))
        .unwrap(),
    );
    // (c) Older sibling kept permanently via `ttl_secs = 0`.
    let dc_keep0 = eph(3600);
    let dc_keep_old = publish(
      Draft::new(kinds::THREAD, Author::node(me.clone()))
        .unwrap()
        .field("compacted", true)
        .unwrap()
        .field("ttl_secs", 3600i64)
        .unwrap()
        .reference("continues", Ref::to(dc_keep0.clone()))
        .unwrap(),
    );
    let dc_keep_new = publish(
      Draft::new(kinds::THREAD, Author::node(me.clone()))
        .unwrap()
        .field("compacted", true)
        .unwrap()
        .field("ttl_secs", 3600i64)
        .unwrap()
        .reference("continues", Ref::to(dc_keep0.clone()))
        .unwrap(),
    );
    publish(
      Draft::new(kinds::SET, Author::user(me.clone()))
        .unwrap()
        .field("field", "ttl_secs")
        .unwrap()
        .field("value", 0i64)
        .unwrap()
        .reference("target", Ref::to(dc_keep_old.clone()))
        .unwrap(),
    );
    assert_eq!(crate::delete::expire_alone_at(&s, future).await, 0);
    for id in [
      &dc_act0,
      &dc_act_old,
      &dc_act_new,
      &dc_pin0,
      &dc_pin_old,
      &dc_pin_new,
      &dc_keep0,
      &dc_keep_old,
      &dc_keep_new,
    ] {
      assert!(exists(id), "double-compaction sibling {id} must survive");
    }

    // 14. `try_turn_with` returns `TurnAdmit::Deleted` for an already-deleted thread.
    assert_eq!(
      crate::detached::try_turn_with(
        s.clone(),
        t_claim.clone(),
        "too late".into(),
        "user@laptop".into(),
        None,
        Vec::new(),
        false,
        crate::detached::TurnOpts::default(),
      ),
      crate::detached::TurnAdmit::Deleted
    );

    node.stop().await.unwrap();
  }

  #[test]
  fn fresh_repos_excludes_failed_sessions_and_partial_not_held() {
    use stitch_net::PeerReport;
    use stitch_records::RepoId;
    let home: RepoId = "home".parse().unwrap();
    let proj_ok: RepoId = "p-ok".parse().unwrap();
    let proj_fail: RepoId = "p-fail".parse().unwrap();
    let local_only: RepoId = "p-local".parse().unwrap();

    // Peer answered summary (Ok PeerReport), `home` same, `proj_ok` synced Ok,
    // `proj_fail` session failed, `local_only` not held; second peer unreachable.
    let reports = vec![
      Ok(PeerReport {
        version: 3,
        same: vec![home.clone()],
        not_held: vec![local_only.clone()],
        synced: vec![
          (
            proj_ok.clone(),
            Ok(stitch_net::SessionReport {
              repo: proj_ok.to_string(),
              version: 3,
              rounds: 1,
              received: Vec::new(),
              sent: 0,
              conflicts: Vec::new(),
              rejected: Vec::new(),
              blobs_received: 0,
              blobs_sent: 0,
              blobs_unavailable: 0,
              elapsed: std::time::Duration::from_millis(5),
            }),
          ),
          (
            proj_fail.clone(),
            Err(stitch_net::Error::Net("session reset".into())),
          ),
        ],
        elapsed: std::time::Duration::from_millis(5),
      }),
      Err("offline".into()),
    ];
    let fresh = fresh_repos(2, &reports);
    assert!(fresh.contains(&home));
    assert!(fresh.contains(&proj_ok));
    assert!(
      !fresh.contains(&proj_fail),
      "failed repo session must not count as fresh"
    );
    assert!(
      !fresh.contains(&local_only),
      "not_held is not fresh while another peer is unreachable"
    );

    // When every known peer is reached and all report `not_held`, it is fresh (local-only).
    let all_reached = vec![
      Ok(PeerReport {
        version: 3,
        same: vec![home.clone()],
        not_held: vec![local_only.clone()],
        synced: Vec::new(),
        elapsed: std::time::Duration::from_millis(5),
      }),
      Ok(PeerReport {
        version: 3,
        same: vec![home.clone()],
        not_held: vec![local_only.clone()],
        synced: Vec::new(),
        elapsed: std::time::Duration::from_millis(5),
      }),
    ];
    let fresh_all = fresh_repos(2, &all_reached);
    assert!(fresh_all.contains(&home));
    assert!(fresh_all.contains(&local_only));
  }

  /// With two separate clones A and B of the same project (B seen last), a
  /// non-fixer thread in A gets A for `cwd`, `rules.place`, `edits.place`,
  /// `sandbox.writable` (and NOT B!), `hazard.roots`, and `guest_work`, while
  /// a fixer thread keeps plain `place_dir` (B) so worktree derivation is
  /// untouched. Also checks `start_dir` fallback with `cwd_node != me`.
  #[tokio::test]
  async fn tools_write_roots_and_sandbox_pin_to_threads_own_checkout() {
    let dir = tempfile::tempdir().unwrap();
    let d = std::fs::canonicalize(dir.path()).unwrap();
    let data = d.join("data");
    let home = data.join("home");
    let clone_a = d.join("clone-a");
    let clone_b = d.join("clone-b");
    std::fs::create_dir_all(&clone_a).unwrap();
    let git = |cwd: &Path, args: &[&str]| {
      let out = std::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .output()
        .unwrap();
      assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
      );
    };
    git(&clone_a, &["init", "--quiet"]);
    git(
      &clone_a,
      &[
        "-c",
        "user.name=Test",
        "-c",
        "user.email=test@example.com",
        "commit",
        "--quiet",
        "--allow-empty",
        "-m",
        "root",
      ],
    );
    git(
      &d,
      &[
        "clone",
        "--quiet",
        clone_a.to_str().unwrap(),
        clone_b.to_str().unwrap(),
      ],
    );

    crate::config::Config {
      node: Some("beast".into()),
      discovery: Some("local".into()),
      sync_interval_secs: Some(0),
      shell: Some(crate::config::ShellSettings {
        approval: Some("sandbox".into()),
        ..Default::default()
      }),
      apps: Some(crate::config::AppsSettings {
        port: Some(0),
        ..Default::default()
      }),
      ..Default::default()
    }
    .save(&data)
    .unwrap();
    let home_root = RecordRoot::init(&home, "home".parse().unwrap(), Role::Home).unwrap();
    stitch_store::Index::open(&data.join("index.sqlite"))
      .unwrap()
      .refresh(&home_root)
      .unwrap();

    let node = start(&data).await.unwrap();
    let s = node.shared();

    // Register clone_a first, then clone_b last (so `place_dir` returns clone_b).
    let here_a = s.place_of_dir(Some(clone_a.to_str().unwrap()));
    let (proj_root, place) = s.placement(None, false, &here_a).unwrap();
    let here_b = s.place_of_dir(Some(clone_b.to_str().unwrap()));
    s.saw(&here_b);
    assert_eq!(s.place_dir(&place), Some(clone_b.clone()));
    assert_eq!(
      s.place_dir_at(&place, Some(&clone_a)),
      Some(clone_a.clone())
    );

    // Publish a local thread recorded in clone_a on `beast` and a remote thread
    // whose cwd was recorded on `mbp` (even though clone_a exists on `beast`).
    let me = s.state().node.clone();
    let t_local = proj_root
      .publish(
        &me,
        stitch_records::Draft::new(
          stitch_records::kinds::THREAD,
          stitch_records::Author::user(me.clone()),
        )
        .unwrap()
        .field("cwd", clone_a.to_str().unwrap())
        .unwrap()
        .field("cwd_node", "beast")
        .unwrap(),
      )
      .unwrap()
      .id;
    let t_remote = proj_root
      .publish(
        &me,
        stitch_records::Draft::new(
          stitch_records::kinds::THREAD,
          stitch_records::Author::user(me.clone()),
        )
        .unwrap()
        .field("cwd", clone_a.to_str().unwrap())
        .unwrap()
        .field("cwd_node", "mbp")
        .unwrap(),
      )
      .unwrap()
      .id;
    let t_fixer = proj_root
      .publish(
        &me,
        stitch_records::Draft::new(
          stitch_records::kinds::THREAD,
          stitch_records::Author::user(me.clone()),
        )
        .unwrap()
        .field("fixer", true)
        .unwrap()
        .field("cwd", clone_a.to_str().unwrap())
        .unwrap()
        .field("cwd_node", "beast")
        .unwrap(),
      )
      .unwrap()
      .id;
    s.state().index.lock().unwrap().refresh(&proj_root).unwrap();

    // `start_dir` with no caller cwd (e.g. web/app) uses `t_local`'s clone_a,
    // while `t_remote` (`cwd_node == "mbp"`) falls back to clone_b.
    assert_eq!(
      s.start_dir(&place, None, Some(&t_local)),
      Some(clone_a.clone())
    );
    assert_eq!(
      s.start_dir(&place, Some(&d), Some(&t_local)),
      Some(clone_a.clone())
    );
    assert_eq!(
      s.start_dir(&place, None, Some(&t_remote)),
      Some(clone_b.clone())
    );

    let approver: crate::tools::Approver =
      Arc::new(|_| Box::pin(async { crate::tools::Decision::decline(None) }));
    let sel = s.selection(&place, Some(&clone_a), Some(&t_local));
    let tools = s.shell_tools(
      &proj_root,
      &place,
      false,
      Some(&t_local),
      Some(&clone_a),
      approver.clone(),
      None,
      &sel,
    );
    assert_eq!(tools.shell.cwd, clone_a);
    assert_eq!(tools.edits.place, Some(clone_a.clone()));
    assert_eq!(
      tools.shell.guest_work.as_ref().map(|(p, _)| p.clone()),
      Some(clone_a.clone())
    );
    assert_eq!(
      tools.shell.hazard.as_ref().unwrap().roots,
      vec![clone_a.clone()]
    );
    if let Some(sb) = &tools.shell.sandbox {
      assert_eq!(tools.shell.rules.place, Some(clone_a.clone()));
      assert!(
        sb.writable.contains(&clone_a),
        "sandbox.writable must contain clone_a: {:?}",
        sb.writable
      );
      assert!(
        !sb.writable.contains(&clone_b),
        "sandbox.writable must NOT contain clone_b: {:?}",
        sb.writable
      );
    }

    // Fixer threads keep plain `place_dir` (clone_b) so fixer worktree
    // derivation (`<main>-fix-<id>`) is untouched.
    let sel_fixer = s.selection(&place, Some(&clone_a), Some(&t_fixer));
    let fixer_tools = s.shell_tools(
      &proj_root,
      &place,
      false,
      Some(&t_fixer),
      Some(&clone_a),
      approver,
      None,
      &sel_fixer,
    );
    assert_eq!(fixer_tools.edits.place, Some(clone_b.clone()));
    if fixer_tools.shell.sandbox.is_some() {
      assert_eq!(fixer_tools.shell.rules.place, Some(clone_b.clone()));
    }

    node.stop().await.unwrap();
  }
}
