//! Linux systemd per-session scope, OOM isolation, OOM reporting, and
//! node-scoped cleanup tests.
//!
//! All OOM tests bound memory strictly (`MemoryMax=16M`, `MemorySwapMax=0`) so
//! they never pressure host memory, and skip cleanly on hosts without a
//! reachable systemd user manager.

#![cfg(target_os = "linux")]

use std::process::Command;
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal};
use stitch_shell::{
  Config, Scope, ScopeLimits, ScopeOomPolicy, Session, Status, Until, Wait, cleanup_scopes,
  scope_available,
};

fn wait(secs: u64) -> Wait {
  Wait::prompt(Duration::from_secs(secs))
}

/// Ensures a detached test process is killed even if an assertion panics.
struct PidGuard(i32);

impl Drop for PidGuard {
  fn drop(&mut self) {
    if let Some(pid) = Pid::from_raw(self.0) {
      let _ = rustix::process::kill_process(pid, Signal::KILL);
    }
  }
}

fn pid_alive(pid: i32) -> bool {
  Pid::from_raw(pid).is_some_and(|p| rustix::process::test_kill_process(p).is_ok())
}

fn wait_dead(pid: i32, limit: Duration) -> bool {
  let start = Instant::now();
  while start.elapsed() < limit {
    if !pid_alive(pid) {
      return true;
    }
    std::thread::sleep(Duration::from_millis(25));
  }
  !pid_alive(pid)
}

fn unit_active_state(unit: &str) -> String {
  Command::new("systemctl")
    .args(["--user", "show", "-p", "ActiveState", "--value", "--", unit])
    .output()
    .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
    .unwrap_or_default()
}

/// Command that touches `mb` MiB of anonymous memory pages so RSS actually
/// exceeds a small `MemoryMax` quickly and deterministically.
fn alloc_cmd(mb: usize) -> String {
  format!(
    "python3 -c 'n = {mb} * 1024 * 1024; b = bytearray(n); \
     step = 4096; b[::step] = b\"x\" * (n // step); print(len(b))'"
  )
}

fn has_python3() -> bool {
  Command::new("python3")
    .arg("--version")
    .output()
    .is_ok_and(|o| o.status.success())
}

#[tokio::test(flavor = "multi_thread")]
async fn scope_places_shell_in_separate_app_slice_scope_and_clean_env_has_no_leaks() {
  if !scope_available() {
    eprintln!("no systemd user manager here: skipped");
    return;
  }

  let tag = format!("place_{}", std::process::id());
  let mut cfg = Config::new(std::env::temp_dir());
  cfg.scope = Scope::Auto {
    node_tag: Some(tag.clone()),
    limits: None,
  };
  let s = Session::spawn(cfg).await.unwrap();

  let unit = s
    .scope_unit()
    .expect("session should run in a systemd scope");
  assert!(
    unit.starts_with(&format!("stitch-sh-{tag}-")) && unit.ends_with(".scope"),
    "unexpected unit name: {unit}"
  );

  let shell_pid = s.shell_pid().expect("shell pid");
  let shell_cgroup = std::fs::read_to_string(format!("/proc/{shell_pid}/cgroup"))
    .unwrap()
    .trim()
    .to_owned();
  let self_cgroup = std::fs::read_to_string("/proc/self/cgroup")
    .unwrap()
    .trim()
    .to_owned();
  assert!(
    shell_cgroup.ends_with(&format!("/{unit}")),
    "shell cgroup {shell_cgroup} did not end with /{unit}"
  );
  assert_ne!(
    shell_cgroup, self_cgroup,
    "shell should not share the parent's cgroup"
  );
  assert!(
    !shell_cgroup.contains("stitch.service"),
    "shell must not be nested inside stitch.service: {shell_cgroup}"
  );
  assert!(
    shell_cgroup.contains("/app.slice/"),
    "expected transient scope in app.slice (sibling of stitch.service): {shell_cgroup}"
  );

  eprintln!("verified cgroups:\n  self={self_cgroup}\n  shell={shell_cgroup}");

  // Best-effort OOM bias: shell oom_score_adj should be raised above self's
  // whenever /proc/<pid>/oom_score_adj is writable (a Landlock-sandboxed test
  // runner may deny writes to /proc, which raise_oom_score_adj ignores).
  let adj_path = format!("/proc/{shell_pid}/oom_score_adj");
  let self_adj: i32 = std::fs::read_to_string("/proc/self/oom_score_adj")
    .unwrap()
    .trim()
    .parse()
    .unwrap();
  let shell_adj: i32 = std::fs::read_to_string(&adj_path)
    .unwrap()
    .trim()
    .parse()
    .unwrap();
  let proc_writable = std::fs::OpenOptions::new()
    .write(true)
    .open(&adj_path)
    .is_ok();
  if proc_writable && self_adj < 1000 {
    assert!(
      shell_adj > self_adj,
      "expected shell oom_score_adj ({shell_adj}) > self ({self_adj})"
    );
  }

  let unit_owned = unit.to_owned();
  s.close().await;

  // Clean close should let the transient scope unload without entering failed.
  let deadline = Instant::now() + Duration::from_secs(2);
  let mut state = unit_active_state(&unit_owned);
  while (state == "active" || state == "deactivating") && Instant::now() < deadline {
    tokio::time::sleep(Duration::from_millis(30)).await;
    state = unit_active_state(&unit_owned);
  }
  assert_ne!(
    state, "failed",
    "cleanly closed scope {unit_owned} should not remain failed"
  );

  // clean_env=true inside a scoped session must NOT leak D-Bus/XDG vars.
  let mut clean = Config::new(std::env::temp_dir());
  clean.clean_env = true;
  clean.env = vec![
    ("HOME".into(), std::env::var("HOME").unwrap()),
    ("PATH".into(), std::env::var("PATH").unwrap()),
    ("FROM_THE_CLIENT".into(), "yes".into()),
  ];
  clean.scope = Scope::Auto {
    node_tag: Some(tag),
    limits: None,
  };
  let s = Session::spawn(clean).await.unwrap();
  assert!(
    s.scope_unit().is_some(),
    "clean_env session should be scoped"
  );
  let o = s
    .run(
      "printf '%s|%s|%s|%s\n' \"$FROM_THE_CLIENT\" \"${CARGO:-unset}\" \
       \"${DBUS_SESSION_BUS_ADDRESS:-unset}\" \"${XDG_RUNTIME_DIR:-unset}\"",
      wait(10),
    )
    .await
    .unwrap();
  assert_eq!(o.status, Status::AtPrompt { exit: 0 });
  assert_eq!(o.output, "yes|unset|unset|unset");
  assert!(!o.oom_killed);
  s.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn kernel_oom_inside_scoped_session_survives_and_reports_oom() {
  if !scope_available() || !has_python3() {
    eprintln!("no systemd user manager or python3 here: skipped");
    return;
  }

  let mut cfg = Config::new(std::env::temp_dir());
  cfg.scope = Scope::Auto {
    node_tag: Some(format!("koom_{}", std::process::id())),
    limits: Some(ScopeLimits {
      memory_max: Some("16M".into()),
      memory_swap_max: Some("0".into()),
      oom_policy: Some(ScopeOomPolicy::Continue),
    }),
  };
  let s = Session::spawn(cfg).await.unwrap();
  assert!(s.scope_unit().is_some());

  // Child exceeds 16M with swap disabled -> kernel OOM kills the child,
  // shell survives because OOMPolicy=continue.
  let o = s.run(&alloc_cmd(64), wait(15)).await.unwrap();
  assert!(
    matches!(o.status, Status::AtPrompt { exit } if exit != 0),
    "expected shell to survive child OOM with non-zero exit, got {o:?}"
  );
  assert!(o.oom_killed, "expected oom_killed=true, got {o:?}");

  // Subsequent normal command in the same session must NOT inherit oom_killed.
  let o2 = s.run("echo still-alive", wait(10)).await.unwrap();
  assert_eq!(o2.status, Status::AtPrompt { exit: 0 });
  assert_eq!(o2.output, "still-alive");
  assert!(
    !o2.oom_killed,
    "normal command after earlier OOM must not report oom_killed: {o2:?}"
  );

  // A later plain SIGKILL on the shell must NOT falsely report OOM even though
  // memory.events already has oom_kill >= 1 from the earlier command.
  let pid = Pid::from_raw(s.shell_pid().unwrap()).unwrap();
  let running = s
    .run("sleep 30", Wait::prompt(Duration::from_millis(200)))
    .await
    .unwrap();
  assert!(matches!(running.status, Status::Running { .. }));
  rustix::process::kill_process(pid, Signal::KILL).unwrap();
  let w = s
    .wait_for(&Until::Done, Some(Duration::from_secs(5)))
    .await
    .unwrap();
  assert_eq!(w.outcome.status, Status::Closed);
  assert!(
    !w.outcome.oom_killed,
    "plain SIGKILL after earlier child OOM must not report oom_killed: {w:?}"
  );
  let ended = w.outcome.ended.as_deref().unwrap_or("");
  assert!(
    ended.contains("signal 9 (SIGKILL)") && !ended.to_lowercase().contains("memory"),
    "expected plain SIGKILL message, got {ended:?}"
  );
}

#[tokio::test(flavor = "multi_thread")]
async fn whole_scope_oom_kill_reports_oom_and_resets_failed_unit() {
  if !scope_available() || !has_python3() {
    eprintln!("no systemd user manager or python3 here: skipped");
    return;
  }

  let mut cfg = Config::new(std::env::temp_dir());
  cfg.scope = Scope::Auto {
    node_tag: Some(format!("soom_{}", std::process::id())),
    limits: Some(ScopeLimits {
      memory_max: Some("16M".into()),
      memory_swap_max: Some("0".into()),
      oom_policy: Some(ScopeOomPolicy::Kill),
    }),
  };
  let s = Session::spawn(cfg).await.unwrap();
  let unit = s.scope_unit().expect("scoped").to_owned();

  // With OOMPolicy=kill (memory.oom.group=1), exceeding 16M kills the entire
  // scope including the shell itself while the test process survives.
  let o = s.run(&alloc_cmd(64), wait(15)).await.unwrap();
  assert_eq!(
    o.status,
    Status::Closed,
    "expected whole scope closed: {o:?}"
  );
  assert!(o.oom_killed, "expected oom_killed=true: {o:?}");
  let ended = o.ended.as_deref().unwrap_or("");
  assert!(
    ended.to_lowercase().contains("out of memory"),
    "expected out-of-memory message, got {ended:?}"
  );

  // Failed unit should be reset automatically so failed units do not pile up.
  let deadline = Instant::now() + Duration::from_secs(3);
  let mut state = unit_active_state(&unit);
  while (state == "active" || state == "deactivating" || state == "failed")
    && Instant::now() < deadline
  {
    tokio::time::sleep(Duration::from_millis(50)).await;
    state = unit_active_state(&unit);
  }
  assert_ne!(
    state, "failed",
    "failed OOM scope {unit} was not reset (ActiveState={state})"
  );
}

#[tokio::test(flavor = "multi_thread")]
async fn plain_sigkill_does_not_claim_oom() {
  if !scope_available() {
    eprintln!("no systemd user manager here: skipped");
    return;
  }

  let mut cfg = Config::new(std::env::temp_dir());
  cfg.scope = Scope::Auto {
    node_tag: Some(format!("kill9_{}", std::process::id())),
    limits: None,
  };
  let s = Session::spawn(cfg).await.unwrap();
  assert!(s.scope_unit().is_some());
  let pid = Pid::from_raw(s.shell_pid().unwrap()).unwrap();

  let running = s
    .run("sleep 30", Wait::prompt(Duration::from_millis(200)))
    .await
    .unwrap();
  assert!(matches!(running.status, Status::Running { .. }));

  rustix::process::kill_process(pid, Signal::KILL).unwrap();
  let w = s
    .wait_for(&Until::Done, Some(Duration::from_secs(5)))
    .await
    .unwrap();
  assert_eq!(w.outcome.status, Status::Closed);
  assert!(
    !w.outcome.oom_killed,
    "plain kill -9 must not set oom_killed"
  );
  let ended = w.outcome.ended.as_deref().unwrap_or("");
  assert!(
    ended.contains("signal 9 (SIGKILL)"),
    "expected SIGKILL text, got {ended:?}"
  );
  assert!(
    !ended.to_lowercase().contains("memory") && !ended.contains("OOM"),
    "plain kill -9 must not mention memory/OOM: {ended:?}"
  );
}

async fn check_lifetimes(scope: Scope) {
  let mut cfg = Config::new(std::env::temp_dir());
  cfg.scope = scope;
  let s = Session::spawn(cfg).await.unwrap();

  // 1. stop_command (Ctrl+C) stops a foreground command cleanly.
  let o = s
    .run("sleep 30", Wait::prompt(Duration::from_millis(200)))
    .await
    .unwrap();
  assert!(matches!(o.status, Status::Running { .. }));
  let stopped = s
    .stop_command(None, 3, Duration::from_secs(2))
    .await
    .unwrap();
  assert!(stopped, "stop_command should interrupt foreground sleep");
  assert!(matches!(s.status(), Status::AtPrompt { .. }));

  // 2. Start a setsid-detached process, then a foreground process, then close.
  let o = s
    .run(
      "(setsid sleep 60 </dev/null >/dev/null 2>&1 & echo $!)",
      wait(10),
    )
    .await
    .unwrap();
  assert_eq!(o.status, Status::AtPrompt { exit: 0 });
  let detached_pid: i32 = o
    .output
    .lines()
    .last()
    .unwrap()
    .trim()
    .parse()
    .unwrap_or_else(|e| panic!("detached pid parse failed ({e}): {:?}", o.output));
  let _guard = PidGuard(detached_pid);
  assert!(
    pid_alive(detached_pid),
    "detached process should be running"
  );

  let shell_pid = s.shell_pid().unwrap();
  let fg = s
    .run("sleep 60", Wait::prompt(Duration::from_millis(200)))
    .await
    .unwrap();
  let fg_pid = match fg.status {
    Status::Running { pid, .. } => pid,
    other => panic!("expected Running, got {other:?}"),
  };

  s.close().await;

  // Shell and foreground command are killed by Session::close().
  assert!(
    wait_dead(shell_pid, Duration::from_secs(3)),
    "shell pid {shell_pid} should die on close"
  );
  assert!(
    wait_dead(fg_pid, Duration::from_secs(3)),
    "foreground pid {fg_pid} should die on close"
  );
  // setsid-detached process keeps today's lifetime and survives Session::close().
  tokio::time::sleep(Duration::from_millis(150)).await;
  assert!(
    pid_alive(detached_pid),
    "setsid-detached process {detached_pid} must survive Session::close()"
  );
}

#[tokio::test(flavor = "multi_thread")]
async fn job_stop_and_close_preserve_lifetimes_with_and_without_scope() {
  // Always test the unscoped fallback path.
  check_lifetimes(Scope::Disabled).await;

  // And test with systemd scope when available.
  if scope_available() {
    check_lifetimes(Scope::Auto {
      node_tag: Some(format!("life_{}", std::process::id())),
      limits: None,
    })
    .await;
  }
}

#[tokio::test(flavor = "multi_thread")]
async fn cleanup_scopes_kills_only_matching_node_tag() {
  if !scope_available() {
    eprintln!("no systemd user manager here: skipped");
    return;
  }

  let pid = std::process::id();
  let tag_a = format!("nodea_{pid}");
  let tag_b = format!("nodeb_{pid}");

  // Start a session for node A with a setsid-detached sleeper and close the
  // session, leaving the detached process running inside node A's scope.
  let mut cfg_a = Config::new(std::env::temp_dir());
  cfg_a.scope = Scope::Auto {
    node_tag: Some(tag_a.clone()),
    limits: None,
  };
  let sa = Session::spawn(cfg_a).await.unwrap();
  assert!(sa.scope_unit().is_some());
  let oa = sa
    .run(
      "(setsid sleep 60 </dev/null >/dev/null 2>&1 & echo $!)",
      wait(10),
    )
    .await
    .unwrap();
  let pid_a: i32 = oa
    .output
    .lines()
    .last()
    .unwrap()
    .trim()
    .parse()
    .unwrap_or_else(|e| panic!("pid A parse failed ({e}): {:?}", oa.output));
  let _guard_a = PidGuard(pid_a);
  sa.close().await;

  // Do the same for node B.
  let mut cfg_b = Config::new(std::env::temp_dir());
  cfg_b.scope = Scope::Auto {
    node_tag: Some(tag_b.clone()),
    limits: None,
  };
  let sb = Session::spawn(cfg_b).await.unwrap();
  assert!(sb.scope_unit().is_some());
  let ob = sb
    .run(
      "(setsid sleep 60 </dev/null >/dev/null 2>&1 & echo $!)",
      wait(10),
    )
    .await
    .unwrap();
  let pid_b: i32 = ob
    .output
    .lines()
    .last()
    .unwrap()
    .trim()
    .parse()
    .unwrap_or_else(|e| panic!("pid B parse failed ({e}): {:?}", ob.output));
  let _guard_b = PidGuard(pid_b);
  sb.close().await;

  assert!(pid_alive(pid_a), "node A detached child should be alive");
  assert!(pid_alive(pid_b), "node B detached child should be alive");

  // Cleaning up node A must kill node A's scope while leaving node B untouched.
  let cleaned_a = cleanup_scopes(&tag_a);
  assert!(cleaned_a >= 1, "expected >=1 scope cleaned for node A");
  assert!(
    wait_dead(pid_a, Duration::from_secs(3)),
    "node A leftover process {pid_a} should have been killed by cleanup_scopes"
  );
  tokio::time::sleep(Duration::from_millis(150)).await;
  assert!(
    pid_alive(pid_b),
    "node B leftover process {pid_b} must NOT be touched when cleaning node A"
  );

  // Now clean up node B too.
  let cleaned_b = cleanup_scopes(&tag_b);
  assert!(cleaned_b >= 1, "expected >=1 scope cleaned for node B");
  assert!(
    wait_dead(pid_b, Duration::from_secs(3)),
    "node B leftover process {pid_b} should have been killed by cleanup_scopes"
  );
}
