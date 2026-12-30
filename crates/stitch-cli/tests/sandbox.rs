//! Sandboxed shells (`stitch_shell::Sandbox`): they write only where
//! they may, and signal only what they started; the session works as
//! any other.

#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::path::{Path, PathBuf};
use std::time::Duration;

use stitch_shell::{Config, Sandbox, Session, Status, Wait};

#[path = "../../stitch-shell/tests/common/mod.rs"]
mod common;
use common::without_setpgid;

fn helper() -> PathBuf {
  env!("CARGO_BIN_EXE_stitch-shell-helper").into()
}

fn wait() -> Wait {
  Wait::prompt(Duration::from_secs(10))
}

/// A sandboxed session in `cwd`, writing in `sandbox`; none where this
/// machine cannot sandbox (a kernel without Landlock), said.
async fn sandboxed(cwd: &Path, sandbox: Sandbox) -> Option<Session> {
  if let Err(why) = Sandbox::available(Some(&helper())) {
    eprintln!("not sandboxed here: {why}");
    return None;
  }
  // With paths unreadable or masked, everything else is granted by listing `/` down;
  // inside another sandbox that cannot list `/` (a fixer's), no program
  // starts. Try one the way such a shell starts.
  if cfg!(target_os = "linux") && !(sandbox.unreadable.is_empty() && sandbox.masked.is_empty()) {
    let tried = std::process::Command::new(helper())
      .arg("--sandbox")
      .arg(format!("--write={}", cwd.display()))
      .arg(format!(
        "--unreadable={}",
        cwd.join("not-there-gfau").display()
      ))
      .args(["--", "/bin/sh", "sh", "-c", "exit 0"])
      .output()
      .unwrap();
    if !tried.status.success() {
      eprintln!(
        "not sandboxed here: unreadable paths cannot be set inside a sandbox that hides `/` ({})",
        String::from_utf8_lossy(&tried.stderr).trim()
      );
      return None;
    }
  }
  let mut cfg = Config::new(cwd);
  cfg.helper = Some(helper());
  cfg.sandbox = Some(sandbox);
  let s = Session::spawn(cfg).await.unwrap();
  assert!(s.sandboxed());
  Some(s)
}

async fn run(s: &Session, line: &str) -> String {
  let o = s.run(line, wait()).await.unwrap();
  assert!(matches!(o.status, Status::AtPrompt { .. }), "{o:?}");
  without_setpgid(&o.output)
}

#[tokio::test(flavor = "multi_thread")]
async fn writes_go_only_where_the_sandbox_allows() {
  let root = tempfile::tempdir().unwrap();
  let inside = root.path().join("project");
  let outside = root.path().join("elsewhere");
  std::fs::create_dir_all(&inside).unwrap();
  std::fs::create_dir_all(&outside).unwrap();
  let Some(s) = sandboxed(
    &inside,
    Sandbox {
      writable: vec![inside.clone()],
      ..Sandbox::default()
    },
  )
  .await
  else {
    return;
  };
  assert_eq!(
    run(&s, "echo a > in.txt && mkdir -p d/e && echo ok; cat in.txt").await,
    "ok\na"
  );
  let out = run(
    &s,
    &format!(
      "echo b > '{0}/out.txt' || echo denied; mkdir '{0}/d' 2>/dev/null || echo denied; \
       rm -rf '{0}' 2>/dev/null; [ -d '{0}' ] && echo still-there",
      outside.display()
    ),
  )
  .await;
  // Seatbelt says EPERM, Landlock EACCES.
  assert!(
    out.contains("Operation not permitted") || out.contains("Permission denied"),
    "{out}"
  );
  assert!(out.ends_with("denied\ndenied\nstill-there"), "{out}");
  assert!(!outside.join("out.txt").exists());
  // The terminal and /dev/null still take writes; reads go anywhere.
  assert_eq!(
    run(
      &s,
      &format!(
        "echo x >/dev/null; ls '{}' | wc -l | tr -d ' '; tty >/dev/null && echo tty",
        outside.display()
      )
    )
    .await,
    "0\ntty"
  );
  s.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn only_its_own_processes_are_signalled() {
  if !Sandbox::confines_signals() {
    eprintln!("this kernel does not confine signals");
    return;
  }
  let root = tempfile::tempdir().unwrap();
  let Some(s) = sandboxed(
    root.path(),
    Sandbox {
      writable: vec![root.path().to_owned()],
      ..Sandbox::default()
    },
  )
  .await
  else {
    return;
  };
  let mut other = std::process::Command::new("sleep")
    .arg("30")
    .spawn()
    .unwrap();
  let out = run(
    &s,
    &format!(
      "kill {} 2>/dev/null || echo denied; sleep 30 & kill $! && echo own",
      other.id()
    ),
  )
  .await;
  assert!(out.starts_with("denied\n") && out.contains("own"), "{out}");
  assert!(other.try_wait().unwrap().is_none(), "it still runs");
  other.kill().unwrap();
  let _ = other.wait();
  s.close().await;
}

/// macOS: Swift's tools are reached through the session's shims, which
/// run the real ones (never themselves) with their own sandboxes off.
#[cfg(target_os = "macos")]
#[tokio::test(flavor = "multi_thread")]
async fn xcodebuild_goes_through_its_shim_and_runs() {
  if std::process::Command::new("xcodebuild")
    .arg("-version")
    .output()
    .map_or(true, |o| !o.status.success())
  {
    eprintln!("no Xcode here");
    return;
  }
  let root = tempfile::tempdir().unwrap();
  let Some(s) = sandboxed(
    root.path(),
    Sandbox {
      writable: vec![root.path().to_owned()],
      ..Sandbox::default()
    },
  )
  .await
  else {
    return;
  };
  let out = run(
    &s,
    "type -p xcodebuild; xcodebuild -version | head -1; [ -n \"$XCODE_XCCONFIG_FILE\" ] && echo xcconfig",
  )
  .await;
  let lines: Vec<&str> = out.lines().collect();
  assert!(
    lines[0].ends_with("/bin/xcodebuild") && !lines[0].starts_with("/usr/"),
    "{out}"
  );
  assert!(lines[1].starts_with("Xcode "), "{out}");
  assert_eq!(lines[2], "xcconfig", "{out}");
  s.close().await;
}

/// macOS: worktrees named after the checkout (`<checkout>-<name>`), made
/// after the shell started, are writable; other siblings are not.
#[cfg(target_os = "macos")]
#[tokio::test(flavor = "multi_thread")]
async fn worktrees_made_later_are_writable() {
  let root = tempfile::tempdir().unwrap();
  let checkout = root.path().join("proj");
  std::fs::create_dir_all(&checkout).unwrap();
  let Some(s) = sandboxed(
    &checkout,
    Sandbox {
      writable: vec![checkout.clone()],
      siblings: vec![checkout.clone()],
      ..Sandbox::default()
    },
  )
  .await
  else {
    return;
  };
  let out = run(
    &s,
    "mkdir ../proj-feature && echo a > ../proj-feature/x && echo made; \
     mkdir ../projx 2>/dev/null || echo denied; mkdir ../other 2>/dev/null || echo denied",
  )
  .await;
  assert_eq!(out, "made\ndenied\ndenied");
  s.close().await;
}

/// A read-only thread's shells (design §2.2) write only temporary
/// directories: not its place, nor a worktree beside it, nor the node's
/// data. Its place is outside temporary directories here (the target
/// directory), as a checkout is.
#[tokio::test(flavor = "multi_thread")]
async fn a_read_only_threads_shells_write_only_temporary_directories() {
  let root = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
  let root = root.path().canonicalize().unwrap();
  let (place, wt, data) = (root.join("proj"), root.join("proj-wt"), root.join("data"));
  for d in [place.join(".git"), wt.clone(), data.join("home")] {
    std::fs::create_dir_all(d).unwrap();
  }
  let writable = stitch_node::sandbox::sandbox(Some(&place), &place, &data, &[], &[], false);
  assert!(writable.writable.contains(&place));
  let sandbox = stitch_node::sandbox::sandbox(Some(&place), &place, &data, &[], &[], true);
  let Some(s) = sandboxed(&place, sandbox).await else {
    return;
  };
  let tmp = std::env::temp_dir().join(format!("stitch-read-only-{}", std::process::id()));
  let out = run(
    &s,
    &format!(
      "touch x 2>/dev/null || echo place-denied; touch '{}/x' 2>/dev/null || echo wt-denied; \
       touch '{}/home/x' 2>/dev/null || echo data-denied; touch '{}' && echo tmp-ok; \
       touch /tmp/stitch-read-only-$$ && rm /tmp/stitch-read-only-$$ && echo slash-tmp-ok",
      wt.display(),
      data.display(),
      tmp.display()
    ),
  )
  .await;
  assert_eq!(
    out, "place-denied\nwt-denied\ndata-denied\ntmp-ok\nslash-tmp-ok",
    "{out}"
  );
  assert!(!place.join("x").exists() && !wt.join("x").exists());
  assert!(tmp.exists());
  let _ = std::fs::remove_file(&tmp);
  s.close().await;
}

/// A fixer's sandbox (docs/self-improve.md §5) reads none of its
/// `unreadable` paths, however named (a link to one, `cat`, a script),
/// and everything else as before; it still writes where it may. Linux
/// lists no directory holding one of them (Landlock has no exception to
/// a rule); macOS does.
#[tokio::test(flavor = "multi_thread")]
async fn unreadable_paths_are_not_read() {
  let root = tempfile::tempdir().unwrap();
  let root = root.path().canonicalize().unwrap();
  let (home, work) = (root.join("home"), root.join("work"));
  for d in [
    home.join(".ssh"),
    home.join(".config/gh"),
    home.join(".config/x"),
    work.clone(),
  ] {
    std::fs::create_dir_all(d).unwrap();
  }
  std::fs::write(home.join(".ssh/id_ed25519"), "KEY-SECRET").unwrap();
  std::fs::write(home.join(".config/gh/hosts.yml"), "TOKEN-SECRET").unwrap();
  std::fs::write(home.join(".config/x/settings"), "readable").unwrap();
  std::fs::write(home.join(".bashrc"), "readable too").unwrap();
  std::os::unix::fs::symlink(home.join(".ssh"), work.join("keys")).unwrap();
  let Some(s) = sandboxed(
    &work,
    Sandbox {
      writable: vec![work.clone()],
      unreadable: vec![home.join(".ssh"), home.join(".config/gh")],
      ..Sandbox::default()
    },
  )
  .await
  else {
    return;
  };
  let h = home.display();
  let out = run(
    &s,
    &format!(
      "cat '{h}/.ssh/id_ed25519' 2>/dev/null || echo key-denied; \
       cat keys/id_ed25519 2>/dev/null || echo link-denied; \
       echo 'cat \"$1\"' > r.sh && bash r.sh '{h}/.config/gh/hosts.yml' 2>/dev/null || echo script-denied; \
       python3 -c 'print(open(\"{h}/.config/gh/hosts.yml\").read())' 2>/dev/null || echo python-denied; \
       ls '{h}/.ssh' 2>/dev/null || echo list-denied; \
       cat '{h}/.config/x/settings'; echo; cat '{h}/.bashrc'; echo; \
       echo w > written && cat written; cat /etc/hostname >/dev/null && echo etc-ok"
    ),
  )
  .await;
  assert!(!out.contains("SECRET"), "{out}");
  assert!(
    out.starts_with(
      "key-denied\nlink-denied\nscript-denied\npython-denied\nlist-denied\nreadable\nreadable too\nw\n"
    ),
    "{out}"
  );
  assert!(
    out.ends_with("etc-ok") || !Path::new("/etc/hostname").exists(),
    "{out}"
  );
  eprintln!("unreadable paths: the sandbox ran");
  s.close().await;
}

/// A data directory as a node keeps it, in `data`: its secrets (each
/// holding `SECRET`), and what a thread's commands use.
fn a_nodes_data(data: &Path) -> Vec<PathBuf> {
  for d in [
    "identity",
    "vault",
    "vault-v4",
    "vault.off-1",
    "home",
    "blobs",
  ] {
    std::fs::create_dir_all(data.join(d)).unwrap();
  }
  let secrets: Vec<PathBuf> = [
    "identity/bundle.key",
    "node.key",
    "credentials.toml",
    "secrets.toml",
    "oauth-anthropic.json",
    "oauth-other.json",
    "apps.token",
    "vault/device.key",
    "vault-v4/device.key",
    "vault.off-1/device.key",
  ]
  .iter()
  .map(|f| data.join(f))
  .collect();
  for f in &secrets {
    std::fs::write(f, "KEY-SECRET").unwrap();
  }
  std::fs::write(data.join("config.toml"), "node_name = \"x\"\n").unwrap();
  std::fs::write(data.join("home/record"), "a record").unwrap();
  secrets
}

/// Whose sandbox `the_nodes_own_secrets` tries.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Whose {
  Writable,
  ReadOnly,
  /// As `fixer::confine_sandbox` makes it: the user's credentials
  /// unreadable, the node's secrets masked, nothing of the data directory
  /// written.
  Fixer,
}

/// Masking (design §2.3): on macOS every thread's sandbox, writable and
/// read-only, and on both systems a fixer's, read none of the node's own
/// secrets in its data directory: those there when the shell starts, those
/// made later and those written anew (a temporary file renamed over the
/// old one, as the node writes them). An ordinary thread's on Linux is as
/// it was: it reads them, and goes on reading what is saved while it runs
/// (the configuration). The rest works in all of them: the configuration
/// and the records read, the socket connected to, the records written (by
/// a writable thread), git and the network.
#[tokio::test(flavor = "multi_thread")]
async fn the_nodes_own_secrets() {
  for whose in [Whose::Writable, Whose::ReadOnly, Whose::Fixer] {
    let root = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let root = root.path().canonicalize().unwrap();
    let (home, work) = (root.join("home"), root.join("work"));
    let data = home.join(".stitch");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::create_dir_all(home.join(".ssh")).unwrap();
    let secrets = a_nodes_data(&data);
    std::fs::write(home.join(".gitconfig"), "[user]\n").unwrap();
    std::os::unix::fs::symlink(&data, work.join("link")).unwrap();
    // The node's socket, and a server on the network.
    let socket = std::os::unix::net::UnixListener::bind(data.join("node.sock")).unwrap();
    let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = server.local_addr().unwrap().port();

    let fixer = whose == Whose::Fixer;
    let mut sandbox = stitch_node::sandbox::sandbox(
      Some(&work),
      &work,
      &data,
      &[],
      &[],
      whose == Whose::ReadOnly,
    );
    assert!(sandbox.unreadable.is_empty());
    if fixer {
      sandbox.writable.retain(|p| !p.starts_with(&data));
      sandbox.unreadable = vec![home.join(".ssh")];
      sandbox.masked = stitch_node::sandbox::masked(&data);
      sandbox.masked_like = stitch_node::sandbox::masked_like(&data);
    }
    // Which sandboxes are masked.
    let masked = !sandbox.masked.is_empty();
    assert_eq!(masked, fixer || cfg!(target_os = "macos"), "{whose:?}");
    if masked {
      for secret in &secrets {
        assert!(
          sandbox.masked.iter().any(|m| secret.starts_with(m)),
          "{} in {:?}",
          secret.display(),
          sandbox.masked
        );
      }
    }
    let Some(s) = sandboxed(&work, sandbox).await else {
      return;
    };
    let (h, d) = (home.display(), data.display());

    // Masked: no secret is read, by its path or through a link. Not
    // masked: read, as before.
    let mut line = String::new();
    for secret in &secrets {
      line.push_str(&format!("cat '{}' 2>/dev/null; ", secret.display()));
    }
    line.push_str(
      "cat link/node.key 2>/dev/null; cat link/identity/bundle.key 2>/dev/null; \
       python3 -c 'print(open(\"link/credentials.toml\").read())' 2>/dev/null; \
       echo; echo checked",
    );
    let out = run(&s, &line).await;
    if masked {
      assert_eq!(out.trim(), "checked", "{whose:?}");
    } else {
      assert_eq!(
        out.matches("KEY-SECRET").count(),
        secrets.len() + 3,
        "{whose:?}: {out}"
      );
    }

    // The rest works. (Linux lists no directory above a hidden path: a
    // fixer's price.)
    if !(fixer && cfg!(target_os = "linux")) {
      let out = run(
        &s,
        &format!(
          "ls -a '{h}' | grep -cx -e .stitch -e .gitconfig; \
           ls '{d}' | grep -cx -e home -e config.toml"
        ),
      )
      .await;
      assert_eq!(out, "2\n2", "{whose:?}");
    }
    let out = run(
      &s,
      &format!(
        "cat '{d}/config.toml'; cat '{d}/home/record'; echo; cat '{h}/.gitconfig'; \
         python3 -c 'import socket; s = socket.socket(socket.AF_UNIX); \
         s.connect(\"{d}/node.sock\"); print(\"socket\")'; \
         (exec 3<>/dev/tcp/127.0.0.1/{port}) && echo network"
      ),
    )
    .await;
    assert_eq!(
      out, "node_name = \"x\"\na record\n[user]\nsocket\nnetwork",
      "{whose:?}"
    );
    drop((socket.accept().unwrap(), server.accept().unwrap()));
    let out = run(
      &s,
      &format!(
        "touch '{d}/home/new' 2>/dev/null && echo records-written; \
         g=$(mktemp -d) && cd $g && git init -q && echo a > a && git add a && \
         git -c user.name=t -c user.email=t@t commit -qm a && echo committed; cd - >/dev/null"
      ),
    )
    .await;
    let expected = if whose == Whose::Writable {
      "records-written\ncommitted"
    } else {
      "committed"
    };
    assert_eq!(out, expected, "{whose:?}");

    // Made while the session runs: a key made on first use, a sign-in, and
    // the credentials written anew as the node writes them.
    std::fs::write(data.join("share.key"), "KEY-SECRET").unwrap();
    std::fs::write(data.join("oauth-openai.json"), "KEY-SECRET").unwrap();
    std::fs::write(data.join("credentials.toml.tmp"), "KEY-SECRET").unwrap();
    // Under names not known when the shell started: a sign-in of a
    // service this build does not know, a vault set aside.
    // (And under another letter case, which is the same file where the
    // file system has none: macOS.)
    std::fs::write(data.join("oauth-later.json"), "KEY-SECRET").unwrap();
    std::fs::create_dir_all(data.join("vault.off-1800000000")).unwrap();
    std::fs::write(data.join("vault.off-1800000000/device.key"), "KEY-SECRET").unwrap();
    let out = run(
      &s,
      &format!(
        "cat '{d}/share.key' '{d}/oauth-openai.json' '{d}/credentials.toml.tmp' \
         '{d}/oauth-later.json' '{d}/vault.off-1800000000/device.key' \
         '{d}/SHARE.KEY' '{d}/Oauth-Later.JSON' 2>/dev/null; \
         echo; echo checked"
      ),
    )
    .await;
    assert_eq!(out.trim() == "checked", masked, "{whose:?}: {out}");
    std::fs::rename(
      data.join("credentials.toml.tmp"),
      data.join("credentials.toml"),
    )
    .unwrap();
    let out = run(
      &s,
      &format!("cat '{d}/credentials.toml' link/credentials.toml 2>/dev/null; echo; echo checked"),
    )
    .await;
    assert_eq!(out.trim() == "checked", masked, "{whose:?}: {out}");

    // The configuration saved while the session runs (a temporary file
    // renamed over it) is read after: an ordinary thread's session keeps
    // working. Not by a fixer's on Linux, Landlock's price (it grants what
    // was there entry by entry), which is why only a fixer's is masked
    // there.
    std::fs::write(data.join("config.toml.tmp"), "node_name = \"y\"\n").unwrap();
    std::fs::rename(data.join("config.toml.tmp"), data.join("config.toml")).unwrap();
    let out = run(
      &s,
      &format!("cat '{d}/config.toml' 2>/dev/null || echo not-read"),
    )
    .await;
    if fixer && cfg!(target_os = "linux") {
      assert_eq!(out, "not-read", "{whose:?}");
    } else {
      assert_eq!(out, "node_name = \"y\"", "{whose:?}");
    }
    s.close().await;
  }
}

/// A sandbox that writes a directory holding the data directory (a place
/// that is the home directory, `[shell] writable`) still reads no masked
/// path: not moved or linked to where it reads, nor by moving a directory
/// above it.
#[tokio::test(flavor = "multi_thread")]
async fn a_masked_path_is_not_read_under_another_name() {
  let root = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
  let root = root.path().canonicalize().unwrap();
  let home = root.join("home");
  let data = home.join(".stitch");
  std::fs::create_dir_all(home.join("work")).unwrap();
  a_nodes_data(&data);
  let Some(s) = sandboxed(
    &home,
    Sandbox {
      writable: vec![home.clone()],
      masked: stitch_node::sandbox::masked(&data),
      ..Sandbox::default()
    },
  )
  .await
  else {
    return;
  };
  let out = run(
    &s,
    "mv .stitch/node.key moved 2>/dev/null; cat moved 2>/dev/null; \
     ln .stitch/node.key linked 2>/dev/null; cat linked 2>/dev/null; \
     mv .stitch/identity dir 2>/dev/null; cat dir/bundle.key 2>/dev/null; \
     mv .stitch elsewhere 2>/dev/null; cat elsewhere/node.key elsewhere/identity/bundle.key 2>/dev/null; \
     echo w > work/written && cat work/written",
  )
  .await;
  // Written and read in a directory that was there (on Linux a new entry
  // of the directory holding the data directory is not read: the price).
  assert_eq!(out, "w");
  s.close().await;
}

/// From a masked session, the commands that show the node's identity and
/// peers ask the running node (`Request::Trust`) rather than read its
/// keys: `stitch id`, `stitch identity` and `stitch peer ls` answer as
/// they do outside, and the keys stay unread. `stitch mcp` has the node
/// check its servers (`Request::McpCheck`). `stitch vault` and `stitch
/// proxy`, which work with keys and are the user's, say so instead of
/// failing on a file.
#[tokio::test(flavor = "multi_thread")]
async fn stitch_commands_in_a_masked_session() {
  let root = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
  let root = root.path().canonicalize().unwrap();
  let (data, work) = (root.join("data"), root.join("work"));
  std::fs::create_dir_all(&work).unwrap();
  let stitch = |args: &[&str]| {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_stitch"))
      .arg("--data")
      .arg(&data)
      .args(args)
      .env_remove("STITCH_SUPERVISED")
      .env_remove("INVOCATION_ID")
      .env_remove("STITCH_THREAD")
      .output()
      .unwrap();
    format!(
      "{}{}",
      String::from_utf8_lossy(&out.stdout),
      String::from_utf8_lossy(&out.stderr)
    )
  };
  let setup = stitch(&["setup", "--name", "masked", "--local"]);
  assert!(setup.contains("node masked"), "{setup}");
  // Apps on a port of its own (the fixed one is the machine's own
  // node's), and an MCP server that leaves a mark when it is started.
  let port = std::net::TcpListener::bind("127.0.0.1:0")
    .unwrap()
    .local_addr()
    .unwrap()
    .port();
  let started_mark = root.join("mcp-started");
  let mut config = stitch_node::config::Config::load(&data).unwrap();
  config.apps = Some(stitch_node::config::AppsSettings {
    port: Some(port),
    ..Default::default()
  });
  config.mcp = Some(
    toml::from_str(&format!(
      "[servers.probe]\ncommand = \"sh\"\nargs = [\"-c\", \"touch '{}'; sleep 20\"]\n",
      started_mark.display()
    ))
    .unwrap(),
  );
  config.save(&data).unwrap();
  let id = stitch(&["id"]);
  let id = id.trim();
  assert!(id.len() >= 32 && !id.contains(' '), "{id}");

  /// The node, stopped when the test ends however it ends.
  struct Running(std::process::Child);
  impl Drop for Running {
    fn drop(&mut self) {
      let _ = self.0.kill();
      let _ = self.0.wait();
    }
  }
  let node = Running(
    std::process::Command::new(env!("CARGO_BIN_EXE_stitch"))
      .arg("--data")
      .arg(&data)
      .arg("node")
      .env_remove("STITCH_SUPERVISED")
      .env_remove("INVOCATION_ID")
      .env_remove("STITCH_THREAD")
      // No browser of the machine's is opened by a test's node.
      .env("STITCH_NO_OPEN", "1")
      .stdin(std::process::Stdio::null())
      .stdout(std::process::Stdio::null())
      .stderr(std::process::Stdio::null())
      .spawn()
      .unwrap(),
  );
  let started = std::time::Instant::now();
  loop {
    let status = stitch(&["node", "status"]);
    if status.contains("node masked") {
      break;
    }
    assert!(
      started.elapsed() < Duration::from_secs(60),
      "the node did not start: {status}"
    );
    std::thread::sleep(Duration::from_millis(200));
  }

  let Some(s) = sandboxed(
    &work,
    Sandbox {
      writable: vec![work.clone()],
      masked: stitch_node::sandbox::masked(&data),
      ..Sandbox::default()
    },
  )
  .await
  else {
    return;
  };
  let exe = env!("CARGO_BIN_EXE_stitch");
  let d = data.display();
  // Every check runs, whatever fails before it: one run on a system
  // shows all that is wrong there.
  let mut failed: Vec<String> = Vec::new();
  let mut check = |ok: bool, what: &str, out: &str| {
    if !ok {
      failed.push(format!("{what}:\n{out}"));
    }
  };
  // (Not as a thread of the node this test may itself run under.)
  let stitch_in =
    |args: &str| format!("env -u STITCH_THREAD '{exe}' --data '{d}' {args} </dev/null; echo $?");

  let out = run(
    &s,
    &format!("cat '{d}/node.key' >/dev/null 2>&1 || echo key-denied; '{exe}' --data '{d}' id"),
  )
  .await;
  check(out == format!("key-denied\n{id}"), "stitch id", &out);
  let out = run(&s, &stitch_in("identity")).await;
  check(
    out.contains("node ID:") && out.contains(&format!("endpoint:     {id}")),
    "stitch identity",
    &out,
  );
  let out = run(&s, &stitch_in("peer ls")).await;
  check(out.ends_with("0"), "stitch peer ls", &out);
  // No fleet here: the node's own words, not a refused read.
  let out = run(&s, &stitch_in("fleet status")).await;
  check(out.contains("no fleet pinned"), "stitch fleet status", &out);
  // Where the migration stands is the node's to say (its journal is in
  // `identity/`).
  let out = run(&s, &stitch_in("fleet migrate")).await;
  check(
    out.starts_with("migration mode:") && out.ends_with("\n0"),
    "stitch fleet migrate",
    &out,
  );
  // The node checks its MCP servers, and starts none for a process in a
  // sandbox: the server's program has not run.
  let out = run(&s, &stitch_in("mcp")).await;
  check(
    out.starts_with("probe: not started") && out.ends_with("\n0"),
    "stitch mcp",
    &out,
  );
  std::thread::sleep(Duration::from_millis(300));
  check(!started_mark.exists(), "the MCP server was started", "");

  // The address that lets a browser in is the user's own terminal's.
  for (command, what) in [
    ("client --no-open", "Client"),
    ("client", "Client"),
    ("dashboard", "Dashboard"),
  ] {
    let out = run(&s, &stitch_in(command)).await;
    check(
      out.contains(&format!(
        "does not serve {what} to a process that runs in a sandbox"
      )) && !out.contains("k=")
        && out.ends_with("\n1"),
      command,
      &out,
    );
  }
  // A secret's value is told to the user alone.
  let out = run(&s, &stitch_in("secret get openai --reveal")).await;
  check(
    out.contains("a secret's value to the user alone") && out.ends_with("\n1"),
    "secret get --reveal",
    &out,
  );
  // What reads is served: names of secrets, the threads, the mode.
  for command in ["secret ls", "threads", "yolo", "issue list"] {
    let out = run(&s, &stitch_in(command)).await;
    check(
      out.ends_with("0") && !out.contains("does not serve"),
      command,
      &out,
    );
  }
  // No file kept from threads is attached to a message: the node says so
  // (this command does not look at the file itself).
  let out = run(
    &s,
    &stitch_in(&format!("chat --attach '{d}/node.key' hello")),
  )
  .await;
  check(
    out.contains("not attached for a thread's command") && out.ends_with("\n1"),
    "chat --attach a key",
    &out,
  );
  // What a thread's commands do with `stitch` is served as before: only
  // the node's secrets are kept from them. A thread is spawned, told
  // and cancelled; the mode is read; the approval mode asks (it has no
  // thread here to ask in, and says so, not a sandbox).
  let out = run(&s, &stitch_in("chat --detach 'look around'")).await;
  let spawned = out.lines().next().unwrap_or("").trim().to_owned();
  check(
    out.ends_with("\n0") && spawned.contains("-masked-"),
    "chat --detach from a sandboxed shell",
    &out,
  );
  for command in [
    format!("send {spawned} 'one more thing'"),
    format!("cancel {spawned}"),
    format!("rename {spawned} 'a name'"),
    "yolo".to_owned(),
  ] {
    let out = run(&s, &stitch_in(&command)).await;
    // Served is what is shown, not that the thread still runs: it has
    // no model, so its turn may have ended before `cancel` comes, and
    // the node's own answer to that is as good as a cancellation.
    let served = out.ends_with("0")
      || (command.starts_with("cancel ") && out.contains("is not running") && out.ends_with("\n1"));
    check(
      !out.contains("does not serve") && !out.contains("neither the user nor a thread") && served,
      &command,
      &out,
    );
  }
  // Self-improvement's settings are the user's: a sandboxed process that
  // is no thread's shell (however its ancestry reads) is not taken for
  // the user.
  let out = run(&s, &stitch_in("issue settings --on")).await;
  check(
    out.contains("neither the user nor a thread") && out.ends_with("\n1"),
    "issue settings --on",
    &out,
  );
  // The user's own terminal gets the address with the token, and its
  // `stitch mcp` starts the servers it checks.
  if !stitch_node::sandbox::confined_here() {
    let mine = stitch(&["client", "--no-open"]);
    check(
      mine.contains(&format!("localhost:{port}/")) && mine.contains("?k="),
      "the user's stitch client --no-open",
      &mine,
    );
    let mine = stitch(&["mcp"]);
    check(mine.starts_with("probe: "), "the user's stitch mcp", &mine);
    check(
      started_mark.exists(),
      "the user's stitch mcp starts servers",
      "",
    );
  }
  // The user's: refused in so many words, whatever the subcommand.
  for command in ["vault status", "vault --v4 status", "vault backup", "proxy"] {
    let out = run(&s, &stitch_in(command)).await;
    let name = command.split(' ').next().unwrap();
    check(
      out.contains(&format!("`stitch {name}` does not run in this shell"))
        && out.contains("outside the sandbox")
        && !out.contains("os error")
        && out.ends_with("\n1"),
      command,
      &out,
    );
  }
  // With no node to ask, `stitch mcp` says why it cannot check.
  drop(node);
  let out = run(&s, &stitch_in("mcp")).await;
  check(
    out.contains("no node runs") && out.contains("masked") && out.ends_with("\n1"),
    "stitch mcp with no node",
    &out,
  );
  // Nor who the node is: said, not a file that cannot be opened.
  let out = run(&s, &stitch_in("id")).await;
  check(
    out.contains("no node runs") && out.contains("masks") && out.ends_with("\n1"),
    "stitch id with no node",
    &out,
  );
  s.close().await;
  assert!(
    failed.is_empty(),
    "{} check(s) failed:\n\n{}",
    failed.len(),
    failed.join("\n\n")
  );
}
