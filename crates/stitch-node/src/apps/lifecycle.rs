//! App services started on demand and stopped when idle (design §2.34,
//! "On demand"): a service whose declaration has `start` is a systemd user
//! unit of the node's user, disabled at boot. The node running it starts
//! it on the first tunnel that finds its port closed, holds that request a
//! few seconds while it comes up and answers `starting` past them (the
//! page asks again), and stops it once no tunnel has used it for
//! `idle_secs`: only a start of its own, told by the unit's invocation
//! (a unit the user or another program started is never stopped).
//!
//! What it started survives the node's restarts (`<data>/apps/units.json`:
//! the unit, its invocation, its idle time), so an update of the node does
//! not leave a heavy service running for good.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use stitch_net::SvcRefusal;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use crate::node::Shared;

/// How a service is started on demand, as declared (`start`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartNeeds {
  /// A systemd user unit of the node's user (`name.service`): started
  /// with `systemctl --user start`, stopped with `systemctl --user stop`.
  /// Optional only so that other kinds (launchd) can come beside it;
  /// exactly one kind is declared.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub systemd: Option<String>,
  /// A path of the service that answers 2xx or 3xx to a GET once it is
  /// ready; none: its port accepting connections is ready.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub ready: Option<String>,
  /// How long it may take to come up, in seconds (300 by default).
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub timeout_secs: Option<u32>,
  /// Stopped after this many seconds without a tunnel to it; none: never
  /// stopped by Stitch.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub idle_secs: Option<u32>,
}

/// The default and the bounds of `timeout_secs`.
const TIMEOUT_DEFAULT: u32 = 300;
const TIMEOUT_RANGE: std::ops::RangeInclusive<u32> = 5..=1800;
/// The bounds of `idle_secs`: a minute to a week.
const IDLE_RANGE: std::ops::RangeInclusive<u32> = 60..=7 * 24 * 3600;
/// How long a request waits for a service coming up before it is told
/// `starting` (well within the dialer's 30 s for an answer).
const HOLD: Duration = Duration::from_secs(10);
/// How often readiness is probed, and idleness looked at.
const PROBE_EVERY: Duration = Duration::from_millis(500);
const REAP_EVERY: Duration = Duration::from_secs(15);
/// A unit still inactive this long after its start did not start.
const START_GRACE: Duration = Duration::from_secs(5);

impl StartNeeds {
  /// Checked as a declaration's: what cannot be declared, said.
  pub fn checked(&mut self, name: &str) -> std::result::Result<(), String> {
    let Some(unit) = self.systemd.as_mut() else {
      return Err(format!(
        "services.{name}.start: name the systemd user unit (`\"systemd\": \"name.service\"`)"
      ));
    };
    *unit = unit.trim().to_owned();
    if !unit_name_ok(unit) {
      return Err(format!(
        "services.{name}.start.systemd: `{unit}` is not a user unit's name (`name.service`: \
         letters, digits, `-`, `_`, `.`, `@`, `:`)"
      ));
    }
    if let Some(r) = self.ready.as_mut() {
      *r = r.trim().to_owned();
      if !super::services::plain_path(r) {
        return Err(format!(
          "services.{name}.start.ready: `{r}`: a plain path starting with `/`"
        ));
      }
    }
    if let Some(t) = self.timeout_secs
      && !TIMEOUT_RANGE.contains(&t)
    {
      return Err(format!(
        "services.{name}.start.timeout_secs: {} to {}",
        TIMEOUT_RANGE.start(),
        TIMEOUT_RANGE.end()
      ));
    }
    if let Some(i) = self.idle_secs
      && !IDLE_RANGE.contains(&i)
    {
      return Err(format!(
        "services.{name}.start.idle_secs: {} to {}",
        IDLE_RANGE.start(),
        IDLE_RANGE.end()
      ));
    }
    Ok(())
  }

  fn unit(&self) -> &str {
    self.systemd.as_deref().unwrap_or_default()
  }

  fn timeout(&self) -> Duration {
    Duration::from_secs(self.timeout_secs.unwrap_or(TIMEOUT_DEFAULT).into())
  }

  /// What the grant shows of it.
  pub fn said(&self) -> String {
    let mut out = format!("started on demand as systemd user unit {}", self.unit());
    if let Some(r) = &self.ready {
      out.push_str(&format!(" (ready when {r} answers)"));
    }
    match self.idle_secs {
      Some(i) => out.push_str(&format!(", stopped after {i} s unused")),
      None => out.push_str(", never stopped by Stitch"),
    }
    out
  }
}

/// A systemd unit's name, as a user unit's: `name.service`, nothing that
/// reads as an option or a path.
fn unit_name_ok(u: &str) -> bool {
  let Some(stem) = u.strip_suffix(".service") else {
    return false;
  };
  !stem.is_empty()
    && u.len() <= 128
    && stem
      .chars()
      .next()
      .is_some_and(|c| c.is_ascii_alphanumeric())
    && stem
      .chars()
      .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '@' | ':'))
}

/// What the node knows of the units it starts.
#[derive(Default)]
pub(crate) struct Units {
  units: Mutex<HashMap<String, Arc<Unit>>>,
}

#[derive(Default)]
struct Unit {
  /// One start (its decision, its command) at a time.
  starting: tokio::sync::Mutex<()>,
  state: Mutex<UnitState>,
}

#[derive(Default)]
struct UnitState {
  /// Tunnels open to it now.
  busy: usize,
  /// When a tunnel last opened or closed.
  last: Option<Instant>,
  /// Since when it comes up, by this node's start or a request that
  /// found it coming up; `None` once it answered, failed, or took longer
  /// than `timeout`.
  since: Option<Instant>,
  timeout: Duration,
  /// The invocation this node started (`InvocationID`): only that one is
  /// stopped, and only when `idle` says so.
  owned: Option<String>,
  /// The longest idle time of the declarations that used it.
  idle: Option<Duration>,
  /// Its reaper runs.
  reaping: bool,
}

/// What `units.json` keeps of a unit this node started.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Owned {
  invocation: String,
  idle_secs: u64,
}

fn units_file(data: &Path) -> std::path::PathBuf {
  data.join("apps").join("units.json")
}

impl UnitState {
  /// It is coming up (not past its time).
  fn coming_up(&self) -> bool {
    self.since.is_some_and(|t| t.elapsed() <= self.timeout)
  }

  /// This node's start to stop, once unused for its idle time: no tunnel
  /// open, not coming up, none for `idle`.
  fn idle_due(&self) -> Option<String> {
    let (inv, idle) = (self.owned.as_ref()?, self.idle?);
    (self.busy == 0 && !self.coming_up() && self.last.is_none_or(|l| l.elapsed() >= idle))
      .then(|| inv.clone())
  }
}

impl Units {
  fn unit(&self, name: &str) -> Arc<Unit> {
    self
      .units
      .lock()
      .expect("units lock")
      .entry(name.to_owned())
      .or_default()
      .clone()
  }

  /// Writes what this node started, for its next run.
  fn save(&self, data: &Path) {
    let owned: BTreeMap<String, Owned> = self
      .units
      .lock()
      .expect("units lock")
      .iter()
      .filter_map(|(n, u)| {
        let st = u.state.lock().expect("unit lock");
        Some((
          n.clone(),
          Owned {
            invocation: st.owned.clone()?,
            idle_secs: st.idle?.as_secs(),
          },
        ))
      })
      .collect();
    let path = units_file(data);
    let write = || -> std::io::Result<()> {
      std::fs::create_dir_all(path.parent().expect("a parent"))?;
      let tmp = path.with_extension("json.tmp");
      std::fs::write(&tmp, serde_json::to_vec_pretty(&owned).unwrap_or_default())?;
      std::fs::rename(&tmp, &path)
    };
    if let Err(e) = write() {
      eprintln!("apps: {} not written: {e}", path.display());
    }
  }
}

/// At the node's start: the units an earlier run started are watched
/// again, each given its whole idle time from now.
pub(crate) fn resume(s: &Arc<Shared>) {
  let Ok(bytes) = std::fs::read(units_file(&s.data)) else {
    return;
  };
  let owned: BTreeMap<String, Owned> = serde_json::from_slice(&bytes).unwrap_or_default();
  for (name, o) in owned {
    if !unit_name_ok(&name) {
      continue;
    }
    let unit = s.apps.units.unit(&name);
    {
      let mut st = unit.state.lock().expect("unit lock");
      st.owned = Some(o.invocation);
      st.idle = Some(Duration::from_secs(o.idle_secs.max(60)));
      st.last = Some(Instant::now());
    }
    reap(s, name, unit);
  }
}

/// A tunnel to a unit's service, counted while open.
pub(crate) struct Counted<T> {
  io: T,
  unit: Arc<Unit>,
}

impl<T> Drop for Counted<T> {
  fn drop(&mut self) {
    let mut st = self.unit.state.lock().expect("unit lock");
    st.busy = st.busy.saturating_sub(1);
    st.last = Some(Instant::now());
  }
}

impl<T: AsyncRead + Unpin> AsyncRead for Counted<T> {
  fn poll_read(
    mut self: Pin<&mut Self>,
    cx: &mut Context<'_>,
    buf: &mut ReadBuf<'_>,
  ) -> Poll<std::io::Result<()>> {
    Pin::new(&mut self.io).poll_read(cx, buf)
  }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for Counted<T> {
  fn poll_write(
    mut self: Pin<&mut Self>,
    cx: &mut Context<'_>,
    buf: &[u8],
  ) -> Poll<std::io::Result<usize>> {
    Pin::new(&mut self.io).poll_write(cx, buf)
  }
  fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
    Pin::new(&mut self.io).poll_flush(cx)
  }
  fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
    Pin::new(&mut self.io).poll_shutdown(cx)
  }
}

fn counted<T>(unit: &Arc<Unit>, io: T) -> Counted<T> {
  let mut st = unit.state.lock().expect("unit lock");
  st.busy += 1;
  st.last = Some(Instant::now());
  Counted {
    io,
    unit: unit.clone(),
  }
}

type Refused = (SvcRefusal, String);

/// The connection to a service declared with `start`, on this node's
/// loopback: at once when it is up, else started (when this node may) and
/// waited for, `Starting` past the hold.
pub(crate) async fn connect(
  s: &Arc<Shared>,
  port: u16,
  start: &StartNeeds,
) -> std::result::Result<Counted<tokio::net::TcpStream>, Refused> {
  let name = start.unit().to_owned();
  let unit = s.apps.units.unit(&name);
  let (coming_up, owned) = {
    let mut st = unit.state.lock().expect("unit lock");
    st.last = Some(Instant::now());
    st.timeout = start.timeout();
    if let Some(i) = start.idle_secs.map(|i| Duration::from_secs(i.into())) {
      st.idle = Some(st.idle.map_or(i, |d| d.max(i)));
    }
    (st.coming_up(), st.owned.is_some() && st.idle.is_some())
  };
  if owned {
    // An idle time may have come with this declaration.
    reap(s, name.clone(), unit.clone());
  }
  if !coming_up && let Some(tcp) = dial(port).await {
    return Ok(counted(&unit, tcp));
  }
  let me = s.state().node.to_string();
  if !cfg!(target_os = "linux") {
    return Err((
      SvcRefusal::Down,
      format!(
        "nothing answers on 127.0.0.1:{port} on {me}, and {me} starts no services on demand: \
         that needs systemd user units (Linux). Start the service yourself"
      ),
    ));
  }
  ensure_started(s, &name, &unit, start.timeout()).await?;
  let until = Instant::now() + HOLD;
  loop {
    if ready(port, start.ready.as_deref()).await
      && let Some(tcp) = dial(port).await
    {
      unit.state.lock().expect("unit lock").since = None;
      return Ok(counted(&unit, tcp));
    }
    let since = unit
      .state
      .lock()
      .expect("unit lock")
      .since
      .unwrap_or_else(Instant::now);
    let shown = systemd::show(&systemctl(s), &name).await;
    let failed = match &shown {
      Ok(u) if u.active == "failed" => Some(format!(
        "systemd user unit {name} failed on {me} (journalctl --user -u {name})"
      )),
      Ok(u) if u.active == "inactive" && since.elapsed() > START_GRACE => Some(format!(
        "systemd user unit {name} on {me} stopped while starting (journalctl --user -u {name})"
      )),
      Err(e) => Some(e.clone()),
      _ => None,
    };
    let failed = failed.or_else(|| {
      (since.elapsed() > start.timeout()).then(|| {
        format!(
          "systemd user unit {name} on {me} did not answer on 127.0.0.1:{port}{} within {} s",
          start.ready.as_deref().unwrap_or_default(),
          start.timeout().as_secs()
        )
      })
    });
    if let Some(why) = failed {
      // The next request starts it afresh (a start of this node's that
      // never came up is stopped when idle, as any other).
      unit.state.lock().expect("unit lock").since = None;
      return Err((SvcRefusal::Down, why));
    }
    if Instant::now() >= until {
      return Err((
        SvcRefusal::Starting,
        format!(
          "systemd user unit {name} on {me} is starting ({} s of at most {} s): ask again",
          since.elapsed().as_secs(),
          start.timeout().as_secs()
        ),
      ));
    }
    tokio::time::sleep(PROBE_EVERY).await;
  }
}

/// Starts the unit when it is not running, owning that start; a unit
/// running (or coming up) of someone else's is only waited for.
async fn ensure_started(
  s: &Arc<Shared>,
  name: &str,
  unit: &Arc<Unit>,
  timeout: Duration,
) -> Result<(), Refused> {
  let _one = unit.starting.lock().await;
  let me = s.state().node.to_string();
  let down = |why: String| (SvcRefusal::Down, why);
  let mut u = systemd::show(&systemctl(s), name).await.map_err(down)?;
  if u.load != "loaded" {
    return Err(down(format!(
      "no systemd user unit {name} on {me} ({}): install it (systemctl --user cat {name})",
      u.load
    )));
  }
  // Stopping (its idle time just ran out): started again once stopped.
  let stopping = Instant::now();
  while u.active == "deactivating" && stopping.elapsed() < Duration::from_secs(30) {
    tokio::time::sleep(PROBE_EVERY).await;
    u = systemd::show(&systemctl(s), name).await.map_err(down)?;
  }
  let now = Instant::now();
  let just_started = {
    let st = unit.state.lock().expect("unit lock");
    st.coming_up() && st.since.is_some_and(|t| t.elapsed() <= START_GRACE)
  };
  if matches!(u.active.as_str(), "inactive" | "failed") && !just_started {
    systemd::run(&systemctl(s), &["start", "--no-block", name])
      .await
      .map_err(|e| down(format!("{name} not started on {me}: {e}")))?;
    // Its invocation, once systemd ran the start job (`--no-block`).
    let mut started = systemd::show(&systemctl(s), name).await.map_err(down)?;
    for _ in 0..10 {
      if !started.invocation.is_empty() {
        break;
      }
      tokio::time::sleep(Duration::from_millis(300)).await;
      started = systemd::show(&systemctl(s), name).await.map_err(down)?;
    }
    let idle = {
      let mut st = unit.state.lock().expect("unit lock");
      st.since = Some(now);
      st.timeout = timeout;
      st.owned = (!started.invocation.is_empty()).then_some(started.invocation);
      st.idle
    };
    eprintln!("apps: started systemd user unit {name} on demand");
    if idle.is_some() {
      s.apps.units.save(&s.data);
      reap(s, name.to_owned(), unit.clone());
    }
  } else {
    // Running or coming up already: someone else's, waited for, never
    // stopped (unless this node's own start, still the same invocation).
    let mut st = unit.state.lock().expect("unit lock");
    if !st.coming_up() {
      st.since = Some(now);
      st.timeout = timeout;
    }
  }
  Ok(())
}

/// Stops the unit once unused for its idle time, if this node's start is
/// still the one running; ends when there is nothing of its own to stop.
fn reap(s: &Arc<Shared>, name: String, unit: Arc<Unit>) {
  {
    let mut st = unit.state.lock().expect("unit lock");
    if st.reaping {
      return;
    }
    st.reaping = true;
  }
  let weak = Arc::downgrade(s);
  tokio::spawn(async move {
    loop {
      tokio::time::sleep(REAP_EVERY).await;
      let Some(s) = weak.upgrade() else {
        return;
      };
      let due = {
        let mut st = unit.state.lock().expect("unit lock");
        if !st.coming_up() {
          st.since = None;
        }
        if st.owned.is_none() || st.idle.is_none() {
          st.reaping = false;
          return;
        }
        st.idle_due()
      };
      let Some(inv) = due else { continue };
      let _one = unit.starting.lock().await;
      // A request came while the lock was waited for.
      {
        let st = unit.state.lock().expect("unit lock");
        if st.busy > 0 || st.coming_up() || st.last.is_some_and(|l| l.elapsed() < REAP_EVERY) {
          continue;
        }
      }
      // Stopped only when what runs is still this node's start.
      let Ok(current) = systemd::show(&systemctl(&s), &name).await else {
        continue;
      };
      let ours =
        current.invocation == inv && !matches!(current.active.as_str(), "inactive" | "failed");
      if ours {
        match systemd::run(&systemctl(&s), &["stop", "--no-block", &name]).await {
          Ok(_) => eprintln!("apps: stopped systemd user unit {name}, unused"),
          Err(e) => {
            eprintln!("apps: systemd user unit {name} not stopped: {e}");
            continue;
          }
        }
      }
      {
        let mut st = unit.state.lock().expect("unit lock");
        st.owned = None;
        st.reaping = false;
      }
      s.apps.units.save(&s.data);
      return;
    }
  });
}

/// The `systemctl` to use (`[apps] systemctl`, for tests).
fn systemctl(s: &Shared) -> String {
  s.config
    .apps
    .as_ref()
    .and_then(|a| a.systemctl.clone())
    .unwrap_or_else(|| "systemctl".into())
}

/// A connection to the port, if it takes one at once.
async fn dial(port: u16) -> Option<tokio::net::TcpStream> {
  let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
  match tokio::time::timeout(Duration::from_secs(2), tokio::net::TcpStream::connect(addr)).await {
    Ok(Ok(tcp)) => {
      let _ = tcp.set_nodelay(true);
      Some(tcp)
    }
    _ => None,
  }
}

/// Whether the service is ready: its port takes a connection and, with a
/// ready path, a GET of it answers 2xx or 3xx.
async fn ready(port: u16, path: Option<&str>) -> bool {
  let Some(tcp) = dial(port).await else {
    return false;
  };
  let Some(path) = path else {
    return true;
  };
  let ask = async move {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut tcp = tcp;
    tcp
      .write_all(
        format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n")
          .as_bytes(),
      )
      .await
      .ok()?;
    let mut head = [0u8; 16];
    let mut n = 0;
    while n < 12 {
      let got = tcp.read(&mut head[n..]).await.ok()?;
      if got == 0 {
        break;
      }
      n += got;
    }
    Some(status_ok(&head[..n]))
  };
  tokio::time::timeout(Duration::from_secs(3), ask)
    .await
    .ok()
    .flatten()
    .unwrap_or(false)
}

/// An HTTP status line's start that says 2xx or 3xx.
fn status_ok(head: &[u8]) -> bool {
  let s = String::from_utf8_lossy(head);
  let mut parts = s.split(' ');
  parts.next().is_some_and(|v| v.starts_with("HTTP/1."))
    && parts
      .next()
      .is_some_and(|c| c.len() == 3 && (c.starts_with('2') || c.starts_with('3')))
}

/// `systemctl --user`, with nothing from the page in its arguments but a
/// unit's name, checked.
mod systemd {
  use std::time::Duration;

  pub(super) struct Shown {
    pub load: String,
    pub active: String,
    pub invocation: String,
  }

  pub(super) async fn run(program: &str, args: &[&str]) -> Result<String, String> {
    let out = tokio::time::timeout(
      Duration::from_secs(20),
      tokio::process::Command::new(program)
        .arg("--user")
        .args(args)
        .kill_on_drop(true)
        .output(),
    )
    .await
    .map_err(|_| "systemctl --user did not answer within 20 s".to_owned())?
    .map_err(|e| format!("systemctl --user: {e}"))?;
    if !out.status.success() {
      return Err(format!(
        "systemctl --user {}: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr).trim()
      ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
  }

  pub(super) async fn show(program: &str, unit: &str) -> Result<Shown, String> {
    let out = run(
      program,
      &[
        "show",
        "-p",
        "LoadState",
        "-p",
        "ActiveState",
        "-p",
        "InvocationID",
        "--",
        unit,
      ],
    )
    .await?;
    Ok(parse(&out))
  }

  pub(super) fn parse(out: &str) -> Shown {
    let mut s = Shown {
      load: String::new(),
      active: String::new(),
      invocation: String::new(),
    };
    for line in out.lines() {
      match line.split_once('=') {
        Some(("LoadState", v)) => s.load = v.trim().to_owned(),
        Some(("ActiveState", v)) => s.active = v.trim().to_owned(),
        Some(("InvocationID", v)) => s.invocation = v.trim().to_owned(),
        _ => {}
      }
    }
    s
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn start(unit: &str) -> StartNeeds {
    StartNeeds {
      systemd: Some(unit.into()),
      ready: Some("/system_stats".into()),
      timeout_secs: None,
      idle_secs: Some(900),
    }
  }

  #[test]
  fn only_user_units_names_are_declared() {
    assert!(start("comfyui.service").checked("s").is_ok());
    assert!(start("app@1.service").checked("s").is_ok());
    for bad in [
      "comfyui",
      "comfyui.timer",
      "-H.service",
      "../x.service",
      "a b.service",
      "a/b.service",
      ".service",
      "x;rm.service",
    ] {
      assert!(start(bad).checked("s").is_err(), "{bad}");
    }
    let mut none = start("x.service");
    none.systemd = None;
    assert!(none.checked("s").is_err());
    let mut s = start("x.service");
    s.idle_secs = Some(5);
    assert!(s.checked("s").is_err());
    let mut s = start("x.service");
    s.timeout_secs = Some(0);
    assert!(s.checked("s").is_err());
    let mut s = start("x.service");
    s.ready = Some("status".into());
    assert!(s.checked("s").is_err());
  }

  #[test]
  fn ready_reads_a_status_line() {
    assert!(status_ok(b"HTTP/1.1 200 OK\r\n"));
    assert!(status_ok(b"HTTP/1.0 302 F"));
    assert!(!status_ok(b"HTTP/1.1 503 Se"));
    assert!(!status_ok(b"HTTP/1.1 2"));
    assert!(!status_ok(b"SSH-2.0-Open"));
  }

  #[test]
  fn systemctl_show_is_read() {
    let u = systemd::parse("LoadState=loaded\nActiveState=active\nInvocationID=abc\n");
    assert_eq!(
      (u.load.as_str(), u.active.as_str(), u.invocation.as_str()),
      ("loaded", "active", "abc")
    );
  }

  /// Only this node's own start is stopped, and only once unused.
  #[test]
  fn idle_is_this_nodes_start_unused() {
    let long_ago = Instant::now() - Duration::from_secs(120);
    let mut st = UnitState {
      last: Some(long_ago),
      idle: Some(Duration::from_secs(60)),
      timeout: Duration::from_secs(300),
      ..Default::default()
    };
    // Someone else's start (or the user's): never.
    assert_eq!(st.idle_due(), None);
    st.owned = Some("inv".into());
    assert_eq!(st.idle_due().as_deref(), Some("inv"));
    st.busy = 1;
    assert_eq!(st.idle_due(), None, "a tunnel is open");
    st.busy = 0;
    st.last = Some(Instant::now());
    assert_eq!(st.idle_due(), None, "used just now");
    st.last = Some(long_ago);
    st.since = Some(Instant::now());
    assert_eq!(st.idle_due(), None, "coming up");
    st.since = Some(long_ago - Duration::from_secs(600));
    assert_eq!(
      st.idle_due().as_deref(),
      Some("inv"),
      "past its start's time"
    );
    st.idle = None;
    assert_eq!(st.idle_due(), None, "no idle time declared");
  }

  /// A tunnel counts while open; closing it is the unit's last use.
  #[test]
  fn tunnels_are_counted() {
    let unit = Arc::new(Unit::default());
    let a = counted(&unit, ());
    let b = counted(&unit, ());
    assert_eq!(unit.state.lock().unwrap().busy, 2);
    drop(a);
    drop(b);
    let st = unit.state.lock().unwrap();
    assert_eq!(st.busy, 0);
    assert!(st.last.is_some());
  }
}
