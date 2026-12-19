//! The worker process when its node goes away mid-request: it ends at
//! once with `_exit`, never through `exit()` while its engine is live (on
//! macOS, ggml's Metal device aborts in its static destructor then). The
//! scripted engine's `abort_at_exit` stands in for that destructor.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use stitch_local::protocol::{
  ChatRequest, In, Limits, Message, Out, Part, Phase, read_frame, write_frame,
};

fn ask(text: &str) -> ChatRequest {
  ChatRequest {
    messages: vec![Message {
      role: "user".into(),
      content: vec![Part::Text { text: text.into() }],
      ..Message::default()
    }],
    ..ChatRequest::default()
  }
}

/// Loads the scripted engine and starts a long prefill that does not heed
/// a cancel; returns once the prefill is under way.
fn start_stubborn(stdin: &mut impl Write, stdout: &mut impl std::io::Read) {
  let key = "fake:w".to_owned();
  write_frame(
    stdin,
    &In::Load {
      key: key.clone(),
      engine: "fake".into(),
      params: serde_json::json!({"abort_at_exit": true}),
    },
    &[],
  )
  .unwrap();
  write_frame(
    stdin,
    &In::Chat {
      id: 1,
      key,
      request: ask("stubborn"),
    },
    &[],
  )
  .unwrap();
  stdin.flush().unwrap();
  loop {
    let (out, _) = read_frame::<Out>(stdout, &Limits::DEFAULT)
      .unwrap()
      .expect("a frame");
    if let Out::Status {
      id: Some(1),
      phase: Phase::Prefill,
      ..
    } = out
    {
      return;
    }
  }
}

fn log_of(path: &Path) -> String {
  std::fs::read_to_string(path).unwrap_or_default()
}

#[test]
fn input_closed_mid_request_ends_the_worker_at_once_without_exit() {
  let dir = tempfile::tempdir().unwrap();
  let log = dir.path().join("worker.log");
  let mut child = Command::new(env!("CARGO_BIN_EXE_stitch-local-worker"))
    .env("STITCH_LOCAL_FAKE_ENGINE", "1")
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(std::fs::File::create(&log).unwrap())
    .spawn()
    .unwrap();
  let mut stdin = child.stdin.take().unwrap();
  let mut stdout = child.stdout.take().unwrap();
  start_stubborn(&mut stdin, &mut stdout);
  // The node is gone: its end of the pipe closes, no `shutdown`.
  let closed = Instant::now();
  drop(stdin);
  let status = child.wait().unwrap();
  assert!(
    closed.elapsed() < Duration::from_millis(1500),
    "ended {:?} after its input closed, not at once",
    closed.elapsed()
  );
  assert_eq!(status.code(), Some(0), "{status:?}; log: {}", log_of(&log));
  assert!(!log_of(&log).contains("alive at exit"), "{}", log_of(&log));
}

#[test]
fn a_dead_parent_ends_the_worker_without_exit() {
  let dir = tempfile::tempdir().unwrap();
  let log = dir.path().join("worker.log");
  // The worker's parent is a shell that ends when told (a line on a FIFO),
  // while the worker's pipes stay open here: only the parent watch sees
  // it. (Its input goes by fd 3: dash gives a background command
  // /dev/null before `<&0` would apply.)
  let fifo = dir.path().join("parent-ends");
  assert!(
    Command::new("mkfifo")
      .arg(&fifo)
      .status()
      .unwrap()
      .success()
  );
  let mut sh = Command::new("sh")
    .arg("-c")
    .arg("exec 3<&0; \"$0\" <&3 3<&- & exec 3<&-; read x < \"$1\"")
    .arg(env!("CARGO_BIN_EXE_stitch-local-worker"))
    .arg(&fifo)
    .env("STITCH_LOCAL_FAKE_ENGINE", "1")
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(std::fs::File::create(&log).unwrap())
    .spawn()
    .unwrap();
  let mut stdin = sh.stdin.take().unwrap();
  let mut stdout = sh.stdout.take().unwrap();
  start_stubborn(&mut stdin, &mut stdout);
  std::fs::write(&fifo, "end\n").unwrap();
  sh.wait().unwrap();
  // The worker's end: its output closes (the stubborn prefill alone
  // would run 3 s).
  let started = Instant::now();
  while let Ok(Some(_)) = read_frame::<Out>(&mut stdout, &Limits::DEFAULT) {}
  assert!(
    started.elapsed() < Duration::from_millis(2500),
    "the worker outlived its parent by {:?}",
    started.elapsed()
  );
  drop(stdin);
  assert!(!log_of(&log).contains("alive at exit"), "{}", log_of(&log));
}

#[test]
fn a_shutdown_frees_the_engine_before_the_worker_exits() {
  let dir = tempfile::tempdir().unwrap();
  let log = dir.path().join("worker.log");
  let mut child = Command::new(env!("CARGO_BIN_EXE_stitch-local-worker"))
    .env("STITCH_LOCAL_FAKE_ENGINE", "1")
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(std::fs::File::create(&log).unwrap())
    .spawn()
    .unwrap();
  let mut stdin = child.stdin.take().unwrap();
  let mut stdout = child.stdout.take().unwrap();
  write_frame(
    &mut stdin,
    &In::Load {
      key: "fake:s".into(),
      engine: "fake".into(),
      params: serde_json::json!({"abort_at_exit": true}),
    },
    &[],
  )
  .unwrap();
  write_frame(&mut stdin, &In::Shutdown, &[]).unwrap();
  drop(stdin);
  let mut unloaded = false;
  while let Ok(Some((out, _))) = read_frame::<Out>(&mut stdout, &Limits::DEFAULT) {
    unloaded |= out == Out::Unloaded;
  }
  let status = child.wait().unwrap();
  assert!(unloaded, "it said it unloaded");
  assert_eq!(status.code(), Some(0), "{status:?}; log: {}", log_of(&log));
  assert!(!log_of(&log).contains("alive at exit"), "{}", log_of(&log));
}
