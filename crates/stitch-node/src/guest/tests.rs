//! The Linux guest end to end, where no iPhone is: a `GuestHost` made of
//! headless Chrome's pages (Chrome has JSPI too), the plugin's files from
//! `just guest-assets` (`STITCH_GUEST_ASSETS`, else
//! `~/.cache/stitch/guest`), and the shell tools driving it as an agent
//! would. Skipped, saying why, without the files or a Chrome.

use std::sync::Mutex;
use std::time::Instant;

use serde_json::json;

use super::*;
use crate::tools::{Rules, ShellTools, Shells, ToolRunner};

/// A host made of Chrome's pages: `load` opens one, `unload` closes it.
struct ChromeHost {
  browser: Arc<chromiumoxide::Browser>,
  rt: tokio::runtime::Handle,
  page: Mutex<Option<chromiumoxide::Page>>,
  loads: AtomicU32,
}

impl GuestHost for ChromeHost {
  fn load(&self, url: &str) -> Result<(), String> {
    self.unload();
    let page = self
      .rt
      .block_on(self.browser.new_page(url))
      .map_err(|e| e.to_string())?;
    *self.page.lock().unwrap() = Some(page);
    self.loads.fetch_add(1, Ordering::SeqCst);
    Ok(())
  }

  fn unload(&self) {
    if let Some(p) = self.page.lock().unwrap().take() {
      let rt = self.rt.clone();
      std::thread::spawn(move || {
        let _ = rt.block_on(p.close());
      });
    }
  }
}

fn assets_dir() -> Option<PathBuf> {
  let dir = std::env::var_os("STITCH_GUEST_ASSETS")
    .map(PathBuf::from)
    .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache/stitch/guest")))?;
  Assets::in_dir(&dir).map(|_| dir)
}

fn tools(guest: Arc<Guest>, work: &Path) -> ShellTools {
  ShellTools {
    shells: Arc::new(Shells::default()),
    rules: Rules::default(),
    approver: None,
    cwd: work.to_owned(),
    env: Vec::new(),
    clean_env: false,
    place_env: None,
    kind: stitch_shell::ShellKind::Bash,
    sandbox: None,
    read_only_sandbox: None,
    redact: None,
    ssh: None,
    notes: Default::default(),
    hazard: None,
    guest: Some(guest),
  }
}

async fn call(
  t: &ShellTools,
  thread: &stitch_records::RecordId,
  name: &str,
  input: Value,
) -> (bool, String, Duration) {
  let started = Instant::now();
  let out = t.call(thread, "", name, &input).await;
  let took = started.elapsed();
  eprintln!(
    "{name} {input} ({} ms):\n{}\n",
    took.as_millis(),
    out.output
  );
  (out.ok, out.output, took)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shells_run_in_a_guest_a_lent_web_view_boots() {
  let Some(dir) = assets_dir() else {
    eprintln!(
      "no Linux guest files (STITCH_GUEST_ASSETS, or ~/.cache/stitch/guest): run `just guest-assets` first: skipped"
    );
    return;
  };
  let data = tempfile::tempdir().unwrap();
  let (_web, browser) = match crate::web::test_browser(data.path()).await {
    Ok(b) => b,
    Err(e) => {
      eprintln!("no Chrome here ({e}): skipped");
      return;
    }
  };
  use_assets_dir(Some(dir));
  let host = Arc::new(ChromeHost {
    browser,
    rt: tokio::runtime::Handle::current(),
    page: Mutex::new(None),
    loads: AtomicU32::new(0),
  });
  let guest = Guest::new(data.path(), host.clone(), GuestOptions::default());
  assert!(guest.available());
  let work = tempfile::tempdir().unwrap();
  std::fs::write(work.path().join("from-host.txt"), "written here\n").unwrap();
  let t = tools(guest.clone(), work.path());
  let thread: stitch_records::RecordId = "2026-11-30T100000Z-gamer-gues".parse().unwrap();

  // The tools are offered, saying where they run.
  let defs = t.definitions();
  let run = defs.iter().find(|d| d.name == "shell_run").unwrap();
  assert!(
    run.description.contains("Linux guest"),
    "{}",
    run.description
  );

  // The first command boots the guest.
  let (ok, out, first) = call(
    &t,
    &thread,
    "shell_run",
    json!({"command": "uname -m; pwd; id -un; cat from-host.txt"}),
  )
  .await;
  assert!(ok, "{out}");
  for want in ["aarch64", "/work", "user", "written here"] {
    assert!(out.contains(want), "{want}: {out}");
  }
  // Then a command is a round trip.
  let (ok, out, again) = call(
    &t,
    &thread,
    "shell_run",
    json!({"command": "echo hello > made.txt && mkdir -p d && printf x > d/y && ls"}),
  )
  .await;
  assert!(ok && out.contains("made.txt"), "{out}");
  assert_eq!(
    std::fs::read_to_string(work.path().join("made.txt")).unwrap(),
    "hello\n"
  );
  assert_eq!(
    std::fs::read_to_string(work.path().join("d/y")).unwrap(),
    "x"
  );
  // The session keeps its directory; its exit status is the marker's.
  let (ok, out, _) = call(
    &t,
    &thread,
    "shell_run",
    json!({"command": "cd d && pwd && false"}),
  )
  .await;
  assert!(
    out.contains("/work/d") && out.contains("exit 1"),
    "{ok} {out}"
  );
  // Tools: git, jq, python3 in the folder.
  let (ok, out, tools_took) = call(
    &t,
    &thread,
    "shell_run",
    json!({"command": "cd /work && git init -q && git -c user.name=t -c user.email=t@t commit -q --allow-empty -m m && git log --oneline | wc -l && echo '{\"a\":41}' | jq '.a+1' && python3 -c 'print(6*7)'"}),
  )
  .await;
  assert!(ok && out.contains("42") && out.contains("\n1\n"), "{out}");
  assert!(work.path().join(".git/HEAD").is_file());
  // A program that asks, answered with shell_send.
  let (ok, out, _) = call(
    &t,
    &thread,
    "shell_run",
    json!({"command": "read -p 'name? ' n; echo \"hi $n\"", "idle_secs": 1.5, "timeout_secs": 10}),
  )
  .await;
  assert!(
    ok && out.contains("still running") && out.contains("name?"),
    "{out}"
  );
  let (ok, out, _) = call(&t, &thread, "shell_send", json!({"text": "bob\n"})).await;
  assert!(ok && out.contains("hi bob"), "{out}");
  // A job in the background, and one stopped (a signal to its group).
  let (ok, out, _) = call(
    &t,
    &thread,
    "shell_run",
    json!({"command": "sleep 2; echo job-done", "background": true, "session": "bg"}),
  )
  .await;
  assert!(
    ok && out.contains("Running in the background as job"),
    "{out}"
  );
  let (ok, out, _) = call(
    &t,
    &thread,
    "shell_wait",
    json!({"session": "bg", "pattern": "job-done", "timeout_secs": 30}),
  )
  .await;
  assert!(ok && out.contains("job-done"), "{out}");
  let (ok, out, _) = call(
    &t,
    &thread,
    "shell_run",
    json!({"command": "sleep 300", "background": true, "session": "long"}),
  )
  .await;
  assert!(ok, "{out}");
  let (ok, out, _) = call(
    &t,
    &thread,
    "job_stop",
    json!({"session": "long", "signal": "term", "grace_secs": 2}),
  )
  .await;
  assert!(ok && out.contains("SIGTERM"), "{out}");
  let (ok, out, _) = call(
    &t,
    &thread,
    "shell_run",
    json!({"command": "echo still-here", "session": "long"}),
  )
  .await;
  assert!(ok && out.contains("still-here"), "{out}");
  // The network: a package added with apk, then run.
  let (ok, out, apk) = call(
    &t,
    &thread,
    "shell_run",
    json!({"command": "sudo apk add -q lua5.4 && lua5.4 -e 'print(6*7)'", "timeout_secs": 180}),
  )
  .await;
  assert!(ok && out.contains("42"), "{out}");
  // Names are real addresses (the node's resolver), not the SDK's
  // placeholders; UDP reaches a real DNS server.
  let (ok, out, dns) = call(
    &t,
    &thread,
    "shell_run",
    json!({"command": "cat /etc/resolv.conf; getent hosts dl-cdn.alpinelinux.org; dig +short +time=5 +tries=2 @1.1.1.1 one.one.one.one A", "timeout_secs": 30}),
  )
  .await;
  assert!(ok && out.contains(wisp::RESOLVER), "{out}");
  assert!(
    out.contains("dl-cdn.alpinelinux.org") && !out.contains(" 198.18."),
    "{out}"
  );
  assert!(out.contains("1.1.1.1") || out.contains("1.0.0.1"), "{out}");
  // UDP to a socket of this device's network, and a port that refuses
  // (the guest's own ICMP port unreachable).
  if let Some(ip) = wisp::lan_address() {
    let echo = tokio::net::UdpSocket::bind("0.0.0.0:0").await.unwrap();
    let port = echo.local_addr().unwrap().port();
    tokio::spawn(async move {
      let mut b = [0u8; 1500];
      while let Ok((n, from)) = echo.recv_from(&mut b).await {
        let mut r = b"echo:".to_vec();
        r.extend_from_slice(&b[..n]);
        let _ = echo.send_to(&r, from).await;
      }
    });
    let closed = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
    let closed_port = closed.local_addr().unwrap().port();
    drop(closed);
    let script = format!(
      "import socket\ns=socket.socket(socket.AF_INET,socket.SOCK_DGRAM)\ns.settimeout(5)\ns.connect(('{ip}',{port}))\ns.send(b'hi')\nprint(s.recv(100).decode())\nr=socket.socket(socket.AF_INET,socket.SOCK_DGRAM)\nr.settimeout(5)\nr.connect(('{ip}',{closed_port}))\ntry:\n  for _ in range(3):\n    r.send(b'x')\n    r.recv(10)\nexcept ConnectionRefusedError:\n  print('refused')\nexcept Exception as e:\n  print('other', type(e).__name__)\n"
    );
    std::fs::write(work.path().join("udp.py"), script).unwrap();
    let (ok, out, _) = call(
      &t,
      &thread,
      "shell_run",
      json!({"command": "python3 /work/udp.py", "timeout_secs": 30}),
    )
    .await;
    assert!(
      ok && out.contains("echo:hi") && out.contains("refused"),
      "{out}"
    );
  } else {
    eprintln!("no non-loopback address here: UDP to this device's network not checked");
  }
  // A full-screen program's screen.
  let (ok, out, _) = call(
    &t,
    &thread,
    "shell_run",
    json!({"command": "less /etc/os-release", "session": "fs", "idle_secs": 1.5}),
  )
  .await;
  assert!(ok && out.contains("still running"), "{out}");
  let (ok, out, _) = call(&t, &thread, "shell_view", json!({"session": "fs"})).await;
  assert!(ok && out.contains("Alpine"), "{out}");
  let _ = call(
    &t,
    &thread,
    "shell_send",
    json!({"session": "fs", "text": "q"}),
  )
  .await;

  // The web content process dies: sessions end, saying so; the next
  // command boots a fresh guest, its packages gone.
  let loads = host.loads.load(Ordering::SeqCst);
  guest.died("a test ended it");
  let (ok, out, reboot) = call(
    &t,
    &thread,
    "shell_run",
    json!({"command": "command -v lua5.4 || echo no-lua; cat made.txt"}),
  )
  .await;
  assert!(
    ok && out.contains("no-lua") && out.contains("hello"),
    "{out}"
  );
  assert!(
    out.contains("Before this: the Linux guest's web view ended"),
    "{out}"
  );
  assert_eq!(host.loads.load(Ordering::SeqCst), loads + 1);

  // Removed (or stopped): its sessions end, said.
  guest.shutdown("the Linux shell plugin was removed").await;
  let (ok, out, _) = call(&t, &thread, "shell_send", json!({"text": "echo x\n"})).await;
  assert!(!ok && out.contains("ended"), "{out}");
  assert!(
    host.page.lock().unwrap().is_none(),
    "the web view is torn down"
  );
  eprintln!(
    "timings: first command (boot) {} ms, a command {} ms, git+jq+python3 {} ms, apk add {} ms, getent+dig {} ms, after a death {} ms",
    first.as_millis(),
    again.as_millis(),
    tools_took.as_millis(),
    apk.as_millis(),
    dns.as_millis(),
    reboot.as_millis()
  );
  use_assets_dir(None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_idle_guest_stops_and_a_read_only_thread_writes_nothing() {
  let Some(dir) = assets_dir() else {
    eprintln!("no Linux guest files: run `just guest-assets` first: skipped");
    return;
  };
  let data = tempfile::tempdir().unwrap();
  let Ok((_web, browser)) = crate::web::test_browser(data.path()).await else {
    eprintln!("no Chrome here: skipped");
    return;
  };
  // Its own data directory's assets: this test runs beside the other.
  let assets_here = data
    .path()
    .join("plugins/linux-guest")
    .join(&manifest().version);
  std::fs::create_dir_all(&assets_here).unwrap();
  let found = Assets::in_dir(&dir).unwrap();
  std::os::unix::fs::symlink(&found.sdk, assets_here.join("sdk")).unwrap();
  std::os::unix::fs::symlink(&found.image, assets_here.join("image.erofs")).unwrap();
  std::fs::write(assets_here.join("installed.toml"), "").unwrap();
  let host = Arc::new(ChromeHost {
    browser,
    rt: tokio::runtime::Handle::current(),
    page: Mutex::new(None),
    loads: AtomicU32::new(0),
  });
  let guest = Guest::new(
    data.path(),
    host.clone(),
    GuestOptions {
      idle: Duration::from_secs(3),
      ..GuestOptions::default()
    },
  );
  if ASSETS.read().unwrap().is_none() {
    assert!(guest.available(), "installed: available");
  }
  let work = tempfile::tempdir().unwrap();
  let mut t = tools(guest.clone(), work.path());
  t.rules = Rules {
    read_only: true,
    ..Rules::default()
  };
  let thread: stitch_records::RecordId = "2026-11-30T100000Z-gamer-gueu".parse().unwrap();
  let (ok, out, _) = call(
    &t,
    &thread,
    "shell_run",
    json!({"command": "touch /work/x; echo made > /tmp/t && cat /tmp/t"}),
  )
  .await;
  assert!(
    ok && out.contains("Read-only file system") && out.contains("made"),
    "{out}"
  );
  assert!(!work.path().join("x").exists());
  // A command that runs keeps it up past its idle time.
  let (ok, out, _) = call(
    &t,
    &thread,
    "shell_run",
    json!({"command": "sleep 6; echo slept", "timeout_secs": 20}),
  )
  .await;
  assert!(ok && out.contains("slept"), "{out}");
  assert!(guest.vm_now().is_some());
  // Idle, it stops; the session ends saying why.
  tokio::time::sleep(Duration::from_secs(6)).await;
  assert!(guest.vm_now().is_none(), "stopped when idle");
  let (ok, out, _) = call(&t, &thread, "shell_run", json!({"command": "echo back"})).await;
  assert!(ok && out.contains("back") && out.contains("idle"), "{out}");
  guest.shutdown("done").await;
}

/// Issue 86sm (2026-11-30): a command running when the plugin was removed
/// came back with a bare "the session has ended", and every command after
/// pointed at SSH hosts only, so the phone's thread blamed memory. Now a
/// session ended under a command says why (its web view gone, the plugin
/// removed), and a device without the plugin says where to get it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_session_ended_under_a_command_says_why() {
  let Some(dir) = assets_dir() else {
    eprintln!("no Linux guest files: run `just guest-assets` first: skipped");
    return;
  };
  let data = tempfile::tempdir().unwrap();
  let Ok((_web, browser)) = crate::web::test_browser(data.path()).await else {
    eprintln!("no Chrome here: skipped");
    return;
  };
  // Its own data directory's assets: this test runs beside the others.
  let assets_here = data
    .path()
    .join("plugins/linux-guest")
    .join(&manifest().version);
  std::fs::create_dir_all(&assets_here).unwrap();
  let found = Assets::in_dir(&dir).unwrap();
  std::os::unix::fs::symlink(&found.sdk, assets_here.join("sdk")).unwrap();
  std::os::unix::fs::symlink(&found.image, assets_here.join("image.erofs")).unwrap();
  std::fs::write(assets_here.join("installed.toml"), "").unwrap();
  let host = Arc::new(ChromeHost {
    browser,
    rt: tokio::runtime::Handle::current(),
    page: Mutex::new(None),
    loads: AtomicU32::new(0),
  });
  let guest = Guest::new(data.path(), host.clone(), GuestOptions::default());
  let work = tempfile::tempdir().unwrap();
  let t = tools(guest.clone(), work.path());
  let thread: stitch_records::RecordId = "2026-11-30T100000Z-gamer-guev".parse().unwrap();
  let (ok, out, _) = call(&t, &thread, "shell_run", json!({"command": "echo up"})).await;
  assert!(ok && out.contains("up"), "{out}");

  // Its web content process dies mid-command.
  let long = json!({"command": "sleep 20; echo never", "timeout_secs": 40});
  let ((ok, out, _), ()) = tokio::join!(call(&t, &thread, "shell_run", long.clone()), async {
    tokio::time::sleep(Duration::from_secs(2)).await;
    guest.died("killed by the test");
  });
  assert!(!ok, "{out}");
  assert!(
    out.contains("the session has ended: the Linux guest's web view ended (killed by the test)"),
    "{out}"
  );

  // The next command boots a fresh one, saying why; then the plugin is
  // removed mid-command.
  let (ok, out, _) = call(&t, &thread, "shell_run", json!({"command": "echo again"})).await;
  assert!(
    ok && out.contains("again") && out.contains("killed by the test"),
    "{out}"
  );
  let ((ok, out, _), ()) = tokio::join!(call(&t, &thread, "shell_run", long), async {
    tokio::time::sleep(Duration::from_secs(2)).await;
    guest.shutdown(REMOVED).await;
    plugin::uninstall(data.path()).unwrap();
  });
  assert!(!ok, "{out}");
  assert!(
    out.contains("the session has ended: the Linux machine was removed from this device"),
    "{out}"
  );

  // Without it, nothing is offered in the guest (where programs run, the
  // tools go back to this machine's shell; on a phone a command without
  // `host` says where the Linux machine comes from:
  // `tools::tests::no_local_shell_says_where_the_linux_machine_comes_from`).
  if ASSETS.read().unwrap().is_none() {
    assert!(!guest.available());
  }
}
