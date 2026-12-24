//! Per-session Linux systemd user scopes and OOM detection (design §2.3).
//!
//! When a node runs as a systemd user service (`stitch.service`), placing every
//! shell in its own transient `.scope` unit (`systemd-run --user --scope`) puts
//! each session in a sibling leaf cgroup under `app.slice` rather than inside
//! `stitch.service`. `systemd-oomd` then picks the runaway session's scope
//! alone instead of killing the node and every other thread's shells.
//!
//! Each unit name carries the owning node's tag (`stitch-sh-<tag>-…`) so the
//! node cleans up only its own leftover scopes on startup and shutdown. When
//! `systemd-run --user --scope` is unavailable (non-Linux, containers, no user
//! bus), shells fall back silently to direct `posix_spawn`.

#![cfg_attr(not(target_os = "linux"), allow(dead_code, unused_imports))]

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// How a local shell is placed in a systemd user scope on Linux (ignored on
/// other OSes).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Scope {
  /// Wrap with `systemd-run --user --scope` when the user manager is
  /// reachable; otherwise fall back silently to direct `posix_spawn`.
  Auto {
    /// Short tag identifying the owning node (e.g. derived from its data
    /// directory), used in unit names (`stitch-sh-<tag>-…`) so a node cleans
    /// up only its own leftover scopes. `None` uses `"local"`.
    node_tag: Option<String>,
    /// Optional memory limits and OOM policy (mainly for tests).
    limits: Option<ScopeLimits>,
  },
  /// Never wrap in a systemd scope; always spawn directly.
  Disabled,
}

impl Default for Scope {
  fn default() -> Self {
    Scope::Auto {
      node_tag: None,
      limits: None,
    }
  }
}

/// Optional systemd resource properties on a session's transient `.scope`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScopeLimits {
  /// `MemoryMax=` property (e.g. `"16M"`).
  pub memory_max: Option<String>,
  /// `MemorySwapMax=` property (e.g. `"0"`).
  pub memory_swap_max: Option<String>,
  /// `OOMPolicy=` property; defaults to [`ScopeOomPolicy::Continue`].
  pub oom_policy: Option<ScopeOomPolicy>,
}

/// Systemd `OOMPolicy=` for a session's transient `.scope`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScopeOomPolicy {
  Continue,
  Stop,
  Kill,
}

impl ScopeOomPolicy {
  #[cfg(target_os = "linux")]
  fn as_str(self) -> &'static str {
    match self {
      ScopeOomPolicy::Continue => "continue",
      ScopeOomPolicy::Stop => "stop",
      ScopeOomPolicy::Kill => "kill",
    }
  }
}

/// Sanitizes a node tag into a valid, dash-free systemd unit-name segment so
/// prefix matching (`stitch-sh-<tag>-*.scope`) never collides across tags.
pub fn sanitize_tag(tag: Option<&str>) -> String {
  let raw = tag.unwrap_or("");
  let mut out = String::with_capacity(raw.len().min(32));
  for ch in raw.chars() {
    if out.len() >= 32 {
      break;
    }
    if ch.is_ascii_alphanumeric() || ch == '_' {
      out.push(ch.to_ascii_lowercase());
    } else if !out.is_empty() && !out.ends_with('_') {
      out.push('_');
    }
  }
  while out.ends_with('_') {
    out.pop();
  }
  if out.is_empty() {
    "local".to_owned()
  } else {
    out
  }
}

/// Unit-name prefix for scopes belonging to `node_tag` (`stitch-sh-<tag>-`).
pub fn unit_prefix(node_tag: Option<&str>) -> String {
  format!("stitch-sh-{}-", sanitize_tag(node_tag))
}

/// Result of wrapping a command for a systemd scope.
pub(crate) struct Wrapped {
  pub program: PathBuf,
  pub argv: Vec<OsString>,
  /// Replacement environment when bus variables were injected for `systemd-run`
  /// (and unset again before executing the inner command).
  pub env: Option<BTreeMap<OsString, OsString>>,
  /// Transient `.scope` unit name if wrapped.
  pub unit: Option<String>,
}

#[cfg(target_os = "linux")]
mod linux {
  use super::*;
  use std::fs::File;
  use std::os::unix::fs::{FileExt, PermissionsExt};
  use std::process::Command;
  use std::sync::{Mutex, OnceLock};
  use std::time::{Duration, Instant};

  static SCOPE_SEQ: AtomicU64 = AtomicU64::new(1);

  /// Resolves an executable from the node's own PATH (never the child's).
  fn resolve_node_bin(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_else(|| OsString::from("/usr/bin:/bin"));
    std::env::split_paths(&path)
      .map(|dir| dir.join(name))
      .find(|p| {
        std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
      })
  }

  /// Bus environment variables from the node's environment (or default runtime
  /// socket path) needed for `systemd-run --user` / `systemctl --user`.
  fn node_bus_env() -> Vec<(OsString, OsString)> {
    let mut vars = Vec::new();
    if let Some(addr) = std::env::var_os("DBUS_SESSION_BUS_ADDRESS").filter(|v| !v.is_empty()) {
      vars.push((OsString::from("DBUS_SESSION_BUS_ADDRESS"), addr));
    }
    if let Some(xdg) = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
      vars.push((OsString::from("XDG_RUNTIME_DIR"), xdg));
    }
    if vars.is_empty() {
      let uid = rustix::process::geteuid().as_raw();
      let bus = PathBuf::from(format!("/run/user/{uid}/bus"));
      if bus.exists() {
        vars.push((
          OsString::from("DBUS_SESSION_BUS_ADDRESS"),
          OsString::from(format!("unix:path={}", bus.display())),
        ));
      }
    }
    vars
  }

  /// Applies `node_bus_env()` to a `Command` when the process's environment
  /// lacks both bus variables.
  fn apply_bus_env(cmd: &mut Command) {
    if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none()
      && std::env::var_os("XDG_RUNTIME_DIR").is_none()
    {
      for (k, v) in node_bus_env() {
        cmd.env(k, v);
      }
    }
  }

  /// Cached path to `systemd-run` when `systemd-run --user --scope` works on
  /// this host.
  pub(super) fn systemd_run_path() -> Option<&'static Path> {
    static PROBED: OnceLock<Option<PathBuf>> = OnceLock::new();
    PROBED
      .get_or_init(|| {
        let bin = resolve_node_bin("systemd-run")?;
        let true_bin = resolve_node_bin("true").unwrap_or_else(|| PathBuf::from("/bin/true"));
        let mut cmd = Command::new(&bin);
        apply_bus_env(&mut cmd);
        let ok = cmd
          .args([
            "--user",
            "--scope",
            "--quiet",
            "--collect",
            "-p",
            "OOMPolicy=continue",
            "--",
          ])
          .arg(&true_bin)
          .stdin(std::process::Stdio::null())
          .stdout(std::process::Stdio::null())
          .stderr(std::process::Stdio::null())
          .status()
          .is_ok_and(|s| s.success());
        ok.then_some(bin)
      })
      .as_deref()
  }

  fn random_suffix() -> String {
    use rand::RngExt;
    let mut rng = rand::rng();
    (0..6)
      .map(|_| char::from(b"abcdefghijklmnopqrstuvwxyz0123456789"[rng.random_range(0..36)]))
      .collect()
  }

  fn next_unit_name(node_tag: Option<&str>) -> String {
    let prefix = unit_prefix(node_tag);
    let pid = std::process::id();
    let seq = SCOPE_SEQ.fetch_add(1, Ordering::Relaxed);
    let rand = random_suffix();
    format!("{prefix}{pid}-{seq}-{rand}.scope")
  }

  pub(super) fn wrap(
    scope: &Scope,
    program: PathBuf,
    argv: Vec<OsString>,
    env: &BTreeMap<OsString, OsString>,
  ) -> Wrapped {
    let Scope::Auto { node_tag, limits } = scope else {
      return Wrapped {
        program,
        argv,
        env: None,
        unit: None,
      };
    };
    let Some(systemd_run) = systemd_run_path() else {
      return Wrapped {
        program,
        argv,
        env: None,
        unit: None,
      };
    };

    // If the child's environment (e.g. `clean_env = true`) lacks both D-Bus
    // discovery variables, inject them only for `systemd-run` and strip them
    // back out via `env -u` before executing the inner command so no node env
    // leaks into the shell.
    let has_bus = env.contains_key(OsStr::new("DBUS_SESSION_BUS_ADDRESS"))
      || env.contains_key(OsStr::new("XDG_RUNTIME_DIR"));
    let (spawn_env, inner_program, inner_args): (
      Option<BTreeMap<OsString, OsString>>,
      PathBuf,
      Vec<OsString>,
    ) = if has_bus {
      (None, program, argv.into_iter().skip(1).collect())
    } else {
      let bus_vars = node_bus_env();
      let Some(env_bin) = resolve_node_bin("env") else {
        return Wrapped {
          program,
          argv,
          env: None,
          unit: None,
        };
      };
      if bus_vars.is_empty() {
        return Wrapped {
          program,
          argv,
          env: None,
          unit: None,
        };
      }
      let mut modified = env.clone();
      let mut args = Vec::new();
      for (k, v) in bus_vars {
        modified.insert(k.clone(), v);
        args.push(OsString::from("-u"));
        args.push(k);
      }
      args.push(OsString::from("--"));
      args.push(program.into_os_string());
      args.extend(argv.into_iter().skip(1));
      (Some(modified), env_bin, args)
    };

    let unit = next_unit_name(node_tag.as_deref());
    let policy = limits
      .as_ref()
      .and_then(|l| l.oom_policy)
      .unwrap_or(ScopeOomPolicy::Continue);

    let mut run_argv: Vec<OsString> = vec![
      OsString::from("systemd-run"),
      OsString::from("--user"),
      OsString::from("--scope"),
      OsString::from("--quiet"),
      OsString::from(format!("--unit={unit}")),
      OsString::from("--description=Stitch shell session"),
      OsString::from("-p"),
      OsString::from(format!("OOMPolicy={}", policy.as_str())),
    ];
    if let Some(limits) = limits {
      if let Some(max) = &limits.memory_max {
        run_argv.push(OsString::from("-p"));
        run_argv.push(OsString::from(format!("MemoryMax={max}")));
      }
      if let Some(swap) = &limits.memory_swap_max {
        run_argv.push(OsString::from("-p"));
        run_argv.push(OsString::from(format!("MemorySwapMax={swap}")));
      }
    }
    run_argv.push(OsString::from("--"));
    run_argv.push(inner_program.into_os_string());
    run_argv.extend(inner_args);

    Wrapped {
      program: systemd_run.to_path_buf(),
      argv: run_argv,
      env: spawn_env,
      unit: Some(unit),
    }
  }

  pub(super) fn oom_score_adj_target(self_adj: i32) -> i32 {
    if self_adj < 900 {
      (self_adj + 300).clamp(300, 900)
    } else {
      1000
    }
  }

  /// Best-effort raises `/proc/<pid>/oom_score_adj` above the node's own
  /// score so even without systemd scopes (e.g. containers), the kernel OOM
  /// killer prefers killing shells over the node.
  pub(super) fn raise_oom_score_adj(pid: i32) {
    let self_adj: i32 = std::fs::read_to_string("/proc/self/oom_score_adj")
      .ok()
      .and_then(|s| s.trim().parse().ok())
      .unwrap_or(0);
    let target = oom_score_adj_target(self_adj);
    let _ = std::fs::write(format!("/proc/{pid}/oom_score_adj"), format!("{target}\n"));
  }

  /// Parses the unified cgroup v2 path (`0::<path>`) from `/proc/<pid>/cgroup`.
  pub(super) fn parse_cgroup_v2(text: &str) -> Option<&str> {
    text
      .lines()
      .find_map(|line| line.strip_prefix("0::"))
      .map(str::trim)
      .filter(|p| !p.is_empty())
  }

  /// Parses `oom_kill + oom_group_kill` from a cgroup v2 `memory.events` file.
  pub(super) fn parse_memory_events(text: &str) -> u64 {
    let mut total = 0u64;
    for line in text.lines() {
      let mut parts = line.split_whitespace();
      if let (Some(key), Some(val)) = (parts.next(), parts.next())
        && matches!(key, "oom_kill" | "oom_group_kill")
        && let Ok(n) = val.parse::<u64>()
      {
        total = total.saturating_add(n);
      }
    }
    total
  }

  /// Tracks a scoped session's cgroup `memory.events` and systemd unit state
  /// for accurate OOM detection.
  pub(crate) struct ScopeMonitor {
    unit: String,
    events: Mutex<Option<File>>,
    baseline: AtomicU64,
  }

  impl ScopeMonitor {
    pub(crate) fn new(unit: String) -> Self {
      ScopeMonitor {
        unit,
        events: Mutex::new(None),
        baseline: AtomicU64::new(0),
      }
    }

    pub(crate) fn unit(&self) -> &str {
      &self.unit
    }

    /// Reads `/proc/<pid>/cgroup`, verifies it belongs to this scope, opens
    /// its `memory.events` file, and snapshots the baseline kill count.
    pub(crate) fn attach(&self, pid: i32) {
      let Ok(cgroup) = std::fs::read_to_string(format!("/proc/{pid}/cgroup")) else {
        return;
      };
      let Some(rel) = parse_cgroup_v2(&cgroup) else {
        return;
      };
      let expected_suffix = format!("/{}", self.unit);
      if !rel.ends_with(&expected_suffix) {
        return;
      }
      let events_path = Path::new("/sys/fs/cgroup")
        .join(rel.trim_start_matches('/'))
        .join("memory.events");
      let Ok(file) = File::open(&events_path) else {
        return;
      };
      let count = read_oom_count(&file).unwrap_or(0);
      *self.events.lock().expect("events lock") = Some(file);
      self.baseline.store(count, Ordering::Release);
    }

    /// Current `oom_kill + oom_group_kill` count from the open `memory.events`
    /// file, if attached.
    pub(crate) fn oom_count(&self) -> Option<u64> {
      let guard = self.events.lock().expect("events lock");
      let file = guard.as_ref()?;
      read_oom_count(file)
    }

    /// Records the current OOM kill count as the baseline for detecting a
    /// subsequent whole-scope kill.
    pub(crate) fn update_baseline(&self) {
      if let Some(n) = self.oom_count() {
        self.baseline.store(n, Ordering::Release);
      }
    }

    /// Checks whether an unexpected `SIGKILL` of the shell was caused by OOM
    /// (either kernel cgroup OOM via `memory.events` or `systemd-oomd` via
    /// `systemctl show Result=oom-kill`), and resets any failed unit state.
    pub(crate) fn check_sigkill_oom(&self) -> bool {
      // Fast path: kernel OOM (including memory.oom.group=1 / OOMPolicy=kill)
      // increments memory.events before the shell is reaped.
      let baseline = self.baseline.load(Ordering::Acquire);
      if self.oom_count().is_some_and(|now| now > baseline) {
        let unit = self.unit.clone();
        let _ = std::thread::Builder::new()
          .name("stitch-scope-reset".into())
          .spawn(move || reset_failed_when_settled(&unit));
        return true;
      }

      // Slow path: systemd-oomd kills via cgroup.kill (which does not bump
      // memory.events oom_kill) and records Result=oom-kill on the unit.
      let Some(systemctl) = resolve_node_bin("systemctl") else {
        return false;
      };
      let deadline = Instant::now() + Duration::from_millis(300);
      let mut oom = false;
      let mut failed = false;
      while let Some((result, active)) = show_unit_state(&systemctl, &self.unit) {
        if result == "oom-kill" {
          oom = true;
          failed = true;
          break;
        }
        if active == "failed" {
          failed = true;
          break;
        }
        if active != "active" && active != "deactivating" {
          break;
        }
        if Instant::now() >= deadline {
          break;
        }
        std::thread::sleep(Duration::from_millis(30));
      }
      if failed {
        reset_failed(&systemctl, std::slice::from_ref(&self.unit));
      }
      oom
    }
  }

  fn read_oom_count(file: &File) -> Option<u64> {
    let mut buf = [0u8; 1024];
    let n = file.read_at(&mut buf, 0).ok()?;
    let text = std::str::from_utf8(&buf[..n]).ok()?;
    Some(parse_memory_events(text))
  }

  fn show_unit_state(systemctl: &Path, unit: &str) -> Option<(String, String)> {
    let mut cmd = Command::new(systemctl);
    apply_bus_env(&mut cmd);
    let out = cmd
      .args([
        "--user",
        "show",
        "-p",
        "Result",
        "-p",
        "ActiveState",
        "--",
        unit,
      ])
      .stdin(std::process::Stdio::null())
      .output()
      .ok()?;
    if !out.status.success() {
      return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut result = String::new();
    let mut active = String::new();
    for line in text.lines() {
      if let Some(v) = line.strip_prefix("Result=") {
        result = v.trim().to_owned();
      } else if let Some(v) = line.strip_prefix("ActiveState=") {
        active = v.trim().to_owned();
      }
    }
    Some((result, active))
  }

  fn reset_failed(systemctl: &Path, units: &[String]) {
    if units.is_empty() {
      return;
    }
    let mut cmd = Command::new(systemctl);
    apply_bus_env(&mut cmd);
    let _ = cmd
      .args(["--user", "reset-failed", "--"])
      .args(units)
      .stdin(std::process::Stdio::null())
      .stdout(std::process::Stdio::null())
      .stderr(std::process::Stdio::null())
      .status();
  }

  fn reset_failed_when_settled(unit: &str) {
    let Some(systemctl) = resolve_node_bin("systemctl") else {
      return;
    };
    let deadline = Instant::now() + Duration::from_millis(500);
    while let Some((_, active)) = show_unit_state(&systemctl, unit) {
      if active == "failed" {
        reset_failed(&systemctl, &[unit.to_owned()]);
        return;
      }
      if active != "active" && active != "deactivating" {
        return;
      }
      if Instant::now() >= deadline {
        break;
      }
      std::thread::sleep(Duration::from_millis(40));
    }
    reset_failed(&systemctl, &[unit.to_owned()]);
  }

  /// Parses `systemctl --user list-units --all --no-legend --no-pager --plain --type=scope`
  /// rows matching `prefix` into `(unit_name, active_state)`.
  pub(super) fn parse_listed_scopes(output: &str, prefix: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for line in output.lines() {
      let cols: Vec<&str> = line.split_whitespace().collect();
      // With `--plain`, column 0 is UNIT, column 1 is LOAD, column 2 is ACTIVE.
      // Tolerate a leading glyph token if any systemd build prints one.
      let Some(idx) = cols
        .iter()
        .position(|c| c.starts_with(prefix) && c.ends_with(".scope"))
      else {
        continue;
      };
      let unit = cols[idx].to_owned();
      let active = cols.get(idx + 2).copied().unwrap_or("").to_owned();
      out.push((unit, active));
    }
    out
  }

  fn list_scopes(systemctl: &Path, prefix: &str, only_active: bool) -> Vec<(String, String)> {
    let pattern = format!("{prefix}*.scope");
    let mut cmd = Command::new(systemctl);
    apply_bus_env(&mut cmd);
    cmd.args([
      "--user",
      "list-units",
      "--all",
      "--no-legend",
      "--no-pager",
      "--plain",
      "--type=scope",
    ]);
    if only_active {
      cmd.args(["--state=active,activating,deactivating"]);
    }
    let Ok(out) = cmd
      .arg(&pattern)
      .stdin(std::process::Stdio::null())
      .output()
    else {
      return Vec::new();
    };
    if !out.status.success() {
      return Vec::new();
    }
    parse_listed_scopes(&String::from_utf8_lossy(&out.stdout), prefix)
  }

  fn kill_scopes(systemctl: &Path, signal: &str, units: &[String]) {
    if units.is_empty() {
      return;
    }
    let mut cmd = Command::new(systemctl);
    apply_bus_env(&mut cmd);
    let _ = cmd
      .args(["--user", "kill", "-s", signal, "--"])
      .args(units)
      .stdin(std::process::Stdio::null())
      .stdout(std::process::Stdio::null())
      .stderr(std::process::Stdio::null())
      .status();
  }

  /// Fast check (via `/sys/fs/cgroup`, no subprocess) for whether any active
  /// scope matching `stitch-sh-<node_tag>-*.scope` currently exists in the
  /// user manager's `app.slice`.
  pub(super) fn has_active_scope(node_tag: &str) -> bool {
    let prefix = unit_prefix(Some(node_tag));
    let uid = rustix::process::geteuid().as_raw();
    let app_slice = PathBuf::from(format!(
      "/sys/fs/cgroup/user.slice/user-{uid}.slice/user@{uid}.service/app.slice"
    ));
    let Ok(entries) = std::fs::read_dir(&app_slice) else {
      return systemd_run_path().is_some();
    };
    entries.flatten().any(|e| {
      let name = e.file_name();
      let name = name.to_string_lossy();
      name.starts_with(&prefix) && name.ends_with(".scope")
    })
  }

  /// Stops/kills and resets any leftover transient scopes matching
  /// `stitch-sh-<node_tag>-*.scope`, leaving scopes of other tags untouched.
  /// Returns the number of matching scopes found and cleaned up.
  pub(super) fn cleanup_scopes(node_tag: &str) -> usize {
    let Some(systemctl) = resolve_node_bin("systemctl") else {
      return 0;
    };
    let prefix = unit_prefix(Some(node_tag));
    let listed = list_scopes(&systemctl, &prefix, false);
    if listed.is_empty() {
      return 0;
    }
    let all: Vec<String> = listed.iter().map(|(u, _)| u.clone()).collect();
    let active: Vec<String> = listed
      .into_iter()
      .filter(|(_, st)| st != "failed" && st != "inactive")
      .map(|(u, _)| u)
      .collect();

    if !active.is_empty() {
      kill_scopes(&systemctl, "SIGTERM", &active);
      let term_deadline = Instant::now() + Duration::from_millis(250);
      let mut still = active;
      while !still.is_empty() && Instant::now() < term_deadline {
        std::thread::sleep(Duration::from_millis(40));
        still = list_scopes(&systemctl, &prefix, true)
          .into_iter()
          .map(|(u, _)| u)
          .collect();
      }
      if !still.is_empty() {
        kill_scopes(&systemctl, "SIGKILL", &still);
        let kill_deadline = Instant::now() + Duration::from_millis(500);
        while Instant::now() < kill_deadline {
          if list_scopes(&systemctl, &prefix, true).is_empty() {
            break;
          }
          std::thread::sleep(Duration::from_millis(40));
        }
      }
    }

    reset_failed(&systemctl, &all);
    all.len()
  }
}

#[cfg(not(target_os = "linux"))]
pub(crate) struct ScopeMonitor;

#[cfg(not(target_os = "linux"))]
impl ScopeMonitor {
  pub(crate) fn new(_unit: String) -> Self {
    ScopeMonitor
  }

  pub(crate) fn unit(&self) -> &str {
    ""
  }

  pub(crate) fn attach(&self, _pid: i32) {}

  pub(crate) fn oom_count(&self) -> Option<u64> {
    None
  }

  pub(crate) fn update_baseline(&self) {}

  pub(crate) fn check_sigkill_oom(&self) -> bool {
    false
  }
}

#[cfg(target_os = "linux")]
pub(crate) use linux::ScopeMonitor;

/// Whether `systemd-run --user --scope` is available on this host.
pub fn available() -> bool {
  #[cfg(target_os = "linux")]
  {
    linux::systemd_run_path().is_some()
  }
  #[cfg(not(target_os = "linux"))]
  {
    false
  }
}

/// Wraps `program` + `argv` in a transient systemd user scope on Linux when
/// enabled and available.
pub(crate) fn wrap(
  scope: &Scope,
  program: PathBuf,
  argv: Vec<OsString>,
  env: &BTreeMap<OsString, OsString>,
) -> Wrapped {
  #[cfg(target_os = "linux")]
  {
    linux::wrap(scope, program, argv, env)
  }
  #[cfg(not(target_os = "linux"))]
  {
    let _ = (scope, env);
    Wrapped {
      program,
      argv,
      env: None,
      unit: None,
    }
  }
}

/// Best-effort raises `/proc/<pid>/oom_score_adj` above this process's own.
pub(crate) fn raise_oom_score_adj(pid: i32) {
  #[cfg(target_os = "linux")]
  linux::raise_oom_score_adj(pid);
  #[cfg(not(target_os = "linux"))]
  let _ = pid;
}

/// Fast check for whether any active transient scope matching `node_tag`
/// currently exists (avoids spawning `systemctl` on fresh nodes with no scopes).
pub fn has_active_scope(node_tag: &str) -> bool {
  #[cfg(target_os = "linux")]
  {
    linux::has_active_scope(node_tag)
  }
  #[cfg(not(target_os = "linux"))]
  {
    let _ = node_tag;
    false
  }
}

/// Stops/kills and resets any leftover transient scopes belonging to
/// `node_tag` (`stitch-sh-<tag>-*.scope`), leaving other nodes' scopes alone.
pub fn cleanup_scopes(node_tag: &str) -> usize {
  #[cfg(target_os = "linux")]
  {
    linux::cleanup_scopes(node_tag)
  }
  #[cfg(not(target_os = "linux"))]
  {
    let _ = node_tag;
    0
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn sanitize_tag_produces_valid_disjoint_prefixes() {
    assert_eq!(sanitize_tag(None), "local");
    assert_eq!(sanitize_tag(Some("")), "local");
    assert_eq!(sanitize_tag(Some("---")), "local");
    assert_eq!(sanitize_tag(Some("Node-A/1")), "node_a_1");
    assert_eq!(unit_prefix(Some("a")), "stitch-sh-a-");
    assert_eq!(unit_prefix(Some("ab")), "stitch-sh-ab-");
    assert!(!"stitch-sh-ab-1-1-xyz.scope".starts_with(&unit_prefix(Some("a"))));
  }

  #[cfg(target_os = "linux")]
  #[test]
  fn parse_cgroup_and_memory_events() {
    assert_eq!(
      linux::parse_cgroup_v2(
        "0::/user.slice/user-1000.slice/user@1000.service/app.slice/stitch-sh-abc-1-1-xyz.scope\n"
      ),
      Some("/user.slice/user-1000.slice/user@1000.service/app.slice/stitch-sh-abc-1-1-xyz.scope")
    );
    let events = "\
low 0
high 0
max 4
oom 2
oom_kill 1
oom_group_kill 2
";
    assert_eq!(linux::parse_memory_events(events), 3);
  }

  #[cfg(target_os = "linux")]
  #[test]
  fn oom_score_adj_target_biases_above_self() {
    assert_eq!(linux::oom_score_adj_target(-500), 300);
    assert_eq!(linux::oom_score_adj_target(0), 300);
    assert_eq!(linux::oom_score_adj_target(200), 500);
    assert_eq!(linux::oom_score_adj_target(700), 900);
    assert_eq!(linux::oom_score_adj_target(950), 1000);
  }

  #[cfg(target_os = "linux")]
  #[test]
  fn parse_listed_scopes_filters_prefix() {
    let out = "\
stitch-sh-nodea-10-1-aaa.scope loaded active running Stitch shell session
stitch-sh-nodea-10-2-bbb.scope loaded failed failed Stitch shell session
stitch-sh-nodeb-10-1-ccc.scope loaded active running Stitch shell session
";
    let parsed = linux::parse_listed_scopes(out, "stitch-sh-nodea-");
    assert_eq!(
      parsed,
      vec![
        ("stitch-sh-nodea-10-1-aaa.scope".into(), "active".into()),
        ("stitch-sh-nodea-10-2-bbb.scope".into(), "failed".into()),
      ]
    );
  }
}
