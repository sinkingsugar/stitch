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
  // Slowly, 40 seconds of it (a word each 200 ms).
  let reply = vec!["word"; 200].join(" ");
  let s = spec("d", serde_json::json!({"reply": reply}));
  // Dropped after its first word (an interrupted turn drops its future), not
  // while its engine starts, which goes with it.
  let word = tokio::sync::Notify::new();
  let mut on = |u| {
    if matches!(u, Update::Delta(_)) {
      word.notify_one();
    }
  };
  let slow = ask("slow please");
  tokio::select! {
    r = m.chat(&s, slow, vec![], Priority::Interactive, true, &mut on) => {
      panic!("ended before it was dropped: {r:?}")
    }
    () = word.notified() => {}
  }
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
  assert_eq!(a.message.content, format!("{reply} (0 images)"));
  assert!(t.elapsed() < Duration::from_secs(20), "{:?}", t.elapsed());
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

#[tokio::test(flavor = "multi_thread")]
async fn requests_queued_behind_crashes_are_refused_once_quarantined() {
  let dir = tempfile::tempdir().unwrap();
  let m = manager(dir.path(), Duration::from_secs(60));
  let s = spec("q", serde_json::json!({}));
  // Four queued at once, each of which crashes the engine.
  let tasks: Vec<_> = (0..4)
    .map(|_| {
      let (m, s) = (m.clone(), s.clone());
      tokio::spawn(async move {
        m.chat(
          &s,
          ask("crash"),
          vec![],
          Priority::Interactive,
          true,
          &mut |_| {},
        )
        .await
      })
    })
    .collect();
  let mut crashed = 0;
  let mut quarantined = 0;
  for t in tasks {
    match t.await.unwrap() {
      Err(LocalError::Crashed(_)) => crashed += 1,
      Err(LocalError::Quarantined(_)) => quarantined += 1,
      other => panic!("{other:?}"),
    }
  }
  assert_eq!((crashed, quarantined), (2, 2));
  assert_eq!(
    spawned(dir.path()),
    2,
    "no engine started past the quarantine"
  );
}

fn crashes(dir: &Path) -> serde_json::Value {
  let book: serde_json::Value =
    serde_json::from_slice(&std::fs::read(dir.join("state.json")).unwrap()).unwrap();
  book["crashes"].clone()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_first_request_then_a_clean_close_is_no_crash() {
  let dir = tempfile::tempdir().unwrap();
  let s = spec(
    "c",
    serde_json::json!({"reply": "one two three four five six seven"}),
  );
  for _ in 0..3 {
    let m = manager(dir.path(), Duration::from_secs(60));
    assert!(!m.quarantined(&s.key));
    // The first request after the load, dropped: the load is unproven.
    let r = tokio::time::timeout(
      Duration::from_millis(400),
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
    // Closed cleanly (an unload, an idle end, the node stopping).
    m.unload().await;
    assert_eq!(crashes(dir.path()), serde_json::json!({}));
  }
  // Reopened (a node's next start): still nothing counted.
  let m = manager(dir.path(), Duration::from_secs(60));
  assert!(!m.quarantined(&s.key));
  assert_eq!(crashes(dir.path()), serde_json::json!({}));
  // A crash before still counts after a clean failure.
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
  let bad = Spec {
    params: serde_json::json!({"fail": true}),
    ..s.clone()
  };
  let e = m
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
  assert_eq!(
    crashes(dir.path())[&s.key],
    1,
    "the clean failure kept the crash"
  );
}

#[tokio::test(flavor = "multi_thread")]
async fn leaving_the_foreground_during_a_load_stops_before_any_chat() {
  fake_engine();
  let dir = tempfile::tempdir().unwrap();
  let m = Manager::new(
    Arc::new(Conn::in_process),
    dir.path(),
    Duration::from_secs(60),
  );
  let s = spec("f", serde_json::json!({"reply": "late", "load_ms": 800}));
  let task = {
    let (m, s) = (m.clone(), s.clone());
    tokio::spawn(async move {
      m.chat(
        &s,
        ask("hello"),
        vec![],
        Priority::Interactive,
        true,
        &mut |_| {},
      )
      .await
    })
  };
  tokio::time::sleep(Duration::from_millis(200)).await;
  m.set_foreground(false).await;
  let r = task.await.unwrap();
  assert!(matches!(r, Err(LocalError::Suspended)), "{r:?}");
  assert!(!m.is_loaded(&s.key).await);
  assert_eq!(crashes(dir.path()), serde_json::json!({}));

  // A manager made while the app is away refuses, and starts nothing.
  let late_dir = tempfile::tempdir().unwrap();
  let late = manager(late_dir.path(), Duration::from_secs(60));
  late.set_admitted(false);
  let r = late
    .chat(
      &s,
      ask("hello"),
      vec![],
      Priority::Interactive,
      true,
      &mut |_| {},
    )
    .await;
  assert!(matches!(r, Err(LocalError::Suspended)), "{r:?}");
  assert_eq!(spawned(late_dir.path()), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_retired_in_process_engine_is_gone_before_another_loads() {
  // On iOS and visionOS the engine is a thread: it cannot be killed, so a
  // retired one must have ended (joined) before a new one loads, or two
  // models are in the app's memory at once.
  fake_engine();
  let dir = tempfile::tempdir().unwrap();
  let m = Manager::new(
    Arc::new(Conn::in_process),
    dir.path(),
    Duration::from_secs(60),
  );
  let s = spec(
    "r",
    serde_json::json!({"reply": "ok", "load_ms": 800, "tag": "retired-thread"}),
  );
  // Dropped mid-load: that engine is retired.
  let r = tokio::time::timeout(
    Duration::from_millis(200),
    m.chat(
      &s,
      ask("hello"),
      vec![],
      Priority::Interactive,
      true,
      &mut |_| {},
    ),
  )
  .await;
  assert!(r.is_err());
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
  assert_eq!(a.message.content, "ok (0 images)");
  assert_eq!(
    stitch_local::engines::fake_most_alive("retired-thread"),
    1,
    "never two at once"
  );
}

/// The node dies (killed, out of memory, a panic, power lost) during the
/// first request after a load: its future and manager go without any
/// close, as a SIGKILL of the node leaves them.
async fn die_mid_first_request(m: Arc<Manager>, s: &Spec) {
  let r = tokio::time::timeout(
    Duration::from_millis(400),
    m.chat(
      s,
      ask("slow please"),
      vec![],
      Priority::Interactive,
      true,
      &mut |_| {},
    ),
  )
  .await;
  assert!(r.is_err(), "still answering");
  drop(m);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_node_dying_during_a_workers_first_request_is_no_crash() {
  let dir = tempfile::tempdir().unwrap();
  let s = spec(
    "n",
    serde_json::json!({"reply": "one two three four five six seven"}),
  );
  for _ in 0..3 {
    let m = manager(dir.path(), Duration::from_secs(60));
    assert!(!m.quarantined(&s.key), "quarantined by the node's deaths");
    die_mid_first_request(m, &s).await;
  }
  let m = manager(dir.path(), Duration::from_secs(60));
  assert_eq!(crashes(dir.path()), serde_json::json!({}));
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
}

#[tokio::test(flavor = "multi_thread")]
async fn the_app_dying_during_an_in_process_first_request_still_counts() {
  fake_engine();
  let dir = tempfile::tempdir().unwrap();
  let s = spec(
    "p",
    serde_json::json!({"reply": "one two three four five six seven"}),
  );
  let open = || {
    Manager::new(
      Arc::new(Conn::in_process),
      dir.path(),
      Duration::from_secs(60),
    )
  };
  // In process, an engine's abort is the app's end: a launch that finds
  // the marker counts it; twice is a quarantine.
  die_mid_first_request(open(), &s).await;
  let m = open();
  assert_eq!(crashes(dir.path())[&s.key], 1);
  assert!(!m.quarantined(&s.key));
  die_mid_first_request(m, &s).await;
  assert!(open().quarantined(&s.key));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_worker_stopped_from_outside_is_no_crash_and_an_abort_is() {
  let dir = tempfile::tempdir().unwrap();
  let m = manager(dir.path(), Duration::from_secs(60));
  let pid_file = dir.path().join("pid");
  // 30 words, 6 s of answer.
  let words = (0..30)
    .map(|i| format!("w{i}"))
    .collect::<Vec<_>>()
    .join(" ");
  let s = spec(
    "t",
    serde_json::json!({
      "reply": words,
      "pid_file": pid_file.to_str().unwrap(),
    }),
  );
  // SIGTERM (a service manager stopping the node's whole group) during
  // the first request, twice: errors, not counted, no quarantine. (Not
  // SIGINT here: a test run from a script may inherit it ignored.)
  for sig in ["TERM", "TERM"] {
    let _ = std::fs::remove_file(&pid_file);
    let pid_file = pid_file.clone();
    let killer = tokio::spawn(async move {
      loop {
        if let Ok(pid) = std::fs::read_to_string(&pid_file) {
          tokio::time::sleep(Duration::from_millis(300)).await;
          std::process::Command::new("kill")
            .args([format!("-{sig}"), pid])
            .status()
            .unwrap();
          return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
      }
    });
    let e = m
      .chat(
        &s,
        ask("slow please"),
        vec![],
        Priority::Interactive,
        true,
        &mut |_| {},
      )
      .await;
    killer.await.unwrap();
    let Err(LocalError::Crashed(why)) = e else {
      panic!("{e:?}")
    };
    assert!(why.contains("signal"), "{why}");
    assert_eq!(crashes(dir.path()), serde_json::json!({}), "{why}");
  }
  assert!(!m.quarantined(&s.key));
  // An abort still counts.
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
  assert_eq!(crashes(dir.path())[&s.key], 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn background_work_gives_way_to_an_interactive_request() {
  let dir = tempfile::tempdir().unwrap();
  let m = manager(dir.path(), Duration::from_secs(60));
  let words = (0..30)
    .map(|i| format!("w{i}"))
    .collect::<Vec<_>>()
    .join(" ");
  let s = spec("g", serde_json::json!({ "reply": words }));
  // Loaded by a turn.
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
  // A digest on the loaded model, 6 s of generation.
  let background = {
    let (m, s) = (m.clone(), s.clone());
    tokio::spawn(async move {
      let started = std::time::Instant::now();
      let r = m
        .chat(
          &s,
          ask("slow please"),
          vec![],
          Priority::Background,
          false,
          &mut |_| {},
        )
        .await;
      (r, started.elapsed())
    })
  };
  tokio::time::sleep(Duration::from_millis(500)).await;
  let asked = std::time::Instant::now();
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
  assert!(a.message.content.starts_with("w0 w1"), "{a:?}");
  assert!(
    asked.elapsed() < Duration::from_secs(2),
    "the turn waited {:?} behind background work",
    asked.elapsed()
  );
  let (r, took) = background.await.unwrap();
  assert!(matches!(r, Err(LocalError::Preempted(_))), "{r:?}");
  assert!(took < Duration::from_secs(3), "{took:?}");
  // A clean stop: nothing counted, the engine kept.
  assert_eq!(crashes(dir.path()), serde_json::json!({}));
  assert_eq!(spawned(dir.path()), 1);
  // Background work alone still runs to its end.
  let r = m
    .chat(
      &s,
      ask("hello"),
      vec![],
      Priority::Background,
      false,
      &mut |_| {},
    )
    .await
    .unwrap();
  assert!(r.message.content.starts_with("w0 w1"));
}
