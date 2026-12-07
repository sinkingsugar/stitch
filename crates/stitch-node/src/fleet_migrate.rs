//! Zero-touch migration to Peer identity v2 (design §2.6, *Zero-touch
//! migration*): the node's side of `stitch/migrate/2`.
//!
//! - The designated seed comes from trusted configuration only: this
//!   node's `[fleet] migration_seed`, or what the app gives at start from
//!   its own build configuration (`set_seed`). Unset: nothing happens.
//! - Named itself, the node is the seed: with no fleet pinned it makes the
//!   genesis live (its legacy list frozen first), pins and switches to v2
//!   in its running process (no restart, no turn cut), signs its own keys,
//!   and serves `stitch/migrate/2`.
//! - Naming another node, it moves to that seed's fleet by itself, and
//!   carries a move on where it stopped (a phone suspended mid-way); an
//!   unreachable seed leaves it on `/1`, tried again later; a conflict
//!   pauses it, said in the log.
//! - The seed tells the user of each device it admits, and of the end.
//!
//! The configuration is read again at every pass, so setting it applies
//! to a running node.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use stitch_net::MigrateOutcome;
use tokio::sync::{mpsc, watch};

use crate::config::Config;
use crate::node::Shared;

/// The seed the host (the app) gives from its own build configuration,
/// used when the node's configuration names none.
static SEED: Mutex<Option<String>> = Mutex::new(None);

/// Where this node's migration stands (`stitch fleet migrate`, the
/// app): the seed configured and the journal, as text.
pub fn status(data: &Path) -> String {
  let seed = configured_seed(data);
  let journal = stitch_net::MigrateJournal::load(&data.join("identity")).unwrap_or_default();
  format!(
    "migration seed: {}\n{}",
    seed.as_deref().unwrap_or("none configured (no migration)"),
    journal.describe()
  )
}

/// Clears a paused migration (the user's): the next pass goes on, and a
/// conflict still there pauses it again. Whether it was paused.
pub fn resume(data: &Path) -> stitch_net::Result<bool> {
  stitch_net::migrate_resume(&data.join("identity"))
}

/// Sets the migration seed from the host's trusted configuration (the
/// app's build), for nodes whose own configuration names none; `None`
/// takes it back. Before or after the node starts: read at every pass.
pub fn set_seed(seed: Option<String>) {
  *SEED.lock().expect("seed lock") = seed.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());
}

/// The designated migration seed: the node's `[fleet] migration_seed`,
/// else the host's.
pub fn configured_seed(data: &Path) -> Option<String> {
  Config::load(data)
    .ok()
    .and_then(|c| c.fleet)
    .and_then(|f| f.migration_seed)
    .map(|s| s.trim().to_owned())
    .filter(|s| !s.is_empty())
    .or_else(|| SEED.lock().expect("seed lock").clone())
}

/// Tests: the time between passes, in milliseconds (0: the default).
static PASS_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Tests: passes `every` apart instead of a minute.
#[doc(hidden)]
pub fn set_pass_interval(every: Duration) {
  PASS_MS.store(
    every.as_millis() as u64,
    std::sync::atomic::Ordering::SeqCst,
  );
}

/// How long between passes: a minute (`STITCH_MIGRATE_SECS`, or
/// `set_pass_interval` in tests), doubling to ten while the seed is not
/// reached.
fn first_wait() -> Duration {
  let ms = PASS_MS.load(std::sync::atomic::Ordering::SeqCst);
  if ms > 0 {
    return Duration::from_millis(ms);
  }
  std::env::var("STITCH_MIGRATE_SECS")
    .ok()
    .and_then(|s| s.parse().ok())
    .map(Duration::from_secs)
    .unwrap_or(Duration::from_secs(60))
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
  let mut wait = Duration::ZERO;
  let mut said = String::new();
  loop {
    tokio::select! {
      _ = tokio::time::sleep(wait) => {}
      Some(t) = told.recv() => {
        tell(&s, t).await;
        continue;
      }
      _ = stop.changed() => return,
    }
    let (next, line) = pass(&s).await;
    if let Some(line) = line
      && line != said
    {
      eprintln!("migration: {line}");
      said = line;
    }
    wait = match next {
      Next::Soon => first,
      Next::Later => (wait * 2).clamp(first, first.max(Duration::from_secs(600))),
      Next::Idle => first * 5,
    };
  }
}

enum Next {
  /// Tried again at the next pass.
  Soon,
  /// The seed not reached: backing off.
  Later,
  /// Nothing to do now (no seed, done, paused): the configuration is
  /// looked at again from time to time.
  Idle,
}

/// One pass: what to do next, and what to say (once while it is the same).
async fn pass(s: &Arc<Shared>) -> (Next, Option<String>) {
  let Some(seed) = configured_seed(&s.data) else {
    return (Next::Idle, None);
  };
  let state = s.state().clone();
  let me = s.net.endpoint().id();
  if seed == state.node.as_str() || seed == me.to_string() {
    return match be_seed(s).await {
      Ok(()) => (Next::Idle, None),
      Err(e) => (Next::Soon, Some(format!("as the seed: {e}"))),
    };
  }
  state.set_migration_seed(false);
  match s.net.migrate(&seed, None).await {
    Ok(MigrateOutcome::Migrated { pin, node }) => (
      Next::Idle,
      Some(format!(
        "moved to fleet {} as {node}, through the seed `{seed}`",
        pin.fleet
      )),
    ),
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

/// This node is the designated seed: the genesis live when no fleet is
/// pinned, then `stitch/migrate/2` served while it is an admin.
async fn be_seed(s: &Arc<Shared>) -> stitch_net::Result<()> {
  let state = s.state().clone();
  let endpoint = s.net.endpoint().id();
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
  let title = format!("{node}: fleet migration paused");
  let body = format!(
    "The move of {node} to the fleet's new identity is paused: {why}. It keeps working on \
     v1 meanwhile. Once that is resolved, `stitch fleet migrate --resume` on {node} (or the \
     app's resume) lets it go on."
  );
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
