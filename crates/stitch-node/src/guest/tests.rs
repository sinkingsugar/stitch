//! The Linux guest end to end, as a desktop node runs it: the production
//! host (`chrome::ChromeHost`, headless Chrome's pages, each guest in a
//! browser context of its own), the plugin's files from `just
//! guest-assets` (`STITCH_GUEST_ASSETS`, else `~/.cache/stitch/guest`),
//! and the shell tools driving it as an agent would, with `host:
//! "linux"`: one guest shared by every thread as on the phone (the first
//! two tests), and a desktop's, a guest per thread. Skipped, saying why,
//! without the files or a Chrome with JSPI.

use std::time::Instant;

use serde_json::json;

use super::chrome::ChromeHost;
use super::*;
use crate::tools::{Rules, ShellTools, Shells, ToolRunner};

/// A desktop's options: a guest per thread.
fn desktop() -> GuestOptions {
  GuestOptions {
    per_thread: true,
    ..GuestOptions::default()
  }
}

/// The node's host, when this machine has a Chrome that runs the guest.
fn chrome_host(data: &Path) -> Option<Arc<ChromeHost>> {
  let host = Arc::new(ChromeHost::new(
    data,
    crate::config::BrowserSettings::default(),
    tokio::runtime::Handle::current(),
  ));
  match host.ready() {
    Ok(()) => Some(host),
    Err(e) => {
      eprintln!("no Chrome for the guest here ({e}): skipped");
      None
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
  tools_on(guest, work, Arc::new(Shells::default()))
}

fn tools_on(guest: Arc<Guest>, work: &Path, shells: Arc<Shells>) -> ShellTools {
  ShellTools {
    shells,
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
    guest_switch: None,
    guest_work: Some((work.to_owned(), false)),
    fresh_opened: Default::default(),
    ceiling: Default::default(),
  }
}

async fn call(
  t: &ShellTools,
  thread: &stitch_records::RecordId,
  name: &str,
  mut input: Value,
) -> (bool, String, Duration) {
  // On a desktop the guest is the host `linux`.
  if (name.starts_with("shell_") || name == "job_stop") && input.get("host").is_none() {
    input["host"] = json!("linux");
  }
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
  let Some(host) = chrome_host(data.path()) else {
    return;
  };
  use_assets_dir(Some(dir));
  let guest = Guest::new(data.path(), host.clone(), GuestOptions::default());
  assert!(guest.available());
  let work = tempfile::tempdir().unwrap();
  std::fs::write(work.path().join("from-host.txt"), "written here\n").unwrap();
  let t = tools(guest.clone(), work.path());
  let thread: stitch_records::RecordId = "2026-11-30T100000Z-gamer-gues".parse().unwrap();

  // The tools are offered with the host `linux`, saying what it is, and
  // `fresh`.
  let defs = t.definitions();
  let run = defs.iter().find(|d| d.name == "shell_run").unwrap();
  let host_prop = &run.input_schema["properties"]["host"];
  assert!(
    host_prop["enum"]
      .as_array()
      .unwrap()
      .contains(&json!("linux")),
    "{host_prop}"
  );
  let said = host_prop["description"].as_str().unwrap();
  assert!(
    said.contains("a Linux VM on this device")
      && said.contains("/work")
      && said.contains("apk add"),
    "{said}"
  );
  assert!(run.input_schema["properties"]["fresh"].is_object());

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
    // Where this host does not report it (a firewall), it only goes quiet.
    let (closed_port, told) = wisp::closed_port(ip);
    let refused = if told { "refused" } else { "other timeout" };
    // This device is out of the guest's reach but for these two (no
    // other machine to reach here); a third port of it is refused.
    wisp::EXCEPT.lock().unwrap().extend([
      std::net::SocketAddr::new(ip, port),
      std::net::SocketAddr::new(ip, closed_port),
    ]);
    let script = format!(
      "import socket\ns=socket.socket(socket.AF_INET,socket.SOCK_DGRAM)\ns.settimeout(5)\ns.connect(('{ip}',{port}))\ns.send(b'hi')\nprint(s.recv(100).decode())\nr=socket.socket(socket.AF_INET,socket.SOCK_DGRAM)\nr.settimeout(5)\nr.connect(('{ip}',{closed_port}))\ntry:\n  for _ in range(3):\n    r.send(b'x')\n    r.recv(10)\nexcept ConnectionRefusedError:\n  print('refused')\nexcept TimeoutError:\n  print('other timeout')\n"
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
      ok && out.contains("echo:hi") && out.contains(refused),
      "{out}"
    );
    // This device's own LAN address, on a port not excepted: refused (the
    // guest's stack accepts a connection itself, so what tells is that
    // nothing of the server's comes back).
    let l = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
    let own = l.local_addr().unwrap().port();
    std::thread::spawn(move || {
      if let Ok((mut c, _)) = l.accept() {
        let _ = std::io::Write::write_all(&mut c, b"hello-self\n");
      }
    });
    let (ok, out, _) = call(
      &t,
      &thread,
      "shell_run",
      json!({"command": format!("nc -w 3 {ip} {own} </dev/null; echo done"), "timeout_secs": 30}),
    )
    .await;
    assert!(
      ok && out.contains("done") && !out.contains("hello-self"),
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
  // command boots the guest again, its package still on its disk.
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
    ok && out.contains("/usr/bin/lua5.4") && out.contains("hello"),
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
  assert!(!host.loaded(), "the web view is torn down");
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
  let Some(host) = chrome_host(data.path()) else {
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

/// The proportional memory (PSS) of every Chrome process the guests'
/// hosts launched here (profiles `…/guest/chrome`), in MiB; Linux only.
fn chrome_pss_mib() -> Option<u64> {
  let mut kib = 0u64;
  for e in std::fs::read_dir("/proc").ok()?.flatten() {
    let p = e.path();
    let Ok(cmd) = std::fs::read(p.join("cmdline")) else {
      continue;
    };
    if !String::from_utf8_lossy(&cmd).contains("/guest/chrome") {
      continue;
    }
    let Ok(roll) = std::fs::read_to_string(p.join("smaps_rollup")) else {
      continue;
    };
    kib += roll
      .lines()
      .find_map(|l| l.strip_prefix("Pss:"))
      .and_then(|v| v.trim().trim_end_matches("kB").trim().parse::<u64>().ok())
      .unwrap_or(0);
  }
  Some(kib >> 10)
}

async fn until(what: &str, mut ok: impl FnMut() -> bool) {
  for _ in 0..100 {
    if ok() {
      return;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
  }
  panic!("{what}: not within 10 s");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fresh_session_has_a_guest_of_its_own_gone_with_it() {
  let Some(dir) = assets_dir() else {
    eprintln!("no Linux guest files: run `just guest-assets` first: skipped");
    return;
  };
  let data = tempfile::tempdir().unwrap();
  let Some(host) = chrome_host(data.path()) else {
    return;
  };
  // Its own data directory's assets: this test runs beside the others.
  let here = data
    .path()
    .join("plugins/linux-guest")
    .join(&manifest().version);
  std::fs::create_dir_all(&here).unwrap();
  let found = Assets::in_dir(&dir).unwrap();
  std::os::unix::fs::symlink(&found.sdk, here.join("sdk")).unwrap();
  std::os::unix::fs::symlink(&found.image, here.join("image.erofs")).unwrap();
  std::fs::write(here.join("installed.toml"), "").unwrap();
  let guest = Guest::new(data.path(), host.clone(), desktop());
  let work = tempfile::tempdir().unwrap();
  let shells = Arc::new(Shells::default());
  let t = tools_on(guest.clone(), work.path(), shells.clone());
  let thread: stitch_records::RecordId = "2026-11-30T100000Z-desk-guef".parse().unwrap();

  let before = chrome_pss_mib();
  let (ok, out, shared_boot) = call(
    &t,
    &thread,
    "shell_run",
    json!({"command": "echo shared > /tmp/mark && echo ok"}),
  )
  .await;
  assert!(ok && out.contains("ok"), "{out}");
  let one = chrome_pss_mib();
  // A fresh session: its own guest, the same /work.
  let (ok, out, fresh_boot) = call(
    &t,
    &thread,
    "shell_run",
    json!({"command": "cat /tmp/mark; echo own > /tmp/own; echo here > /work/both; uname -m", "session": "f1", "fresh": true}),
  )
  .await;
  assert!(
    ok && out.contains("No such file") && out.contains("aarch64"),
    "{out}"
  );
  assert_eq!(guest.fresh_count(), 1);
  let two = chrome_pss_mib();
  let (ok, out, _) = call(
    &t,
    &thread,
    "shell_run",
    json!({"command": "cat /tmp/own; cat /work/both"}),
  )
  .await;
  assert!(
    ok && out.contains("No such file") && out.contains("here"),
    "{out}"
  );
  // Fresh only as a session is created.
  let (ok, out, _) = call(
    &t,
    &thread,
    "shell_run",
    json!({"command": "true", "fresh": true}),
  )
  .await;
  assert!(!ok && out.contains("not in a fresh Linux guest"), "{out}");
  // Without the guest's host, `fresh` means nothing.
  let (ok, out, _) = call(
    &t,
    &thread,
    "shell_run",
    json!({"command": "true", "fresh": true, "host": "devbox"}),
  )
  .await;
  assert!(
    !ok && out.contains("`fresh` is for the Linux guest"),
    "{out}"
  );
  // At most three at once.
  for s in ["f2", "f3"] {
    let (ok, out, _) = call(
      &t,
      &thread,
      "shell_run",
      json!({"command": "echo up", "session": s, "fresh": true}),
    )
    .await;
    assert!(ok && out.contains("up"), "{out}");
  }
  let (ok, out, _) = call(
    &t,
    &thread,
    "shell_run",
    json!({"command": "echo up", "session": "f4", "fresh": true}),
  )
  .await;
  assert!(!ok && out.contains("at most 3"), "{out}");
  assert_eq!(guest.fresh_count(), 3);
  // Closed, its guest goes (its page with it), and its /tmp.
  let (ok, out, _) = call(&t, &thread, "shell_close", json!({"session": "f1"})).await;
  assert!(ok, "{out}");
  until("the closed session's guest gone", || {
    guest.fresh_count() == 2
  })
  .await;
  // A turn that ends with its fresh session idle takes it along.
  {
    let turn = tools_on(guest.clone(), work.path(), shells.clone());
    let (ok, out, _) = call(
      &turn,
      &thread,
      "shell_run",
      json!({"command": "echo again; cat /tmp/own", "session": "f1", "fresh": true}),
    )
    .await;
    assert!(
      ok && out.contains("again") && out.contains("No such file"),
      "{out}"
    );
    assert_eq!(guest.fresh_count(), 3);
  }
  until("the ended turn's fresh guest gone", || {
    guest.fresh_count() == 2
  })
  .await;
  for s in ["f2", "f3"] {
    let _ = call(&t, &thread, "shell_close", json!({"session": s})).await;
  }
  until("every fresh guest gone", || guest.fresh_count() == 0).await;
  guest.shutdown("done").await;
  eprintln!(
    "timings: shared guest boot+command {} ms, fresh guest boot+command {} ms; Chrome PSS: {:?} MiB before, {:?} with the shared guest, {:?} with a fresh one too",
    shared_boot.as_millis(),
    fresh_boot.as_millis(),
    before,
    one,
    two
  );
}

/// The plugin "installed" in `data` from `dir`'s files (links): a test's
/// own, beside the others.
fn installed_from(data: &Path, dir: &Path) {
  let here = data.join("plugins/linux-guest").join(&manifest().version);
  std::fs::create_dir_all(&here).unwrap();
  let found = Assets::in_dir(dir).unwrap();
  std::os::unix::fs::symlink(&found.sdk, here.join("sdk")).unwrap();
  std::os::unix::fs::symlink(&found.image, here.join("image.erofs")).unwrap();
  std::fs::write(here.join("installed.toml"), "").unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn each_thread_has_a_guest_of_its_own_and_room_is_made() {
  let Some(dir) = assets_dir() else {
    eprintln!("no Linux guest files: run `just guest-assets` first: skipped");
    return;
  };
  let data = tempfile::tempdir().unwrap();
  let Some(host) = chrome_host(data.path()) else {
    return;
  };
  installed_from(data.path(), &dir);
  let guest = Guest::new(
    data.path(),
    host.clone(),
    GuestOptions {
      max_guests: 2,
      ..desktop()
    },
  );
  let shells = Arc::new(Shells::default());
  let (wa, wb, wc) = (
    tempfile::tempdir().unwrap(),
    tempfile::tempdir().unwrap(),
    tempfile::tempdir().unwrap(),
  );
  std::fs::write(wa.path().join("only-a.txt"), "a\n").unwrap();
  std::fs::write(wb.path().join("only-b.txt"), "b\n").unwrap();
  let ta = tools_on(guest.clone(), wa.path(), shells.clone());
  let tb = tools_on(guest.clone(), wb.path(), shells.clone());
  let tc = tools_on(guest.clone(), wc.path(), shells.clone());
  let a: stitch_records::RecordId = "2026-11-30T100000Z-desk-thra".parse().unwrap();
  let b: stitch_records::RecordId = "2026-11-30T100000Z-desk-thrb".parse().unwrap();
  let c: stitch_records::RecordId = "2026-11-30T100000Z-desk-thrc".parse().unwrap();

  let before = chrome_pss_mib();
  let (ok, out, boot_a) = call(
    &ta,
    &a,
    "shell_run",
    json!({"command": "echo a > /tmp/mark; sudo apk add -q lua5.4 && lua5.4 -v; ls /work; echo mounts=$(ls /run/stitch/mnt | wc -l)", "timeout_secs": 180}),
  )
  .await;
  assert!(
    ok && out.contains("only-a.txt") && out.contains("Lua 5.4") && out.contains("mounts=1"),
    "{out}"
  );
  let one = chrome_pss_mib();
  // Another thread: its own guest, with its folder alone; nothing of the
  // first's /tmp, packages or folder.
  let (ok, out, boot_b) = call(
    &tb,
    &b,
    "shell_run",
    json!({"command": "cat /tmp/mark; command -v lua5.4 || echo no-lua; ls /work; echo mounts=$(ls /run/stitch/mnt | wc -l)"}),
  )
  .await;
  assert!(
    ok && out.contains("No such file") && out.contains("no-lua") && out.contains("only-b.txt"),
    "{out}"
  );
  assert!(
    !out.contains("only-a.txt") && out.contains("mounts=1"),
    "{out}"
  );
  let two = chrome_pss_mib();
  assert_eq!(guest.live().len(), 2);
  // A third thread past the cap (two here): the least recently used idle
  // guest (the first thread's) stops for it.
  let (ok, out, _) = call(&tc, &c, "shell_run", json!({"command": "echo c"})).await;
  assert!(ok && out.contains("c"), "{out}");
  assert_eq!(guest.live().len(), 2);
  let (ok, out, _) = call(
    &ta,
    &a,
    "shell_run",
    json!({"command": "cat /tmp/mark; command -v lua5.4 || echo no-lua"}),
  )
  .await;
  assert!(
    ok && out.contains("make room")
      && out.contains("No such file")
      && out.contains("/usr/bin/lua5.4"),
    "{out}"
  );
  // That made room in turn (the second thread's went); now with a command
  // running in both guests, a third is refused.
  for (t, th) in [(&ta, &a), (&tc, &c)] {
    let (ok, out, _) = call(
      t,
      th,
      "shell_run",
      json!({"command": "sleep 30", "background": true, "session": "busy"}),
    )
    .await;
    assert!(ok, "{out}");
  }
  let (ok, out, _) = call(&tb, &b, "shell_run", json!({"command": "echo b"})).await;
  assert!(!ok && out.contains("are busy"), "{out}");
  for (t, th) in [(&ta, &a), (&tc, &c)] {
    let _ = call(
      t,
      th,
      "job_stop",
      json!({"session": "busy", "signal": "kill"}),
    )
    .await;
  }
  // A thread that became read-only gets its guest again, its folder
  // read-only and nothing writable of it left mounted.
  let mut ra = tools_on(guest.clone(), wa.path(), shells.clone());
  ra.rules = Rules {
    read_only: true,
    ..Rules::default()
  };
  let (ok, out, _) = call(
    &ra,
    &a,
    "shell_run",
    json!({"command": "touch /work/x; echo mounts=$(ls /run/stitch/mnt | wc -l); echo t > /tmp/t && cat /tmp/t"}),
  )
  .await;
  assert!(
    ok && out.contains("Read-only file system") && out.contains("mounts=1\nt"),
    "{out}"
  );
  assert!(!wa.path().join("x").exists());
  for g in guest.children() {
    g.shutdown("done").await;
  }
  eprintln!(
    "timings: thread A's guest boot + apk add {} ms, thread B's guest boot + command {} ms; Chrome PSS: {:?} MiB before, {:?} with one guest, {:?} with two",
    boot_a.as_millis(),
    boot_b.as_millis(),
    before,
    one,
    two
  );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_thread_s_guest_keeps_its_disk_across_reboots_until_a_reset() {
  let Some(dir) = assets_dir() else {
    eprintln!("no Linux guest files: run `just guest-assets` first: skipped");
    return;
  };
  let data = tempfile::tempdir().unwrap();
  let Some(host) = chrome_host(data.path()) else {
    return;
  };
  installed_from(data.path(), &dir);
  let guest = Guest::new(data.path(), host.clone(), desktop());
  let work = tempfile::tempdir().unwrap();
  let t = tools_on(guest.clone(), work.path(), Arc::new(Shells::default()));
  let thread: stitch_records::RecordId = "2026-11-30T100000Z-desk-disk".parse().unwrap();
  let (ok, out, boot) = call(
    &t,
    &thread,
    "shell_run",
    json!({"command": "grep upper= /run/kw-base; df -m / | tail -1"}),
  )
  .await;
  assert!(ok && out.contains("upper=data"), "{out}");
  // A package and a file in ~ (a small package by default, so a slow
  // mirror does not stall the test; STITCH_GUEST_HEAVY=1: build-base and
  // gcc, more than the root's memory could hold).
  let heavy = std::env::var_os("STITCH_GUEST_HEAVY").is_some();
  let (install, check) = if heavy {
    (
      "sudo apk add -q build-base && printf '#include <stdio.h>\\nint main(){puts(\"kept\");}\\n' > /tmp/h.c && gcc -O2 -o ~/kept /tmp/h.c && ~/kept",
      "gcc",
    )
  } else {
    (
      "sudo apk add -q lua5.4 && printf '#!/bin/sh\\necho kept\\n' > ~/kept && chmod +x ~/kept && ~/kept",
      "lua5.4",
    )
  };
  let (ok, out, apk) = call(
    &t,
    &thread,
    "shell_run",
    json!({"command": install, "timeout_secs": if heavy { 900 } else { 180 }}),
  )
  .await;
  if out.contains("still running") {
    eprintln!(
      "`apk add` did not finish in time (a slow mirror?): the disk's persistence not checked"
    );
    for g in guest.children() {
      g.shutdown("done").await;
    }
    return;
  }
  assert!(ok && out.contains("kept"), "{out}");
  // Stopped and booted again: the package and ~ are still there.
  let g = guest.for_thread(thread.as_str()).unwrap();
  g.shutdown("a test stopped it").await;
  let (ok, out, reboot) = call(
    &t,
    &thread,
    "shell_run",
    json!({"command": format!("command -v {check}; ~/kept; df -m / | tail -1")}),
  )
  .await;
  assert!(
    ok && out.contains(&format!("/usr/bin/{check}")) && out.contains("kept"),
    "{out}"
  );
  // Reset: made again, empty, at the next boot.
  let names = guest.reset_disks(Some(thread.as_str())).await;
  assert_eq!(names, vec![format!("t-{thread}")]);
  let (ok, out, after_reset) = call(
    &t,
    &thread,
    "shell_run",
    json!({"command": format!("command -v {check} || echo not-there; ls ~/kept 2>&1; grep upper= /run/kw-base")}),
  )
  .await;
  assert!(
    ok && out.contains("not-there") && out.contains("No such file") && out.contains("upper=data"),
    "{out}"
  );
  assert!(out.contains("disk was reset"), "{out}");
  // A disk broken under it (its file system's superblock zeroed, then the
  // guest killed): found at the next boot, made again, said.
  let (ok, out, _) = call(
    &t,
    &thread,
    "shell_run",
    json!({"command": "dev=$(awk '$2==\"/data\"{print $1}' /proc/mounts); echo dev=$dev; sudo dd if=/dev/zero of=$dev bs=1024 seek=1 count=8 conv=fsync 2>&1 | tail -1"}),
  )
  .await;
  assert!(ok && out.contains("dev=/dev/"), "{out}");
  guest
    .for_thread(thread.as_str())
    .unwrap()
    .died("a test broke its disk");
  let (ok, out, broken) = call(
    &t,
    &thread,
    "shell_run",
    json!({"command": "grep upper= /run/kw-base; echo fine > ~/again && cat ~/again"}),
  )
  .await;
  assert!(
    ok && out.contains("upper=data") && out.contains("fine"),
    "{out}"
  );
  assert!(
    out.contains("could not be used") && out.contains("made again"),
    "{out}"
  );
  eprintln!(
    "a broken disk found and made again: {} ms",
    broken.as_millis()
  );
  for g in guest.children() {
    g.shutdown("done").await;
  }
  eprintln!(
    "timings: boot {} ms, apk add {check} {} ms, reboot + command {} ms, after a reset {} ms",
    boot.as_millis(),
    apk.as_millis(),
    reboot.as_millis(),
    after_reset.as_millis()
  );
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
  let Some(host) = chrome_host(data.path()) else {
    return;
  };
  // Its own data directory's assets: this test runs beside the others.
  installed_from(data.path(), &dir);
  let guest = Guest::new(data.path(), host.clone(), GuestOptions::default());
  let work = tempfile::tempdir().unwrap();
  let t = tools(guest.clone(), work.path());
  let thread: stitch_records::RecordId = "2026-11-30T100000Z-desk-guev".parse().unwrap();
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

  // The next command boots it again, saying why; then the plugin is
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

/// The phone's shared guest: a thread switched to read-only keeps no
/// writable mount of its folder (its writable session's mount goes with
/// it, file system and all), not even for root in the guest.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_thread_made_read_only_keeps_no_writable_mount() {
  let Some(dir) = assets_dir() else {
    eprintln!("no Linux guest files: run `just guest-assets` first: skipped");
    return;
  };
  let data = tempfile::tempdir().unwrap();
  let Some(host) = chrome_host(data.path()) else {
    return;
  };
  installed_from(data.path(), &dir);
  let guest = Guest::new(data.path(), host.clone(), GuestOptions::default());
  let work = tempfile::tempdir().unwrap();
  let shells = Arc::new(Shells::default());
  let t = tools_on(guest.clone(), work.path(), shells.clone());
  let thread: stitch_records::RecordId = "2026-11-30T100000Z-desk-gurw".parse().unwrap();
  let (ok, out, _) = call(
    &t,
    &thread,
    "shell_run",
    json!({"command": "echo w > /work/w && ls /run/stitch/mnt"}),
  )
  .await;
  assert!(ok && out.contains("exit 0"), "{out}");
  assert!(work.path().join("w").exists());
  // Switched to read-only: its next command starts it again, read-only.
  let mut ro = tools_on(guest.clone(), work.path(), shells.clone());
  ro.rules = Rules {
    read_only: true,
    ..Rules::default()
  };
  let (ok, out, _) = call(
    &ro,
    &thread,
    "shell_run",
    json!({"command": "touch /work/x; for m in /run/stitch/mnt/*; do sudo sh -c \"echo y > $m/y\" 2>&1 | tail -1; done; echo mounts=$(ls /run/stitch/mnt | wc -l)"}),
  )
  .await;
  assert!(ok && out.contains("Read-only file system"), "{out}");
  assert!(!work.path().join("x").exists());
  assert!(!work.path().join("y").exists(), "no writable way in: {out}");
  let vm = guest.vm_now().unwrap();
  assert_eq!(vm.mounted(), vec![(work.path().to_owned(), true)]);
  guest.shutdown("done").await;
}

/// A guest stopped (turned off, removed, reset) while it boots is not
/// kept: the boot's result is thrown away, its page closed, and a guest
/// turned off does not boot again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_guest_stopped_while_it_boots_is_not_kept() {
  let Some(dir) = assets_dir() else {
    eprintln!("no Linux guest files: run `just guest-assets` first: skipped");
    return;
  };
  let data = tempfile::tempdir().unwrap();
  let Some(host) = chrome_host(data.path()) else {
    return;
  };
  installed_from(data.path(), &dir);
  let guest = Guest::new(data.path(), host.clone(), GuestOptions::default());
  let work = tempfile::tempdir().unwrap();
  let t = Arc::new(tools(guest.clone(), work.path()));
  let thread: stitch_records::RecordId = "2026-11-30T100000Z-desk-gubt".parse().unwrap();
  let booting = {
    let (t, thread) = (t.clone(), thread.clone());
    tokio::spawn(async move { call(&t, &thread, "shell_run", json!({"command": "echo up"})).await })
  };
  tokio::time::sleep(Duration::from_millis(150)).await;
  guest.enable(false).await;
  let (ok, out, _) = booting.await.unwrap();
  assert!(!ok, "{out}");
  assert!(guest.vm_now().is_none());
  until("its page closed", || !host.loaded()).await;
  // Off: nothing boots.
  let (ok, out, _) = call(&t, &thread, "shell_run", json!({"command": "echo again"})).await;
  assert!(!ok && out.contains("turned off"), "{out}");
  assert!(guest.vm_now().is_none());
  // On again: it boots.
  guest.enable(true).await;
  let (ok, out, _) = call(&t, &thread, "shell_run", json!({"command": "echo back"})).await;
  assert!(ok && out.contains("back"), "{out}");
  guest.shutdown("done").await;
}
