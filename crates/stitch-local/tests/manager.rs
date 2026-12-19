//! The manager against a real worker process running the scripted engine
//! (`STITCH_LOCAL_FAKE_ENGINE`): nothing starts until a request, it ends
//! when idle, a crash is an error and twice a quarantine, a dropped
//! request is cancelled and the next one answers.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use stitch_local::protocol::{ChatRequest, Delta, Message, Part};
use stitch_local::{Conn, LocalError, Manager, Priority, Spec, Update};

#[allow(unsafe_code)]
fn fake_engine() {
  // SAFETY: set before any thread of the test reads the environment.
  unsafe { std::env::set_var("STITCH_LOCAL_FAKE_ENGINE", "1") };
}

fn manager(dir: &Path, idle: Duration) -> Arc<Manager> {
  fake_engine();
  let log = dir.join("worker.log");
  let spawned = dir.join("spawned");
  Manager::new(
    Arc::new(move || {
      let n = std::fs::read_to_string(&spawned)
        .ok()
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(0);
      std::fs::write(&spawned, (n + 1).to_string()).unwrap();
      Conn::process(
        Path::new(env!("CARGO_BIN_EXE_stitch-local-worker")),
        &[],
        &log,
      )
    }),
    dir,
    idle,
  )
}

fn spawned(dir: &Path) -> u32 {
  std::fs::read_to_string(dir.join("spawned"))
    .ok()
    .and_then(|s| s.parse().ok())
    .unwrap_or(0)
}

fn spec(key: &str, params: serde_json::Value) -> Spec {
  Spec {
    name: "fake".into(),
    key: format!("fake:{key}"),
    engine: "fake".into(),
    params,
  }
}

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

#[tokio::test(flavor = "multi_thread")]
async fn nothing_runs_until_asked_and_it_ends_when_idle() {
  let dir = tempfile::tempdir().unwrap();
  let m = manager(dir.path(), Duration::from_millis(600));
  let s = spec("a", serde_json::json!({"reply": "hi there"}));
  tokio::time::sleep(Duration::from_millis(200)).await;
  assert_eq!(spawned(dir.path()), 0, "nothing at start");
  assert!(!m.is_loaded(&s.key).await);

  let mut updates = Vec::new();
  let a = m
    .chat(
      &s,
      ask("hello"),
      vec![b"img".to_vec()],
      Priority::Interactive,
      true,
      &mut |u| updates.push(u),
    )
    .await
    .unwrap();
  assert_eq!(a.message.content, "hi there (1 images)");
  assert!(
    updates
      .iter()
      .any(|u| matches!(u, Update::Status(s) if s.starts_with("loading")))
  );
  assert!(
    updates
      .iter()
      .any(|u| matches!(u, Update::Delta(Delta::Text { .. })))
  );
  assert_eq!(spawned(dir.path()), 1);
  // The same model again: no new process, no new load.
  let mut updates = Vec::new();
  m.chat(
    &s,
    ask("again"),
    vec![],
    Priority::Interactive,
    true,
    &mut |u| updates.push(u),
  )
  .await
  .unwrap();
  assert!(
    !updates
      .iter()
      .any(|u| matches!(u, Update::Status(s) if s.starts_with("loading")))
  );
  assert_eq!(spawned(dir.path()), 1);
  assert!(m.is_loaded(&s.key).await);

  // Idle: ended.
  tokio::time::sleep(Duration::from_millis(1500)).await;
  assert!(!m.is_loaded(&s.key).await, "ended when idle");
  // Background work does not start it again.
  let e = m
    .chat(
      &s,
      ask("title"),
      vec![],
      Priority::Background,
      false,
      &mut |_| {},
    )
    .await;
  assert!(matches!(e, Err(LocalError::NotLoaded(_))), "{e:?}");
  assert_eq!(spawned(dir.path()), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_crash_is_an_error_and_twice_a_quarantine() {
  let dir = tempfile::tempdir().unwrap();
  let m = manager(dir.path(), Duration::from_secs(60));
  let s = spec("b", serde_json::json!({}));
  let e = m
    .chat(
      &s,
      ask("please crash"),
      vec![],
      Priority::Interactive,
      true,
      &mut |_| {},
    )
    .await;
  let Err(LocalError::Crashed(why)) = e else {
    panic!("{e:?}")
  };
  assert!(why.contains("SIGABRT"), "{why}");
  // The next request starts a new engine.
  m.chat(
    &s,
    ask("hello"),
    vec![],
    Priority::Interactive,
    true,
    &mut |_| {},
  )
  .await
  .unwrap();
  // Crashing right after a load, twice: quarantined.
  m.unload().await;
  for _ in 0..2 {
    let e = m
      .chat(
        &s,
        ask("crash"),
        vec![],
        Priority::Interactive,
        true,
        &mut |_| {},
      )
      .await;
    assert!(matches!(e, Err(LocalError::Crashed(_))), "{e:?}");
  }
  let e = m
    .chat(
      &s,
      ask("hello"),
      vec![],
      Priority::Interactive,
      true,
      &mut |_| {},
    )
    .await;
  assert!(matches!(e, Err(LocalError::Quarantined(_))), "{e:?}");
  // Kept across a restart of the node.
  let again = manager(dir.path(), Duration::from_secs(60));
  assert!(again.quarantined(&s.key));
  assert!(again.retry("fake"));
  again
    .chat(
      &s,
      ask("hello"),
      vec![],
      Priority::Interactive,
      true,
      &mut |_| {},
    )
    .await
    .unwrap();
  // A load that fails cleanly is an error, not a crash.
  let bad = spec("c", serde_json::json!({"fail": true}));
  for _ in 0..3 {
    let e = again
      .chat(
        &bad,
        ask("hello"),
        vec![],
        Priority::Interactive,
        true,
        &mut |_| {},
      )
      .await;
    assert!(matches!(e, Err(LocalError::Load { .. })), "{e:?}");
  }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_request_is_cancelled_and_the_next_one_answers() {
  let dir = tempfile::tempdir().unwrap();
  let m = manager(dir.path(), Duration::from_secs(60));
  let s = spec(
    "d",
    serde_json::json!({"reply": "one two three four five six seven"}),
  );
  // Dropped after its first words (an interrupted turn drops its future).
  let mut words = 0;
  let slow = tokio::time::timeout(
    Duration::from_millis(700),
    m.chat(
      &s,
      ask("slow please"),
      vec![],
      Priority::Interactive,
      true,
      &mut |u| {
        if matches!(u, Update::Delta(_)) {
          words += 1;
        }
      },
    ),
  )
  .await;
  assert!(slow.is_err(), "timed out");
  let t = std::time::Instant::now();
  let a = m
    .chat(
      &s,
      ask("hello"),
      vec![],
      Priority::Interactive,
      true,
      &mut |_| {},
    )
    .await
    .unwrap();
  assert_eq!(
    a.message.content,
    "one two three four five six seven (0 images)"
  );
  assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
  assert_eq!(spawned(dir.path()), 1, "the same engine");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_same_engine_runs_in_process() {
  fake_engine();
  let dir = tempfile::tempdir().unwrap();
  let m = Manager::new(
    Arc::new(Conn::in_process),
    dir.path(),
    Duration::from_secs(60),
  );
  let s = spec("e", serde_json::json!({"reply": "inside"}));
  let a = m
    .chat(
      &s,
      ask("use the tool"),
      vec![],
      Priority::Interactive,
      true,
      &mut |_| {},
    )
    .await
    .unwrap();
  assert_eq!(a.message.tool_calls[0].name, "echo");
  let a = m
    .chat(
      &s,
      ask("hello"),
      vec![],
      Priority::Interactive,
      true,
      &mut |_| {},
    )
    .await
    .unwrap();
  assert_eq!(a.message.content, "inside (0 images)");
  // Leaving the foreground ends it and refuses new requests until back.
  m.set_foreground(false).await;
  let e = m
    .chat(
      &s,
      ask("hello"),
      vec![],
      Priority::Interactive,
      true,
      &mut |_| {},
    )
    .await;
  assert!(matches!(e, Err(LocalError::Suspended)), "{e:?}");
  m.set_foreground(true).await;
  assert!(!m.is_loaded(&s.key).await);
  m.chat(
    &s,
    ask("hello"),
    vec![],
    Priority::Interactive,
    true,
    &mut |_| {},
  )
  .await
  .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_load_dropped_midway_never_answers_for_the_model_before() {
  let dir = tempfile::tempdir().unwrap();
  let m = manager(dir.path(), Duration::from_secs(60));
  let a = spec("a", serde_json::json!({"reply": "from A"}));
  let b = spec("b", serde_json::json!({"reply": "from B", "load_ms": 1500}));
  let r = m
    .chat(
      &a,
      ask("hello"),
      vec![],
      Priority::Interactive,
      true,
      &mut |_| {},
    )
    .await
    .unwrap();
  assert_eq!(r.message.content, "from A (0 images)");
  // Switching to B, dropped after its load was sent, before it ended.
  let dropped = tokio::time::timeout(
    Duration::from_millis(300),
    m.chat(
      &b,
      ask("hello"),
      vec![],
      Priority::Interactive,
      true,
      &mut |_| {},
    ),
  )
  .await;
  assert!(dropped.is_err());
  assert!(
    !m.is_loaded(&a.key).await,
    "A is no longer loaded once B's load was sent"
  );
  // A again: answered by A, from a fresh engine (the one loading B ended).
  let r = m
    .chat(
      &a,
      ask("hello"),
      vec![],
      Priority::Interactive,
      true,
      &mut |_| {},
    )
    .await
    .unwrap();
  assert_eq!(r.message.content, "from A (0 images)");
  assert_eq!(spawned(dir.path()), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn requests_dropped_one_after_another_leave_the_engine_answering() {
  let dir = tempfile::tempdir().unwrap();
  let m = manager(dir.path(), Duration::from_secs(60));
  let s = spec(
    "d",
    serde_json::json!({"reply": "one two three four five six seven"}),
  );
  m.chat(
    &s,
    ask("hello"),
    vec![],
    Priority::Interactive,
    true,
    &mut |_| {},
  )
  .await
  .unwrap();
  // Two dropped in a row: the second while the first's end is awaited.
  for _ in 0..2 {
    let r = tokio::time::timeout(
      Duration::from_millis(250),
      m.chat(
        &s,
        ask("slow please"),
        vec![],
        Priority::Interactive,
        true,
        &mut |_| {},
      ),
    )
    .await;
    assert!(r.is_err());
  }
  let r = m
    .chat(
      &s,
      ask("hello"),
      vec![],
      Priority::Interactive,
      true,
      &mut |_| {},
    )
    .await
    .unwrap();
  assert_eq!(
    r.message.content,
    "one two three four five six seven (0 images)"
  );
  assert_eq!(spawned(dir.path()), 1, "the same engine");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_dropped_with_none_after_still_ends_the_engine_when_idle() {
  let dir = tempfile::tempdir().unwrap();
  let m = manager(dir.path(), Duration::from_millis(500));
  let s = spec(
    "e",
    serde_json::json!({"reply": "one two three four five six seven"}),
  );
  let r = tokio::time::timeout(
    Duration::from_millis(700),
    m.chat(
      &s,
      ask("slow please"),
      vec![],
      Priority::Interactive,
      true,
      &mut |_| {},
    ),
  )
  .await;
  assert!(r.is_err());
  tokio::time::sleep(Duration::from_millis(1500)).await;
  assert!(!m.is_loaded(&s.key).await, "ended when idle");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_worker_outlives_the_thread_that_started_it() {
  // The node starts workers from pool threads that end when idle; a
  // worker tied to its starting thread (PR_SET_PDEATHSIG) died mid-answer.
  use stitch_local::protocol::{In, Out};
  fake_engine();
  let dir = tempfile::tempdir().unwrap();
  let log = dir.path().join("w.log");
  let mut conn = std::thread::spawn(move || {
    Conn::process(
      Path::new(env!("CARGO_BIN_EXE_stitch-local-worker")),
      &[],
      &log,
    )
    .unwrap()
  })
  .join()
  .unwrap();
  tokio::time::sleep(Duration::from_millis(500)).await;
  assert!(conn.exit_status().is_none(), "alive after its thread ended");
  assert!(conn.send(
    &In::Load {
      key: "k".into(),
      engine: "fake".into(),
      params: serde_json::json!({}),
    },
    &[]
  ));
  assert!(conn.send(
    &In::Chat {
      id: 1,
      key: "k".into(),
      request: ask("hello"),
    },
    &[]
  ));
  // A chat naming another load is refused, not answered by this one.
  assert!(conn.send(
    &In::Chat {
      id: 2,
      key: "other".into(),
      request: ask("hello"),
    },
    &[]
  ));
  let mut done = false;
  let mut refused = false;
  while !(done && refused) {
    let ev = tokio::time::timeout(Duration::from_secs(5), conn.recv())
      .await
      .unwrap()
      .unwrap();
    match ev.unwrap().0 {
      Out::Done { id: 1, .. } => done = true,
      Out::Error { id: Some(2), .. } => refused = true,
      _ => {}
    }
  }
}
