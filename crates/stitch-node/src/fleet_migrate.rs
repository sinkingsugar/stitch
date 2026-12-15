//! Zero-touch migration to Peer identity v2 (design §2.6, *Zero-touch
//! migration*): the node's side of `stitch/migrate/2`.
//!
//! - By default (generic public builds, `[fleet] migration_seed` unset):
//!   - Running `stitch fleet migrate --start` writes the durable local
//!     marker `<data>/identity/migrate-seed`. On that node, with no fleet
//!     pinned it makes the genesis live (its legacy list frozen first),
//!     pins and switches to v2 in its running process (no restart, no turn
//!     cut), signs its own keys, and serves `stitch/migrate/2`.
//!     `stitch fleet migrate --stop` removes the marker and stops serving.
//!   - Every other already-paired node discovers the active seed
//!     automatically among its v1 peers, moves to that seed's fleet in
//!     place, and carries a move on where it stopped (a phone suspended
//!     mid-way). When no seed is active it stays quietly on `/1` and writes
//!     nothing of v2; competing seeds offering different geneses pause it.
//! - `[fleet] migration_seed` in `config.toml` remains an optional explicit
//!   local override (naming self to serve as seed, or a specific peer to
//!   pin only from that peer). Parse errors fail closed rather than falling
//!   back to automatic discovery.
//! - The seed tells the user of each device it admits, and of the end.

use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use stitch_net::MigrateOutcome;
use tokio::sync::{Notify, mpsc, watch};
use tokio::time::Instant;

use crate::config::Config;
use crate::node::Shared;

/// In-process wakeup channel (used by `resume`, `start_seed`, `stop_seed` so
/// phones and tests wake immediately without polling).
static WAKE: OnceLock<watch::Sender<u64>> = OnceLock::new();

fn wake_tx() -> &'static watch::Sender<u64> {
  WAKE.get_or_init(|| watch::channel(0).0)
}

fn wake_in_process() {
  wake_tx().send_modify(|n| *n = n.wrapping_add(1));
}

/// Whether the local migration seed marker (`<data>/identity/migrate-seed`)
/// is present.
pub fn is_seed_marked(data: &Path) -> bool {
  stitch_net::migrate_seed_marked(&data.join("identity"))
}

/// Whether `seed` (a node name or endpoint ID from `[fleet] migration_seed`)
/// names this node (`node_name` or the public key in `<data>/node.key`).
pub fn is_self_seed(data: &Path, node_name: &str, seed: &str) -> bool {
  if seed == node_name {
    return true;
  }
  let key_path = data.join("node.key");
  key_path.is_file()
    && stitch_net::load_or_create_key(&key_path)
      .ok()
      .is_some_and(|k| k.public().to_string() == seed)
}

/// Enables this node as its fleet's migration seed by durably writing
/// `<data>/identity/migrate-seed`. Refuses cleanly before writing the marker
/// if `config.toml` cannot be parsed, if `[fleet] migration_seed` explicitly
/// points to another node, or if a fleet is already pinned here and this
/// node is not an admin of it. Returns whether the marker was newly created.
pub fn start_seed(data: &Path, state: &stitch_net::NodeState) -> stitch_net::Result<bool> {
  if let Some(other) = configured_seed(data)?
    && !is_self_seed(data, state.node.as_str(), &other)
  {
    return Err(stitch_net::Error::Config(format!(
      "[fleet] migration_seed = \"{other}\" in config.toml names another node; remove it before \
       running `stitch fleet migrate --start`"
    )));
  }
  if state.identity().is_some() && !state.fleet_status()?.admin {
    return Err(stitch_net::Error::Refused(
      "this node is not an admin of the pinned fleet: run `stitch fleet migrate --start` on an \
       admin node instead"
        .into(),
    ));
  }
  let created = stitch_net::set_migrate_seed_marker(&data.join("identity"), true)?;
  wake_in_process();
  Ok(created)
}

/// Disables this node as a migration seed by durably removing
/// `<data>/identity/migrate-seed`. Returns whether a marker was removed.
pub fn stop_seed(data: &Path) -> stitch_net::Result<bool> {
  let removed = stitch_net::set_migrate_seed_marker(&data.join("identity"), false)?;
  wake_in_process();
  Ok(removed)
}

/// Where this node's migration stands (`stitch fleet migrate`, the
/// app): the mode/seed, seed progress when serving, and the journal, as text.
pub fn status(data: &Path) -> String {
  let identity = data.join("identity");
  let seed = configured_seed(data);
  let marked = stitch_net::migrate_seed_marked(&identity);
  let (mode, show_seed_progress) = match &seed {
    Ok(Some(s)) => (
      format!("explicit seed `{s}` ([fleet] migration_seed)"),
      true,
    ),
    Ok(None) if marked => ("seed (`stitch fleet migrate --start`)".into(), true),
    Ok(None) => ("automatic discovery (generic)".into(), false),
    Err(e) => (
      format!("error reading config.toml (migration halted): {e}"),
      false,
    ),
  };
  let journal = stitch_net::MigrateJournal::load(&identity).unwrap_or_default();
  let mut out = format!("migration mode: {mode}\n{}", journal.describe());
  if show_seed_progress {
    let progress = stitch_net::SeedProgress::load(&identity);
    if progress.complete || !progress.committed.is_empty() || !progress.synced_v2.is_empty() {
      let committed: Vec<&str> = progress.committed.iter().map(String::as_str).collect();
      let synced: Vec<&str> = progress.synced_v2.iter().map(String::as_str).collect();
      out.push_str(&format!(
        "\nseed progress: {}; committed: {}; synced /2: {}",
        if progress.complete {
          "complete"
        } else {
          "in progress"
        },
        if committed.is_empty() {
          "none".into()
        } else {
          committed.join(", ")
        },
        if synced.is_empty() {
          "none".into()
        } else {
          synced.join(", ")
        },
      ));
    }
  }
  out
}

/// Clears a paused migration (the user's): the next pass goes on, and a
/// conflict still there pauses it again. Whether it was paused.
pub fn resume(data: &Path) -> stitch_net::Result<bool> {
  let resumed = stitch_net::migrate_resume(&data.join("identity"))?;
  if resumed {
    wake_in_process();
  }
  Ok(resumed)
}

/// Optional explicit override from this node's `[fleet] migration_seed`
/// in `config.toml`. Fails closed on config read/parse errors so a broken
/// `config.toml` never silently falls back to generic automatic discovery.
pub fn configured_seed(data: &Path) -> stitch_net::Result<Option<String>> {
  // A live pass must never wait on a FIFO put in place of the config
  // (including while the old process drains for a build upgrade). Open
  // nonblocking and check the opened file, not a path checked before open.
  use std::io::Read;
  use std::os::unix::fs::OpenOptionsExt;
  let path = data.join("config.toml");
  let io = |source| stitch_net::Error::Io {
    path: path.display().to_string(),
    source,
  };
  let mut file = match std::fs::OpenOptions::new()
    .read(true)
    .custom_flags(libc::O_NONBLOCK)
    .open(&path)
  {
    Ok(file) => file,
    Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
    Err(e) => return Err(io(e)),
  };
  if !file.metadata().map_err(io)?.is_file() {
    return Err(stitch_net::Error::Config(
      "config.toml is not a regular file".into(),
    ));
  }
  let mut text = String::new();
  file.read_to_string(&mut text).map_err(io)?;
  let cfg: Config = toml::from_str(&text).map_err(|e| stitch_net::Error::Config(e.to_string()))?;
  Ok(
    cfg
      .fleet
      .and_then(|f| f.migration_seed)
      .map(|s| s.trim().to_owned())
      .filter(|s| !s.is_empty()),
  )
}

/// Tests: the time between passes, in milliseconds (0: the default).
static PASS_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Tests: passes `every` apart instead of a minute.
#[doc(hidden)]
pub fn set_pass_interval(every: Duration) {
  let ms = every.as_millis().min(u64::MAX as u128) as u64;
  PASS_MS.store(ms, std::sync::atomic::Ordering::SeqCst);
}

fn parse_migrate_secs(val: Option<&str>) -> Duration {
  val
    .and_then(|s| s.trim().parse::<u64>().ok())
    .filter(|&s| s > 0)
    .map(Duration::from_secs)
    .unwrap_or(Duration::from_secs(60))
}

/// How long between passes: a minute (`STITCH_MIGRATE_SECS`, or
/// `set_pass_interval` in tests), backing off up to ten minutes when idle
/// or when a seed is not reached. Always non-zero.
fn first_wait() -> Duration {
  let ms = PASS_MS.load(std::sync::atomic::Ordering::SeqCst);
  if ms > 0 {
    return Duration::from_millis(ms);
  }
  parse_migrate_secs(std::env::var("STITCH_MIGRATE_SECS").ok().as_deref())
}

#[cfg(not(any(target_os = "ios", target_os = "visionos")))]
mod desktop_watch {
  use std::path::Path;
  use std::time::{Duration, SystemTime};

  #[derive(Clone, Copy, Debug, PartialEq, Eq)]
  struct FileSig {
    exists: bool,
    len: u64,
    modified: Option<SystemTime>,
  }

  fn file_sig(path: &Path) -> FileSig {
    match std::fs::metadata(path) {
      Ok(m) => FileSig {
        exists: true,
        len: m.len(),
        modified: m.modified().ok(),
      },
      Err(_) => FileSig {
        exists: false,
        len: 0,
        modified: None,
      },
    }
  }

  /// Watches local CLI/config changes (`migrate-seed`, `migrate.toml`,
  /// `config.toml`) on desktop nodes so `stitch fleet migrate --start` /
  /// `--stop` / `--resume` apply promptly without a restart. Not compiled on
  /// iOS/visionOS, where no separate CLI runs.
  pub(super) struct Watcher {
    tick: tokio::time::Interval,
    seed_marked: FileSig,
    config: FileSig,
    journal: FileSig,
  }

  impl Watcher {
    pub(super) async fn new(data: &Path, first: Duration) -> Self {
      let poll = first
        .min(Duration::from_secs(5))
        .max(Duration::from_millis(1));
      let mut tick = tokio::time::interval(poll);
      tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
      tick.tick().await;
      let (seed_marked, config, journal) = Self::sample(data);
      Self {
        tick,
        seed_marked,
        config,
        journal,
      }
    }

    fn sample(data: &Path) -> (FileSig, FileSig, FileSig) {
      let id = data.join("identity");
      (
        file_sig(&stitch_net::migrate_seed_path(&id)),
        file_sig(&data.join("config.toml")),
        file_sig(&stitch_net::MigrateJournal::path(&id)),
      )
    }

    pub(super) async fn changed(&mut self, data: &Path) {
      loop {
        self.tick.tick().await;
        let cur = Self::sample(data);
        if cur != (self.seed_marked, self.config, self.journal) {
          (self.seed_marked, self.config, self.journal) = cur;
          return;
        }
      }
    }
  }
}

#[cfg(any(target_os = "ios", target_os = "visionos"))]
mod desktop_watch {
  use std::path::Path;
  use std::time::Duration;

  pub(super) struct Watcher;

  impl Watcher {
    pub(super) async fn new(_data: &Path, _first: Duration) -> Self {
      Self
    }

    pub(super) async fn changed(&mut self, _data: &Path) {
      std::future::pending::<()>().await
    }
  }
}

/// The migration's events, as the network layer gives them.
pub(crate) enum Told {
  Migrated {
    name: String,
    node: String,
    fingerprint: String,
    remaining: Vec<String>,
  },
  Complete(Vec<String>),
}

/// Runs until the node stops.
pub(crate) async fn run(
  s: Arc<Shared>,
  mut told: mpsc::UnboundedReceiver<Told>,
  mut stop: watch::Receiver<bool>,
) {
  let first = first_wait();
  let max_wait = (first * 10).min(Duration::from_secs(600)).max(first);
  let mut watcher = desktop_watch::Watcher::new(&s.data, first).await;
  let mut in_proc = wake_tx().subscribe();

  // Wake promptly when a peer sync brings a fleet authority record to an
  // unpinned node (e.g. a seed just ran `stitch fleet migrate --start`).
  let home_wake = Arc::new(Notify::new());
  {
    let wake = home_wake.clone();
    s.state()
      .index
      .lock()
      .expect("index lock")
      .changes()
      .subscribe(move |c| {
        if c.origin.is_some() {
          wake.notify_one();
        }
      });
  }

  let mut wait = Duration::ZERO;
  let mut next_pass = Instant::now();
  let mut last_pass = Instant::now();
  let mut saw_authority = false;
  let mut said = String::new();

  loop {
    tokio::select! {
      _ = tokio::time::sleep_until(next_pass) => {}
      _ = watcher.changed(&s.data) => {
        wait = Duration::ZERO;
      }
      Ok(()) = in_proc.changed() => {
        wait = Duration::ZERO;
      }
      _ = home_wake.notified() => {
        if !should_wake_on_sync(&s, &mut saw_authority, last_pass, first).await {
          continue;
        }
        wait = Duration::ZERO;
      }
      Some(t) = told.recv() => {
        tell(&s, t).await;
        continue;
      }
      _ = stop.changed() => return,
    }
    let (next, line) = pass(&s).await;
    last_pass = Instant::now();
    if let Some(line) = line
      && line != said
    {
      eprintln!("migration: {line}");
      said = line;
    }
    wait = match next {
      Next::Soon => first,
      Next::Later | Next::Idle => (wait * 2).clamp(first, max_wait),
    };
    next_pass = last_pass + wait;
  }
}

/// Whether an incoming peer sync should trigger an immediate migration pass.
/// Stays quiet in normal v1 fleets (no `authority` records), on config
/// errors, and once pinned.
async fn should_wake_on_sync(
  s: &Arc<Shared>,
  saw_authority: &mut bool,
  last_pass: Instant,
  cooldown: Duration,
) -> bool {
  let state = s.state().clone();
  let Ok(configured) = configured_seed(&s.data) else {
    return false;
  };
  if state.is_migration_seed() || (configured.is_none() && is_seed_marked(&s.data)) {
    return false;
  }
  let journal = stitch_net::MigrateJournal::load(&s.data.join("identity")).unwrap_or_default();
  if journal.paused.is_some() {
    return false;
  }
  let incomplete = matches!(journal.state.as_deref(), Some("prepared" | "pinned"));
  if state.identity().is_some() && !incomplete {
    return false;
  }
  if state.home().is_none() {
    return false;
  }
  let has_authority = tokio::task::spawn_blocking(move || {
    state
      .index
      .lock()
      .expect("index lock")
      .records(Some(stitch_records::kinds::AUTHORITY))
      .is_ok_and(|r| !r.is_empty())
  })
  .await
  .unwrap_or(false);
  if !has_authority {
    return false;
  }
  let first_seen = !*saw_authority;
  *saw_authority = true;
  first_seen || last_pass.elapsed() >= cooldown
}

enum Next {
  /// Tried again at the next pass.
  Soon,
  /// The seed not reached: backing off.
  Later,
  /// Nothing to do now (no active seed, done, paused): backing off gently.
  Idle,
}

fn stop_serving(state: &stitch_net::NodeState) {
  if state.is_migration_seed() {
    state.set_migration_seed(false);
    eprintln!("migration: stopped serving stitch/migrate/2");
  }
}

/// One pass: what to do next, and what to say (once while it is the same).
async fn pass(s: &Arc<Shared>) -> (Next, Option<String>) {
  let state = s.state().clone();
  // An embedded node has no peers to migrate with (`crate::embedded`).
  let Some(net) = s.net() else {
    return (Next::Idle, None);
  };
  let me = net.endpoint().id();
  let configured = match configured_seed(&s.data) {
    Ok(c) => c,
    Err(e) => {
      stop_serving(&state);
      return (Next::Later, Some(format!("config error: {e}")));
    }
  };
  if let Some(seed) = configured {
    if seed == state.node.as_str() || seed == me.to_string() {
      return match be_seed(s).await {
        Ok(()) => (Next::Idle, None),
        Err(e) => (Next::Soon, Some(format!("as the seed: {e}"))),
      };
    }
    stop_serving(&state);
    return handle_join_outcome(s, Some(&seed), net.migrate(&seed, None).await).await;
  }
  if is_seed_marked(&s.data) {
    return match be_seed(s).await {
      Ok(()) => (Next::Idle, None),
      Err(e) => (Next::Soon, Some(format!("as the seed: {e}"))),
    };
  }
  stop_serving(&state);
  handle_join_outcome(s, None, net.discover_migration().await).await
}

async fn handle_join_outcome(
  s: &Arc<Shared>,
  seed: Option<&str>,
  result: stitch_net::Result<MigrateOutcome>,
) -> (Next, Option<String>) {
  match result {
    Ok(MigrateOutcome::Migrated { pin, node }) => {
      let via = match seed {
        Some(seed) => format!(", through the seed `{seed}`"),
        None => String::new(),
      };
      (
        Next::Idle,
        Some(format!("moved to fleet {} as {node}{via}", pin.fleet)),
      )
    }
    Ok(MigrateOutcome::Done | MigrateOutcome::IsSeed) => (Next::Idle, None),
    Ok(MigrateOutcome::Paused(why)) => {
      tell_paused(s, &why).await;
      (Next::Idle, Some(format!("paused: {why}")))
    }
    Ok(MigrateOutcome::Later(why)) => (
      Next::Later,
      Some(format!("not yet ({why}); on /1 meanwhile")),
    ),
    Ok(MigrateOutcome::Refused(why)) => (Next::Later, Some(format!("the seed refused: {why}"))),
    Err(e) => (Next::Later, Some(e.to_string())),
  }
}

/// This node is the migration seed: the genesis live when no fleet is
/// pinned, then `stitch/migrate/2` served while it is an admin.
async fn be_seed(s: &Arc<Shared>) -> stitch_net::Result<()> {
  let state = s.state().clone();
  let endpoint = s
    .net()
    .ok_or_else(|| stitch_net::Error::Config(crate::embedded::NO_NETWORK.into()))?
    .endpoint()
    .id();
  tokio::task::spawn_blocking(move || -> stitch_net::Result<()> {
    let dir = state
      .identity_dir()
      .ok_or_else(|| stitch_net::Error::Config("no identity directory".into()))?
      .to_owned();
    if state.identity().is_none() {
      let pin = stitch_net::fleet::genesis(&state, &dir, endpoint, false)?;
      state.activate_identity()?;
      eprintln!(
        "migration: this node, the migration seed, made fleet {} (genesis {}) and pinned it live",
        pin.fleet,
        pin.genesis.fingerprint()
      );
    }
    state.ensure_route(endpoint)?;
    state.resign_device_keys()?;
    let admin = state.fleet_status().is_ok_and(|st| st.admin);
    if admin != state.is_migration_seed() {
      state.set_migration_seed(admin);
      if admin {
        eprintln!("migration: serving stitch/migrate/2 to the frozen legacy peers");
      } else {
        eprintln!("migration: not an admin of the pinned fleet: stitch/migrate/2 not served");
      }
    }
    Ok(())
  })
  .await
  .map_err(|e| stitch_net::Error::Net(e.to_string()))?
}

fn paused_notice_body(node: &str, why: &str, pinned: bool) -> String {
  if pinned {
    format!(
      "The move of {node} to the fleet's new identity is paused after pinning: {why}. Its fleet \
       is pinned locally, but the move has not committed with the seed yet. Once that is \
       resolved, `stitch fleet migrate --resume` on {node} (or the app's resume) lets it finish."
    )
  } else {
    format!(
      "The move of {node} to the fleet's new identity is paused: {why}. It keeps working on \
       v1 meanwhile. Once that is resolved, `stitch fleet migrate --resume` on {node} (or the \
       app's resume) lets it go on."
    )
  }
}

/// Tells the user, once per pause, that this node's migration is paused
/// and why (pushed to the phones, shown on this desktop).
async fn tell_paused(s: &Arc<Shared>, why: &str) {
  let Some(dir) = s.state().identity_dir().map(Path::to_owned) else {
    return;
  };
  if !stitch_net::migrate_note_pause_told(&dir, why).unwrap_or(false) {
    return;
  }
  let node = s.state().node.to_string();
  let pinned = s.state().identity().is_some() || dir.join("fleet.toml").is_file();
  let title = format!("{node}: fleet migration paused");
  let body = paused_notice_body(&node, why, pinned);
  if let Err(e) = crate::notices::send(s, None, Some(&title), &body).await {
    eprintln!("migration: notice not sent: {e}");
  }
}

/// Tells the user (pushed to the phones, shown on this desktop).
async fn tell(s: &Arc<Shared>, t: Told) {
  let (title, body) = match t {
    Told::Migrated {
      name,
      node,
      fingerprint,
      remaining,
    } => (
      format!("{name} moved to the fleet's new identity"),
      format!(
        "{name} ({node}, key {fingerprint}) was admitted by this migration seed and is on the \
         verified /2 protocols now. Still on v1: {}. If you do not know this device, revoke it \
         (`stitch fleet revoke {name}`).",
        if remaining.is_empty() {
          "nobody".to_owned()
        } else {
          remaining.join(", ")
        }
      ),
    ),
    Told::Complete(peers) => (
      "Fleet migration complete".to_owned(),
      format!(
        "Every device of the frozen legacy list ({}) moved to the new identity and synced over \
         verified /2. The v1 protocols stay registered until you turn them off \
         (`stitch fleet legacy disable`).",
        peers.join(", ")
      ),
    ),
  };
  if let Err(e) = crate::notices::send(s, None, Some(&title), &body).await {
    eprintln!("migration: notice not sent: {e}");
  }
}

#[cfg(test)]
mod tests {
  use std::collections::BTreeMap;

  use stitch_net::{BlobPolicy, NodeState, Peers, Policy};
  use stitch_store::{BlobStore, Index, RecordRoot, Role};

  use super::*;

  fn make_state(data: &Path, name: &str) -> NodeState {
    std::fs::create_dir_all(data).unwrap();
    let home = RecordRoot::init(&data.join("home"), "home".parse().unwrap(), Role::Home).unwrap();
    let mut index = Index::open(&data.join("index.sqlite")).unwrap();
    index.refresh(&home).unwrap();
    let mut roots = BTreeMap::new();
    roots.insert(home.repo().clone(), home);
    NodeState::new(
      name.parse().unwrap(),
      roots,
      index,
      BlobStore::open(&data.join("blobs")).unwrap(),
      Peers::default(),
      None,
      Policy {
        blobs: BlobPolicy::Lazy,
      },
    )
    .with_identity(&data.join("identity"))
    .unwrap()
  }

  #[test]
  fn parse_migrate_secs_guards_zero_and_invalid() {
    assert_eq!(parse_migrate_secs(Some("0")), Duration::from_secs(60));
    assert_eq!(parse_migrate_secs(Some("")), Duration::from_secs(60));
    assert_eq!(parse_migrate_secs(Some("bogus")), Duration::from_secs(60));
    assert_eq!(parse_migrate_secs(None), Duration::from_secs(60));
    assert_eq!(parse_migrate_secs(Some("15")), Duration::from_secs(15));
  }

  #[test]
  fn configured_seed_fails_closed_on_invalid_config_and_start_seed_rejects_conflict() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("n");
    let state = make_state(&data, "n");

    // Broken TOML fails closed.
    std::fs::write(data.join("config.toml"), "[fleet\nbroken = ").unwrap();
    assert!(configured_seed(&data).is_err());
    assert!(start_seed(&data, &state).is_err());
    assert!(!is_seed_marked(&data));
    assert!(status(&data).contains("error reading config.toml"));

    // Explicit override naming another node is refused before writing marker.
    std::fs::write(
      data.join("config.toml"),
      "[fleet]\nmigration_seed = \"other\"\n",
    )
    .unwrap();
    let err = start_seed(&data, &state).unwrap_err();
    assert!(err.to_string().contains("names another node"), "{err}");
    assert!(!is_seed_marked(&data));

    // Explicit override naming self is allowed.
    std::fs::write(
      data.join("config.toml"),
      "[fleet]\nmigration_seed = \"n\"\n",
    )
    .unwrap();
    assert!(start_seed(&data, &state).unwrap());
    assert!(is_seed_marked(&data));
  }

  #[test]
  fn start_seed_refuses_non_admin_on_pinned_fleet_and_allows_v1_and_admin() {
    let dir = tempfile::tempdir().unwrap();
    let admin_data = dir.path().join("admin");
    let member_data = dir.path().join("member");
    let admin_state = make_state(&admin_data, "admin");
    let admin_ep = stitch_net::load_or_create_key(&admin_data.join("node.key"))
      .unwrap()
      .public();

    // Unpinned v1 node: allowed to start and stop.
    assert!(start_seed(&admin_data, &admin_state).unwrap());
    assert!(is_seed_marked(&admin_data));
    assert!(!start_seed(&admin_data, &admin_state).unwrap());
    assert!(stop_seed(&admin_data).unwrap());
    assert!(!is_seed_marked(&admin_data));

    // Pinned admin: allowed to start as seed.
    let admin_id = admin_data.join("identity");
    let pin = stitch_net::fleet::genesis(&admin_state, &admin_id, admin_ep, false).unwrap();
    admin_state.activate_identity().unwrap();
    assert!(admin_state.fleet_status().unwrap().admin);
    assert!(start_seed(&admin_data, &admin_state).unwrap());
    assert!(is_seed_marked(&admin_data));

    // Pinned non-admin: refused cleanly without writing the marker.
    let member_state = make_state(&member_data, "member");
    let member_ep = stitch_net::load_or_create_key(&member_data.join("node.key"))
      .unwrap()
      .public();
    let member_id = member_data.join("identity");
    let member_local = stitch_net::fleet::Local::load_or_create(&member_id).unwrap();
    let req = stitch_net::fleet::Request::new("member", &member_local, Some(member_ep));
    let welcome = admin_state
      .fleet_admit_request(
        &req,
        &member_local.fingerprint(),
        stitch_net::trust::Reason::Lost,
      )
      .unwrap();
    stitch_net::fleet::pin_welcome(&member_id, &member_local, &welcome, pin.genesis, &[]).unwrap();
    member_state.activate_identity().unwrap();
    assert!(!member_state.fleet_status().unwrap().admin);

    let err = start_seed(&member_data, &member_state).unwrap_err();
    assert!(
      err.to_string().contains("not an admin"),
      "unexpected error: {err}"
    );
    assert!(
      !is_seed_marked(&member_data),
      "refused --start must not write the marker"
    );
  }

  #[test]
  fn paused_notice_wording_distinguishes_unpinned_and_pinned() {
    let unpinned = paused_notice_body("phone", "competing seeds", false);
    assert!(unpinned.contains("keeps working on v1 meanwhile"));
    assert!(unpinned.contains("--resume"));

    let pinned = paused_notice_body("phone", "commit mismatch", true);
    assert!(!pinned.contains("keeps working on v1"));
    assert!(pinned.contains("paused after pinning"));
    assert!(pinned.contains("pinned locally"));
    assert!(pinned.contains("--resume"));
  }

  #[test]
  fn status_reflects_automatic_marker_and_override_modes() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();

    let s = status(data);
    assert!(s.contains("automatic discovery"), "{s}");
    assert!(
      !data.join("identity").exists(),
      "status must not create identity/"
    );

    stitch_net::set_migrate_seed_marker(&data.join("identity"), true).unwrap();
    let s = status(data);
    assert!(s.contains("stitch fleet migrate --start"), "{s}");

    std::fs::write(
      data.join("config.toml"),
      "[fleet]\nmigration_seed = \"mac\"\n",
    )
    .unwrap();
    let s = status(data);
    assert!(s.contains("explicit seed `mac`"), "{s}");
  }

  #[tokio::test(flavor = "multi_thread")]
  async fn stop_seed_stops_serving_migrate_alpn_on_running_node() {
    set_pass_interval(Duration::from_millis(200));
    let dir = tempfile::tempdir().unwrap();
    let d = std::fs::canonicalize(dir.path()).unwrap();
    let data = d.join("seed");
    std::fs::create_dir_all(&data).unwrap();
    let sock = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let port = sock.local_addr().unwrap().port();
    drop(sock);
    std::fs::write(
      data.join("config.toml"),
      // [apps] port 0: a test node never takes the fixed port 7177.
      format!("node = \"seed\"\ndiscovery = \"local\"\nport = {port}\n\n[apps]\nport = 0\n"),
    )
    .unwrap();
    let home = RecordRoot::init(&d.join("seed-home"), "home".parse().unwrap(), Role::Home).unwrap();
    Index::open(&data.join("index.sqlite"))
      .unwrap()
      .refresh(&home)
      .unwrap();

    let node = crate::start(&data).await.unwrap();
    // Initially unpinned and not marked: identity dir stays absent.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!data.join("identity").exists());

    // Write the durable marker as `--start` does: running node activates live.
    stitch_net::set_migrate_seed_marker(&data.join("identity"), true).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !data.join("identity").join("fleet.toml").is_file() {
      assert!(Instant::now() < deadline, "seed never activated live");
      tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // Dial `stitch/migrate/2` from a separate iroh endpoint: while active,
    // the seed does NOT close with "not a migration seed" (it rejects our
    // unknown endpoint instead).
    let probe_ep = stitch_net::bind(
      stitch_net::load_or_create_key(&d.join("probe.key")).unwrap(),
      stitch_net::Discovery::Local,
      None,
    )
    .await
    .unwrap();
    let seed_id = stitch_net::load_or_create_key(&data.join("node.key"))
      .unwrap()
      .public();
    let seed_addr = iroh::EndpointAddr::from_parts(
      seed_id,
      [iroh::TransportAddr::Ip(std::net::SocketAddr::new(
        std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
        port,
      ))],
    );
    let close_reason = async |ep: &iroh::Endpoint, addr: iroh::EndpointAddr| -> String {
      match ep.connect(addr, stitch_net::MIGRATE_ALPN).await {
        Ok(conn) => {
          if let Ok((mut s, _r)) = conn.open_bi().await {
            let _ = s.finish();
          }
          match conn.closed().await {
            iroh::endpoint::ConnectionError::ApplicationClosed(a) => {
              String::from_utf8_lossy(&a.reason).into_owned()
            }
            other => format!("{other:?}"),
          }
        }
        Err(e) => format!("{e:?}"),
      }
    };

    // Wait until the handler is actively serving.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
      let r = close_reason(&probe_ep, seed_addr.clone()).await;
      if r != "not a migration seed" {
        break;
      }
      assert!(Instant::now() < deadline, "seed never started serving");
      tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // Remove the marker as `--stop` does: running node stops serving promptly.
    assert!(stop_seed(&data).unwrap());
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
      let r = close_reason(&probe_ep, seed_addr.clone()).await;
      if r == "not a migration seed" {
        break;
      }
      assert!(
        Instant::now() < deadline,
        "seed kept serving after --stop (last close: {r})"
      );
      tokio::time::sleep(Duration::from_millis(50)).await;
    }

    probe_ep.close().await;
    node.stop().await.unwrap();
  }
}
