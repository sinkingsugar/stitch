//! `stitch node restart` and `stop --when-idle` on a real node process
//! (docs/self-improve.md §2.1): the node starts its successor itself, from
//! the binary it was started from, and says its build; a build that fails
//! or hangs at its start gives way to the healthy one; a stop asked for
//! during a build's trial is not a failure.
//!
//! A debug `stitch` is over 1 GB, and a node reads all of it each time it
//! hashes a build (when it starts, keeps one, finds one installed). So the
//! nodes here share two files, a build and another one, each on disk and
//! in the page cache once (`Shared`), and no test counts on how fast a
//! disk is: each wait is for what it names, and ends as a failure only
//! after `HANGS` (issue dps4).

mod support;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

/// How long nothing waited for takes, on a machine however busy: only a
/// hang does.
const HANGS: Duration = Duration::from_secs(300);

/// The binaries the tests' nodes run, each a file of its own that every
/// node links (`Node::new`, `Node::install`): the build, and another one
/// that runs as it does (its hash differs). Nothing may write to them, and
/// they are read-only for that: an install or a rollback puts a new file in
/// a link's place. Removed with the last node that uses them.
struct Shared {
  dir: PathBuf,
  build: PathBuf,
  variant: PathBuf,
}

impl Shared {
  fn get() -> Arc<Shared> {
    static NOW: Mutex<(Weak<Shared>, u32)> = Mutex::new((Weak::new(), 0));
    let mut now = NOW.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(shared) = now.0.upgrade() {
      return shared;
    }
    now.1 += 1;
    let shared = Arc::new(Shared::new(now.1));
    now.0 = Arc::downgrade(&shared);
    shared
  }

  fn new(n: u32) -> Shared {
    // On disk beside the build, not in /tmp (a tmpfs on the CI box).
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
      .join(format!("stitch-restart-builds-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let (build, other) = (dir.join("build"), dir.join("variant"));
    std::fs::copy(env!("CARGO_BIN_EXE_stitch"), &build).unwrap();
    variant(&build, &other);
    use std::os::unix::fs::PermissionsExt;
    for file in [&build, &other] {
      std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o555)).unwrap();
    }
    Shared {
      dir,
      build,
      variant: other,
    }
  }
}

impl Drop for Shared {
  fn drop(&mut self) {
    let _ = std::fs::remove_dir_all(&self.dir);
  }
}

struct Node {
  data: PathBuf,
  exe: PathBuf,
  /// `STITCH_HEALTHY_AFTER_SECS` for the nodes its commands start.
  healthy_after: u64,
  /// `STITCH_TRIAL_GRACE_SECS` for them: the product's own, but where a
  /// test waits for a trial to end (`start_healthy_with_short_trials`). A good build on trial
  /// gives up past it too, when it is slow to start.
  grace: u64,
  shared: Arc<Shared>,
}

impl Node {
  /// A data directory and a binary of its own (what a restart starts
  /// again, kept in `<data>/bin`; a link to the shared build), set up as
  /// node `name`.
  fn new(name: &str) -> Node {
    // Beside the shared builds, which are linked here.
    let shared = Shared::get();
    let dir =
      Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("stitch-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("bin")).unwrap();
    let exe = dir.join("bin/stitch");
    std::fs::hard_link(&shared.build, &exe).unwrap();
    let node = Node {
      data: dir.join("data"),
      exe,
      healthy_after: 2,
      grace: 120,
      shared,
    };
    let setup = node.stitch(&["setup", "--name", name, "--local"]);
    assert!(setup.contains(&format!("node {name}")), "{setup}");
    // Apps not served: a test node never takes the fixed port 7177, which
    // a node running on the machine (the user's, a service) holds.
    let mut config = stitch_node::config::Config::load(&node.data).unwrap();
    config.apps = Some(stitch_node::config::AppsSettings {
      port: Some(0),
      ..Default::default()
    });
    config.save(&node.data).unwrap();
    node
  }

  fn stitch(&self, args: &[&str]) -> String {
    // On Linux a binary just copied may be "busy" for a moment: another
    // test's fork can still hold the copy's write descriptor (ETXTBSY).
    let mut tries = 0;
    let out = loop {
      match support::stitch(&self.exe)
        .arg("--data")
        .arg(&self.data)
        .args(args)
        .env_remove("STITCH_SUPERVISED")
        .env_remove("INVOCATION_ID")
        .env("STITCH_HEALTHY_AFTER_SECS", self.healthy_after.to_string())
        .env("STITCH_TRIAL_GRACE_SECS", self.grace.to_string())
        .env("STITCH_START_WAIT_SECS", HANGS.as_secs().to_string())
        .output()
      {
        Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && tries < 100 => {
          tries += 1;
          std::thread::sleep(Duration::from_millis(50));
        }
        other => break other.expect("stitch runs"),
      }
    };
    format!(
      "{}{}",
      String::from_utf8_lossy(&out.stdout),
      String::from_utf8_lossy(&out.stderr)
    )
  }

  fn log(&self) -> String {
    std::fs::read_to_string(self.data.join("node.log")).unwrap_or_default()
  }

  fn state(&self) -> String {
    std::fs::read_to_string(self.data.join("bin/state.json")).unwrap_or_default()
  }

  /// Waits for `f`, however long it takes short of a hang.
  fn until(&self, what: &str, f: impl Fn(&Node) -> bool) {
    let start = Instant::now();
    while !f(self) {
      assert!(
        start.elapsed() < HANGS,
        "{what}: not within {} s\n{}\n{}",
        HANGS.as_secs(),
        self.log(),
        self.state()
      );
      std::thread::sleep(Duration::from_millis(200));
    }
  }

  /// Starts the node (any command does) and waits for its build to be
  /// healthy here.
  fn start_healthy(&self) {
    assert_eq!(
      self.stitch(&["jobs"]).trim(),
      "nothing runs in the background"
    );
    self.until("healthy", |n| {
      n.log().contains("upgrade: build ") && n.log().contains(" healthy")
    });
  }

  /// `start_healthy`, and from then on trials of `grace` seconds past
  /// `healthy_after`, for a build that hangs in one. The healthy build is
  /// started again for it: it is on no trial any more, so however slow its
  /// start is, it does not give up. The second node to serve here.
  fn start_healthy_with_short_trials(&mut self, grace: u64) {
    self.start_healthy();
    self.stop();
    self.grace = grace;
    assert_eq!(
      self.stitch(&["jobs"]).trim(),
      "nothing runs in the background"
    );
    self.until("serving again", |n| n.log().matches("serving").count() == 2);
  }

  fn stop(&self) {
    let said = self.stitch(&["node", "stop"]);
    assert!(!said.contains("error"), "{said}");
    self.until("stopped", |n| {
      n.stitch(&["node", "status"]).contains("no node runs")
    });
  }

  /// Puts `bin` where the node's binary is, as an install does: another
  /// file renamed over it (a link to `bin`, whose bytes are not touched).
  fn install(&self, bin: &Path) {
    let tmp = self.exe.with_extension("new");
    std::fs::hard_link(bin, &tmp).unwrap();
    std::fs::rename(&tmp, &self.exe).unwrap();
    // A rename onto a link to the same file does nothing.
    assert!(!tmp.exists(), "{} was installed already", bin.display());
  }
}

impl Drop for Node {
  fn drop(&mut self) {
    let _ = self.stitch(&["node", "stop"]);
    // A restart's old process may still watch its successor, and write
    // to the data directory: gone for good only once nothing comes back.
    let dir = self.data.parent().unwrap_or(Path::new("/nonexistent"));
    for _ in 0..30 {
      let _ = std::fs::remove_dir_all(dir);
      std::thread::sleep(Duration::from_secs(1));
      if !dir.exists() {
        break;
      }
    }
  }
}

/// Writes at `at` another build of the binary `of`, that runs as it does
/// (its hash differs).
fn variant(of: &Path, at: &Path) {
  std::fs::copy(of, at).unwrap();
  if cfg!(target_os = "macos") {
    // Signed again (ad hoc) under another identifier: other bytes.
    let out = Command::new("codesign")
      .args(["-f", "-s", "-", "-i", "dev.stitch.test.variant"])
      .arg(at)
      .output()
      .unwrap();
    assert!(out.status.success(), "{out:?}");
  } else {
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new().append(true).open(at).unwrap();
    f.write_all(b"\0another build").unwrap();
  }
}

/// A "build" that says it is one and then does `then` (a shell line).
fn script(at: &Path, label: &str, then: &str) {
  std::fs::write(
    at,
    format!(
      "#!/bin/sh\n[ \"$1\" = --version ] && {{ echo 'stitch 0.1.0 ({label})'; exit 0; }}\n{then}\n"
    ),
  )
  .unwrap();
  use std::os::unix::fs::PermissionsExt;
  std::fs::set_permissions(at, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// This test acts as the user on the node's socket, which a process in a
/// sandbox is not (the node serves it what a sandboxed shell does, no
/// more): not run there, said; CI runs it unsandboxed.
fn in_a_sandbox(test: &str) -> bool {
  if !stitch_node::sandbox::confined_here() {
    return false;
  }
  assert!(
    std::env::var_os("CI").is_none(),
    "{test}: sandboxed under CI: it must run unsandboxed there"
  );
  eprintln!(
    "{test}: acts as the user, which a sandboxed process is not: not run (run it unsandboxed)"
  );
  true
}

#[test]
fn a_node_restarts_itself_and_says_its_build() {
  if in_a_sandbox("a_node_restarts_itself_and_says_its_build") {
    return;
  }
  let node = Node::new("restarttest");
  let version = node.stitch(&["--version"]);
  let build = version
    .trim()
    .split_once(" (")
    .unwrap()
    .1
    .trim_end_matches(')');
  assert!(!build.is_empty() && build != "unknown", "{version}");
  assert_eq!(
    node.stitch(&["jobs"]).trim(),
    "nothing runs in the background"
  );
  let status = node.stitch(&["node", "status"]);
  assert!(status.contains(&format!("build: {build}")), "{status}");

  let said = node.stitch(&["node", "restart"]);
  assert!(said.contains("the node restarts now (idle)"), "{said}");
  node.until("the successor started", |n| n.log().contains("): started "));
  node.until("the successor serves", |n| {
    n.log().matches("serving").count() == 2 && n.stitch(&["node", "status"]).contains("build: ")
  });
  // The successor took over: no client was left to start its own.
  assert!(!node.data.join("restarting").exists());

  let said = node.stitch(&["node", "stop", "--when-idle"]);
  assert!(said.contains("the node stops now (idle)"), "{said}");
  node.until("stopped", |n| {
    n.stitch(&["node", "status"]).contains("no node runs")
  });
  // A stop starts nothing again.
  std::thread::sleep(Duration::from_secs(2));
  assert!(node.stitch(&["node", "status"]).contains("no node runs"));
  assert_eq!(node.log().matches("serving").count(), 2, "{}", node.log());
}

/// A build installed that does not run gives way to the healthy one: the
/// old process, watching its successor, installs it back and starts it.
#[test]
fn a_build_that_fails_at_its_start_is_rolled_back() {
  let node = Node::new("rollback");
  node.start_healthy();
  let bad = node.data.parent().unwrap().join("broken");
  script(&bad, "broken", "exit 3");
  node.install(&bad);

  node.until("rolled back", |n| n.log().contains("rolling back to"));
  node.until("the healthy build serves again", |n| {
    n.log().matches("serving").count() == 2 && n.stitch(&["node", "status"]).contains("build: ")
  });
  let version = node.stitch(&["--version"]);
  assert!(!version.contains("broken"), "{version}");
  let state = node.state();
  assert!(state.contains("\"failed\""), "{state}");
  assert!(state.contains("broken-"), "{state}");
}

/// A build that hangs before its node starts (never taking the lock) is
/// stopped at the end of its trial, and the healthy one comes back.
#[test]
fn a_build_that_hangs_at_its_start_is_rolled_back() {
  let mut node = Node::new("hang");
  node.start_healthy_with_short_trials(5);
  let hangs = node.data.parent().unwrap().join("hangs");
  script(&hangs, "hangs", "sleep 600");
  node.install(&hangs);

  node.until("rolled back", |n| {
    n.log().contains("did not start within its trial") && n.log().contains("rolling back to")
  });
  node.until("the healthy build serves again", |n| {
    n.log().matches("serving").count() == 3
  });
  assert!(node.state().contains("hangs-"), "{}", node.state());
}

/// A build on trial stopped because someone asked (`node stop`, a
/// restart) has not failed: it is neither rolled back nor counted.
#[test]
fn a_stop_during_the_trial_is_not_a_failure() {
  let mut node = Node::new("trialstop");
  node.start_healthy();
  node.stop();
  // From now on, a trial long enough to stop the node during it.
  node.healthy_after = 120;
  assert_eq!(
    node.stitch(&["jobs"]).trim(),
    "nothing runs in the background"
  );
  let b = node.shared.variant.clone();
  node.install(&b);
  node.until("the new build serves, on trial", |n| {
    n.log().contains(", on trial)")
  });
  node.stop();
  // Its watcher (the old process) lets it be.
  std::thread::sleep(Duration::from_secs(3));
  assert!(!node.log().contains("rolling back"), "{}", node.log());
  let state = node.state();
  assert!(!state.contains("\"failed\": [\n    \""), "{state}");
  assert!(state.contains("\"attempts\": 0"), "{state}");
  // It starts again as itself, still on trial.
  assert_eq!(
    node.stitch(&["jobs"]).trim(),
    "nothing runs in the background"
  );
  assert_eq!(
    std::fs::read(&node.exe).unwrap(),
    std::fs::read(&b).unwrap(),
    "the build stopped during its trial was replaced"
  );
}

/// A build that hangs inside the node's start, holding the lock (here: its
/// config is a FIFO nobody writes), gives up at the end of its trial (its
/// watchdog runs from before the start), and the healthy one comes back.
#[test]
fn a_build_that_hangs_holding_the_lock_is_rolled_back() {
  let mut node = Node::new("hanglock");
  // Long enough for the new build to take the lock first: past it (and
  // 15 s) its watcher takes it for one that never got that far.
  node.start_healthy_with_short_trials(15);
  let config = node.data.join("config.toml");
  let text = std::fs::read_to_string(&config).unwrap();
  let b = node.shared.variant.clone();
  // From now on, whatever starts blocks reading its config.
  std::fs::remove_file(&config).unwrap();
  let made = Command::new("mkfifo").arg(&config).status().unwrap();
  assert!(made.success());
  node.install(&b);

  // The node finds the build at its second look (2 × `WATCH_SECS`, 20 s),
  // stops once idle (2 s) and starts it; its watchdog gives up after
  // healthy_after + grace and a look at the socket. The line must be in the
  // log before the process exits (`logstamp::flush`: it was lost once).
  node.until("given up", |n| {
    n.log().contains("giving up for the healthy build")
  });
  node.until("rolled back", |n| {
    n.log().contains("restarting (rolled back to")
  });
  // The healthy build is back where the binary is; it hangs on the same
  // config until it is given one.
  assert!(
    std::fs::read(&node.exe).unwrap() != std::fs::read(&b).unwrap(),
    "the new build is still installed\n{}\n{}",
    node.log(),
    node.state()
  );
  std::fs::write(&config, &text).unwrap();
  std::fs::remove_file(&config).unwrap();
  std::fs::write(&config, &text).unwrap();
  node.until("the healthy build serves again", |n| {
    n.log().matches("serving").count() == 3
  });
  let state = node.state();
  assert!(state.contains("\"failed\": [\n    \""), "{state}");
}

/// `node builds --healthy-for` counts the running process's time up, not
/// the build's first health: after a crash and a start again, the trial
/// begins again.
#[test]
#[allow(unsafe_code)]
fn healthy_for_starts_again_after_a_crash() {
  let node = Node::new("healthyfor");
  node.start_healthy();
  let healthy_for = |n: &Node, secs: &str| {
    let out = n.stitch(&["node", "builds", "--healthy-for", secs]);
    !out.contains("not healthy for that long")
  };
  node.until("healthy for 10 s", |n| healthy_for(n, "10"));
  // A crash.
  let pid: i32 = std::fs::read_to_string(node.data.join("node.lock"))
    .unwrap()
    .trim()
    .parse()
    .unwrap();
  // SAFETY: a signal to the test's own node.
  unsafe { libc::kill(pid, libc::SIGKILL) };
  let crashed = Instant::now();
  node.until("gone", |n| {
    n.stitch(&["node", "status"]).contains("no node runs")
  });
  assert!(
    !healthy_for(&node, "0"),
    "{}",
    node.stitch(&["node", "builds"])
  );
  // Started again: the same build, healthy still, but up for less than
  // the trial.
  assert_eq!(
    node.stitch(&["jobs"]).trim(),
    "nothing runs in the background"
  );
  node.until("up", |n| {
    n.stitch(&["node", "builds"]).contains("running: ")
  });
  // The new process is younger than the time since the crash, however
  // slow a loaded machine was to start it; the build's first health is
  // older by the 10 s waited above, or more. So for a time between the
  // two it is not healthy yet, when asked and told before that time came
  // (a command slower than that says nothing: asked again).
  loop {
    let limit = crashed.elapsed().as_secs() + 8;
    let healthy = healthy_for(&node, &limit.to_string());
    if crashed.elapsed() < Duration::from_secs(limit) {
      assert!(!healthy, "{}", node.stitch(&["node", "builds"]));
      break;
    }
    assert!(crashed.elapsed() < HANGS, "`node builds` takes over 8 s");
  }
  node.until("healthy for 3 s again", |n| healthy_for(n, "3"));
}

/// Starts `stitch node` of `node` by hand, as its service would (`args`
/// after `node`), its output appended to `node.log`.
fn start_node_process(node: &Node, args: &[&str]) -> std::process::Child {
  let log = || {
    std::fs::OpenOptions::new()
      .create(true)
      .append(true)
      .open(node.data.join("node.log"))
      .unwrap()
  };
  let mut tries = 0;
  loop {
    match support::stitch(&node.exe)
      .arg("--data")
      .arg(&node.data)
      .arg("node")
      .args(args)
      .env_remove("STITCH_SUPERVISED")
      .env_remove("INVOCATION_ID")
      .env("STITCH_HEALTHY_AFTER_SECS", node.healthy_after.to_string())
      .env("STITCH_TRIAL_GRACE_SECS", node.grace.to_string())
      .stdin(std::process::Stdio::null())
      .stdout(log())
      .stderr(log())
      .spawn()
    {
      Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && tries < 100 => {
        tries += 1;
        std::thread::sleep(Duration::from_millis(50));
      }
      other => break other.expect("stitch runs"),
    }
  }
}

/// Stops the node and waits (a while) for a process started by hand to end.
fn reap(node: &Node, mut child: std::process::Child) {
  node.stitch(&["node", "stop"]);
  let start = Instant::now();
  while child.try_wait().ok().flatten().is_none() && start.elapsed() < HANGS {
    std::thread::sleep(Duration::from_millis(200));
  }
}

/// A node whose binary was replaced by another build before it got the
/// lock (here it waits behind another node, as a service's did behind a
/// client's node: incident 2026-11-02, 9 hours on the old build) finds
/// the build installed by itself and restarts into it once idle.
#[test]
fn a_node_started_before_an_install_restarts_into_it() {
  let node = Node::new("replaced");
  node.start_healthy();
  let running = std::fs::read_to_string(node.data.join("bin/running")).unwrap();
  let first = running.split_whitespace().next().unwrap().to_owned();
  // The next node, waiting for the first to let go of the lock.
  let next = start_node_process(&node, &["--after", &first]);
  std::thread::sleep(Duration::from_secs(1));
  // Another build installed meanwhile.
  let b = node.shared.variant.clone();
  node.install(&b);
  // The first stops; the next serves, on its old build.
  let said = node.stitch(&["node", "stop"]);
  assert!(!said.contains("error"), "{said}");
  node.until("the next node serves", |n| {
    n.log().matches("serving").count() == 2
  });
  node.until("it restarts into the build installed", |n| {
    n.log()
      .contains(" installed is waiting: stopping once idle")
      && n.log().matches("serving").count() == 3
      && n.log().contains(", on trial)")
  });
  reap(&node, next);
}

/// A client that finds no node while the node's service may bring it up
/// waits for the service's node instead of starting one of its own (a
/// node outside the service held the lock and took the notice of a new
/// build meant for the service's: incident 2026-11-02).
#[test]
fn a_client_waits_for_the_service_instead_of_starting_a_node() {
  let node = Node::new("servicewait");
  // A service that cannot be started from here: what starts the node is
  // this test, a few seconds later, as a restarting service would.
  std::fs::write(
    node.data.join("service"),
    format!("systemd\nstitch-absent-test-{}\n", std::process::id()),
  )
  .unwrap();
  let client = {
    let (exe, data) = (node.exe.clone(), node.data.clone());
    std::thread::spawn(move || {
      support::stitch(exe)
        .arg("--data")
        .arg(data)
        .arg("jobs")
        .env_remove("STITCH_SUPERVISED")
        .env_remove("INVOCATION_ID")
        .env("STITCH_SERVICE_WAIT_SECS", HANGS.as_secs().to_string())
        .env("STITCH_START_WAIT_SECS", HANGS.as_secs().to_string())
        .output()
        .unwrap()
    })
  };
  std::thread::sleep(Duration::from_secs(4));
  assert!(
    !node.log().contains("serving"),
    "the client started a node\n{}",
    node.log()
  );
  let service = start_node_process(&node, &[]);
  let out = client.join().unwrap();
  let said = String::from_utf8_lossy(&out.stdout);
  assert!(
    said.contains("nothing runs in the background"),
    "{said}{}\n{}",
    String::from_utf8_lossy(&out.stderr),
    node.log()
  );
  assert_eq!(node.log().matches("serving").count(), 1, "{}", node.log());
  assert!(!node.log().contains("starting a node outside it"));
  reap(&node, service);
}

/// A service that stays down past the window: the client starts a node
/// of its own, and says so in `node.log`.
#[test]
fn a_client_starts_a_node_when_the_service_stays_down() {
  let node = Node::new("servicedown");
  std::fs::write(
    node.data.join("service"),
    format!("systemd\nstitch-absent-test-{}\n", std::process::id()),
  )
  .unwrap();
  let out = support::stitch(&node.exe)
    .arg("--data")
    .arg(&node.data)
    .arg("jobs")
    .env_remove("STITCH_SUPERVISED")
    .env_remove("INVOCATION_ID")
    .env("STITCH_SERVICE_WAIT_SECS", "2")
    .env("STITCH_START_WAIT_SECS", HANGS.as_secs().to_string())
    .output()
    .unwrap();
  let said = String::from_utf8_lossy(&out.stdout);
  assert!(said.contains("nothing runs in the background"), "{said}");
  assert!(
    node
      .log()
      .contains("no node within 2 s: starting a node outside it"),
    "{}",
    node.log()
  );
}

/// A client waits for the node it started as long as that one's process
/// lives, however late it takes its lock (its binary read from a disk that
/// stalls: issue dps4); it said "no node runs" after 10 s.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_waits_for_the_node_it_started() {
  let node = Node::new("slowstart");
  let slow = node.data.parent().unwrap().join("slow");
  std::fs::write(
    &slow,
    format!(
      "#!/bin/sh\nsleep 12\n{}='{}' exec '{}' \"$@\"\n",
      support::NO_AGY.0,
      support::NO_AGY.1,
      node.exe.display()
    ),
  )
  .unwrap();
  use std::os::unix::fs::PermissionsExt;
  std::fs::set_permissions(&slow, std::fs::Permissions::from_mode(0o755)).unwrap();
  let mut tries = 0;
  let mut client = loop {
    match stitch_node::client::Client::connect_or_start(&node.data, &slow).await {
      // Just written: another test's fork may hold it open still.
      Err(e) if e.to_string().contains("Text file busy") && tries < 100 => {
        tries += 1;
        tokio::time::sleep(Duration::from_millis(50)).await;
      }
      other => break other.unwrap_or_else(|e| panic!("{e}\n{}", node.log())),
    }
  };
  let said = client.request(&stitch_node::api::Request::Status).await;
  assert!(
    matches!(said, Ok(stitch_node::api::Reply::Status { .. })),
    "{said:?}"
  );
  assert_eq!(node.log().matches("serving").count(), 1, "{}", node.log());
}
