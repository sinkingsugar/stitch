//! A local Linux shell where no programs run (design §2.32): the node runs
//! shell sessions in a Linux guest, unkernel's (Linux compiled to
//! WebAssembly, running unmodified aarch64 Alpine programs), inside a web
//! view the host app lends, as it lends a browser for `browse_web`
//! (`web::hosted`).
//!
//! - **An external plugin, fetched with consent** (`plugin`): nothing of it
//!   ships with the node or the app; the user installs it from Settings,
//!   the node downloads and checks the pinned files, and serves its own
//!   installed copy. Until then the guest does not exist for the node: no
//!   tools, nothing said in the prompt.
//! - **The host is kept dumb** (`GuestHost`): it loads a URL in a hidden
//!   web view, tears it down, and says when its web content process died.
//!   The node owns the rest: a loopback bridge (`server`) serving the page,
//!   the SDK and the image, one WebSocket to the page for everything the
//!   guest does, and the guest's network (`wisp`).
//! - **Sessions are `stitch_shell::Session::remote`**, as an SSH host's:
//!   the guest's pty is the terminal, so every shell tool works as it does
//!   elsewhere. Each runs bash as the guest's `user` in a mount namespace
//!   of its own, the thread's working folder at `/work` (`fs`, served from
//!   here, confined to that folder), its `/etc/resolv.conf` the node's
//!   resolver (`wisp::RESOLVER`: real addresses, not the SDK's
//!   placeholders).
//! - **One guest per node**, booted at the first command, shared by every
//!   session, stopped after `idle` with no terminal traffic and no command
//!   running (its memory is the web view's, given back only when the view
//!   goes), started again after its web content process died.

#[cfg(not(mobile))]
pub mod chrome;
mod disk;
mod fs;
pub mod plugin;
mod server;
mod wisp;

#[cfg(all(test, not(mobile)))]
mod tests;

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use stitch_shell::{BoxFuture, Remote, RemoteConfig, Session, StopSignal};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_tungstenite::tungstenite::Message;

pub use plugin::{Assets, Manifest, Source, installed, manifest};

use fs::WorkFs;

/// Where the work folder is in the guest.
pub const WORK: &str = "/work";

/// A web view the host app lends the node for the guest: hidden (in its
/// window, so its timers run), loopback allowed, JSPI (WebKit 27+). The
/// calls come on the node's threads and may block briefly.
pub trait GuestHost: Send + Sync + 'static {
  /// Loads `url` in a fresh hidden web view (any earlier one torn down);
  /// returns once asked: the page connects back to the node.
  fn load(&self, url: &str) -> Result<(), String>;
  /// Tears the web view down, which frees the guest's memory.
  fn unload(&self);
  /// A host of its own for another guest (a `fresh` session's): another
  /// page or view. `None` (the default): this host lends one view, so
  /// there is only the shared guest.
  fn another(&self) -> Option<Arc<dyn GuestHost>> {
    None
  }
  /// Whether it can run the guest now; why not (no Chrome, one without
  /// JSPI).
  fn ready(&self) -> Result<(), String> {
    Ok(())
  }
  /// Forgets what pages of `origin` kept (a data disk left behind when its
  /// port was taken): done where the host can (Chrome), else nothing.
  fn forget(&self, _origin: &str) {}
  /// What it is, for the status (`stitch guest status`).
  fn describe(&self) -> String {
    "a web view the app lends".into()
  }
}

/// Why nothing runs in the guest: the node has it off.
pub(crate) const OFF: &str = "the Linux guest is turned off on this node (`stitch guest on`, or \
  the app's settings, turns it on)";

/// Fresh guests (`Guest::fresh`) at once on a node, at most.
pub const MAX_FRESH: usize = 3;

/// How the guest runs.
#[derive(Clone, Debug)]
pub struct GuestOptions {
  /// The guest's memory, in MiB (what a runaway program can take before
  /// it fails in the guest).
  pub memory_mib: u32,
  /// Stopped after this long without terminal traffic and with no
  /// command running.
  pub idle: Duration,
  /// The guest reaches the network (`wisp`).
  pub net: bool,
  /// One guest per thread (a desktop's): each thread's sessions in a
  /// guest of their own, with only its folder. Otherwise one guest shared
  /// by every thread (the phone's).
  pub per_thread: bool,
  /// Guests running at once with `per_thread` (threads' and `fresh`
  /// sessions'): past it the least recently used idle one stops.
  pub max_guests: usize,
  /// Each guest's data disk, in GiB (sparse: what is written takes
  /// space), where its root's changes are kept across reboots; 0: none
  /// (its root's changes in memory).
  pub disk_gib: u32,
}

impl Default for GuestOptions {
  fn default() -> GuestOptions {
    GuestOptions {
      memory_mib: 256,
      idle: Duration::from_secs(10 * 60),
      net: true,
      per_thread: false,
      max_guests: 6,
      disk_gib: 8,
    }
  }
}

type Lent = (Arc<dyn GuestHost>, GuestOptions);

static HOST: RwLock<Option<Lent>> = RwLock::new(None);
static ASSETS: RwLock<Option<PathBuf>> = RwLock::new(None);
static GUESTS: Mutex<Vec<Arc<Guest>>> = Mutex::new(Vec::new());

/// Lends the node a web view for the guest (the app does, before it opens
/// the node).
pub fn set_host(host: Arc<dyn GuestHost>, options: GuestOptions) {
  *HOST.write().unwrap_or_else(|e| e.into_inner()) = Some((host, options));
}

fn lent() -> Option<Lent> {
  HOST.read().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Serves the plugin's files from `dir` (`just guest-assets`' output)
/// instead of an installed copy: for desktops and tests.
pub fn use_assets_dir(dir: Option<PathBuf>) {
  *ASSETS.write().unwrap_or_else(|e| e.into_inner()) = dir;
}

/// The host's web content process died (iOS ended it: memory): sessions
/// end, saying so, and the guest starts again at the next command.
pub fn content_died(why: &str) {
  let guests: Vec<Arc<Guest>> = GUESTS.lock().expect("guests lock").clone();
  for g in guests {
    g.died(why);
  }
}

/// The node's guest: in the web view a host lent (iOS, visionOS), else,
/// on a desktop, in headless Chrome (`chrome::ChromeHost`, found as the
/// web tools find theirs, `browser`); `None` where neither is.
pub(crate) fn for_node(data: &Path, config: &crate::config::Config) -> Option<Arc<Guest>> {
  let mut all = GUESTS.lock().expect("guests lock");
  if let Some(g) = all.iter().find(|g| g.data == data) {
    return Some(g.clone());
  }
  let (host, options) = lent().or_else(|| desktop_host(data, config))?;
  let g = Guest::new(data, host, options);
  let on = config.guest.as_ref().and_then(|g| g.enabled) != Some(false);
  g.enabled.store(on, Ordering::SeqCst);
  all.push(g.clone());
  Some(g)
}

/// The node's guests (one per data directory; tests make their own).
fn roots(data: &Path) -> Vec<Arc<Guest>> {
  GUESTS
    .lock()
    .expect("guests lock")
    .iter()
    .filter(|g| g.data == data)
    .cloned()
    .collect()
}

/// Turns the guest on or off on this node (`[guest] enabled`, written by
/// the caller): off, no guest is offered or started, and running ones
/// stop, their sessions told why.
pub async fn set_enabled(data: &Path, on: bool) {
  for root in roots(data) {
    root.enable(on).await;
  }
}

/// The threads whose own guest runs here now (a desktop's).
pub(crate) fn thread_guests_up(data: &Path) -> Vec<String> {
  roots(data)
    .iter()
    .flat_map(|r| {
      r.threads
        .lock()
        .expect("threads lock")
        .iter()
        .filter(|(_, g)| g.vm_now().is_some())
        .map(|(t, _)| t.clone())
        .collect::<Vec<_>>()
    })
    .collect()
}

/// A thread's Linux sandbox was turned off (`Shared::set_guest`): its
/// guest stops, its sessions told why.
pub(crate) async fn thread_off(data: &Path, thread: &str) {
  for root in roots(data) {
    let g = root
      .threads
      .lock()
      .expect("threads lock")
      .get(thread)
      .cloned();
    if let Some(g) = g {
      g.shutdown("the user turned this thread's Linux sandbox off")
        .await;
    }
  }
}

/// What a client shows of the guest (`Request::GuestInfo`): one JSON
/// object, its status lines and the consent dialog's text with them.
pub fn info(data: &Path, guest: Option<&Arc<Guest>>) -> Value {
  let m = manifest();
  json!({
    "supported": guest.is_some(),
    "installed": installed(data),
    "enabled": guest.is_some_and(|g| g.enabled.load(Ordering::SeqCst)),
    "available": guest.is_some_and(|g| g.available()),
    "running": guest.map_or(0, |g| if g.per_thread() { g.live().len() } else { usize::from(g.vm_now().is_some()) }),
    "status": status(data, guest),
    "name": m.name,
    "version": m.version,
    "summary": m.summary,
    "download_bytes": m.download_size(),
    "installed_bytes": plugin::installed_size(),
    "sources": m.sources.iter().map(|s| json!({"name": s.name, "about": s.about, "url": s.url, "license": s.license})).collect::<Vec<_>>(),
  })
}

/// A desktop's host: headless Chrome, a guest per thread, with a
/// desktop's memory (`[guest]` settings).
#[cfg(not(mobile))]
fn desktop_host(data: &Path, config: &crate::config::Config) -> Option<Lent> {
  if !stitch_shell::CAN_SPAWN {
    return None;
  }
  let rt = tokio::runtime::Handle::try_current().ok()?;
  let browser = config.browser.clone().unwrap_or_default();
  let settings = config.guest.clone().unwrap_or_default();
  let host: Arc<dyn GuestHost> = Arc::new(chrome::ChromeHost::new(data, browser, rt));
  Some((
    host,
    GuestOptions {
      memory_mib: settings.memory_mib.filter(|m| *m >= 64).unwrap_or(512),
      per_thread: true,
      max_guests: settings.max_guests.filter(|n| *n > 0).unwrap_or(6),
      disk_gib: settings.disk_gib.unwrap_or(8),
      ..GuestOptions::default()
    },
  ))
}

#[cfg(mobile)]
fn desktop_host(_: &Path, _: &crate::config::Config) -> Option<Lent> {
  None
}

/// The status as this process sees it (`stitch guest status` with no
/// node running): within a Tokio runtime.
pub fn status_here(data: &Path, config: &crate::config::Config) -> Vec<String> {
  let guest = for_node(data, config);
  status(data, guest.as_ref())
}

/// Whether the node's guest is available (on, its plugin installed, its
/// host ready): on a node that runs no programs, its turns' local shell
/// (`node.rs`'s turn note, the app's "Continue here").
pub fn available_here(data: &Path, config: &crate::config::Config) -> bool {
  for_node(data, config).is_some_and(|g| g.available())
}

/// What the status says of the guest (`stitch guest status`, `stitch node
/// status`): the plugin, the host, whether it is available and runs.
pub fn status(data: &Path, guest: Option<&Arc<Guest>>) -> Vec<String> {
  let m = manifest();
  let mut out = Vec::new();
  let dir = ASSETS.read().unwrap_or_else(|e| e.into_inner()).clone();
  out.push(if let Some(dir) = dir {
    format!("plugin: served from {}", dir.display())
  } else if installed(data) {
    format!("plugin: {} {} installed", m.name, m.version)
  } else {
    format!(
      "plugin: not installed ({} MB to download: `stitch guest install`)",
      m.download_size() >> 20
    )
  });
  let Some(g) = guest else {
    out.push("host: none (no web view lent, and no Chrome on this kind of device)".into());
    out.push("available: no".into());
    return out;
  };
  out.push(format!("host: {}", g.host.describe()));
  let ready = g.host.ready();
  if let Err(e) = &ready {
    out.push(format!("  not ready: {e}"));
  }
  out.push(format!(
    "enabled: {}",
    if g.enabled() && g.per_thread() {
      "yes (`stitch guest off` turns it off); a thread has it once the user turns its Linux sandbox on (`stitch thread guest <id> on`)"
    } else if g.enabled() {
      "yes (`stitch guest off` turns it off)"
    } else {
      "no (`stitch guest on` turns it on)"
    }
  ));
  out.push(format!(
    "available: {}",
    if g.available() {
      "yes (shell tools: `host: \"linux\"`)"
    } else {
      "no"
    }
  ));
  if g.options.disk_gib > 0 {
    let pending = disk::names(data)
      .iter()
      .filter(|n| disk::reset_pending(data, n))
      .count();
    out.push(format!(
      "disk: {} GiB each (sparse), packages and files outside /work kept across reboots (`stitch guest reset`){}",
      g.options.disk_gib,
      if pending > 0 {
        format!("; {pending} to be made again at their next boot")
      } else {
        String::new()
      }
    ));
  } else {
    out.push("disk: none (the root's changes in memory)".into());
  }
  if g.options.per_thread {
    let threads = g
      .thread_guests()
      .iter()
      .filter(|t| t.vm_now().is_some())
      .count();
    out.push(format!(
      "running: {} of at most {} guests ({threads} threads', {} fresh)",
      g.live().len(),
      g.options.max_guests,
      g.fresh_count()
    ));
  } else {
    out.push(format!(
      "running: shared guest {}, {} fresh of at most {MAX_FRESH}",
      if g.vm_now().is_some() {
        "up"
      } else {
        "stopped"
      },
      g.fresh_count()
    ));
  }
  out
}

/// Whether a host lent a web view for the guest (it can run here).
pub fn supported() -> bool {
  lent().is_some()
}

/// Whether the guest runs now (booted, in its web view).
pub fn running(data: &Path) -> bool {
  GUESTS
    .lock()
    .expect("guests lock")
    .iter()
    .any(|g| g.data == data && g.vm_now().is_some())
}

/// Downloads and installs the plugin (`plugin::install`): the user agreed.
pub async fn install(
  data: &Path,
  progress: impl FnMut(&str, u64, u64) + Send,
) -> crate::Result<()> {
  plugin::install(data, progress).await.map(|_| ())
}

/// Removes the plugin: a guest running stops first, its sessions ended
/// saying why.
pub async fn uninstall(data: &Path) -> crate::Result<()> {
  let guests: Vec<Arc<Guest>> = GUESTS
    .lock()
    .expect("guests lock")
    .iter()
    .filter(|g| g.data == data)
    .cloned()
    .collect();
  for g in guests {
    for f in g.children() {
      f.shutdown(REMOVED).await;
    }
    g.shutdown(REMOVED).await;
  }
  plugin::uninstall(data)
}

/// Resets data disks (`stitch guest reset`, the app's `reset_guest`):
/// a desktop thread's (`thread`), else every one this node made. A guest
/// running on one stops, its sessions told; each is made again, empty, at
/// its next boot (`disk::mark_reset`). The names reset.
pub async fn reset(data: &Path, thread: Option<&str>) -> crate::Result<Vec<String>> {
  let roots: Vec<Arc<Guest>> = GUESTS
    .lock()
    .expect("guests lock")
    .iter()
    .filter(|g| g.data == data)
    .cloned()
    .collect();
  let mut names = disk_names(data, thread);
  for n in &names {
    disk::mark_reset(data, n);
  }
  for root in roots {
    names = root.reset_disks(thread).await;
  }
  Ok(names)
}

fn disk_names(data: &Path, thread: Option<&str>) -> Vec<String> {
  match thread {
    Some(t) => vec![format!("t-{t}")],
    None => disk::names(data),
  }
}

/// Why a guest's sessions ended when its plugin was removed.
pub(crate) const REMOVED: &str = "the Linux machine was removed from this device (Settings → \
  Linux Machine): its sessions ended, and commands without `host` no longer run here until it \
  is downloaded again";

/// Single-quoted for sh.
fn q(s: &str) -> String {
  format!("'{}'", s.replace('\'', "'\\''"))
}

/// The guest's own processes' groups: `tpgid` of a pid, from `/proc`.
const TPGID: &str = r#"tpgid() { sed 's/^.*) //' "/proc/$1/stat" 2>/dev/null | cut -d' ' -f6; }
"#;

// ---------------------------------------------------------------------

/// A session to open (`Guest::open`).
pub struct Open {
  /// For `STITCH_THREAD`.
  pub thread: String,
  /// The thread's working folder, mounted at `/work`.
  pub work: PathBuf,
  /// Where the session starts: in the work folder (`work` itself, or
  /// below it).
  pub start: PathBuf,
  /// The folder is mounted read-only (a read-only thread's).
  pub read_only: bool,
  pub rows: u16,
  pub cols: u16,
  pub max_output: usize,
  pub redact: Option<stitch_shell::Redact>,
}

/// The node's guest: booted when first needed, one for every session.
pub struct Guest {
  data: PathBuf,
  host: Arc<dyn GuestHost>,
  options: GuestOptions,
  booting: tokio::sync::Mutex<()>,
  current: Mutex<Option<Arc<Vm>>>,
  reaping: AtomicBool,
  /// Why the last guest ended, said with the next boot.
  ended: Mutex<Option<String>>,
  /// The fresh guests started from this one, while they live.
  fresh: Mutex<Vec<std::sync::Weak<Guest>>>,
  /// One session's own guest (`fresh`), stopped when the session ends.
  is_fresh: bool,
  /// With `per_thread`: each thread's guest, by thread.
  threads: Mutex<HashMap<String, Arc<Guest>>>,
  /// The node's guest this one was started from (a thread's or a fresh
  /// one's), which keeps the count of guests running.
  root: std::sync::Weak<Guest>,
  /// Boots one at a time, each making room first (the root's).
  slots: tokio::sync::Mutex<()>,
  /// Its data disk's name (`disk`): none for a desktop's node guest,
  /// which never boots itself.
  disk: Option<String>,
  /// The node has it on (`[guest] enabled`; the node's guest's counts).
  enabled: AtomicBool,
  /// Bumped by every stop (`shutdown`, `died`): a boot that saw another
  /// count when it began is not kept (stopped, turned off, removed or
  /// reset meanwhile).
  stops: AtomicU64,
}

impl Guest {
  pub fn new(data: &Path, host: Arc<dyn GuestHost>, options: GuestOptions) -> Arc<Guest> {
    let options_per_thread = options.per_thread;
    Arc::new(Guest {
      data: data.to_owned(),
      host,
      options,
      booting: tokio::sync::Mutex::new(()),
      current: Mutex::new(None),
      reaping: AtomicBool::new(false),
      ended: Mutex::new(None),
      fresh: Mutex::new(Vec::new()),
      is_fresh: false,
      threads: Mutex::new(HashMap::new()),
      root: std::sync::Weak::new(),
      slots: tokio::sync::Mutex::new(()),
      disk: (!options_per_thread).then(|| "node".to_owned()),
      enabled: AtomicBool::new(true),
      stops: AtomicU64::new(0),
    })
  }

  /// A guest started from this one, on its own host, its disk `disk`.
  fn child(self: &Arc<Self>, host: Arc<dyn GuestHost>, fresh: bool, disk: String) -> Arc<Guest> {
    Arc::new(Guest {
      data: self.data.clone(),
      host,
      options: self.options.clone(),
      booting: tokio::sync::Mutex::new(()),
      current: Mutex::new(None),
      reaping: AtomicBool::new(false),
      ended: Mutex::new(None),
      fresh: Mutex::new(Vec::new()),
      is_fresh: fresh,
      threads: Mutex::new(HashMap::new()),
      root: Arc::downgrade(self),
      slots: tokio::sync::Mutex::new(()),
      disk: Some(disk),
      enabled: AtomicBool::new(true),
      stops: AtomicU64::new(0),
    })
  }

  /// Where a thread's sessions run: with `per_thread`, its own guest
  /// (made when first asked, in another page: `GuestHost::another`), else
  /// this one, shared.
  pub fn for_thread(self: &Arc<Self>, thread: &str) -> Result<Arc<Guest>, String> {
    if !self.options.per_thread {
      return Ok(self.clone());
    }
    let mut threads = self.threads.lock().expect("threads lock");
    if let Some(g) = threads.get(thread) {
      return Ok(g.clone());
    }
    let host = self
      .host
      .another()
      .ok_or("this host lends one web view: no guest per thread")?;
    let g = self.child(host, false, format!("t-{thread}"));
    threads.insert(thread.to_owned(), g.clone());
    Ok(g)
  }

  /// The threads' guests, running or not.
  fn thread_guests(&self) -> Vec<Arc<Guest>> {
    self
      .threads
      .lock()
      .expect("threads lock")
      .values()
      .cloned()
      .collect()
  }

  /// Every guest started from this one: the threads' and the fresh ones.
  fn children(&self) -> Vec<Arc<Guest>> {
    let mut all = self.thread_guests();
    all.extend(self.fresh_guests());
    all
  }

  /// The guests started from this one running now.
  fn live(&self) -> Vec<Arc<Guest>> {
    self
      .children()
      .into_iter()
      .filter(|g| g.vm_now().is_some())
      .collect()
  }

  /// Before `me` boots: past `max_guests` running, the least recently
  /// used idle one stops (its sessions told why); all busy, refused.
  async fn make_room(&self, me: &Guest) -> Result<(), String> {
    let max = self.options.max_guests.max(1);
    loop {
      let mut live: Vec<(Duration, Arc<Guest>, Arc<Vm>)> = self
        .live()
        .into_iter()
        .filter(|g| !std::ptr::eq(Arc::as_ptr(g), me))
        .filter_map(|g| g.vm_now().map(|v| (v.quiet_for(), g, v)))
        .collect();
      if live.len() < max {
        return Ok(());
      }
      live.sort_by_key(|(quiet, _, _)| std::cmp::Reverse(*quiet));
      let mut freed = false;
      for (_, g, vm) in live {
        if !vm.busy().await {
          g.shutdown(&format!(
            "the Linux guest was stopped to make room for another (at most {max} run at once on \
             this node): its sessions ended, its disk is kept"
          ))
          .await;
          freed = true;
          break;
        }
      }
      if !freed {
        return Err(format!(
          "all {max} Linux guests this node runs at once are busy (a command runs in each): try \
           again once one is done, or raise `[guest] max_guests` in config.toml"
        ));
      }
    }
  }

  /// A throwaway guest of its own for one session (`fresh`), in another
  /// page of the host: booted with the session, stopped when it ends.
  /// Refused past `MAX_FRESH` at once, and where the host lends one view.
  pub fn fresh(self: &Arc<Self>) -> Result<Arc<Guest>, String> {
    let host = self.host.another().ok_or(
      "this device lends one web view for the Linux guest, so it has no fresh guests: use the \
       shared one (without `fresh`)",
    )?;
    let mut list = self.fresh.lock().expect("fresh lock");
    list.retain(|w| w.strong_count() > 0);
    if list.len() >= MAX_FRESH {
      return Err(format!(
        "{} fresh Linux guests run on this node already, at most {MAX_FRESH}: close the session \
         of one you are done with (shell_close), or use the shared guest (without `fresh`)",
        list.len()
      ));
    }
    // A slot of its own: its disk, made again at each boot.
    let used: Vec<String> = list
      .iter()
      .filter_map(std::sync::Weak::upgrade)
      .filter_map(|g| g.disk.clone())
      .collect();
    let slot = (1..=MAX_FRESH)
      .map(|n| format!("fresh-{n}"))
      .find(|n| !used.contains(n))
      .unwrap_or_else(|| "fresh-0".into());
    let g = self.child(host, true, slot);
    list.push(Arc::downgrade(&g));
    Ok(g)
  }

  /// The fresh guests alive now.
  fn fresh_guests(&self) -> Vec<Arc<Guest>> {
    self
      .fresh
      .lock()
      .expect("fresh lock")
      .iter()
      .filter_map(std::sync::Weak::upgrade)
      .collect()
  }

  /// How many fresh guests live now.
  pub fn fresh_count(&self) -> usize {
    self.fresh_guests().len()
  }

  /// Resets data disks (`reset`): marked to be made again at their next
  /// boot, the guests running on them stopped. The names.
  pub async fn reset_disks(self: &Arc<Self>, thread: Option<&str>) -> Vec<String> {
    let names = disk_names(&self.data, thread);
    for n in &names {
      disk::mark_reset(&self.data, n);
    }
    let mut all = self.children();
    all.push(self.clone());
    for g in all {
      if g.disk.as_ref().is_some_and(|d| names.contains(d)) && g.vm_now().is_some() {
        g.shutdown(
          "the Linux guest's disk was reset: its packages and files outside /work are gone",
        )
        .await;
      }
    }
    names
  }

  /// Whether each thread has a guest of its own here (a desktop's).
  pub fn per_thread(&self) -> bool {
    self.options.per_thread
  }

  /// Whether this is a session's own guest.
  pub fn is_fresh(&self) -> bool {
    self.is_fresh
  }

  /// The plugin's files: the directory `use_assets_dir` named, else the
  /// installed copy.
  pub fn assets(&self) -> Option<Assets> {
    if let Some(dir) = ASSETS.read().unwrap_or_else(|e| e.into_inner()).clone() {
      return Assets::in_dir(&dir);
    }
    plugin::installed_assets(&self.data)
  }

  /// Whether the guest can run here (its plugin installed, its host
  /// ready: on a desktop, a Chrome with JSPI).
  pub fn available(&self) -> bool {
    self.enabled() && self.assets().is_some() && self.host.ready().is_ok()
  }

  /// Whether the node has it on (`[guest] enabled`): the node's guest's
  /// switch, which its threads' and fresh guests follow.
  pub fn enabled(&self) -> bool {
    match self.root.upgrade() {
      Some(r) => r.enabled.load(Ordering::SeqCst),
      None => self.enabled.load(Ordering::SeqCst),
    }
  }

  /// Turns it on or off here; off, every guest of it stops.
  pub async fn enable(self: &Arc<Self>, on: bool) {
    self.enabled.store(on, Ordering::SeqCst);
    if !on {
      let why = "the Linux guest was turned off on this node (`stitch guest on` turns it on again)";
      for g in self.children() {
        g.shutdown(why).await;
      }
      self.shutdown(why).await;
    }
  }

  /// Why it cannot run here, when it cannot.
  pub fn unavailable(&self) -> Option<String> {
    if !self.enabled() {
      return Some(OFF.into());
    }
    if self.assets().is_none() {
      return Some(
        "the Linux guest's plugin is not installed on this node (`stitch guest install`)".into(),
      );
    }
    self.host.ready().err()
  }

  fn vm_now(&self) -> Option<Arc<Vm>> {
    self
      .current
      .lock()
      .expect("vm lock")
      .clone()
      .filter(|v| v.alive())
  }

  /// The running guest, booted when there is none.
  async fn vm(self: &Arc<Self>) -> Result<Arc<Vm>, String> {
    if let Some(v) = self.vm_now() {
      return Ok(v);
    }
    let _booting = self.booting.lock().await;
    if let Some(v) = self.vm_now() {
      return Ok(v);
    }
    if !self.enabled() {
      return Err(OFF.into());
    }
    let stops = self.stops.load(Ordering::SeqCst);
    let assets = self
      .assets()
      .ok_or("the Linux shell plugin is not installed")?;
    // Started from the node's guest: one boot at a time, past the count
    // of guests running only once another made room.
    let root = self.root.upgrade();
    let _slot = match &root {
      Some(r) => {
        let slot = r.slots.lock().await;
        r.make_room(self).await?;
        Some(slot)
      }
      None => None,
    };
    let started = Instant::now();
    let mut booted = self.boot(assets.clone()).await;
    // A disk the base could not use (cut off mid-write, broken): made
    // again, empty, once, and said.
    if let Ok((v, Some(why))) = &booted
      && let Some(name) = &self.disk
    {
      eprintln!("guest: disk {name} unusable ({why}): made again");
      v.kill("its disk is made again");
      let host = self.host.clone();
      let _ = tokio::task::spawn_blocking(move || host.unload()).await;
      disk::mark_reset(&self.data, name);
      *self.ended.lock().expect("ended lock") = Some(format!(
        "the Linux guest's disk could not be used ({why}): it was made again, empty (packages and \
         files outside /work are gone)"
      ));
      booted = self.boot(assets).await;
    }
    match booted.map(|(v, _)| v) {
      Ok(v) => {
        // Stopped, turned off or removed while it booted: not kept.
        let kept = {
          let mut current = self.current.lock().expect("vm lock");
          let still =
            self.stops.load(Ordering::SeqCst) == stops && self.enabled() && self.assets().is_some();
          if still {
            *current = Some(v.clone());
          }
          still
        };
        if !kept {
          let why = self
            .ended
            .lock()
            .expect("ended lock")
            .clone()
            .unwrap_or_else(|| "the Linux guest was stopped while it started".into());
          v.kill(&why);
          let host = self.host.clone();
          let _ = tokio::task::spawn_blocking(move || host.unload()).await;
          return Err(why);
        }
        eprintln!("guest: booted in {} ms", started.elapsed().as_millis());
        self.reap();
        Ok(v)
      }
      Err(e) => {
        let host = self.host.clone();
        let _ = tokio::task::spawn_blocking(move || host.unload()).await;
        Err(format!("the Linux guest did not start: {e}"))
      }
    }
  }

  /// Boots it: the page loaded, the kernel up, its data disk (made again
  /// first when a reset is marked) checked to hold the root's changes;
  /// when it does not, why.
  async fn boot(&self, assets: Assets) -> Result<(Arc<Vm>, Option<String>), String> {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let disk = self.disk.clone().filter(|_| self.options.disk_gib > 0);
    let (port, reset) = match &disk {
      Some(name) => (
        disk::port_of(&self.data, name),
        self.is_fresh || disk::reset_pending(&self.data, name),
      ),
      None => (0, false),
    };
    // The port of a guest stopped a moment ago is free again soon.
    let mut first = server::start(assets.clone(), tx.clone(), port).await;
    for _ in 0..20 {
      if port == 0 || first.is_ok() {
        break;
      }
      tokio::time::sleep(Duration::from_millis(100)).await;
      first = server::start(assets.clone(), tx.clone(), port).await;
    }
    let server = match first {
      Ok(s) => s,
      Err(e) if port != 0 => {
        let name = disk.as_deref().unwrap_or_default();
        let other = disk::repick(&self.data, name, port);
        eprintln!("guest: port {port} of disk {name} is taken ({e}): a new disk on {other}");
        // The disk left at the old origin is out of reach: its storage goes.
        let (host, origin) = (self.host.clone(), format!("http://127.0.0.1:{port}"));
        let _ = tokio::task::spawn_blocking(move || host.forget(&origin)).await;
        *self.ended.lock().expect("ended lock") = Some(format!(
          "the Linux guest's disk could not be reached (its port {port} is taken on this device): \
           it starts on a new, empty one"
        ));
        server::start(assets, tx, other)
          .await
          .map_err(|e| format!("its loopback bridge: {e}"))?
      }
      Err(e) => return Err(format!("its loopback bridge: {e}")),
    };
    let url = server.url();
    let host = self.host.clone();
    tokio::task::spawn_blocking(move || host.load(&url))
      .await
      .map_err(|e| e.to_string())??;
    let ws = tokio::time::timeout(Duration::from_secs(30), rx.recv())
      .await
      .ok()
      .flatten()
      .ok_or("its page did not connect back within 30 s (a web view without JSPI? the guest needs WebKit 27 or newer)")?;
    let vm = Vm::start(ws, server);
    let mut boot =
      json!({"t": "boot", "memoryMiB": self.options.memory_mib, "net": self.options.net});
    if disk.is_some() {
      boot["disk"] = json!({
        "size": u64::from(self.options.disk_gib) << 30,
        "reset": reset,
      });
    }
    let booted = vm.request(boot, Duration::from_secs(90)).await;
    match booted {
      Ok(b) => {
        eprintln!("guest: kernel up in {} ms ({})", b["ms"], b["transport"]);
        let Some(name) = disk else {
          return Ok((vm, None));
        };
        if reset {
          disk::reset_done(&self.data, &name);
        }
        // The base says where the root's changes go (`/run/kw-base`).
        let base = vm
          .exec(
            "cat /run/kw-base; cat /run/kw-overlay.msg 2>/dev/null",
            "root",
            None,
          )
          .await
          .map(|(_, out, _)| String::from_utf8_lossy(&out).into_owned())
          .unwrap_or_default();
        if base.lines().any(|l| l == "upper=data") {
          return Ok((vm, None));
        }
        let why = base
          .lines()
          .filter(|l| l.starts_with("why=") || l.starts_with("kw-"))
          .map(|l| l.trim_start_matches("why="))
          .filter(|l| !l.is_empty())
          .collect::<Vec<_>>()
          .join("; ");
        Ok((
          vm,
          Some(if why.is_empty() {
            "its root's changes are not on it".into()
          } else if why == "no data disk" {
            "its file system was not found or did not mount".into()
          } else {
            why
          }),
        ))
      }
      Err(e) => {
        vm.kill(&e);
        let page = vm.hello.lock().expect("hello lock").clone();
        Err(match page {
          Some(h) if h["isolated"] == false => {
            format!("{e} (the page is not cross-origin isolated)")
          }
          _ => e,
        })
      }
    }
  }

  /// Stops the idle guest now and then (one task, while one runs).
  fn reap(self: &Arc<Self>) {
    if self.reaping.swap(true, Ordering::SeqCst) {
      return;
    }
    let weak = Arc::downgrade(self);
    let every = (self.options.idle / 4).clamp(Duration::from_millis(200), Duration::from_secs(30));
    tokio::spawn(async move {
      loop {
        tokio::time::sleep(every).await;
        let Some(g) = weak.upgrade() else { return };
        let Some(vm) = g.vm_now() else {
          g.reaping.store(false, Ordering::SeqCst);
          return;
        };
        if vm.quiet_for() < g.options.idle || vm.busy().await {
          continue;
        }
        g.shutdown(&format!(
          "the Linux guest was stopped after {} idle, to give its memory back",
          crate::jobs::spoken(g.options.idle)
        ))
        .await;
      }
    });
  }

  /// Stops the guest: its sessions end, saying `why`.
  pub async fn shutdown(&self, why: &str) {
    let vm = {
      let mut current = self.current.lock().expect("vm lock");
      self.stops.fetch_add(1, Ordering::SeqCst);
      current.take()
    };
    if let Some(vm) = vm {
      *vm.stopping.lock().expect("stopping lock") = Some(why.to_owned());
      let _ = vm
        .request(json!({"t": "stop"}), Duration::from_secs(3))
        .await;
      vm.kill(why);
      let host = self.host.clone();
      let _ = tokio::task::spawn_blocking(move || host.unload()).await;
      *self.ended.lock().expect("ended lock") = Some(why.to_owned());
    }
  }

  fn died(&self, why: &str) {
    let vm = {
      let mut current = self.current.lock().expect("vm lock");
      self.stops.fetch_add(1, Ordering::SeqCst);
      current.take()
    };
    if let Some(vm) = vm {
      let said = format!(
        "the Linux guest's web view ended ({why}): its sessions and what ran in them are gone \
         (what it installed stays on its disk); it starts again at the next command"
      );
      // Before its sessions end: the next command, which may come at once,
      // says it.
      *self.ended.lock().expect("ended lock") = Some(said.clone());
      vm.kill(&said);
    }
    self.host.unload();
  }

  /// Opens a session: bash as `user` in the guest, the work folder at
  /// `/work`, started in `o.start`.
  pub async fn open(self: &Arc<Self>, o: Open) -> Result<(Session, Arc<GuestPty>), String> {
    let rel = o
      .start
      .strip_prefix(&o.work)
      .map_err(|_| {
        format!(
          "{} is outside the working folder ({}): in the Linux guest only it is there, at {WORK}",
          o.start.display(),
          o.work.display()
        )
      })?
      .to_owned();
    if !rel.components().all(|c| matches!(c, Component::Normal(_))) {
      return Err(format!("{}: not a plain path", o.start.display()));
    }
    let start = if rel.as_os_str().is_empty() {
      WORK.to_owned()
    } else {
      format!("{WORK}/{}", rel.to_string_lossy())
    };
    let vm = self.vm().await?;
    let mount = vm.mount_for(&o.work, o.read_only).await?;
    let used = Arc::new(MountUse {
      vm: Arc::downgrade(&vm),
      key: (o.work.clone(), o.read_only),
      done: AtomicBool::new(false),
    });
    let nonce = nonce();
    let rc = stitch_shell::remote_rc(&nonce);
    let id = vm.next.fetch_add(1, Ordering::Relaxed);
    let dir = format!("/run/stitch/s/{id}");
    let script = format!(
      r#"set -e
d={dir}
mkdir -p "$d" {WORK}
printf '%s' {rc} > "$d/rc"
chown -R 1000:1000 "$d"
chmod 700 "$d"
printf 'nameserver %s\n' {resolver} > /run/stitch/resolv.conf
cd /
exec unshare -m sh -c 'mount --bind "$1" {WORK} && {{ [ "$5" != 1 ] || mount --bind /run/stitch/resolv.conf /etc/resolv.conf; }} && cd "$2" && exec setpriv --reuid=1000 --regid=1000 --init-groups env -i HOME=/home/user USER=user LOGNAME=user SHELL=/bin/bash TERM=xterm-256color LANG=C.UTF-8 PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin STITCH_THREAD="$3" bash --noprofile --rcfile "$4/rc" --noediting -i' sh {mount} {start} {thread} "$d" {net}
"#,
      resolver = wisp::RESOLVER,
      net = u8::from(self.options.net),
      rc = q(&rc),
      mount = q(&mount),
      start = q(&start),
      thread = q(&o.thread),
    );
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let (end_tx, end_rx) = watch::channel(None);
    {
      // The mount is released when the session ends, however it ends (or
      // when it never starts: its end's sender dropped).
      let (used, mut end) = (used.clone(), end_rx.clone());
      tokio::spawn(async move {
        let _ = end.wait_for(Option::is_some).await;
        used.release();
      });
    }
    vm.ptys.lock().expect("ptys lock").insert(
      id,
      PtyEnds {
        output: out_tx,
        end: end_tx,
        pid: 0,
      },
    );
    let spawned = vm
      .request(
        json!({"t": "spawn", "p": id, "file": "/bin/sh", "args": ["-c", script],
          "opts": {"user": "root", "cwd": "/", "cols": o.cols, "rows": o.rows}}),
        Duration::from_secs(30),
      )
      .await;
    let pid = match spawned {
      Ok(v) => v["pid"].as_u64().unwrap_or(0) as u32,
      Err(e) => {
        vm.ptys.lock().expect("ptys lock").remove(&id);
        return Err(format!("the Linux guest started no shell: {e}"));
      }
    };
    if let Some(p) = vm.ptys.lock().expect("ptys lock").get_mut(&id) {
      p.pid = pid;
    }
    vm.touch();
    // What the shell prints, to the session.
    let (mut out_w, out_r) = tokio::io::duplex(64 * 1024);
    tokio::spawn(async move {
      while let Some(d) = out_rx.recv().await {
        if out_w.write_all(&d).await.is_err() {
          break;
        }
      }
    });
    // What the session types, to the shell.
    let (in_w, mut in_r) = tokio::io::duplex(64 * 1024);
    let to = vm.clone();
    tokio::spawn(async move {
      let mut buf = vec![0u8; 16 * 1024];
      loop {
        match in_r.read(&mut buf).await {
          Ok(0) | Err(_) => break,
          Ok(n) => {
            to.touch();
            let mut f = Vec::with_capacity(5 + n);
            f.push(2u8);
            f.extend_from_slice(&id.to_le_bytes());
            f.extend_from_slice(&buf[..n]);
            if to.out.send(Message::Binary(f.into())).is_err() {
              break;
            }
          }
        }
      }
    });
    let owner = self.is_fresh.then(|| self.clone());
    if let Some(g) = owner.clone() {
      // A fresh guest goes with its session, however it ends.
      let mut end = end_rx.clone();
      tokio::spawn(async move {
        let _ = end.wait_for(Option::is_some).await;
        g.shutdown("its session ended").await;
      });
    }
    let pty = Arc::new(GuestPty {
      vm: vm.clone(),
      id,
      pid,
      dir,
      end: end_rx,
      closed: AtomicBool::new(false),
      owner,
    });
    let session = Session::remote(RemoteConfig {
      nonce,
      output: Box::new(out_r),
      input: Box::new(in_w),
      remote: pty.clone(),
      rows: o.rows,
      cols: o.cols,
      max_output: o.max_output,
      redact: o.redact,
      resumed: None,
    })
    .await;
    match session {
      Ok(s) => Ok((s, pty)),
      Err(e) => {
        pty.close().await;
        Err(format!("the Linux guest's shell did not start: {e}"))
      }
    }
  }

  /// Whether its running guest has a folder mounted writable (a thread
  /// that became read-only has its guest started again first).
  pub fn mounted_writable(&self) -> bool {
    self.vm_now().is_some_and(|vm| {
      vm.mounts
        .lock()
        .expect("mounts lock")
        .keys()
        .any(|(_, ro)| !ro)
    })
  }

  /// What the last guest ended with, once (said with the next session).
  pub fn take_ended(&self) -> Option<String> {
    self.ended.lock().expect("ended lock").take()
  }
}

fn nonce() -> String {
  let t = server::token();
  t[..24].to_owned()
}

// ---------------------------------------------------------------------

struct PtyEnds {
  output: mpsc::UnboundedSender<Vec<u8>>,
  end: watch::Sender<Option<String>>,
  pid: u32,
}

/// A folder mounted in the guest.
struct Mounted {
  path: String,
  /// Its file system's number (`Vm::fs`).
  m: u32,
  /// Sessions using it.
  users: usize,
}

/// One session's use of a mount: released once (its session ended, or it
/// never started).
struct MountUse {
  vm: std::sync::Weak<Vm>,
  key: (PathBuf, bool),
  done: AtomicBool,
}

impl MountUse {
  fn release(&self) {
    if !self.done.swap(true, Ordering::SeqCst)
      && let Some(vm) = self.vm.upgrade()
    {
      vm.release(&self.key);
    }
  }
}

impl Drop for MountUse {
  fn drop(&mut self) {
    self.release();
  }
}

/// One booted guest: its page's connection.
struct Vm {
  out: mpsc::UnboundedSender<Message>,
  rid: AtomicU64,
  waiting: Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>,
  ptys: Mutex<HashMap<u32, PtyEnds>>,
  /// The folders mounted, by folder and mode: where, and how many
  /// sessions use each (unmounted, its file system dropped, when none).
  mounts: Mutex<HashMap<(PathBuf, bool), Mounted>>,
  /// One mount at a time (two sessions of a folder opening at once share
  /// one).
  mounting: tokio::sync::Mutex<()>,
  fs: Mutex<HashMap<u32, Arc<WorkFs>>>,
  next: AtomicU32,
  dead: watch::Sender<Option<String>>,
  last_io: Mutex<Instant>,
  hello: Mutex<Option<Value>>,
  /// Why the node is stopping it (`Guest::shutdown`): the sessions the
  /// stop ends say so, rather than how their shells went.
  stopping: Mutex<Option<String>>,
  _server: server::Server,
}

fn ended_as(end: &Value) -> String {
  match end["type"].as_str() {
    Some("exit") => format!("the shell exited with status {}", end["code"]),
    Some("signal") => format!("the shell was killed by signal {}", end["signal"]),
    Some("closed") => "the session was closed".into(),
    _ => match end["error"].as_str() {
      Some(e) => format!("the guest lost the session: {e}"),
      None => "the guest lost the session".into(),
    },
  }
}

impl Vm {
  fn start(ws: server::Control, server: server::Server) -> Arc<Vm> {
    let (mut sink, mut source) = ws.split();
    let (out, mut out_rx) = mpsc::unbounded_channel::<Message>();
    let (dead, _) = watch::channel(None);
    let mut lost = server.lost.clone();
    let vm = Arc::new(Vm {
      out,
      rid: AtomicU64::new(1),
      waiting: Mutex::new(HashMap::new()),
      ptys: Mutex::new(HashMap::new()),
      mounts: Mutex::new(HashMap::new()),
      mounting: tokio::sync::Mutex::new(()),
      fs: Mutex::new(HashMap::new()),
      next: AtomicU32::new(1),
      dead,
      last_io: Mutex::new(Instant::now()),
      hello: Mutex::new(None),
      stopping: Mutex::new(None),
      _server: server,
    });
    tokio::spawn(async move {
      while let Some(m) = out_rx.recv().await {
        let close = matches!(m, Message::Close(_));
        if sink.send(m).await.is_err() || close {
          break;
        }
      }
      let _ = sink.close().await;
    });
    let reader = vm.clone();
    tokio::spawn(async move {
      while let Some(Ok(m)) = source.next().await {
        match m {
          Message::Text(t) => reader.text(&t),
          Message::Binary(b) if b.len() >= 5 && b[0] == 1 => {
            let id = u32::from_le_bytes([b[1], b[2], b[3], b[4]]);
            reader.touch();
            if let Some(p) = reader.ptys.lock().expect("ptys lock").get(&id) {
              let _ = p.output.send(b[5..].to_vec());
            }
          }
          Message::Close(_) => break,
          _ => {}
        }
      }
      reader.kill(
        "the Linux guest's web view went away (its page closed, or its web content process ended)",
      );
    });
    // The bridge's listener reclaimed (iOS, while the app was suspended):
    // the guest can no longer read its image, so it is over.
    let weak = Arc::downgrade(&vm);
    tokio::spawn(async move {
      let why = match lost.wait_for(|l| l.is_some()).await {
        Ok(l) => l.clone().unwrap_or_default(),
        Err(_) => return,
      };
      if let Some(vm) = weak.upgrade() {
        vm.kill(&format!(
          "the Linux guest's loopback bridge was lost ({why})"
        ));
      }
    });
    vm
  }

  fn alive(&self) -> bool {
    self.dead.borrow().is_none()
  }

  fn touch(&self) {
    *self.last_io.lock().expect("io lock") = Instant::now();
  }

  fn quiet_for(&self) -> Duration {
    self.last_io.lock().expect("io lock").elapsed()
  }

  fn text(self: &Arc<Self>, t: &str) {
    let Ok(v) = serde_json::from_str::<Value>(t) else {
      return;
    };
    match v["t"].as_str() {
      Some("re") => {
        let rid = v["rid"].as_u64().unwrap_or(0);
        if let Some(tx) = self.waiting.lock().expect("waiting lock").remove(&rid) {
          let _ = tx.send(match v["err"].as_str() {
            Some(e) => Err(e.to_owned()),
            None => Ok(v["ok"].clone()),
          });
        }
      }
      Some("fs") => {
        let fs = v["m"]
          .as_u64()
          .and_then(|m| self.fs.lock().expect("fs lock").get(&(m as u32)).cloned());
        let out = self.out.clone();
        tokio::task::spawn_blocking(move || {
          let rid = v["rid"].clone();
          let r = match fs {
            Some(fs) => fs.call(v["op"].as_str().unwrap_or(""), &v),
            None => Err("ENODEV"),
          };
          let reply = match r {
            Ok(ok) => json!({"t": "fsr", "rid": rid, "ok": ok}),
            Err(e) => json!({"t": "fsr", "rid": rid, "err": e}),
          };
          let _ = out.send(Message::Text(reply.to_string().into()));
        });
      }
      Some("end") => {
        let id = v["p"].as_u64().unwrap_or(0) as u32;
        if let Some(p) = self.ptys.lock().expect("ptys lock").remove(&id) {
          let why = self.stopping.lock().expect("stopping lock").clone();
          let _ = p.end.send(Some(why.unwrap_or_else(|| ended_as(&v["end"]))));
        }
        self.touch();
      }
      Some("exited") => {
        let console = v["console"].as_str().unwrap_or("");
        let tail: String = console
          .lines()
          .rev()
          .take(5)
          .collect::<Vec<_>>()
          .into_iter()
          .rev()
          .collect::<Vec<_>>()
          .join("\n");
        self.kill(&format!(
          "the Linux guest's kernel stopped ({}){}",
          v["how"],
          if tail.is_empty() {
            String::new()
          } else {
            format!(":\n{tail}")
          }
        ));
      }
      Some("log") => eprintln!("guest: {}", v["msg"].as_str().unwrap_or("")),
      Some("hello") => *self.hello.lock().expect("hello lock") = Some(v),
      _ => {}
    }
  }

  /// Ends it: its sessions end saying `why`, what waits on it fails.
  fn kill(&self, why: &str) {
    let first = self.dead.send_if_modified(|d| {
      if d.is_none() {
        *d = Some(why.to_owned());
        true
      } else {
        false
      }
    });
    if !first {
      return;
    }
    for (_, p) in self.ptys.lock().expect("ptys lock").drain() {
      let _ = p.end.send(Some(why.to_owned()));
    }
    for (_, w) in self.waiting.lock().expect("waiting lock").drain() {
      let _ = w.send(Err(why.to_owned()));
    }
    for (_, fs) in self.fs.lock().expect("fs lock").drain() {
      fs.close_all();
    }
    let _ = self.out.send(Message::Close(None));
    self._server.stop();
  }

  /// Sends a request; its answer.
  async fn request(&self, mut v: Value, timeout: Duration) -> Result<Value, String> {
    if let Some(why) = self.dead.borrow().clone() {
      return Err(why);
    }
    let rid = self.rid.fetch_add(1, Ordering::Relaxed);
    v["rid"] = json!(rid);
    let (tx, rx) = oneshot::channel();
    self.waiting.lock().expect("waiting lock").insert(rid, tx);
    if self.out.send(Message::Text(v.to_string().into())).is_err() {
      self.waiting.lock().expect("waiting lock").remove(&rid);
      return Err("the guest's page is gone".into());
    }
    match tokio::time::timeout(timeout, rx).await {
      Ok(Ok(r)) => r,
      Ok(Err(_)) => Err("the guest's page is gone".into()),
      Err(_) => {
        self.waiting.lock().expect("waiting lock").remove(&rid);
        Err(format!(
          "the guest did not answer `{}` within {} s",
          v["t"].as_str().unwrap_or("?"),
          timeout.as_secs()
        ))
      }
    }
  }

  fn send(&self, v: Value) {
    let _ = self.out.send(Message::Text(v.to_string().into()));
  }

  /// Runs a program to its end: its status and outputs.
  async fn exec(
    &self,
    script: &str,
    user: &str,
    input: Option<&[u8]>,
  ) -> Result<(i64, Vec<u8>, Vec<u8>), String> {
    let b64 = base64::engine::general_purpose::STANDARD;
    let mut v = json!({"t": "exec", "file": "/bin/sh", "args": ["-c", script], "opts": {"user": user, "cwd": "/"}});
    if let Some(i) = input {
      v["input"] = json!(b64.encode(i));
    }
    let r = self.request(v, Duration::from_secs(30)).await?;
    let dec = |k: &str| b64.decode(r[k].as_str().unwrap_or("")).unwrap_or_default();
    Ok((
      r["code"].as_i64().unwrap_or(-1),
      dec("stdout"),
      dec("stderr"),
    ))
  }

  /// The guest path where `dir` is mounted (`read_only` or not), mounted
  /// first when it is not yet; counted as used by one more session until
  /// `release`.
  async fn mount_for(&self, dir: &Path, read_only: bool) -> Result<String, String> {
    let key = (dir.to_owned(), read_only);
    let _one = self.mounting.lock().await;
    if let Some(m) = self.mounts.lock().expect("mounts lock").get_mut(&key) {
      m.users += 1;
      return Ok(m.path.clone());
    }
    if !dir.is_dir() {
      return Err(format!(
        "the working folder {} is not a directory",
        dir.display()
      ));
    }
    let m = self.next.fetch_add(1, Ordering::Relaxed);
    let path = format!("/run/stitch/mnt/{m}");
    self
      .fs
      .lock()
      .expect("fs lock")
      .insert(m, Arc::new(WorkFs::new(dir, read_only)));
    let mounted = self
      .request(
        json!({"t": "mount", "m": m, "path": path, "readOnly": read_only}),
        Duration::from_secs(30),
      )
      .await;
    if let Err(e) = mounted {
      // Nothing of it is kept.
      if let Some(fs) = self.fs.lock().expect("fs lock").remove(&m) {
        fs.close_all();
      }
      return Err(format!("mounting {} in the guest: {e}", dir.display()));
    }
    self.mounts.lock().expect("mounts lock").insert(
      key,
      Mounted {
        path: path.clone(),
        m,
        users: 1,
      },
    );
    Ok(path)
  }

  /// A session that used `key`'s mount ended: the last one gone, the
  /// folder is unmounted and its file system dropped here, so nothing in
  /// the guest reaches it any more (a thread switched to read-only keeps
  /// no writable mount of its folder).
  fn release(self: &Arc<Self>, key: &(PathBuf, bool)) {
    let gone = {
      let mut mounts = self.mounts.lock().expect("mounts lock");
      match mounts.get_mut(key) {
        Some(m) if m.users > 1 => {
          m.users -= 1;
          None
        }
        Some(_) => mounts.remove(key),
        None => None,
      }
    };
    let Some(gone) = gone else { return };
    if let Some(fs) = self.fs.lock().expect("fs lock").remove(&gone.m) {
      fs.close_all();
    }
    if self.alive() {
      let vm = self.clone();
      tokio::spawn(async move {
        let _ = vm
          .exec(&format!("umount -l {}", q(&gone.path)), "root", None)
          .await;
      });
    }
  }

  /// The mounts there are now (tests).
  #[cfg(all(test, not(mobile)))]
  pub(crate) fn mounted(&self) -> Vec<(PathBuf, bool)> {
    self
      .mounts
      .lock()
      .expect("mounts lock")
      .keys()
      .cloned()
      .collect()
  }

  /// Whether a command runs in any session (its terminal held by a group
  /// other than the shell's).
  async fn busy(&self) -> bool {
    let pids: Vec<u32> = self
      .ptys
      .lock()
      .expect("ptys lock")
      .values()
      .map(|p| p.pid)
      .filter(|p| *p > 0)
      .collect();
    if pids.is_empty() {
      return false;
    }
    let list = pids
      .iter()
      .map(u32::to_string)
      .collect::<Vec<_>>()
      .join(" ");
    let script = format!(
      "{TPGID}for p in {list}; do g=$(tpgid $p); if [ -n \"$g\" ] && [ \"$g\" != \"$p\" ] && [ \"$g\" -gt 0 ]; then echo busy; fi; done"
    );
    match self.exec(&script, "root", None).await {
      Ok((_, out, _)) => !out.is_empty(),
      // Unknown: not stopped on a guess.
      Err(_) => true,
    }
  }
}

/// A session's terminal in the guest, as `Session::remote` needs it.
pub struct GuestPty {
  vm: Arc<Vm>,
  id: u32,
  pid: u32,
  dir: String,
  end: watch::Receiver<Option<String>>,
  closed: AtomicBool,
  /// A fresh guest's: stopped when this session closes.
  owner: Option<Arc<Guest>>,
}

impl Remote for GuestPty {
  fn gone(&self) -> bool {
    self.end.borrow().is_some() || self.vm.dead.borrow().is_some()
  }

  fn resize(&self, rows: u16, cols: u16) {
    self
      .vm
      .send(json!({"t": "resize", "p": self.id, "cols": cols, "rows": rows}));
  }

  fn put_file(&self, name: String, data: Vec<u8>) -> BoxFuture<'_, std::io::Result<String>> {
    Box::pin(async move {
      let path = format!("{}/{name}", self.dir);
      let (code, _, err) = self
        .vm
        .exec(
          &format!("umask 077; cat > {}", q(&path)),
          "user",
          Some(&data),
        )
        .await
        .map_err(std::io::Error::other)?;
      if code != 0 {
        return Err(std::io::Error::other(format!(
          "writing {path} in the guest failed: {}",
          String::from_utf8_lossy(&err).trim()
        )));
      }
      Ok(path)
    })
  }

  fn signal(&self, signal: StopSignal) -> BoxFuture<'_, Option<i32>> {
    Box::pin(async move {
      let sig = match signal {
        StopSignal::Term => "TERM",
        StopSignal::Kill => "KILL",
      };
      let p = self.pid;
      let script = format!(
        "{TPGID}g=$(tpgid {p}); if [ -n \"$g\" ] && [ \"$g\" != {p} ] && [ \"$g\" -gt 1 ]; then kill -{sig} \"-$g\" && echo \"$g\"; fi"
      );
      let (_, out, _) = self.vm.exec(&script, "root", None).await.ok()?;
      String::from_utf8_lossy(&out).trim().parse().ok()
    })
  }

  fn close(&self) -> BoxFuture<'_, ()> {
    Box::pin(async move {
      if self.closed.swap(true, Ordering::SeqCst) {
        return;
      }
      let _ = self
        .vm
        .request(json!({"t": "close", "p": self.id}), Duration::from_secs(5))
        .await;
      let dir = self.dir.clone();
      let _ = self
        .vm
        .exec(&format!("rm -rf {}", q(&dir)), "root", None)
        .await;
      let mut end = self.end.clone();
      let _ = tokio::time::timeout(Duration::from_secs(2), end.wait_for(Option::is_some)).await;
      if let Some(g) = &self.owner {
        g.shutdown("its session was closed").await;
      }
    })
  }

  fn ended(&self) -> BoxFuture<'_, String> {
    Box::pin(async move {
      let mut end = self.end.clone();
      match end.wait_for(Option::is_some).await {
        Ok(v) => v.clone().unwrap_or_default(),
        Err(_) => "the guest went away".into(),
      }
    })
  }
}

impl GuestPty {
  /// The shell's pid in the guest.
  pub fn pid(&self) -> u32 {
    self.pid
  }
}
