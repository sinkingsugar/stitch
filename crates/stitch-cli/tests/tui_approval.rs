//! An approval answered in the TUI itself: the real binary in a pseudo
//! terminal, the node beside it, a mock model, and a session bus of the
//! test's own, whose secret service may stop answering (issue vqfb).

#![cfg(target_os = "linux")]
#![allow(unsafe_code)]

mod support;

use std::io::{Read, Write};
use std::os::fd::FromRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use alacritty_terminal::event::{Event, EventListener};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::test::TermSize;
use alacritty_terminal::term::{Config as TermConfig, Term};
use alacritty_terminal::vte::ansi::Processor;
use serde_json::{Value, json};
use stitch_node::api::{Reply, Request};
use stitch_node::client::Client;
use stitch_node::config::{AppsSettings, Config, ProviderConfig, ShellSettings, ThreadSettings};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const ROWS: u16 = 45;
const COLS: u16 = 150;

/// A mock model: a turn's first request gets `command` as a call of
/// `shell_run`, one with its result "All done.".
async fn model(command: &'static str) -> String {
  let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
  let base = format!("http://{}", listener.local_addr().unwrap());
  tokio::spawn(async move {
    loop {
      let (mut sock, _) = listener.accept().await.unwrap();
      let mut buf = Vec::new();
      let mut chunk = [0u8; 65536];
      let body = loop {
        let n = sock.read(&mut chunk).await.unwrap();
        if n == 0 {
          break String::new();
        }
        buf.extend_from_slice(&chunk[..n]);
        let text = String::from_utf8_lossy(&buf);
        let Some((head, body)) = text.split_once("\r\n\r\n") else {
          continue;
        };
        let len: usize = head
          .to_ascii_lowercase()
          .lines()
          .find_map(|l| l.strip_prefix("content-length:")?.trim().parse().ok())
          .unwrap_or(0);
        if body.len() >= len {
          break body.to_owned();
        }
      };
      let (block, delta, stop) = if body.contains("tool_result") {
        (
          json!({"type": "text", "text": ""}),
          json!({"type": "text_delta", "text": "All done."}),
          "end_turn",
        )
      } else {
        (
          json!({"type": "tool_use", "id": "t1", "name": "shell_run", "input": {}}),
          json!({"type": "input_json_delta",
            "partial_json": json!({"command": command}).to_string()}),
          "tool_use",
        )
      };
      let events: String = [
        json!({"type": "message_start", "message":
          {"model": "claude-opus-5-5", "usage": {"input_tokens": 50}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": block}),
        json!({"type": "content_block_delta", "index": 0, "delta": delta}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": stop},
          "usage": {"output_tokens": 5}}),
        json!({"type": "message_stop"}),
      ]
      .iter()
      .map(|e: &Value| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
      .collect();
      let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close";
      let _ = sock
        .write_all(format!("{head}\r\n\r\n{events}").as_bytes())
        .await;
      let _ = sock.shutdown().await;
    }
  });
  base
}

/// A session bus with an empty secret service and nothing else on it.
/// While `hangs`, a search in the keychain is never answered; `asked` once
/// one was not.
#[derive(Clone, Default)]
struct Bus {
  hangs: Arc<AtomicBool>,
  asked: Arc<AtomicBool>,
}

impl Bus {
  fn serve(&self, path: &Path) {
    let listener = UnixListener::bind(path).unwrap();
    let bus = self.clone();
    std::thread::spawn(move || {
      for sock in listener.incoming().flatten() {
        let bus = bus.clone();
        std::thread::spawn(move || bus.client(sock));
      }
    });
  }

  fn client(&self, mut sock: UnixStream) {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 65536];
    let mut begun = false;
    let mut serial = 0u32;
    while let Ok(n) = sock.read(&mut chunk)
      && n > 0
    {
      buf.extend_from_slice(&chunk[..n]);
      while !begun && let Some(end) = buf.windows(2).position(|w| w == b"\r\n") {
        let line = String::from_utf8_lossy(&buf[..end]).into_owned();
        buf.drain(..end + 2);
        let said: &[u8] = match line.trim_start_matches('\0') {
          "BEGIN" => {
            begun = true;
            continue;
          }
          // systemd's client gives its identity once asked.
          "AUTH EXTERNAL" => b"DATA\r\n",
          "NEGOTIATE_UNIX_FD" => b"AGREE_UNIX_FD\r\n",
          _ => b"OK 0123456789abcdef0123456789abcdef\r\n",
        };
        let _ = sock.write_all(said);
      }
      let at = |b: &[u8], i: usize| u32::from_le_bytes(b[i..i + 4].try_into().unwrap());
      while begun && buf.len() >= 16 {
        let head = 16 + (at(&buf, 12) as usize).next_multiple_of(8);
        let len = head + at(&buf, 4) as usize;
        if buf.len() < len {
          break;
        }
        let call = String::from_utf8_lossy(&buf[..head]).into_owned();
        let to = at(&buf, 8);
        buf.drain(..len);
        if call.contains("SearchItems") && self.hangs.load(Ordering::SeqCst) {
          self.asked.store(true, Ordering::SeqCst);
          continue;
        }
        serial += 1;
        let _ = sock.write_all(&answer(&call, to, serial));
      }
    }
  }
}

/// The reply to a call by its header fields: a result, or no such service.
fn answer(call: &str, to: u32, serial: u32) -> Vec<u8> {
  let mut body = Vec::new();
  // The reply's serial, then its signature, or an error's name.
  let mut fields = vec![5, 1, b'u', 0];
  fields.extend(to.to_le_bytes());
  let mut signature = |s: &str| {
    fields.extend([8, 1, b'g', 0, s.len() as u8]);
    fields.extend(s.as_bytes());
    fields.push(0);
  };
  let mut kind = 2;
  if call.contains("Hello") {
    signature("s");
    body.extend(4u32.to_le_bytes());
    body.extend(b":1.7\0");
  } else if call.contains("OpenSession") {
    // The other side's public key, and the session's path.
    signature("vo");
    body.extend([2, b'a', b'y', 0]);
    body.extend(128u32.to_le_bytes());
    body.extend([7u8; 128]);
    body.extend(5u32.to_le_bytes());
    body.extend(b"/sess\0");
  } else if call.contains("SearchItems") {
    signature("aoao");
    body.extend([0u8; 8]);
  } else if !call.contains("AddMatch") && !call.contains("RemoveMatch") {
    kind = 3;
    let name = "org.freedesktop.DBus.Error.ServiceUnknown";
    fields.extend([4, 1, b's', 0]);
    fields.extend((name.len() as u32).to_le_bytes());
    fields.extend(name.as_bytes());
    fields.push(0);
  }
  let mut m = vec![b'l', kind, 1, 1];
  m.extend((body.len() as u32).to_le_bytes());
  m.extend(serial.to_le_bytes());
  m.extend((fields.len() as u32).to_le_bytes());
  m.extend(fields);
  m.resize(m.len().next_multiple_of(8), 0);
  m.extend(body);
  m
}

/// A data directory, home, folder and session bus of its own; its node is
/// stopped and all of it removed when dropped.
struct World {
  dir: PathBuf,
  bus: Bus,
  /// The bus's socket, its path short enough for one.
  run: tempfile::TempDir,
}

impl World {
  fn new(name: &str, base: String) -> World {
    let dir =
      Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("stitch-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("home")).unwrap();
    std::fs::create_dir_all(dir.join("work")).unwrap();
    let w = World {
      dir,
      bus: Bus::default(),
      run: tempfile::tempdir().unwrap(),
    };
    w.bus.serve(&w.run.path().join("bus"));
    let setup = w.stitch(&["setup", "--name", "mbp", "--local"]);
    assert!(setup.contains("node mbp"), "{setup}");
    let mut c = Config::load(&w.data()).unwrap();
    // Apps not served: a test node never takes the fixed port 7177.
    c.apps = Some(AppsSettings {
      port: Some(0),
      ..Default::default()
    });
    c.threads = Some(ThreadSettings {
      titles: Some(false),
      ..Default::default()
    });
    c.shell = Some(ShellSettings {
      approval: Some("ask".into()),
      ..Default::default()
    });
    c.providers.insert(
      "anthropic".into(),
      ProviderConfig {
        kind: "anthropic".into(),
        base_url: Some(base),
        ..ProviderConfig::default()
      },
    );
    c.save(&w.data()).unwrap();
    assert_eq!(w.stitch(&["jobs"]).trim(), "nothing runs in the background");
    w
  }

  fn data(&self) -> PathBuf {
    self.dir.join("data")
  }

  fn command(&self) -> Command {
    let mut c = support::stitch(env!("CARGO_BIN_EXE_stitch"));
    c.arg("--data")
      .arg(self.data())
      .current_dir(self.dir.join("work"))
      .env("HOME", self.dir.join("home"))
      .env("TERM", "xterm-256color")
      .env("ANTHROPIC_API_KEY", "sk-test")
      .env(
        "DBUS_SESSION_BUS_ADDRESS",
        format!("unix:path={}", self.run.path().join("bus").display()),
      )
      // The keychain (the test's) is asked for what is not in a file.
      .env_remove("STITCH_SECRETS_FILE")
      .env_remove("OPENAI_API_KEY")
      .env_remove("XDG_CONFIG_HOME")
      .env_remove("XDG_RUNTIME_DIR")
      .env_remove("STITCH_SUPERVISED")
      .env_remove("INVOCATION_ID")
      .env_remove("STITCH_THREAD");
    c
  }

  fn stitch(&self, args: &[&str]) -> String {
    let out = self.command().args(args).output().unwrap();
    format!(
      "{}{}",
      String::from_utf8_lossy(&out.stdout),
      String::from_utf8_lossy(&out.stderr)
    )
  }

  fn log(&self) -> String {
    std::fs::read_to_string(self.data().join("node.log")).unwrap_or_default()
  }
}

impl Drop for World {
  fn drop(&mut self) {
    // A node that reads no socket is not stopped by asking it: ended by
    // the process its lock names.
    let stop = self.command().args(["node", "stop"]).spawn();
    if let Ok(mut c) = stop {
      let start = Instant::now();
      while matches!(c.try_wait(), Ok(None)) && start.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(50));
      }
      let _ = c.kill();
      let _ = c.wait();
    }
    let data = self.data().display().to_string();
    for p in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
      let Some(pid) = p.file_name().to_str().and_then(|p| p.parse::<i32>().ok()) else {
        continue;
      };
      let line = std::fs::read(p.path().join("cmdline")).unwrap_or_default();
      if String::from_utf8_lossy(&line).contains(&data) {
        // SAFETY: a process of this test's data directory.
        unsafe { libc::kill(pid, libc::SIGKILL) };
      }
    }
    let _ = std::fs::remove_dir_all(&self.dir);
  }
}

/// What the terminal answers the program (a cursor position asked).
#[derive(Clone)]
struct Answers(Arc<Mutex<std::fs::File>>);

impl EventListener for Answers {
  fn send_event(&self, event: Event) {
    if let Event::PtyWrite(text) = event {
      let _ = self.0.lock().unwrap().write_all(text.as_bytes());
    }
  }
}

/// The TUI in a pseudo terminal, killed when dropped.
struct Tui {
  child: Child,
  keys: Arc<Mutex<std::fs::File>>,
  term: Arc<Mutex<Term<Answers>>>,
}

impl Tui {
  fn start(w: &World) -> Tui {
    let (mut master, mut slave) = (0, 0);
    let size = libc::winsize {
      ws_row: ROWS,
      ws_col: COLS,
      ws_xpixel: 0,
      ws_ypixel: 0,
    };
    // SAFETY: both descriptors are written by a call that succeeded, and
    // owned from here on.
    let (master, slave) = unsafe {
      let ok = libc::openpty(
        &mut master,
        &mut slave,
        std::ptr::null_mut(),
        std::ptr::null(),
        &size,
      );
      assert_eq!(ok, 0, "openpty: {}", std::io::Error::last_os_error());
      libc::fcntl(master, libc::F_SETFD, libc::FD_CLOEXEC);
      (
        std::fs::File::from_raw_fd(master),
        std::fs::File::from_raw_fd(slave),
      )
    };
    let mut c = w.command();
    c.stdin(Stdio::from(slave.try_clone().unwrap()))
      .stdout(Stdio::from(slave.try_clone().unwrap()))
      .stderr(Stdio::from(slave));
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
      c.pre_exec(|| {
        if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY, 0) < 0 {
          return Err(std::io::Error::last_os_error());
        }
        Ok(())
      });
    }
    let child = c.spawn().unwrap();
    let mut out = master.try_clone().unwrap();
    let keys = Arc::new(Mutex::new(master));
    let term = Arc::new(Mutex::new(Term::new(
      TermConfig::default(),
      &TermSize::new(COLS.into(), ROWS.into()),
      Answers(keys.clone()),
    )));
    let screen = term.clone();
    std::thread::spawn(move || {
      let mut parser: Processor = Processor::new();
      let mut buf = [0u8; 65536];
      while let Ok(n) = out.read(&mut buf)
        && n > 0
      {
        parser.advance(&mut *screen.lock().unwrap(), &buf[..n]);
      }
    });
    Tui { child, keys, term }
  }

  fn press(&self, keys: &str) {
    let mut to = self.keys.lock().unwrap();
    to.write_all(keys.as_bytes()).unwrap();
  }

  fn screen(&self) -> String {
    let term = self.term.lock().unwrap();
    let grid = term.grid();
    (0..grid.screen_lines() as i32)
      .map(|l| {
        let row: String = (0..grid.columns())
          .map(|c| grid[Line(l)][Column(c)].c)
          .collect();
        row.trim_end().to_owned() + "\n"
      })
      .collect()
  }

  async fn shows(&self, w: &World, what: &str, secs: u64) {
    let start = Instant::now();
    while !self.screen().contains(what) {
      assert!(
        start.elapsed() < Duration::from_secs(secs),
        "{what:?} not on the screen within {secs} s:\n{}\nattention: {}\n{}",
        self.screen(),
        w.stitch(&["attention"]),
        w.log()
      );
      tokio::time::sleep(Duration::from_millis(50)).await;
    }
  }

  /// A message to a new thread, whose command asks.
  async fn ask(&self, w: &World) {
    self.shows(w, "stitch on mbp", 30).await;
    self.press("Make a file");
    self.shows(w, "Make a file", 10).await;
    self.press("\r");
    self.shows(w, "allow? y / n", 30).await;
    // Keys right after the prompt came are taken for a message being typed.
    tokio::time::sleep(Duration::from_millis(1500)).await;
  }
}

impl Drop for Tui {
  fn drop(&mut self) {
    let _ = self.child.kill();
    let _ = self.child.wait();
  }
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

#[tokio::test(flavor = "multi_thread")]
async fn y_runs_the_command() {
  if in_a_sandbox("y_runs_the_command") {
    return;
  }
  let w = World::new("tui-y", model("touch made.txt").await);
  let tui = Tui::start(&w);
  tui.ask(&w).await;
  tui.press("y");
  tui.shows(&w, "All done.", 30).await;
  assert!(w.dir.join("work/made.txt").exists());
}

/// The secret service stops answering while the question is on the screen,
/// and a client asks what looks a key up there (what the TUI asks to show
/// the model of a new thread): the node still reads the `y`, and answers
/// that client without the keychain.
#[tokio::test(flavor = "multi_thread")]
async fn y_runs_the_command_while_the_keychain_does_not_answer() {
  if in_a_sandbox("y_runs_the_command_while_the_keychain_does_not_answer") {
    return;
  }
  let w = World::new("tui-keychain", model("touch made.txt").await);
  let tui = Tui::start(&w);
  tui.ask(&w).await;
  w.bus.hangs.store(true, Ordering::SeqCst);
  let mut c = Client::connect(&w.data()).await.unwrap();
  let model = tokio::spawn(async move {
    c.request(&Request::EffectiveModel {
      thread: None,
      place: Some("global".into()),
      cwd: None,
      model: None,
      node: None,
    })
    .await
  });
  let start = Instant::now();
  while !w.bus.asked.load(Ordering::SeqCst) {
    assert!(start.elapsed() < Duration::from_secs(10), "{}", w.log());
    tokio::time::sleep(Duration::from_millis(20)).await;
  }
  tokio::time::sleep(Duration::from_millis(500)).await;
  tui.press("y");
  tui.shows(&w, "All done.", 25).await;
  assert!(w.dir.join("work/made.txt").exists());
  let model = tokio::time::timeout(Duration::from_secs(20), model).await;
  assert!(matches!(model, Ok(Ok(Ok(Reply::Lines(_))))), "{model:?}");
}
