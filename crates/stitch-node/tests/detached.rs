//! Detached threads on a running node, against a mock model: approvals
//! with nobody attached, reports to the thread that started them, budgets,
//! cancelling, and resuming after a restart.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[path = "support/restart.rs"]
mod restart_support;
use restart_support::restart;

use serde_json::{Value, json};
use stitch_node::api::{Reply, Request};
use stitch_node::client::Client;
use stitch_node::config::{AppsSettings, Config, ProviderConfig};
use stitch_node::keys::{self, Store};
use stitch_store::{Index, IndexedRecord, RecordRoot, Role};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// Serves `responses` in order, one per connection; records request bodies.
async fn serve<R>(responses: R) -> (String, Arc<Mutex<Vec<Value>>>)
where
  R: IntoIterator<Item = String>,
  R::IntoIter: Send + 'static,
{
  let responses = responses.into_iter();
  let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
  let base = format!("http://{}", listener.local_addr().unwrap());
  let seen = Arc::new(Mutex::new(Vec::new()));
  let log = seen.clone();
  tokio::spawn(async move {
    for response in responses {
      let (mut sock, _) = listener.accept().await.unwrap();
      let mut buf = Vec::new();
      let mut chunk = [0u8; 65536];
      loop {
        let n = sock.read(&mut chunk).await.unwrap();
        buf.extend_from_slice(&chunk[..n]);
        if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
          let head = String::from_utf8_lossy(&buf[..end]).to_ascii_lowercase();
          let len: usize = head
            .lines()
            .find_map(|l| {
              l.strip_prefix("content-length:")
                .map(|v| v.trim().parse().unwrap())
            })
            .unwrap_or(0);
          while buf.len() < end + 4 + len {
            let n = sock.read(&mut chunk).await.unwrap();
            buf.extend_from_slice(&chunk[..n]);
          }
          log
            .lock()
            .unwrap()
            .push(serde_json::from_slice(&buf[end + 4..end + 4 + len]).unwrap());
          break;
        }
      }
      if response == HANG {
        // A model call that never answers (a long first step): the
        // connection is held open, unanswered.
        tokio::spawn(async move {
          let _held = sock;
          std::future::pending::<()>().await;
        });
        continue;
      }
      sock.write_all(response.as_bytes()).await.unwrap();
      sock.shutdown().await.unwrap();
    }
  });
  (base, seen)
}

/// A response `serve` never gives: that model call hangs.
const HANG: &str = "HANG";

fn sse(events: Vec<(&str, Value)>) -> String {
  let body: String = events
    .iter()
    .map(|(n, d)| format!("event: {n}\ndata: {d}\n\n"))
    .collect();
  format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n{body}")
}

fn tool_use(id: &str, command: &str) -> String {
  tool_use_in(id, command, 50)
}

/// `tool_use`, its prompt `input_tokens` long (what it costs).
fn tool_use_in(id: &str, command: &str, input_tokens: u64) -> String {
  call_in(id, "shell_run", json!({"command": command}), input_tokens)
}

/// A call of tool `name` with `input`.
fn call_in(id: &str, name: &str, input: Value, input_tokens: u64) -> String {
  sse(vec![
    (
      "message_start",
      json!({"type": "message_start", "message": {"model": "claude-opus-5-5", "usage": {"input_tokens": input_tokens}}}),
    ),
    (
      "content_block_start",
      json!({"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": id, "name": name, "input": {}}}),
    ),
    (
      "content_block_delta",
      json!({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": input.to_string()}}),
    ),
    (
      "content_block_stop",
      json!({"type": "content_block_stop", "index": 0}),
    ),
    (
      "message_delta",
      json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 20}}),
    ),
    ("message_stop", json!({"type": "message_stop"})),
  ])
}

fn answer(text: &str) -> String {
  answer_in(text, 80)
}

/// `answer`, its prompt `input_tokens` long (what it costs).
fn answer_in(text: &str, input_tokens: u64) -> String {
  sse(vec![
    (
      "message_start",
      json!({"type": "message_start", "message": {"model": "claude-opus-5-5", "usage": {"input_tokens": input_tokens}}}),
    ),
    (
      "content_block_start",
      json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
    ),
    (
      "content_block_delta",
      json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}}),
    ),
    (
      "content_block_stop",
      json!({"type": "content_block_stop", "index": 0}),
    ),
    (
      "message_delta",
      json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 5}}),
    ),
    ("message_stop", json!({"type": "message_stop"})),
  ])
}

fn setup(data: &Path, home: &Path, anthropic: &str) {
  let mut c = Config {
    node: Some("mbp".into()),
    discovery: Some("local".into()),
    sync_interval_secs: Some(0),
    // No titles asked of the mock model: its answers go in order.
    threads: Some(stitch_node::config::ThreadSettings {
      titles: Some(false),
      ..Default::default()
    }),
    // The approvals tested here are of commands the sandbox would let run.
    shell: Some(stitch_node::config::ShellSettings {
      approval: Some("ask".into()),
      ..Default::default()
    }),
    // Apps not served: a test node never takes the fixed port 7177.
    apps: Some(AppsSettings {
      port: Some(0),
      ..Default::default()
    }),
    ..Config::default()
  };
  c.providers.insert(
    "anthropic".into(),
    ProviderConfig {
      kind: "anthropic".into(),
      base_url: Some(anthropic.into()),
      ..ProviderConfig::default()
    },
  );
  c.save(data).unwrap();
  keys::set(data, "anthropic", "sk-test", Store::File).unwrap();
  let root = RecordRoot::init(home, "home".parse().unwrap(), Role::Home).unwrap();
  Index::open(&data.join("index.sqlite"))
    .unwrap()
    .refresh(&root)
    .unwrap();
}

/// The records of `kind` in the home workspace, read from its files.
fn records(home: &Path, kind: &str) -> Vec<IndexedRecord> {
  let root = RecordRoot::open(home).unwrap();
  let mut index = Index::open_in_memory().unwrap();
  index.refresh(&root).unwrap();
  index.records(Some(kind)).unwrap()
}

/// Waits until `f` gives something.
async fn until<T>(what: &str, mut f: impl FnMut() -> Option<T>) -> T {
  for _ in 0..200 {
    if let Some(v) = f() {
      return v;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
  }
  panic!("timed out waiting for {what}");
}

/// Allows a question. The test reads questions from disk, where the node
/// writes one a moment before its own index has it; an answer in that gap
/// is refused as "no thread … here" (nothing a client sees: they list what
/// the node's index holds), so ask again until the node knows it.
async fn answer_when_known(c: &mut Client, question: &str) {
  for _ in 0..200 {
    let reply = c
      .request(&Request::Answer {
        question: question.into(),
        allow: true,
        reason: None,
        always: false,
      })
      .await;
    match reply {
      Ok(_) => return,
      Err(e) if e.to_string().contains("no thread") => {
        tokio::time::sleep(Duration::from_millis(50)).await
      }
      Err(e) => panic!("{e}"),
    }
  }
  panic!("the node never knew {question}");
}

fn refs(home: &Path, r: &IndexedRecord, rel: &str) -> Option<String> {
  let root = RecordRoot::open(home).unwrap();
  root
    .read_record(&r.id)
    .unwrap()
    .refs
    .first(rel)
    .map(|x| x.id.to_string())
}

fn detach(goal: &str, parent: Option<&str>, tokens: Option<u64>) -> Request {
  Request::Detach {
    goal: goal.into(),
    model: None,
    repo: None,
    cwd: None,
    parent: parent.map(str::to_owned),
    budget_usd: None,
    budget_tokens: tokens,
    budget_minutes: None,
    max_steps: None,
    global: false,
    node: None,
    context: None,
    no_tools: false,
    tools: Vec::new(),
    skills: Vec::new(),
    keep: false,
    memory: false,
    read_only: false,
    scopes: Vec::new(),
    ttl_secs: None,
  }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_detached_thread_asks_works_reports_and_wakes_its_parent() {
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let made = d.join("made.txt");
  let (base, sent) = serve(vec![
    answer("Parent here."),
    tool_use("t1", &format!("touch '{}'", made.display())),
    answer("Made the file."),
    answer("Noted: the file is there."),
  ])
  .await;
  let (data, home) = (d.join("data"), d.join("home"));
  setup(&data, &home, &base);
  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();

  let parent_chat = Request::Chat {
    thread: None,
    text: "I am the parent".into(),
    attachments: vec![],
    model: None,
    repo: None,
    cwd: None,
    global: false,
    env: Vec::new(),
    tools: Vec::new(),
    skills: Vec::new(),
    place: None,
    memory: None,
    end_user: None,
    node: None,
    spoken: false,
    scopes: Vec::new(),
    ttl_secs: None,
  };
  let Reply::ChatDone { thread: parent, .. } = c.chat(&parent_chat, |_| None).await.unwrap() else {
    panic!()
  };
  let Reply::Detached(child) = c
    .request(&detach("Make the file", Some(&parent), None))
    .await
    .unwrap()
  else {
    panic!()
  };

  // The write needs approval; with nobody attached it becomes a question.
  let q = until("the question", || {
    records(&home, "question")
      .into_iter()
      .find(|q| refs(&home, q, "thread").as_deref() == Some(child.as_str()))
  })
  .await;
  assert_eq!(q.fields["approval"], true);
  assert!(q.title.as_deref().unwrap().starts_with("Run `touch"));
  assert!(!made.exists());
  answer_when_known(&mut c, &q.id.to_string()).await;

  // It runs, finishes and reports to its parent.
  let report = until("the report", || {
    records(&home, "report")
      .into_iter()
      .find(|r| refs(&home, r, "thread").as_deref() == Some(child.as_str()))
  })
  .await;
  assert!(made.exists());
  assert_eq!(report.fields["outcome"], "done");
  assert_eq!(
    refs(&home, &report, "reports-to").as_deref(),
    Some(parent.as_str())
  );
  let body = RecordRoot::open(&home)
    .unwrap()
    .read_record(&report.id)
    .unwrap()
    .body;
  assert!(body.contains("Made the file."), "{body}");
  let thread = records(&home, "thread")
    .into_iter()
    .find(|t| t.id.as_str() == child)
    .unwrap();
  assert_eq!(thread.fields["detached"], true);
  assert_eq!(thread.fields["goal"], "Make the file");
  assert_eq!(
    refs(&home, &thread, "spawned-by").as_deref(),
    Some(parent.as_str())
  );

  // The parent's agent was woken with the report.
  until("the parent's wake", || {
    (sent.lock().unwrap().len() >= 4).then_some(())
  })
  .await;
  let wake = sent.lock().unwrap()[3].clone();
  let last = wake["messages"].as_array().unwrap().last().unwrap().clone();
  let text = last["content"][0]["text"].as_str().unwrap();
  assert!(
    text.starts_with("[Report ") && text.contains("# Make the file: done"),
    "{text}"
  );
  assert!(text.contains("Made the file."));
  // The detached thread's own prompt says it runs on its own.
  assert!(
    sent.lock().unwrap()[1]["system"][0]["text"]
      .as_str()
      .unwrap()
      .contains("running detached")
  );

  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();
}

/// A spawned thread that ends a turn waiting on its own wake-up (CI, say)
/// has not said its last word: that report is kept, waking nobody. The
/// turn its wake-up fires, setting none, wakes the parent, once, with that
/// report alone (issue 2026-12-04T211555Z-beast-94h8: a fixer's parent
/// woken by every interim turn, to answer `[nothing new]`).
#[tokio::test(flavor = "multi_thread")]
async fn only_a_threads_turn_with_no_wake_up_to_come_wakes_its_parent() {
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let (base, sent) = serve(vec![
    answer("Parent here."),
    call_in(
      "w1",
      "wake_at",
      json!({"minutes": 0.03, "note": "See whether CI passed."}),
      50,
    ),
    answer("Waiting for CI."),
    answer("CI passed: landed."),
    answer("Noted."),
  ])
  .await;
  let (data, home) = (d.join("data"), d.join("home"));
  setup(&data, &home, &base);
  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();
  let parent_chat = Request::Chat {
    thread: None,
    text: "I am the parent".into(),
    attachments: vec![],
    model: None,
    repo: None,
    cwd: None,
    global: false,
    env: Vec::new(),
    tools: Vec::new(),
    skills: Vec::new(),
    place: None,
    memory: None,
    end_user: None,
    node: None,
    spoken: false,
    scopes: Vec::new(),
    ttl_secs: None,
  };
  let Reply::ChatDone { thread: parent, .. } = c.chat(&parent_chat, |_| None).await.unwrap() else {
    panic!()
  };
  let Reply::Detached(child) = c
    .request(&detach("Land the fix", Some(&parent), None))
    .await
    .unwrap()
  else {
    panic!()
  };
  let reports = || {
    let mut r: Vec<IndexedRecord> = records(&home, "report")
      .into_iter()
      .filter(|r| refs(&home, r, "thread").as_deref() == Some(child.as_str()))
      .collect();
    r.sort_by_key(|r| r.created);
    r
  };
  let two = until("both reports", || {
    let r = reports();
    (r.len() >= 2).then_some(r)
  })
  .await;
  assert_eq!(two[0].fields["outcome"], "done");
  assert_eq!(
    two[0].fields.get("wake"),
    Some(&json!(false)),
    "waiting on its wake-up: kept"
  );
  assert_eq!(two[1].fields["outcome"], "done");
  assert_eq!(two[1].fields.get("wake"), None, "its last word wakes");
  // The parent is woken once, with the last report alone.
  until("the parent's wake", || {
    (sent.lock().unwrap().len() >= 5).then_some(())
  })
  .await;
  let wake = sent.lock().unwrap()[4].to_string();
  assert!(wake.contains("CI passed: landed."), "{wake}");
  assert!(!wake.contains("Waiting for CI."), "{wake}");
  tokio::time::sleep(Duration::from_secs(1)).await;
  assert_eq!(sent.lock().unwrap().len(), 5, "woken once");

  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn budgets_stop_threads_and_cancelling_closes_their_questions() {
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let (base, sent) = serve(vec![
    // Over budget after one step (70 tokens of 10).
    tool_use("t1", "echo allowed"),
    // Waits for an approval, then is cancelled.
    tool_use("t2", "touch /nonexistent/never"),
  ])
  .await;
  let (data, home) = (d.join("data"), d.join("home"));
  setup(&data, &home, &base);
  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();

  let Reply::Detached(cheap) = c
    .request(&detach("Spend little", None, Some(10)))
    .await
    .unwrap()
  else {
    panic!()
  };
  let report = until("the budget report", || {
    records(&home, "report")
      .into_iter()
      .find(|r| refs(&home, r, "thread").as_deref() == Some(cheap.as_str()))
  })
  .await;
  assert_eq!(report.fields["outcome"], "over-budget");
  assert_eq!(
    sent.lock().unwrap().len(),
    1,
    "no model call after the budget ran out"
  );

  let Reply::Detached(slow) = c.request(&detach("Wait for me", None, None)).await.unwrap() else {
    panic!()
  };
  let q = until("the question", || {
    records(&home, "question")
      .into_iter()
      .find(|q| refs(&home, q, "thread").as_deref() == Some(slow.as_str()))
  })
  .await;
  c.request(&Request::Cancel {
    thread: slow.clone(),
  })
  .await
  .unwrap();
  let report = until("the cancel report", || {
    records(&home, "report")
      .into_iter()
      .find(|r| refs(&home, r, "thread").as_deref() == Some(slow.as_str()))
  })
  .await;
  assert_eq!(report.fields["outcome"], "cancelled");
  // Its question is closed, so it leaves the attention list.
  let closed = records(&home, "answer")
    .into_iter()
    .any(|a| refs(&home, &a, "answers").as_deref() == Some(q.id.as_str()));
  assert!(closed);
  assert!(
    c.request(&Request::Cancel { thread: slow }).await.is_err(),
    "not running any more"
  );

  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();
}

/// A cancel that stops a turn the user typed before its first step was
/// written keeps their message in the thread (issue
/// 2026-12-11T081822Z-mbp-hmqk: a chat typed on another node was
/// cancelled during its first model call, and the message, written only
/// with that step, was lost).
#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_before_the_first_step_keeps_the_users_message() {
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let (base, sent) = serve(vec![answer("Done the first time."), HANG.into()]).await;
  let (data, home) = (d.join("data"), d.join("home"));
  setup(&data, &home, &base);
  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();

  let Reply::Detached(t) = c.request(&detach("Say it", None, None)).await.unwrap() else {
    panic!()
  };
  until("its first report", || {
    records(&home, "report")
      .into_iter()
      .find(|r| refs(&home, r, "thread").as_deref() == Some(t.as_str()))
  })
  .await;
  // The user writes in it: a turn of its own, whose model call hangs.
  c.request(&Request::Send {
    thread: t.clone(),
    text: "very weird, it's one I used often".into(),
    from: None,
    keep: false,
    interject: true,
    scopes: Vec::new(),
  })
  .await
  .unwrap();
  until("its model call", || {
    (sent.lock().unwrap().len() >= 2).then_some(())
  })
  .await;
  c.request(&Request::Cancel { thread: t.clone() })
    .await
    .unwrap();
  let read = Request::Transcript {
    thread: t.clone(),
    after: None,
    before: None,
    tail: None,
  };
  let mut last = Value::Null;
  for _ in 0..100 {
    let Reply::Lines(l) = c.request(&read).await.unwrap() else {
      panic!()
    };
    last = serde_json::from_str(&l[0]).unwrap();
    let kept = last["entries"]
      .as_array()
      .unwrap()
      .iter()
      .any(|e| e["kind"] == "user" && e["text"] == "very weird, it's one I used often");
    if kept {
      break;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
  }
  let entries = last["entries"].as_array().unwrap();
  assert!(
    entries
      .iter()
      .any(|e| e["kind"] == "user" && e["text"] == "very weird, it's one I used often"),
    "the user's message is kept: {last}"
  );

  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();
}

/// The default mode where shells can be sandboxed: a write runs at once,
/// a push asks.
#[tokio::test(flavor = "multi_thread")]
async fn in_the_sandbox_a_write_runs_and_a_push_asks() {
  // Linux needs the shell helper, which this test binary has not beside it.
  if stitch_shell::Sandbox::available(None).is_err() {
    eprintln!("no sandbox for this test here");
    return;
  }
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let made = d.join("made.txt");
  let (base, _) = serve(vec![
    tool_use("t1", &format!("touch '{}'", made.display())),
    tool_use("t2", &format!("cd '{}' && git push", d.display())),
  ])
  .await;
  let (data, home) = (d.join("data"), d.join("home"));
  setup(&data, &home, &base);
  let mut config = Config::load(&data).unwrap();
  config.shell = None;
  config.save(&data).unwrap();
  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();

  let Reply::Detached(t) = c
    .request(&detach("Make and push", None, None))
    .await
    .unwrap()
  else {
    panic!()
  };
  let q = until("the push's question", || {
    records(&home, "question")
      .into_iter()
      .find(|q| refs(&home, q, "thread").as_deref() == Some(t.as_str()))
  })
  .await;
  assert!(made.exists(), "the write ran without asking");
  assert!(
    q.title.as_deref().unwrap().contains("git push"),
    "{:?}",
    q.title
  );
  assert_eq!(
    records(&home, "question")
      .iter()
      .filter(|q| refs(&home, q, "thread").as_deref() == Some(t.as_str()))
      .count(),
    1,
    "only the push asked"
  );
  c.request(&Request::Cancel { thread: t }).await.unwrap();
  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_chat_waiting_for_another_turn_can_be_interrupted_unsent() {
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  // The detached turn waits for an approval, holding its thread.
  let (base, sent) = serve(vec![tool_use("t1", "touch /nonexistent/never")]).await;
  let (data, home) = (d.join("data"), d.join("home"));
  setup(&data, &home, &base);
  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();
  let Reply::Detached(busy) = c.request(&detach("Hold on", None, None)).await.unwrap() else {
    panic!()
  };
  until("the question", || {
    records(&home, "question")
      .into_iter()
      .find(|q| refs(&home, q, "thread").as_deref() == Some(busy.as_str()))
  })
  .await;

  let mut chat = Client::connect(&data).await.unwrap();
  let req = Request::Chat {
    thread: Some(busy.clone()),
    text: "how is it going?".into(),
    attachments: Vec::new(),
    model: None,
    repo: None,
    cwd: None,
    global: false,
    env: Vec::new(),
    tools: Vec::new(),
    skills: Vec::new(),
    place: None,
    memory: None,
    end_user: None,
    node: None,
    spoken: false,
    scopes: Vec::new(),
    ttl_secs: None,
  };
  let (to_chat, outgoing) = tokio::sync::mpsc::unbounded_channel();
  let mut waited = false;
  let done = tokio::time::timeout(
    Duration::from_secs(10),
    chat.chat_with(&req, Some(outgoing), |r| {
      if let Reply::Waiting(true) = r {
        waited = true;
        let _ = to_chat.send(Request::Interrupt);
      }
      None
    }),
  )
  .await
  .expect("the interrupt ends the wait")
  .unwrap();
  assert!(waited, "told it waits");
  assert!(matches!(done, Reply::Unsent), "{done:?}");
  assert_eq!(sent.lock().unwrap().len(), 1, "no model call for it");

  c.request(&Request::Cancel { thread: busy }).await.unwrap();
  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();
}

/// A chat sent to a thread whose turn runs here (one a job's note woke)
/// goes into that turn, woven in between its steps with what its client
/// queued meanwhile, and ends with it: no turn of its own (2026-10-21,
/// four messages queued behind such a turn were never seen by it).
#[tokio::test(flavor = "multi_thread")]
async fn a_chat_waiting_for_another_turn_is_woven_into_it_with_what_was_queued() {
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let (base, sent) = serve(vec![
    tool_use("t1", "touch /nonexistent/never"),
    answer("Got both."),
    answer("Should never be asked."),
  ])
  .await;
  let (data, home) = (d.join("data"), d.join("home"));
  setup(&data, &home, &base);
  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();
  let Reply::Detached(busy) = c.request(&detach("Hold on", None, None)).await.unwrap() else {
    panic!()
  };
  let q = until("the question", || {
    records(&home, "question")
      .into_iter()
      .find(|q| refs(&home, q, "thread").as_deref() == Some(busy.as_str()))
  })
  .await;

  let waited = Arc::new(std::sync::atomic::AtomicBool::new(false));
  let (to_chat, outgoing) = tokio::sync::mpsc::unbounded_channel();
  let chatting = tokio::spawn({
    let (data, busy, waited) = (data.clone(), busy.clone(), waited.clone());
    async move {
      let mut chat = Client::connect(&data).await.unwrap();
      let req = Request::Chat {
        thread: Some(busy),
        text: "first".into(),
        attachments: Vec::new(),
        model: None,
        repo: None,
        cwd: None,
        global: false,
        env: Vec::new(),
        tools: Vec::new(),
        skills: Vec::new(),
        place: None,
        memory: None,
        end_user: None,
        node: None,
        spoken: false,
        scopes: Vec::new(),
        ttl_secs: None,
      };
      let mut woven = Vec::new();
      let done = chat
        .chat_with(&req, Some(outgoing), |r| {
          match r {
            Reply::Waiting(true) => {
              waited.store(true, std::sync::atomic::Ordering::SeqCst);
              let _ = to_chat.send(Request::Interject {
                id: 1,
                text: "queued one".into(),
                attachments: Vec::new(),
                scopes: Vec::new(),
              });
            }
            Reply::Woven(ids) => woven.extend(ids.iter().copied()),
            _ => {}
          }
          None
        })
        .await;
      (done, woven)
    }
  });
  until("told it waits", || {
    waited
      .load(std::sync::atomic::Ordering::SeqCst)
      .then_some(())
  })
  .await;
  tokio::time::sleep(Duration::from_millis(500)).await;
  c.request(&Request::Answer {
    question: q.id.to_string(),
    allow: false,
    reason: None,
    always: false,
  })
  .await
  .unwrap();
  let (done, mut woven) = tokio::time::timeout(Duration::from_secs(20), chatting)
    .await
    .expect("the chat ended with the turn it went into")
    .unwrap();
  let done = done.unwrap();
  let Reply::ChatDone { stop, thread, .. } = &done else {
    panic!("{done:?}")
  };
  assert_eq!(stop, "woven");
  assert_eq!(thread, &busy);
  woven.sort();
  assert_eq!(woven, vec![0, 1], "both said woven");
  tokio::time::sleep(Duration::from_millis(500)).await;
  let bodies = sent.lock().unwrap().clone();
  assert_eq!(bodies.len(), 2, "no turn of its own");
  let last = bodies.last().unwrap().to_string();
  assert!(
    last.contains("first") && last.contains("queued one"),
    "{last}"
  );

  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();
}

/// A client that leaves while its message waits for another turn on the
/// thread (a TUI quit or killed) takes its message with it: it was sent
/// later, when that turn ended, to no one (2026-10-21).
#[tokio::test(flavor = "multi_thread")]
async fn a_chat_waiting_for_another_turn_is_unsent_when_its_client_leaves() {
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  // The detached turn asks for a command, is told no, and ends.
  let (base, sent) = serve(vec![
    tool_use("t1", "touch /nonexistent/never"),
    answer("Not run."),
    answer("Should never be asked."),
  ])
  .await;
  let (data, home) = (d.join("data"), d.join("home"));
  setup(&data, &home, &base);
  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();
  let Reply::Detached(busy) = c.request(&detach("Hold on", None, None)).await.unwrap() else {
    panic!()
  };
  let q = until("the question", || {
    records(&home, "question")
      .into_iter()
      .find(|q| refs(&home, q, "thread").as_deref() == Some(busy.as_str()))
  })
  .await;

  let waited = Arc::new(std::sync::atomic::AtomicBool::new(false));
  let chatting = tokio::spawn({
    let (data, busy, waited) = (data.clone(), busy.clone(), waited.clone());
    async move {
      let mut chat = Client::connect(&data).await.unwrap();
      let req = Request::Chat {
        thread: Some(busy),
        text: "sent to no one".into(),
        attachments: Vec::new(),
        model: None,
        repo: None,
        cwd: None,
        global: false,
        env: Vec::new(),
        tools: Vec::new(),
        skills: Vec::new(),
        place: None,
        memory: None,
        end_user: None,
        node: None,
        spoken: false,
        scopes: Vec::new(),
        ttl_secs: None,
      };
      let _ = chat
        .chat_with(&req, None, |r| {
          if let Reply::Waiting(true) = r {
            waited.store(true, std::sync::atomic::Ordering::SeqCst);
          }
          None
        })
        .await;
    }
  });
  until("told it waits", || {
    waited
      .load(std::sync::atomic::Ordering::SeqCst)
      .then_some(())
  })
  .await;
  // The client goes (its connection closes), then the other turn ends.
  chatting.abort();
  let _ = chatting.await;
  tokio::time::sleep(Duration::from_millis(300)).await;
  c.request(&Request::Answer {
    question: q.id.to_string(),
    allow: false,
    reason: None,
    always: false,
  })
  .await
  .unwrap();
  until("the other turn's end", || {
    (sent.lock().unwrap().len() >= 2).then_some(())
  })
  .await;
  tokio::time::sleep(Duration::from_secs(2)).await;
  assert_eq!(sent.lock().unwrap().len(), 2, "no model call for it");

  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restarted_node_resumes_and_finds_its_question() {
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let made = d.join("after-restart.txt");
  let command = format!("touch '{}'", made.display());
  let (base, sent) = serve(vec![
    tool_use("t1", &command),
    // After the restart its step is replayed, not asked again.
    answer("Done after a restart."),
  ])
  .await;
  let (data, home) = (d.join("data"), d.join("home"));
  setup(&data, &home, &base);
  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();
  let Reply::Detached(thread) = c
    .request(&detach("Survive a restart", None, None))
    .await
    .unwrap()
  else {
    panic!()
  };
  let q = until("the question", || {
    records(&home, "question")
      .into_iter()
      .find(|q| refs(&home, q, "thread").as_deref() == Some(thread.as_str()))
  })
  .await;
  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();

  // Answered while the node was down (as sync would bring it): the loop
  // that resumes finds its question answered before it asks again.
  let node_name: stitch_records::NodeName = "mbp".parse().unwrap();
  let answer =
    stitch_records::Draft::new("answer", stitch_records::Author::user(node_name.clone()))
      .unwrap()
      .field("choice", "allow")
      .unwrap()
      .reference("answers", stitch_records::Ref::to(q.id.clone()))
      .unwrap();
  RecordRoot::open(&home)
    .unwrap()
    .publish(&node_name, answer)
    .unwrap();
  let node = restart(&data).await;
  let mut c = Client::connect(&data).await.unwrap();
  let report = until("the report", || {
    records(&home, "report")
      .into_iter()
      .find(|r| refs(&home, r, "thread").as_deref() == Some(thread.as_str()))
  })
  .await;
  assert_eq!(report.fields["outcome"], "done");
  assert!(made.exists());
  // One question in all: the resumed loop found the old one.
  let questions = records(&home, "question")
    .into_iter()
    .filter(|q| refs(&home, q, "thread").as_deref() == Some(thread.as_str()))
    .count();
  assert_eq!(questions, 1);
  assert_eq!(sent.lock().unwrap().len(), 2, "the step was replayed");
  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();
}

/// A thread waiting on an approval when its node stops resumes with the
/// same call and the same question, not a new model call (which may ask
/// for something else, as a real model did, losing the user's answer):
/// answered after the restart, the very command it asked for runs.
#[tokio::test(flavor = "multi_thread")]
async fn a_thread_resumed_after_a_restart_replays_its_waiting_call() {
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let made = d.join("asked-before.txt");
  let command = format!("touch '{}'", made.display());
  let (base, sent) = serve(vec![
    tool_use("t1", &command),
    // What a new model call after the restart would get: no call at all
    // (so the command would never run).
    answer("Done."),
  ])
  .await;
  let (data, home) = (d.join("data"), d.join("home"));
  setup(&data, &home, &base);
  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();
  let Reply::Detached(thread) = c
    .request(&detach("Replay after a restart", None, None))
    .await
    .unwrap()
  else {
    panic!()
  };
  let q = until("the question", || {
    records(&home, "question")
      .into_iter()
      .find(|q| refs(&home, q, "thread").as_deref() == Some(thread.as_str()))
  })
  .await;
  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();

  // Back, it waits on the same question; the user answers it then.
  let node = restart(&data).await;
  let mut c = Client::connect(&data).await.unwrap();
  tokio::time::sleep(Duration::from_secs(2)).await;
  assert_eq!(
    sent.lock().unwrap().len(),
    1,
    "no model call before the answer"
  );
  c.request(&Request::Answer {
    question: q.id.to_string(),
    allow: true,
    reason: None,
    always: false,
  })
  .await
  .unwrap();
  until("the command it asked for", || made.exists().then_some(())).await;
  let questions: Vec<_> = records(&home, "question")
    .into_iter()
    .filter(|r| refs(&home, r, "thread").as_deref() == Some(thread.as_str()))
    .collect();
  assert_eq!(questions.len(), 1, "asked once: {questions:?}");
  until("the report", || {
    records(&home, "report")
      .into_iter()
      .find(|r| refs(&home, r, "thread").as_deref() == Some(thread.as_str()))
  })
  .await;
  // The model's next call reads the call it made before the restart.
  let model_calls = sent.lock().unwrap().clone();
  assert_eq!(model_calls.len(), 2);
  let last = model_calls[1].to_string();
  assert!(last.contains("\"t1\""), "{last}");
  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();
}

/// Issue vr5n (2026-12-23): a command its node restarted in was run a
/// second time when the thread resumed, in a fresh shell (edits applied
/// twice, commits repeated). It is run once: its result says the restart
/// interrupted it, and the thread goes on. So a command that stops its
/// node (`pkill -f "stitch node"`, a SIGTERM, as clean a stop as a Stop
/// request: issue n6rx) cannot stop it again at every start.
///
/// One worker, as a small runner or container has (issue svf3,
/// 2026-11-22): the turn the note of the cut shells starts runs before
/// the resumed loop (the task spawned last runs first) unless the
/// resumed loop takes notes from the start; with more workers it was a
/// race, the call's step moot and its result never told.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn a_command_the_node_stops_in_is_not_run_again() {
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let runs = d.join("runs.txt");
  let command = format!("echo run >> '{}'; sleep 60", runs.display());
  let (base, sent) = serve(vec![tool_use("t1", &command), answer("Done.")]).await;
  let (data, home) = (d.join("data"), d.join("home"));
  setup(&data, &home, &base);
  let ran = || {
    std::fs::read_to_string(&runs)
      .map(|t| t.lines().count())
      .unwrap_or(0)
  };
  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();
  let Reply::Detached(t) = c
    .request(&detach("Stop the node", None, None))
    .await
    .unwrap()
  else {
    panic!()
  };
  let q = until("the question", || {
    records(&home, "question")
      .into_iter()
      .find(|q| refs(&home, q, "thread").as_deref() == Some(t.as_str()))
  })
  .await;
  answer_when_known(&mut c, q.id.as_str()).await;
  until("its run", || (ran() == 1).then_some(())).await;
  // Marked as entered before it was typed: were it to ask the user through
  // the node now, it would not be replayed either.
  let kept = Index::open(&data.join("index.sqlite"))
    .unwrap()
    .local(&format!("pending-step:{t}"))
    .unwrap()
    .unwrap();
  let kept: Value = serde_json::from_str(&kept).unwrap();
  assert_eq!(kept["entered"], "t1", "{kept}");
  // The node stops (cleanly) while it runs.
  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();
  let node = restart(&data).await;
  let mut c = Client::connect(&data).await.unwrap();
  let report = until("the report", || {
    records(&home, "report")
      .into_iter()
      .find(|r| refs(&home, r, "thread").as_deref() == Some(t.as_str()))
  })
  .await;
  assert_eq!(ran(), 1, "not run again");
  let body = RecordRoot::open(&home)
    .unwrap()
    .read_record(&report.id)
    .unwrap()
    .body;
  // Its only call failed (not run again), so it reports not done.
  assert_eq!(report.fields["outcome"], "not-done", "{body}");
  assert!(body.contains("Done."), "{body}");
  let model_calls = sent.lock().unwrap().clone();
  assert_eq!(model_calls.len(), 2);
  let last = model_calls[1].to_string();
  assert!(last.contains("interrupted: the node"), "{last}");
  assert!(last.contains("not run again"), "{last}");
  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();
}

/// `setup`, with commands run unasked.
fn setup_allowing(data: &Path, home: &Path, anthropic: &str) {
  setup(data, home, anthropic);
  let mut c = Config::load(data).unwrap();
  c.shell.as_mut().unwrap().approval = Some("allow".into());
  c.save(data).unwrap();
}

/// A model that never ends its turn: every answer is another short command,
/// the `i`-th writing its number to `runs`, until `done` (a second each, so
/// no test comes to a turn's step limit, where it would ask the user).
fn never_idle(
  runs: &Path,
  done: &Arc<std::sync::atomic::AtomicBool>,
) -> impl Iterator<Item = String> + Send + 'static {
  let (runs, done) = (runs.to_owned(), done.clone());
  (0..).map(move |i| {
    if done.load(std::sync::atomic::Ordering::SeqCst) {
      answer("Done at last.")
    } else {
      tool_use(
        &format!("n{i}"),
        &format!("echo {i} >> '{}'; sleep 1", runs.display()),
      )
    }
  })
}

fn lines_of(file: &Path) -> Vec<String> {
  std::fs::read_to_string(file)
    .map(|t| t.lines().map(str::to_owned).collect())
    .unwrap_or_default()
}

async fn pending_stop(c: &mut Client) -> String {
  let Reply::Status { pending, .. } = c.request(&Request::Status).await.unwrap() else {
    panic!()
  };
  pending.unwrap_or_default()
}

/// Issue 3nsr: a new build waited 9 to 13 hours for a node whose detached
/// threads were never all idle. Past its notice the threads are held at
/// their next step, the node restarts, and they go on from there: no model
/// call or command cut or run again.
#[tokio::test(flavor = "multi_thread")]
async fn a_thread_never_idle_is_held_at_a_step_for_a_new_build() {
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let runs = d.join("runs.txt");
  let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
  let (base, sent) = serve(never_idle(&runs, &done)).await;
  let (data, home) = (d.join("data"), d.join("home"));
  setup_allowing(&data, &home, &base);
  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();
  let Reply::Detached(t) = c.request(&detach("Never idle", None, None)).await.unwrap() else {
    panic!()
  };
  until("its first commands", || {
    (lines_of(&runs).len() >= 2).then_some(())
  })
  .await;
  // The bound is far: what stops the node is the hold.
  let restart_it =
    node.restart_when_idle_noticing(Duration::from_secs(600), Duration::from_secs(4));
  restart_it("build new installed".into());
  // Until the notice it only waits: the thread works on.
  let before = lines_of(&runs).len();
  tokio::time::sleep(Duration::from_secs(2)).await;
  assert!(lines_of(&runs).len() > before, "held before the notice");
  let why = tokio::time::timeout(Duration::from_secs(20), node.wait_restart())
    .await
    .expect("a thread that is never idle kept the restart waiting past its notice")
    .unwrap()
    .expect("a restart");
  assert_eq!(why.why, "build new installed");
  let ran = lines_of(&runs);
  assert_eq!(
    sent.lock().unwrap().len(),
    ran.len(),
    "every model call was answered and its command run"
  );
  let reports = || {
    records(&home, "report")
      .into_iter()
      .filter(|r| refs(&home, r, "thread").as_deref() == Some(t.as_str()))
      .collect::<Vec<_>>()
  };
  assert!(reports().is_empty(), "held, not ended");

  done.store(true, std::sync::atomic::Ordering::SeqCst);
  let node = restart(&data).await;
  let mut c = Client::connect(&data).await.unwrap();
  let report = until("the report", || reports().pop()).await;
  assert_eq!(report.fields["outcome"], "done");
  // Each command once, in order.
  let ran_after = lines_of(&runs);
  let want: Vec<String> = (0..ran_after.len()).map(|i| i.to_string()).collect();
  assert_eq!(ran_after, want);
  assert!(ran_after.len() >= ran.len());
  let calls = sent.lock().unwrap().clone();
  // The next call after the restart has the last step before it, whole.
  let next = calls[ran.len()].to_string();
  assert!(next.contains(&format!("\"n{}\"", ran.len() - 1)), "{next}");
  assert!(
    calls
      .iter()
      .all(|c| !c.to_string().contains("interrupted: the node")),
    "nothing was cut"
  );
  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();
}

/// A chat's message, typed into `thread` or a new one.
fn typed(thread: Option<&str>, text: &str) -> Request {
  Request::Chat {
    thread: thread.map(str::to_owned),
    text: text.into(),
    attachments: vec![],
    model: None,
    repo: None,
    cwd: None,
    global: false,
    env: Vec::new(),
    tools: Vec::new(),
    skills: Vec::new(),
    place: None,
    memory: None,
    end_user: None,
    node: None,
    spoken: false,
    scopes: Vec::new(),
    ttl_secs: None,
  }
}

/// A node whose thread `thread` is held for a new build, a command that
/// `asker` (a chat) left in a shell keeping it from stopping for 12 s.
struct HeldThread {
  data: std::path::PathBuf,
  home: std::path::PathBuf,
  sent: Arc<Mutex<Vec<Value>>>,
  node: stitch_node::NodeHandle,
  c: Client,
  asker: String,
  thread: String,
  _dir: tempfile::TempDir,
}

async fn held_thread(done: &Arc<std::sync::atomic::AtomicBool>) -> HeldThread {
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let runs = d.join("runs.txt");
  // First a thread that leaves a command running: it holds the node a while
  // once the other is held.
  let first = vec![
    call_in(
      "s1",
      "shell_run",
      json!({"command": "sleep 600", "background": true}),
      50,
    ),
    answer("Serving."),
  ];
  let (base, sent) = serve(first.into_iter().chain(never_idle(&runs, done))).await;
  let (data, home) = (d.join("data"), d.join("home"));
  setup_allowing(&data, &home, &base);
  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();
  let chat = typed(None, "Serve it");
  let Reply::ChatDone { thread: asker, .. } = c.chat(&chat, |_| None).await.unwrap() else {
    panic!()
  };
  let Reply::Detached(t) = c.request(&detach("Never idle", None, None)).await.unwrap() else {
    panic!()
  };
  until("its first command", || {
    (!lines_of(&runs).is_empty()).then_some(())
  })
  .await;
  let restart_it = node.restart_when_idle_noticing(Duration::from_secs(12), Duration::from_secs(1));
  restart_it("build new installed".into());
  let mut said = String::new();
  for _ in 0..100 {
    said = pending_stop(&mut c).await;
    if said.contains("1 thread held at its next step") {
      break;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
  }
  assert!(
    said.contains("1 thread held at its next step") && !said.contains(" working"),
    "{said}"
  );
  HeldThread {
    data,
    home,
    sent,
    node,
    c,
    asker,
    thread: t,
    _dir: dir,
  }
}

/// What is said to a thread held for a restart (woven in, or sent for a
/// turn of its own) reaches its model after it, once, and the thread that
/// sent it still hears the reply.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_to_a_held_thread_survives_the_restart() {
  let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
  let HeldThread {
    data,
    home,
    sent,
    node,
    mut c,
    asker,
    thread: t,
    _dir,
  } = held_thread(&done).await;
  let before = sent.lock().unwrap().len();
  // Woven in, from a thread that waits for the reply; and for a turn of its
  // own, behind the held one, from the user (so a reply to `asker` can only
  // be to the first).
  for (text, from, interject) in [
    ("NOTE-WOVEN", Some(asker.clone()), true),
    ("NOTE-QUEUED", None, false),
  ] {
    c.request(&Request::Send {
      thread: t.clone(),
      text: text.into(),
      from,
      keep: false,
      interject,
      scopes: Vec::new(),
    })
    .await
    .unwrap();
  }
  // The one woven in is written while it is held, and it stays held.
  until("the note written", || {
    let steps = home.join("threads").join(&t);
    let mut dirs = vec![steps];
    while let Some(dir) = dirs.pop() {
      for e in std::fs::read_dir(dir).ok()?.flatten() {
        let p = e.path();
        if p.is_dir() {
          dirs.push(p);
        } else if std::fs::read(&p)
          .is_ok_and(|b| String::from_utf8_lossy(&b).contains("NOTE-WOVEN"))
        {
          return Some(());
        }
      }
    }
    None
  })
  .await;
  assert_eq!(sent.lock().unwrap().len(), before, "no model call for it");
  tokio::time::timeout(Duration::from_secs(20), node.wait_restart())
    .await
    .expect("it stopped")
    .unwrap()
    .expect("a restart");
  assert_eq!(sent.lock().unwrap().len(), before, "held till the end");

  done.store(true, std::sync::atomic::Ordering::SeqCst);
  let node = restart(&data).await;
  let mut c = Client::connect(&data).await.unwrap();
  until("both read by the model", || {
    let calls = sent.lock().unwrap().clone();
    calls[before..]
      .iter()
      .any(|r| {
        let r = r.to_string();
        r.matches("NOTE-WOVEN").count() == 1 && r.matches("NOTE-QUEUED").count() == 1
      })
      .then_some(())
  })
  .await;
  until("the reply to who sent them", || {
    records(&home, "report").into_iter().find(|r| {
      refs(&home, r, "thread").as_deref() == Some(t.as_str())
        && refs(&home, r, "reports-to").as_deref() == Some(asker.as_str())
    })
  })
  .await;
  // Once each: neither comes again, in this turn or one of its own.
  tokio::time::sleep(Duration::from_secs(2)).await;
  let read = |note: &str| {
    let calls = sent.lock().unwrap().clone();
    calls
      .iter()
      .map(|r| r["messages"].to_string().matches(note).count())
      .max()
  };
  assert_eq!(read("NOTE-QUEUED"), Some(1));
  let replies = records(&home, "report")
    .into_iter()
    .filter(|r| refs(&home, r, "reports-to").as_deref() == Some(asker.as_str()))
    .count();
  assert_eq!(replies, 1, "one reply to who sent it");
  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();
}

/// A message typed into a held thread is taken by it, and the chat that
/// waits on it holds the restart no longer; its interrupt ends the turn,
/// held as it is, with no model call.
#[tokio::test(flavor = "multi_thread")]
async fn a_held_thread_takes_what_is_typed_and_a_stop() {
  let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
  let HeldThread {
    data,
    home,
    sent,
    node,
    mut c,
    thread,
    _dir,
    ..
  } = held_thread(&done).await;
  let before = sent.lock().unwrap().len();
  let mut typing = Client::connect(&data).await.unwrap();
  let (to_chat, outgoing) = tokio::sync::mpsc::unbounded_channel();
  let (woven, mut taken) = tokio::sync::mpsc::unbounded_channel();
  let message = typed(Some(&thread), "NOTE-TYPED");
  let chatting = tokio::spawn(async move {
    typing
      .chat_with(&message, Some(outgoing), |r| {
        if let Reply::Woven(_) = r {
          let _ = woven.send(());
        }
        None
      })
      .await
  });
  tokio::time::timeout(Duration::from_secs(5), taken.recv())
    .await
    .expect("taken by the held loop");
  tokio::time::sleep(Duration::from_millis(300)).await;
  let said = pending_stop(&mut c).await;
  assert!(
    said.contains("1 thread held") && !said.contains("a chat") && !said.contains(" working"),
    "{said}"
  );
  to_chat.send(Request::Interrupt).unwrap();
  let ended = tokio::time::timeout(Duration::from_secs(5), chatting)
    .await
    .expect("the interrupt ended the held turn")
    .unwrap()
    .unwrap();
  assert!(matches!(ended, Reply::ChatDone { .. }), "{ended:?}");
  until("the turn's report", || {
    records(&home, "report")
      .into_iter()
      .find(|r| refs(&home, r, "thread").as_deref() == Some(thread.as_str()))
  })
  .await;
  assert_eq!(sent.lock().unwrap().len(), before, "no model call");
  assert!(pending_stop(&mut c).await.contains("0 threads held"));
  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();
}

/// The hold is bounded: a long command is cut at its end, told as
/// interrupted once the node is back, and not run again.
#[tokio::test(flavor = "multi_thread")]
async fn a_long_command_holds_a_new_build_only_so_long() {
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let runs = d.join("runs.txt");
  let command = format!("echo run >> '{}'; sleep 600", runs.display());
  let (base, sent) = serve(vec![tool_use("t1", &command), answer("Done.")]).await;
  let (data, home) = (d.join("data"), d.join("home"));
  setup_allowing(&data, &home, &base);
  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();
  let Reply::Detached(t) = c.request(&detach("Take long", None, None)).await.unwrap() else {
    panic!()
  };
  until("its run", || (lines_of(&runs).len() == 1).then_some(())).await;
  let started = std::time::Instant::now();
  let restart_it = node.restart_when_idle_noticing(Duration::from_secs(5), Duration::from_secs(1));
  restart_it("build new installed".into());
  tokio::time::sleep(Duration::from_secs(4)).await;
  let said = pending_stop(&mut c).await;
  assert!(
    said.contains("thread") && said.contains("at the latest in 1 min"),
    "{said}"
  );
  tokio::time::timeout(Duration::from_secs(20), node.wait_restart())
    .await
    .expect("it stopped, cutting the command")
    .unwrap()
    .expect("a restart");
  assert!(started.elapsed() >= Duration::from_secs(6), "cut too early");
  let node = restart(&data).await;
  let mut c = Client::connect(&data).await.unwrap();
  until("the report", || {
    records(&home, "report")
      .into_iter()
      .find(|r| refs(&home, r, "thread").as_deref() == Some(t.as_str()))
  })
  .await;
  assert_eq!(lines_of(&runs).len(), 1, "not run again");
  let told = sent.lock().unwrap()[1].to_string();
  assert!(told.contains("interrupted: the node"), "{told}");
  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();
}

// SIGTERM and the drain setting are process-wide. Run each case alone,
// never signalling the test runner that hosts the other nodes.
#[test]
fn plain_chat_shutdown() {
  const CASE: &str = "STITCH_TEST_CHAT_SHUTDOWN";
  if let Ok(case) = std::env::var(CASE) {
    check_plain_chat_shutdown(&case);
    return;
  }
  let mut failed = Vec::new();
  for case in ["now", "drain", "stop", "term", "build"] {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
      .args(["--exact", "plain_chat_shutdown", "--nocapture"])
      .env(CASE, case)
      .env("STITCH_DRAIN_SECS", "0")
      .output()
      .unwrap();
    if !output.status.success() {
      eprintln!(
        "{case}: {}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
      );
      failed.push(case);
    }
  }
  assert!(failed.is_empty(), "failed: {failed:?}");
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn check_plain_chat_shutdown(case: &str) {
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let (base, sent) = serve(vec![
    answer("Hello."),
    HANG.into(),
    answer("Here."),
    answer("Extra."),
  ])
  .await;
  let (data, home) = (d.join("data"), d.join("home"));
  setup(&data, &home, &base);
  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();
  let Reply::ChatDone { thread, .. } = c.chat(&typed(None, "Hi"), |_| None).await.unwrap() else {
    panic!()
  };
  let message = typed(Some(&thread), "CUT-FIRST");
  let chatting = tokio::spawn(async move { c.chat(&message, |_| None).await });
  until("first model call", || {
    (sent.lock().unwrap().len() == 2).then_some(())
  })
  .await;
  let mut control = Client::connect(&data).await.unwrap();
  // Node-owned sends, not typing still in a client's queue.
  for text in ["CUT-SECOND", "CUT-THIRD"] {
    let reply = control
      .request(&Request::Send {
        thread: thread.clone(),
        text: text.into(),
        from: None,
        keep: false,
        interject: true,
        scopes: Vec::new(),
      })
      .await
      .unwrap();
    assert!(
      matches!(&reply, Reply::Lines(l) if l[0].contains("woven")),
      "{reply:?}"
    );
  }
  // A second chat is still waiting for its first step. Its relayed
  // message belongs to its client unless the running loop takes it.
  let mut waiting = Client::connect(&data).await.unwrap();
  let unsent = typed(Some(&thread), "CUT-UNSENT");
  let ready = Arc::new(tokio::sync::Notify::new());
  let notified = ready.clone();
  let pending = tokio::spawn(async move {
    waiting
      .chat(&unsent, |r| {
        if matches!(r, Reply::Waiting(true)) {
          notified.notify_one();
        }
        None
      })
      .await
  });
  tokio::time::timeout(Duration::from_secs(10), ready.notified())
    .await
    .unwrap();
  match case {
    "now" | "drain" => {
      control
        .request(&Request::Restart {
          now: case == "now",
          successor: true,
        })
        .await
        .unwrap();
    }
    "stop" => {
      control.request(&Request::Stop).await.unwrap();
    }
    "term" => {
      assert!(
        std::process::Command::new("/bin/kill")
          .args(["-TERM", &std::process::id().to_string()])
          .status()
          .unwrap()
          .success()
      );
    }
    "build" => node.restart_when_idle_noticing(Duration::ZERO, Duration::ZERO)("new build".into()),
    _ => unreachable!(),
  }
  let successor = tokio::time::timeout(Duration::from_secs(20), node.wait_restart())
    .await
    .unwrap()
    .unwrap();
  assert_eq!(
    successor.is_some(),
    matches!(case, "now" | "drain" | "build")
  );
  // The service can exit now. Nothing may depend on the old runtime
  // getting another poll, or on starting a successor to save the text.
  {
    let root = RecordRoot::open(&home).unwrap();
    let index = Mutex::new(Index::open(&data.join("index.sqlite")).unwrap());
    index.lock().unwrap().refresh(&root).unwrap();
    let ctx = stitch_node::chat::ChatContext {
      node: &"test".parse().unwrap(),
      root: &root,
      index: &index,
      blobs: &stitch_store::BlobStore::open(&data.join("blobs")).unwrap(),
    };
    let id = thread.parse().unwrap();
    let said = stitch_node::chat::transcript(&ctx, &id).unwrap();
    // A run from one sender can share a transcript entry.
    let text = said
      .iter()
      .map(|(_, t)| t.as_str())
      .collect::<Vec<_>>()
      .join("\n");
    assert!(!text.contains("CUT-UNSENT"), "{said:?}");
    let mut rest = text.as_str();
    for marker in ["CUT-FIRST", "CUT-SECOND", "CUT-THIRD"] {
      assert_eq!(text.matches(marker).count(), 1, "{marker}: {said:?}");
      rest = rest.split_once(marker).expect("in send order").1;
    }
    let turn = stitch_node::chat::unfinished(&ctx, &id)
      .unwrap()
      .expect("interrupted");
    assert_eq!(turn.why, "suspended");
  }
  let reply = tokio::time::timeout(Duration::from_secs(2), pending)
    .await
    .unwrap()
    .unwrap()
    .unwrap();
  assert!(matches!(reply, Reply::Unsent), "{reply:?}");
  match tokio::time::timeout(Duration::from_secs(2), chatting)
    .await
    .unwrap()
    .unwrap()
  {
    Ok(Reply::ChatDone { stop, .. }) => assert_eq!(stop, "suspended"),
    other => panic!("{other:?}"),
  }
  let node = restart(&data).await;
  let mut c = Client::connect(&data).await.unwrap();
  c.chat(&typed(Some(&thread), "CUT-NEXT"), |_| None)
    .await
    .unwrap();
  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();
  let calls = sent.lock().unwrap();
  assert_eq!(calls.len(), 3, "no automatic rerun");
  let next = calls[2]["messages"].to_string();
  for text in ["CUT-FIRST", "CUT-SECOND", "CUT-THIRD", "CUT-NEXT"] {
    assert_eq!(next.matches(text).count(), 1, "{next}");
  }
}

/// A plain chat cut at the bound in its first step keeps the message typed,
/// marked as interrupted, and its client is told so. A turn queued behind
/// it runs once after the restart, with that history.
#[tokio::test(flavor = "multi_thread")]
async fn a_plain_chat_cut_at_the_bound_keeps_its_message_and_the_turn_behind_it() {
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let (base, sent) = serve(vec![
    answer("Hello."),
    HANG.into(),
    answer("Both read."),
    answer("Still here."),
  ])
  .await;
  let (data, home) = (d.join("data"), d.join("home"));
  setup_allowing(&data, &home, &base);
  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();
  let Reply::ChatDone { thread, .. } = c.chat(&typed(None, "Hi"), |_| None).await.unwrap() else {
    panic!()
  };
  let message = typed(Some(&thread), "TYPED-CUT");
  let chatting = tokio::spawn(async move { c.chat(&message, |_| None).await });
  until("its model call", || {
    (sent.lock().unwrap().len() == 2).then_some(())
  })
  .await;
  let mut c = Client::connect(&data).await.unwrap();
  c.request(&Request::Send {
    thread: thread.clone(),
    text: "NOTE-BEHIND".into(),
    from: None,
    keep: false,
    interject: false,
    scopes: Vec::new(),
  })
  .await
  .unwrap();
  let restart_it = node.restart_when_idle_noticing(Duration::from_secs(3), Duration::from_secs(1));
  restart_it("build new installed".into());
  tokio::time::timeout(Duration::from_secs(20), node.wait_restart())
    .await
    .expect("it stopped, cutting the chat")
    .unwrap()
    .expect("a restart");
  match chatting.await.unwrap() {
    Ok(Reply::ChatDone { stop, .. }) => assert_eq!(stop, "suspended"),
    other => panic!("{other:?}"),
  }
  assert_eq!(sent.lock().unwrap().len(), 2, "the turn behind it waits");
  {
    let me: stitch_records::NodeName = "mbp".parse().unwrap();
    let index = Mutex::new(Index::open(&data.join("index.sqlite")).unwrap());
    let ctx = stitch_node::chat::ChatContext {
      node: &me,
      root: &RecordRoot::open(&home).unwrap(),
      index: &index,
      blobs: &stitch_store::BlobStore::open(&data.join("blobs")).unwrap(),
    };
    let turn = stitch_node::chat::unfinished(&ctx, &thread.parse().unwrap()).unwrap();
    assert_eq!(turn.expect("interrupted").why, "suspended");
  }

  let node = restart(&data).await;
  let mut c = Client::connect(&data).await.unwrap();
  until("the turn behind it", || {
    (sent.lock().unwrap().len() >= 3).then_some(())
  })
  .await;
  let Reply::ChatDone { .. } = c
    .chat(&typed(Some(&thread), "And now?"), |_| None)
    .await
    .unwrap()
  else {
    panic!()
  };
  let calls = sent.lock().unwrap().clone();
  assert_eq!(calls.len(), 4, "the cut turn does not go on by itself");
  let next = calls[3]["messages"].to_string();
  for said in ["TYPED-CUT", "NOTE-BEHIND", "Both read.", "And now?"] {
    assert_eq!(next.matches(said).count(), 1, "{said}: {next}");
  }
  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();
}

/// The same with a command running in its first step: it is stopped, its
/// call told so, all in the thread, which waits for the user.
#[tokio::test(flavor = "multi_thread")]
async fn a_plain_chat_cut_in_a_command_keeps_the_step() {
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let runs = d.join("runs.txt");
  let command = format!("echo run >> '{}'; sleep 600", runs.display());
  let (base, sent) = serve(vec![tool_use("t1", &command), answer("Going on.")]).await;
  let (data, home) = (d.join("data"), d.join("home"));
  setup_allowing(&data, &home, &base);
  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();
  let chatting = tokio::spawn(async move { c.chat(&typed(None, "TYPED-CUT"), |_| None).await });
  until("its run", || (lines_of(&runs).len() == 1).then_some(())).await;
  let restart_it = node.restart_when_idle_noticing(Duration::from_secs(3), Duration::from_secs(1));
  restart_it("build new installed".into());
  tokio::time::timeout(Duration::from_secs(20), node.wait_restart())
    .await
    .expect("it stopped, cutting the chat")
    .unwrap()
    .expect("a restart");
  let Reply::ChatDone { thread, stop, .. } = chatting.await.unwrap().unwrap() else {
    panic!()
  };
  assert_eq!(stop, "suspended");
  let node = restart(&data).await;
  let mut c = Client::connect(&data).await.unwrap();
  tokio::time::sleep(Duration::from_secs(3)).await;
  assert_eq!(sent.lock().unwrap().len(), 1, "it waits for the user");
  // The client's transcript says why the reply stops there (issue 2k78).
  let entries = shown(&mut c, &thread).await;
  let note = entries.last().unwrap();
  assert_eq!(note["kind"], "note", "{entries:?}");
  assert_eq!(note["suspended"], true, "{note}");
  assert!(
    note["text"].as_str().unwrap().contains("restarted"),
    "{note}"
  );
  c.chat(&typed(Some(&thread), "Go on"), |_| None)
    .await
    .unwrap();
  let next = sent.lock().unwrap()[1]["messages"].to_string();
  assert_eq!(next.matches("TYPED-CUT").count(), 1, "{next}");
  assert!(
    next.contains("the app running this node was suspended"),
    "{next}"
  );
  assert_eq!(lines_of(&runs).len(), 1, "not run again");
  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();
}

/// A thread's transcript entries, as the user's client reads them.
async fn shown(c: &mut Client, thread: &str) -> Vec<Value> {
  let read = Request::Transcript {
    thread: thread.into(),
    after: None,
    before: None,
    tail: None,
  };
  let Reply::Lines(l) = c.request(&read).await.unwrap() else {
    panic!()
  };
  let mut v: Value = serde_json::from_str(&l[0]).unwrap();
  serde_json::from_value(v["entries"].take()).unwrap()
}

/// What a message typed in a client into a plain chat of this node begins
/// (`Send { interject: true }` with no turn running) is not resumed by the
/// next start either: cut by a stop, its transcript says so.
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_a_send_began_on_a_plain_chat_has_the_note_after_a_stop() {
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let (base, sent) = serve(vec![answer("Hello."), HANG.into(), answer("Unasked.")]).await;
  let (data, home) = (d.join("data"), d.join("home"));
  setup_allowing(&data, &home, &base);
  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();
  let Reply::ChatDone { thread, .. } = c.chat(&typed(None, "Hi"), |_| None).await.unwrap() else {
    panic!()
  };
  c.request(&Request::Send {
    thread: thread.clone(),
    text: "TYPED-SENT".into(),
    from: None,
    keep: false,
    interject: true,
    scopes: Vec::new(),
  })
  .await
  .unwrap();
  until("its model call", || {
    (sent.lock().unwrap().len() == 2).then_some(())
  })
  .await;
  let restart_it = node.restart_when_idle_noticing(Duration::from_secs(3), Duration::from_secs(1));
  restart_it("build new installed".into());
  tokio::time::timeout(Duration::from_secs(20), node.wait_restart())
    .await
    .expect("it stopped, cutting the turn")
    .unwrap()
    .expect("a restart");

  let node = restart(&data).await;
  let mut c = Client::connect(&data).await.unwrap();
  tokio::time::sleep(Duration::from_secs(3)).await;
  assert_eq!(sent.lock().unwrap().len(), 2, "it does not go on by itself");
  let entries = shown(&mut c, &thread).await;
  let [.., message, note] = &entries[..] else {
    panic!("{entries:?}")
  };
  assert_eq!(message["text"], "TYPED-SENT", "{entries:?}");
  assert_eq!(note["suspended"], true, "{entries:?}");
  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();
}

/// A stop of the user's own needs no note: they know why it ends there.
#[tokio::test(flavor = "multi_thread")]
async fn a_chat_the_user_stopped_has_no_note_in_its_transcript() {
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let (base, sent) = serve(vec![answer("Hello."), HANG.into()]).await;
  let (data, home) = (d.join("data"), d.join("home"));
  setup_allowing(&data, &home, &base);
  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();
  let Reply::ChatDone { thread, .. } = c.chat(&typed(None, "Hi"), |_| None).await.unwrap() else {
    panic!()
  };
  let message = typed(Some(&thread), "TYPED-STOPPED");
  let chatting = tokio::spawn(async move { c.chat(&message, |_| None).await });
  until("its model call", || {
    (sent.lock().unwrap().len() == 2).then_some(())
  })
  .await;
  let mut c = Client::connect(&data).await.unwrap();
  c.request(&Request::Cancel {
    thread: thread.clone(),
  })
  .await
  .unwrap();
  let Reply::ChatDone { stop, .. } = chatting.await.unwrap().unwrap() else {
    panic!()
  };
  assert_eq!(stop, "interrupted");
  let entries = shown(&mut c, &thread).await;
  assert_eq!(
    entries.last().unwrap()["text"],
    "TYPED-STOPPED",
    "{entries:?}"
  );
  assert!(entries.iter().all(|e| e["kind"] != "note"), "{entries:?}");
  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();
}

/// A plain chat would not be resumed by the next node: it is not held, and
/// the restart waits for its end.
#[tokio::test(flavor = "multi_thread")]
async fn a_plain_chat_is_not_held_for_a_new_build() {
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let runs = d.join("runs.txt");
  let steps = 8;
  let mut responses: Vec<String> = (0..steps)
    .map(|i| {
      tool_use(
        &format!("p{i}"),
        &format!("echo {i} >> '{}'; sleep 1", runs.display()),
      )
    })
    .collect();
  responses.push(answer("All said."));
  let (base, sent) = serve(responses).await;
  let (data, home) = (d.join("data"), d.join("home"));
  setup_allowing(&data, &home, &base);
  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();
  let restart_it =
    node.restart_when_idle_noticing(Duration::from_secs(600), Duration::from_secs(1));
  let chat = typed(None, "Say it all");
  let chatting = tokio::spawn(async move { c.chat(&chat, |_| None).await });
  until("its first command", || {
    (!lines_of(&runs).is_empty()).then_some(())
  })
  .await;
  restart_it("build new installed".into());
  let done = tokio::time::timeout(Duration::from_secs(40), chatting)
    .await
    .expect("the chat went on")
    .unwrap()
    .unwrap();
  let Reply::ChatDone { stop, .. } = done else {
    panic!("{done:?}")
  };
  assert_eq!(stop, "end_turn");
  assert_eq!(lines_of(&runs).len(), steps);
  assert_eq!(sent.lock().unwrap().len(), steps + 1);
  tokio::time::timeout(Duration::from_secs(20), node.wait_restart())
    .await
    .expect("it restarts after it")
    .unwrap()
    .expect("a restart");
}

/// A script whose first command ran and whose second waits on an approval
/// when the node stops is not replayed (the first would run twice, issue
/// vr5n). The question stays open meanwhile: the model asking for the same
/// command again takes it up, and the user is asked once.
#[tokio::test(flavor = "multi_thread")]
async fn a_script_that_ran_a_command_before_it_asked_is_not_replayed() {
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let (runs, made) = (d.join("runs.txt"), d.join("made.txt"));
  let call = |command: String| format!("{{command: \"{command}\"}} | Tool.Call(\"shell_run\")");
  let first = call(format!("echo run >> '{}'", runs.display()));
  let second = call(format!("touch '{}'", made.display()));
  let script = |id: &str, code: String| call_in(id, "otter_run", json!({ "code": code }), 50);
  let (base, sent) = serve(vec![
    script("t1", format!("{first}\n{second}")),
    script("t2", second.clone()),
    answer("Done."),
  ])
  .await;
  let (data, home) = (d.join("data"), d.join("home"));
  setup(&data, &home, &base);
  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();
  let Reply::Detached(t) = c.request(&detach("Do both", None, None)).await.unwrap() else {
    panic!()
  };
  let asked = |command: &str| {
    let of: Vec<_> = records(&home, "question")
      .into_iter()
      .filter(|q| {
        refs(&home, q, "thread").as_deref() == Some(t.as_str())
          && q.fields["command"].as_str().unwrap().contains(command)
      })
      .collect();
    of
  };
  let q = until("the first question", || asked("echo run").pop()).await;
  answer_when_known(&mut c, q.id.as_str()).await;
  let q = until("the second question", || asked("touch").pop()).await;
  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();

  let node = restart(&data).await;
  let mut c = Client::connect(&data).await.unwrap();
  until("the model told", || {
    (sent.lock().unwrap().len() == 2).then_some(())
  })
  .await;
  let told = sent.lock().unwrap()[1].to_string();
  assert!(told.contains("interrupted: the node"), "{told}");
  // Answered once the new call waits on it.
  let index = Index::open(&data.join("index.sqlite")).unwrap();
  let key = format!("pending-step:{t}");
  until("the new call waiting", || {
    let kept: Value = serde_json::from_str(&index.local(&key).unwrap()?).unwrap();
    (kept["waiting"] == "t2").then_some(())
  })
  .await;
  tokio::time::sleep(Duration::from_millis(500)).await;
  assert_eq!(asked("touch").len(), 1, "the open question taken up");
  answer_when_known(&mut c, q.id.as_str()).await;
  until("the second command", || made.exists().then_some(())).await;
  until("the report", || {
    records(&home, "report")
      .into_iter()
      .find(|r| refs(&home, r, "thread").as_deref() == Some(t.as_str()))
  })
  .await;
  let ran = std::fs::read_to_string(&runs).unwrap();
  assert_eq!(ran.lines().count(), 1, "the first command ran once");
  assert_eq!(asked("echo run").len(), 1);
  assert_eq!(asked("touch").len(), 1, "asked once");
  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();
}

/// A step is written once its calls returned; meanwhile clients following
/// the thread (the TUI, the app, the web page) read its running call, with
/// its whole input and since when, from what the loop keeps
/// (2026-11-01: a 13-minute deploy showed only "a turn is running").
#[tokio::test(flavor = "multi_thread")]
async fn a_running_call_is_seen_in_flight_till_its_step_is_written() {
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let command = "sleep 2";
  let (base, _sent) = serve(vec![tool_use("t1", command), answer("Deployed.")]).await;
  let (data, home) = (d.join("data"), d.join("home"));
  setup(&data, &home, &base);
  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();
  let Reply::Detached(thread) = c.request(&detach("Deploy it", None, None)).await.unwrap() else {
    panic!()
  };
  let thread: stitch_records::RecordId = thread.parse().unwrap();
  // Read as a client reads it: its own connection to the index.
  let index = Mutex::new(Index::open(&data.join("index.sqlite")).unwrap());
  let pid = stitch_node::node_pid(&data);
  assert!(pid.is_some());
  let step = until("the call in flight", || {
    stitch_node::chat::step_in_flight(&index, &thread, pid)
  })
  .await;
  let call = step.running().expect("its running call");
  assert_eq!(call.name, "shell_run");
  assert_eq!(call.input["command"], command);
  assert_eq!(call.summary, format!("$ {command}"));
  assert!(call.since.is_some_and(|t| t <= jiff::Timestamp::now()));
  assert_eq!(call.ok, None);
  // The same through the API (the app, a TUI on another node).
  let asked = |lines: Reply| match lines {
    Reply::Lines(l) => l
      .first()
      .map(|j| serde_json::from_str::<stitch_node::chat::StepInFlight>(j).unwrap()),
    other => panic!("{other:?}"),
  };
  let in_flight = Request::InFlight {
    thread: thread.to_string(),
  };
  let via_api = asked(c.request(&in_flight).await.unwrap());
  assert_eq!(via_api.as_ref().and_then(|s| s.running()), Some(call));
  // Another process's step (a node that stopped) is not in flight.
  assert_eq!(
    stitch_node::chat::step_in_flight(&index, &thread, pid.map(|p| p + 1)),
    None
  );
  // It asks first (this node asks for every command): in flight all along.
  let q = until("the question", || {
    records(&home, "question")
      .into_iter()
      .find(|q| refs(&home, q, "thread").as_deref() == Some(thread.as_str()))
  })
  .await;
  // The web client opening the thread now reads the step in its
  // transcript: the message, and the call without its result (it showed
  // none of the turn's calls till its step was written).
  let transcript = |r: Reply| match r {
    Reply::Lines(l) => serde_json::from_str::<serde_json::Value>(&l[0]).unwrap(),
    other => panic!("{other:?}"),
  };
  let read = Request::Transcript {
    thread: thread.to_string(),
    after: None,
    before: None,
    tail: None,
  };
  let mid = transcript(c.request(&read).await.unwrap());
  let entries = mid["entries"].as_array().unwrap();
  let user: Vec<_> = entries.iter().filter(|e| e["kind"] == "user").collect();
  assert_eq!(user.len(), 1, "{mid}");
  assert_eq!(user[0]["text"], "Deploy it");
  let tools: Vec<_> = entries.iter().filter(|e| e["kind"] == "tool").collect();
  assert_eq!(tools.len(), 1, "{mid}");
  assert_eq!(tools[0]["call"], format!("$ {command}"));
  assert!(tools[0]["result"].is_null(), "{mid}");
  answer_when_known(&mut c, q.id.as_str()).await;
  let still = stitch_node::chat::step_in_flight(&index, &thread, pid);
  assert_eq!(still.as_ref().and_then(|s| s.running()), Some(call));
  until("the step written", || {
    stitch_node::chat::step_in_flight(&index, &thread, pid)
      .is_none()
      .then_some(())
  })
  .await;
  until("the report", || {
    records(&home, "report")
      .into_iter()
      .find(|r| refs(&home, r, "thread").as_deref() == Some(thread.as_str()))
  })
  .await;
  assert_eq!(
    stitch_node::chat::step_in_flight(&index, &thread, pid),
    None
  );
  assert_eq!(asked(c.request(&in_flight).await.unwrap()), None);
  // Written, it is there once, with its result.
  let after = transcript(c.request(&read).await.unwrap());
  let entries = after["entries"].as_array().unwrap();
  let tools: Vec<_> = entries.iter().filter(|e| e["kind"] == "tool").collect();
  assert_eq!(tools.len(), 1, "{after}");
  assert!(!tools[0]["result"].is_null(), "{after}");
  let user = entries.iter().filter(|e| e["kind"] == "user").count();
  assert_eq!(user, 1, "{after}");
  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn an_answer_from_a_node_whose_clock_is_behind_is_taken_up() {
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let made = d.join("skewed.txt");
  let command = format!("touch '{}'", made.display());
  let (base, _sent) = serve(vec![
    // A step written first, so the question comes after it.
    tool_use("t0", "echo first"),
    tool_use("t1", &command),
    // After the restart its waiting step is replayed: no model call.
    answer("Done, answered from afar."),
  ])
  .await;
  let (data, home) = (d.join("data"), d.join("home"));
  setup(&data, &home, &base);
  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();
  let Reply::Detached(thread) = c
    .request(&detach("Survive a skewed answer", None, None))
    .await
    .unwrap()
  else {
    panic!()
  };
  let q = until("the question", || {
    records(&home, "question")
      .into_iter()
      .find(|q| refs(&home, q, "thread").as_deref() == Some(thread.as_str()))
  })
  .await;
  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();

  // Answered while the node was down, by a node whose clock is an hour
  // behind: the answer looks older than the step before the question.
  let phone: stitch_records::NodeName = "phone".parse().unwrap();
  let at = jiff::Timestamp::now() - jiff::SignedDuration::from_hours(1);
  let answer = stitch_records::Draft::new("answer", stitch_records::Author::user(phone.clone()))
    .unwrap()
    .field("choice", "allow")
    .unwrap()
    .reference("answers", stitch_records::Ref::to(q.id.clone()))
    .unwrap()
    .into_record(stitch_records::RecordId::random(at, &phone), at);
  RecordRoot::open(&home)
    .unwrap()
    .publish_record(&answer)
    .unwrap();
  let node = restart(&data).await;
  let mut c = Client::connect(&data).await.unwrap();
  let report = until("the report", || {
    records(&home, "report")
      .into_iter()
      .find(|r| refs(&home, r, "thread").as_deref() == Some(thread.as_str()))
  })
  .await;
  assert_eq!(report.fields["outcome"], "done");
  assert!(made.exists());
  let questions = records(&home, "question")
    .into_iter()
    .filter(|q| refs(&home, q, "thread").as_deref() == Some(thread.as_str()))
    .count();
  assert_eq!(questions, 1, "the answer was taken up, not asked again");
  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();
}

/// A report to a thread past its budget is kept in that thread, not only
/// in the thread's own over-budget report to its spawner: the thread may
/// be the one the user talks to (2026-10-19: a blocked report to a thread
/// past its deadline went to the thread above it and never showed where
/// the user was talking). No model call for it.
#[tokio::test(flavor = "multi_thread")]
async fn a_report_to_a_thread_past_its_budget_is_kept_in_it() {
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let (base, sent) = serve(vec![
    // The parent: over budget after one step (70 tokens of 10).
    tool_use("t1", "echo allowed"),
    // The child it started.
    answer("Child done: CHILD-WORDS."),
  ])
  .await;
  let (data, home) = (d.join("data"), d.join("home"));
  setup(&data, &home, &base);
  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();

  let Reply::Detached(parent) = c
    .request(&detach("Spend little", None, Some(10)))
    .await
    .unwrap()
  else {
    panic!()
  };
  until("the parent's budget report", || {
    records(&home, "report")
      .into_iter()
      .find(|r| refs(&home, r, "thread").as_deref() == Some(parent.as_str()))
  })
  .await;
  let Reply::Detached(child) = c
    .request(&detach("Report back", Some(&parent), None))
    .await
    .unwrap()
  else {
    panic!()
  };
  let report = until("the child's report", || {
    records(&home, "report")
      .into_iter()
      .find(|r| refs(&home, r, "thread").as_deref() == Some(child.as_str()))
  })
  .await;
  // The parent's turn does not run, and says so to its own spawner (the
  // user here) with what came for it...
  let refused = until("the parent's second report", || {
    let mine: Vec<IndexedRecord> = records(&home, "report")
      .into_iter()
      .filter(|r| refs(&home, r, "thread").as_deref() == Some(parent.as_str()))
      .collect();
    (mine.len() >= 2).then(|| mine.into_iter().max_by_key(|r| r.created).unwrap())
  })
  .await;
  assert_eq!(refused.fields["outcome"], "over-budget");
  let body = RecordRoot::open(&home)
    .unwrap()
    .read_record(&refused.id)
    .unwrap()
    .body;
  assert!(body.contains("CHILD-WORDS"), "{body}");
  // ...and the report is kept in the parent's own transcript, with
  // Stitch's line on why no turn ran.
  let transcript = until("the report kept in the parent", || {
    let dir = home.join("threads").join(parent.as_str());
    let all: String = std::fs::read_dir(&dir)
      .ok()?
      .filter_map(|e| std::fs::read_to_string(e.ok()?.path()).ok())
      .collect();
    all
      .contains(&format!("[Report {}", report.id))
      .then_some(all)
  })
  .await;
  assert!(transcript.contains("CHILD-WORDS"), "{transcript}");
  assert!(
    transcript.contains("[Stitch: no turn ran for this: "),
    "{transcript}"
  );
  assert_eq!(
    sent.lock().unwrap().len(),
    2,
    "no model call for the parent"
  );

  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();
}

/// A thread past its budget that its spawner's reply reaches (the reply
/// to a `send` it made while it ran) keeps it, and does not report it
/// back to that spawner: it would come back to the thread that wrote it as
/// a new report, which it answers, and so on (issue
/// 2026-11-11T154611Z-beast-5vp5).
#[tokio::test(flavor = "multi_thread")]
async fn a_spawners_reply_to_a_thread_past_its_budget_is_not_echoed_back() {
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let (base, sent) = serve(vec![
    // The parent's first turn.
    answer("Parent started."),
    // The child: over budget after one step (70 tokens of 10).
    tool_use("t1", "echo allowed"),
    // The parent, woken by the child's report.
    answer("Parent read it."),
    // The parent's reply to what the child sent it.
    answer("PARENT-REPLY-TO-CHILD"),
  ])
  .await;
  let (data, home) = (d.join("data"), d.join("home"));
  setup(&data, &home, &base);
  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();

  let reports_of = |thread: &str| -> Vec<IndexedRecord> {
    records(&home, "report")
      .into_iter()
      .filter(|r| refs(&home, r, "thread").as_deref() == Some(thread))
      .collect()
  };
  let Reply::Detached(parent) = c.request(&detach("Lead", None, None)).await.unwrap() else {
    panic!()
  };
  until("the parent's report", || {
    (!reports_of(&parent).is_empty()).then_some(())
  })
  .await;
  let Reply::Detached(child) = c
    .request(&detach("Spend little", Some(&parent), Some(10)))
    .await
    .unwrap()
  else {
    panic!()
  };
  until("the child's budget report and the parent's answer", || {
    (!reports_of(&child).is_empty() && reports_of(&parent).len() >= 2).then_some(())
  })
  .await;
  // The child (past its budget) had sent its parent a note: the reply is
  // reported to it.
  c.request(&Request::Send {
    thread: parent.clone(),
    text: "A progress note from the child.".into(),
    from: Some(child.clone()),
    keep: false,
    interject: false,
    scopes: Vec::new(),
  })
  .await
  .unwrap();
  // Kept in the child, with Stitch's line on why no turn ran...
  until("the reply kept in the child", || {
    let dir = home.join("threads").join(child.as_str());
    let all: String = std::fs::read_dir(&dir)
      .ok()?
      .filter_map(|e| std::fs::read_to_string(e.ok()?.path()).ok())
      .collect();
    (all.contains("PARENT-REPLY-TO-CHILD") && all.contains("[Stitch: no turn ran for this: "))
      .then_some(())
  })
  .await;
  tokio::time::sleep(Duration::from_millis(1500)).await;
  // ...and not reported back to the parent, which wrote it.
  for r in reports_of(&child) {
    let body = RecordRoot::open(&home)
      .unwrap()
      .read_record(&r.id)
      .unwrap()
      .body;
    assert!(!body.contains("PARENT-REPLY-TO-CHILD"), "echoed: {body}");
  }
  assert_eq!(
    sent.lock().unwrap().len(),
    4,
    "no turn of the parent for its own reply"
  );

  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();
}

/// The user writing in a spawned thread takes it over: its spawn budget is
/// lifted (a user's `set` of `budget`), so a report that comes for it later
/// runs a turn instead of being refused as over budget (2026-10-19: a
/// thread the user chatted with kept its spawner's deadline, and every
/// thread it spawned, and every report to it, died with it).
#[tokio::test(flavor = "multi_thread")]
async fn the_user_writing_in_a_spawned_thread_lifts_its_budget() {
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let (base, sent) = serve(vec![
    // The parent: over budget after one step (70 tokens of 10).
    tool_use("t1", "echo allowed"),
    // The user's chat in it.
    answer("Yours now."),
    // The child it started.
    answer("Child done: CHILD-WORDS."),
    // The parent, woken by the child's report: it runs.
    answer("Parent read CHILD-WORDS."),
  ])
  .await;
  let (data, home) = (d.join("data"), d.join("home"));
  setup(&data, &home, &base);
  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();

  let Reply::Detached(parent) = c
    .request(&detach("Spend little", None, Some(10)))
    .await
    .unwrap()
  else {
    panic!()
  };
  until("the parent's budget report", || {
    records(&home, "report")
      .into_iter()
      .find(|r| refs(&home, r, "thread").as_deref() == Some(parent.as_str()))
  })
  .await;
  let done = c
    .chat(
      &Request::Chat {
        thread: Some(parent.clone()),
        text: "I'll take it from here".into(),
        attachments: Vec::new(),
        model: None,
        repo: None,
        cwd: None,
        global: true,
        env: Vec::new(),
        tools: Vec::new(),
        skills: Vec::new(),
        place: None,
        memory: None,
        end_user: None,
        node: None,
        spoken: false,
        scopes: Vec::new(),
        ttl_secs: None,
      },
      |_| None,
    )
    .await
    .unwrap();
  assert!(matches!(done, Reply::ChatDone { .. }), "{done:?}");
  let lifted = records(&home, "set")
    .into_iter()
    .filter(|r| refs(&home, r, "target").as_deref() == Some(parent.as_str()))
    .filter(|r| r.fields.get("field").and_then(|v| v.as_str()) == Some("budget"))
    .count();
  assert_eq!(lifted, 1, "the spawn budget is lifted once");

  let Reply::Detached(child) = c
    .request(&detach("Report back", Some(&parent), None))
    .await
    .unwrap()
  else {
    panic!()
  };
  until("the child's report", || {
    records(&home, "report")
      .into_iter()
      .find(|r| refs(&home, r, "thread").as_deref() == Some(child.as_str()))
  })
  .await;
  // The parent's turn runs on the report: a model call for it, and its
  // report is no longer over budget.
  let last = until("the parent's turn on the report", || {
    let mine: Vec<IndexedRecord> = records(&home, "report")
      .into_iter()
      .filter(|r| refs(&home, r, "thread").as_deref() == Some(parent.as_str()))
      .collect();
    (mine.len() >= 2).then(|| mine.into_iter().max_by_key(|r| r.created).unwrap())
  })
  .await;
  assert_eq!(last.fields["outcome"], "done");
  assert_eq!(sent.lock().unwrap().len(), 4);

  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();
}

/// A report to a thread that was compacted since is the newest thread's
/// once it had it: a restarted node finds it there and does not deliver it
/// again (issue 2026-10-31T064612Z-gamer-evuq: reports to a compacted
/// chat were redelivered, "[Late: … held until now]", at every restart,
/// as its node looked for them only in the thread they were addressed to).
#[tokio::test(flavor = "multi_thread")]
async fn a_report_had_by_a_compacted_thread_is_not_delivered_again() {
  use stitch_records::{Author, Draft, Event, Msg, NodeName, Part, Ref, Role as Who, kinds};
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let (base, sent) = serve(vec![answer("Read the new one.")]).await;
  let (data, home) = (d.join("data"), d.join("home"));
  setup(&data, &home, &base);
  let mut config = Config::load(&data).unwrap();
  config.detached = Some(stitch_node::config::DetachedSettings {
    gather_secs: Some(1),
    ..Default::default()
  });
  config.save(&data).unwrap();

  let root = RecordRoot::open(&home).unwrap();
  let mbp: NodeName = "mbp".parse().unwrap();
  let msg = |id: &str, role: Who, text: &str| {
    Event::Msg(Msg {
      id: id.into(),
      at: jiff::Timestamp::now(),
      role,
      from: None,
      model: (role == Who::Assistant).then(|| "claude-opus-5-5".into()),
      parts: vec![Part::Text { text: text.into() }],
      native: None,
    })
  };
  let thread = |draft: Draft| root.publish(&mbp, draft).unwrap().id;
  // The user's chat, and a thread it started.
  let old = thread(
    Draft::new(kinds::THREAD, Author::user(mbp.clone()))
      .unwrap()
      .body("# a chat\n"),
  );
  let first = root
    .publish_segment(
      &mbp,
      &old,
      None,
      None,
      vec![
        msg("m1", Who::User, "spawn a helper"),
        msg("m2", Who::Assistant, "spawned"),
      ],
    )
    .unwrap()
    .header
    .segment;
  let child = thread(
    Draft::new(kinds::THREAD, Author::node(mbp.clone()))
      .unwrap()
      .body("# a helper\n"),
  );
  let report = |words: &str| {
    root
      .publish(
        &mbp,
        Draft::new(kinds::REPORT, Author::node(mbp.clone()))
          .unwrap()
          .field("final", true)
          .unwrap()
          .field("outcome", "done")
          .unwrap()
          .reference("thread", Ref::to(child.clone()))
          .unwrap()
          .reference("reports-to", Ref::to(old.clone()))
          .unwrap()
          .body(format!("# a helper: done\n\n{words}\n")),
      )
      .unwrap()
      .id
  };
  let had = report("HAD-WORDS");
  // Compacted, then the report came: the chat it continues in had it.
  let continues = stitch_node::chat::Continues {
    thread: old.clone(),
    at: stitch_node::chat::Upto::Segment(first),
    shape: stitch_node::chat::Shape {
      summary: Some("A chat that spawned a helper.".into()),
      ..Default::default()
    },
  };
  let new = thread(
    continues
      .write(
        Draft::new(kinds::THREAD, Author::user(mbp.clone()))
          .unwrap()
          .field("compacted", true)
          .unwrap(),
      )
      .unwrap()
      .body("# a chat\n"),
  );
  root
    .publish_segment(
      &mbp,
      &new,
      None,
      None,
      vec![
        msg(
          "m3",
          Who::User,
          &format!("[Report {had} from mbp: thread {child}]\nHAD-WORDS"),
        ),
        msg("m4", Who::Assistant, "noted"),
      ],
    )
    .unwrap();
  // One it never had, while the node was down.
  let fresh = report("FRESH-WORDS");

  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();
  until("the turn on the report it did not have", || {
    (!sent.lock().unwrap().is_empty()).then_some(())
  })
  .await;
  tokio::time::sleep(Duration::from_secs(3)).await;
  let calls = sent.lock().unwrap().clone();
  assert_eq!(calls.len(), 1, "one turn");
  let last = calls[0]["messages"]
    .as_array()
    .unwrap()
    .last()
    .unwrap()
    .to_string();
  assert!(last.contains(&format!("[Report {fresh}")), "{last}");
  assert!(
    !last.contains(&format!("[Report {had}")),
    "had already: {last}"
  );
  assert!(!last.contains("held until now"), "{last}");

  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();
}

/// A message for a thread whose turn runs, past its compaction threshold,
/// waits for that turn before the thread is compacted: the thread it goes
/// on in runs no turn beside the one still running (issue
/// 2026-11-04T102014Z-gamer-mfnh: a child's note compacted its waiting
/// parent at once, and the compacted thread's turn ran beside the
/// original's, two supervisors on one goal).
#[tokio::test(flavor = "multi_thread")]
async fn a_message_to_a_running_thread_compacts_it_only_after_its_turn() {
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let (base, sent) = serve(vec![
    // A first step, written: its prompt (50 tokens of a 60-token window)
    // is past the threshold.
    tool_use("t0", "touch /nonexistent/first"),
    // Then the turn waits for an approval, holding its thread.
    tool_use("t1", "touch /nonexistent/never"),
    answer("First done."),
    // The message's turn, after it: compacted first.
    answer("SUMMARY-WORDS"),
    answer("Second done."),
  ])
  .await;
  let (data, home) = (d.join("data"), d.join("home"));
  setup(&data, &home, &base);
  let mut config = Config::load(&data).unwrap();
  config
    .providers
    .get_mut("anthropic")
    .unwrap()
    .context_window = Some(60);
  config.threads = Some(stitch_node::config::ThreadSettings {
    compact_at: Some(80),
    compact_keep: Some(2),
    titles: Some(false),
    ..Default::default()
  });
  config.save(&data).unwrap();
  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();
  let Reply::Detached(busy) = c.request(&detach("Hold on", None, None)).await.unwrap() else {
    panic!()
  };
  let asked = |n: usize| {
    let home = home.clone();
    let busy = busy.clone();
    move || {
      let mut qs: Vec<IndexedRecord> = records(&home, "question")
        .into_iter()
        .filter(|q| refs(&home, q, "thread").as_deref() == Some(busy.as_str()))
        .collect();
      qs.sort_by_key(|q| q.created);
      (qs.len() >= n).then(|| qs.swap_remove(n - 1))
    }
  };
  let first = until("the first question", asked(1)).await;
  answer_when_known(&mut c, &first.id.to_string()).await;
  let question = until("the second question", asked(2)).await;
  assert_eq!(sent.lock().unwrap().len(), 2);

  // A chat typed into it meanwhile waits for that turn (here interrupted,
  // unsent) instead of compacting it and running beside it.
  let mut chat = Client::connect(&data).await.unwrap();
  let req = Request::Chat {
    thread: Some(busy.clone()),
    text: "how is it going?".into(),
    attachments: Vec::new(),
    model: None,
    repo: None,
    cwd: None,
    global: false,
    env: Vec::new(),
    tools: Vec::new(),
    skills: Vec::new(),
    place: None,
    memory: None,
    end_user: None,
    node: None,
    spoken: false,
    scopes: Vec::new(),
    ttl_secs: None,
  };
  let (to_chat, outgoing) = tokio::sync::mpsc::unbounded_channel();
  let done = tokio::time::timeout(
    Duration::from_secs(10),
    chat.chat_with(&req, Some(outgoing), |r| {
      if let Reply::Waiting(true) = r {
        let _ = to_chat.send(Request::Interrupt);
      }
      None
    }),
  )
  .await
  .expect("the interrupt ends the wait")
  .unwrap();
  assert!(matches!(done, Reply::Unsent), "{done:?}");

  c.request(&Request::Send {
    thread: busy.clone(),
    text: "NOTE-FROM-CHILD".into(),
    from: None,
    keep: false,
    interject: false,
    scopes: Vec::new(),
  })
  .await
  .unwrap();
  tokio::time::sleep(Duration::from_secs(2)).await;
  let calls = shown_calls(&sent);
  assert_eq!(
    calls.len(),
    2,
    "no model call while the turn runs: {calls:?}"
  );
  assert!(
    records(&home, "thread")
      .iter()
      .all(|t| t.fields.get("compacted").is_none()),
    "not compacted while its turn runs"
  );

  answer_when_known(&mut c, &question.id.to_string()).await;
  for _ in 0..200 {
    if sent.lock().unwrap().len() >= 5 {
      break;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
  }
  let calls = shown_calls(&sent);
  assert_eq!(calls.len(), 5, "{calls:?}");
  // The running turn ends first, then the message's: compacted (the
  // summary's call), then on the new thread.
  assert!(calls[2].contains("\"t1\""), "the turn first: {calls:?}");
  assert!(!calls[2].contains("NOTE-FROM-CHILD"), "{calls:?}");
  assert!(calls[4].contains("SUMMARY-WORDS"), "{calls:?}");
  assert!(calls[4].contains("NOTE-FROM-CHILD"), "{calls:?}");
  until("the compacted thread", || {
    records(&home, "thread")
      .into_iter()
      .find(|t| t.fields.get("compacted").is_some())
  })
  .await;

  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();
}

/// The model calls' messages, as text.
fn shown_calls(sent: &Arc<Mutex<Vec<Value>>>) -> Vec<String> {
  sent
    .lock()
    .unwrap()
    .iter()
    .map(|b| b["messages"].to_string())
    .collect()
}

/// A turn that outgrows its model's window midway (its prompt under the
/// compaction threshold as it started, past the window steps later) is
/// compacted when the model refuses it as too long, and goes on in the new
/// thread, told it was compacted midway, instead of ending failed (issue
/// 2026-11-19T095120Z-gamer-rwg5).
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_too_long_for_the_model_midway_is_compacted_and_goes_on() {
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let too_long = "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\nconnection: close\r\n\r\n{\"type\":\"error\",\"error\":{\"type\":\"invalid_request_error\",\"message\":\"prompt is too long: 1012940 tokens > 1000000 maximum\"}}".to_owned();
  let (base, sent) = serve(vec![
    // A first step, written, with its call's result.
    tool_use("t0", "echo STEP-ONE"),
    // The next one is too long for the model.
    too_long,
    answer("SUMMARY-WORDS"),
    answer("Finished after compaction."),
  ])
  .await;
  let (data, home) = (d.join("data"), d.join("home"));
  setup(&data, &home, &base);
  // Its window known (not looked up): the first step's prompt far under
  // its compaction threshold.
  let mut config = Config::load(&data).unwrap();
  config
    .providers
    .get_mut("anthropic")
    .unwrap()
    .context_window = Some(1_000_000);
  config.save(&data).unwrap();
  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();
  let Reply::Detached(child) = c
    .request(&detach("THE-GOAL-WORDS", None, None))
    .await
    .unwrap()
  else {
    panic!()
  };
  let report = until("the report", || records(&home, "report").into_iter().next()).await;
  let index = {
    let root = RecordRoot::open(&home).unwrap();
    let mut index = Index::open_in_memory().unwrap();
    index.refresh(&root).unwrap();
    index
  };
  let new = index
    .compacted_into(&child.parse().unwrap())
    .unwrap_or_else(|| {
      panic!(
        "not compacted: {:?} {:?}",
        report.fields,
        shown_calls(&sent)
      )
    });
  assert_eq!(report.fields["outcome"], "done", "{:?}", report.fields);
  assert_eq!(
    refs(&home, &report, "thread").as_deref(),
    Some(new.as_str()),
    "reported by the thread it went on in"
  );
  let body = RecordRoot::open(&home)
    .unwrap()
    .read_record(&report.id)
    .unwrap()
    .body;
  assert!(body.contains("Finished after compaction."), "{body}");
  let calls = shown_calls(&sent);
  assert_eq!(calls.len(), 4, "{calls:?}");
  // On the new thread: the summary, and a note that it goes on, not the
  // goal sent again as a new message.
  assert!(calls[3].contains("SUMMARY-WORDS"), "{calls:?}");
  assert!(calls[3].contains("compacted"), "{}", calls[3]);
  assert_eq!(
    calls[3].matches("THE-GOAL-WORDS").count(),
    calls[3].contains("THE-GOAL-WORDS") as usize,
    "the goal at most once: {}",
    calls[3]
  );

  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();
}

/// The same for a turn sent to a thread that ran before (`turn_with`):
/// compacted midway, it goes on in the new thread within the same turn.
#[tokio::test(flavor = "multi_thread")]
async fn a_sent_turn_too_long_for_the_model_midway_is_compacted_and_goes_on() {
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let too_long = "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\nconnection: close\r\n\r\n{\"type\":\"error\",\"error\":{\"type\":\"invalid_request_error\",\"message\":\"prompt is too long: 1012940 tokens > 1000000 maximum\"}}".to_owned();
  let (base, sent) = serve(vec![
    answer("First turn done."),
    // The message's turn: a step written, then one too long.
    tool_use("t1", "echo STEP-TWO"),
    too_long,
    answer("SUMMARY-WORDS"),
    answer("Second finished after compaction."),
  ])
  .await;
  let (data, home) = (d.join("data"), d.join("home"));
  setup(&data, &home, &base);
  let mut config = Config::load(&data).unwrap();
  config
    .providers
    .get_mut("anthropic")
    .unwrap()
    .context_window = Some(1_000_000);
  config.save(&data).unwrap();
  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();
  let Reply::Detached(child) = c
    .request(&detach("THE-GOAL-WORDS", None, None))
    .await
    .unwrap()
  else {
    panic!()
  };
  until("the first report", || {
    records(&home, "report").into_iter().next()
  })
  .await;
  c.request(&Request::Send {
    thread: child.clone(),
    text: "SECOND-MESSAGE".into(),
    from: None,
    keep: false,
    interject: false,
    scopes: Vec::new(),
  })
  .await
  .unwrap();
  let report = until("the second report", || {
    let mut reports = records(&home, "report");
    reports.sort_by_key(|r| r.created);
    (reports.len() >= 2).then(|| reports.swap_remove(1))
  })
  .await;
  let index = {
    let root = RecordRoot::open(&home).unwrap();
    let mut index = Index::open_in_memory().unwrap();
    index.refresh(&root).unwrap();
    index
  };
  let new = index
    .compacted_into(&child.parse().unwrap())
    .unwrap_or_else(|| {
      panic!(
        "not compacted: {:?} {:?}",
        report.fields,
        shown_calls(&sent)
      )
    });
  assert_eq!(report.fields["outcome"], "done", "{:?}", report.fields);
  assert_eq!(
    refs(&home, &report, "thread").as_deref(),
    Some(new.as_str())
  );
  let calls = shown_calls(&sent);
  assert_eq!(calls.len(), 5, "{calls:?}");
  assert!(calls[4].contains("SUMMARY-WORDS"), "{}", calls[4]);
  assert!(calls[4].contains("compacted in the middle"), "{}", calls[4]);
  assert!(
    calls[4].matches("SECOND-MESSAGE").count() <= 1,
    "the message at most once: {}",
    calls[4]
  );

  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();
}

/// `detach`, with a step limit and a budget in money.
fn detach_with(goal: &str, steps: Option<u64>, usd: Option<f64>) -> Request {
  let mut r = detach(goal, None, None);
  if let Request::Detach {
    max_steps,
    budget_usd,
    ..
  } = &mut r
  {
    *max_steps = steps;
    *budget_usd = usd;
  }
  r
}

/// A provider's refusal of a prompt too long for the model's window.
fn too_long() -> String {
  "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\nconnection: close\r\n\r\n{\"type\":\"error\",\"error\":{\"type\":\"invalid_request_error\",\"message\":\"prompt is too long: 1012940 tokens > 1000000 maximum\"}}".to_owned()
}

/// Its window known (not looked up): a first step's prompt far under the
/// compaction threshold.
fn known_window(data: &Path) {
  let mut config = Config::load(data).unwrap();
  config
    .providers
    .get_mut("anthropic")
    .unwrap()
    .context_window = Some(1_000_000);
  config.save(data).unwrap();
}

fn compacted_into(home: &Path, thread: &str) -> Option<String> {
  let root = RecordRoot::open(home).unwrap();
  let mut index = Index::open_in_memory().unwrap();
  index.refresh(&root).unwrap();
  index
    .compacted_into(&thread.parse().unwrap())
    .map(|t| t.to_string())
}

/// The `n`th report written (oldest first), once there is one, then a
/// moment for any model call after it.
async fn nth_report(home: &Path, n: usize) -> IndexedRecord {
  let report = until("the report", || {
    let mut reports = records(home, "report");
    reports.sort_by_key(|r| r.created);
    (reports.len() > n).then(|| reports.swap_remove(n))
  })
  .await;
  tokio::time::sleep(Duration::from_millis(1500)).await;
  report
}

/// More answers than a turn may take: what a continuation given more
/// than was left of its turn would go on with.
fn spare(n: usize) -> Vec<String> {
  (0..n)
    .map(|i| tool_use(&format!("x{i}"), &format!("echo SPARE-{i}")))
    .collect()
}

/// A sent turn (`turn_with`'s retry) compacted midway goes on with the
/// steps left of it: of 4 steps (and the wrap-up call the step limit
/// makes), 2 written and the refused call taken, the retry takes 1 and its
/// wrap-up, never 4 more. Sent by another thread: the user's own message
/// would take a chat's steps.
#[tokio::test(flavor = "multi_thread")]
async fn a_retry_after_a_midway_compaction_takes_only_the_steps_left() {
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let mut responses = vec![
    answer("The sender is here."),
    answer("First turn done."),
    tool_use("t1", "echo ONE"),
    tool_use("t2", "echo TWO"),
    too_long(),
    answer("SUMMARY-WORDS"),
    tool_use("t3", "echo THREE"),
  ];
  responses.extend(spare(6));
  let (base, sent) = serve(responses).await;
  let (data, home) = (d.join("data"), d.join("home"));
  setup(&data, &home, &base);
  known_window(&data);
  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();
  let Reply::Detached(sender) = c.request(&detach("THE-SENDER", None, None)).await.unwrap() else {
    panic!()
  };
  nth_report(&home, 0).await;
  let Reply::Detached(child) = c
    .request(&detach_with("THE-GOAL-WORDS", Some(4), None))
    .await
    .unwrap()
  else {
    panic!()
  };
  nth_report(&home, 1).await;
  c.request(&Request::Send {
    thread: child.clone(),
    text: "SECOND-MESSAGE".into(),
    from: Some(sender),
    keep: true,
    interject: false,
    scopes: Vec::new(),
  })
  .await
  .unwrap();
  let report = nth_report(&home, 2).await;
  let new = compacted_into(&home, &child).expect("compacted");
  assert_eq!(
    refs(&home, &report, "thread").as_deref(),
    Some(new.as_str())
  );
  assert_eq!(report.fields["outcome"], "stopped", "{:?}", report.fields);
  // The sender's call and the first turn's; the sent turn's 2 steps, its
  // refused call, the summary; then 1 step and the wrap-up: 4 + 1 calls
  // of the turn, as many as it had without compacting (4 steps and the
  // wrap-up).
  let calls = shown_calls(&sent);
  assert_eq!(calls.len(), 2 + 3 + 1 + 2, "{calls:#?}");
  // The retry, on the compacted thread.
  assert!(calls[6].contains("SUMMARY-WORDS"), "{}", calls[6]);
  assert!(calls[6].contains("compacted in the middle"), "{}", calls[6]);
  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();
}

/// No step left when the refused call comes: no compaction and no step
/// after it; the report says the step limit stopped it.
#[tokio::test(flavor = "multi_thread")]
async fn no_step_left_at_the_overflow_means_no_continuation() {
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let mut responses = vec![tool_use("t1", "echo ONE"), too_long()];
  responses.push(answer("SUMMARY-WORDS"));
  responses.extend(spare(6));
  let (base, sent) = serve(responses).await;
  let (data, home) = (d.join("data"), d.join("home"));
  setup(&data, &home, &base);
  known_window(&data);
  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();
  let Reply::Detached(child) = c
    .request(&detach_with("THE-GOAL-WORDS", Some(2), None))
    .await
    .unwrap()
  else {
    panic!()
  };
  let report = nth_report(&home, 0).await;
  assert_eq!(report.fields["outcome"], "stopped", "{:?}", report.fields);
  assert_eq!(compacted_into(&home, &child), None);
  assert_eq!(shown_calls(&sent).len(), 2);
  let body = RecordRoot::open(&home)
    .unwrap()
    .read_record(&report.id)
    .unwrap()
    .body;
  assert!(body.contains("most steps"), "{body}");
  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();
}

/// A turn's money carries across a midway compaction: of $2.95 (the
/// summary's bound, about $1.92, left after the first step), a step of
/// about $1 spent before the refused call, the continuation has about
/// $1.95, so it stops over budget after its second step of $1 (with its
/// whole budget again, it would take a third).
#[tokio::test(flavor = "multi_thread")]
async fn a_continuation_after_a_midway_compaction_has_the_money_left() {
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  // 250k prompt tokens of claude-opus-5-5: $1.00 a step.
  let mut responses = vec![
    tool_use_in("t1", "echo ONE", 250_000),
    too_long(),
    answer("SUMMARY-WORDS"),
    tool_use_in("t2", "echo TWO", 250_000),
    tool_use_in("t3", "echo THREE", 250_000),
  ];
  responses.extend((0..4).map(|i| tool_use_in(&format!("x{i}"), "echo SPARE", 250_000)));
  let (base, sent) = serve(responses).await;
  let (data, home) = (d.join("data"), d.join("home"));
  setup(&data, &home, &base);
  known_window(&data);
  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();
  let Reply::Detached(child) = c
    .request(&detach_with("THE-GOAL-WORDS", None, Some(2.95)))
    .await
    .unwrap()
  else {
    panic!()
  };
  let report = nth_report(&home, 0).await;
  let new = compacted_into(&home, &child).expect("compacted");
  assert_eq!(
    refs(&home, &report, "thread").as_deref(),
    Some(new.as_str())
  );
  assert_eq!(
    report.fields["outcome"], "over-budget",
    "{:?}",
    report.fields
  );
  assert_eq!(shown_calls(&sent).len(), 5, "{:#?}", shown_calls(&sent));
  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();
}

/// A schedule's firing brings its own cap (here 3 steps), smaller than its
/// thread's (none): compacted midway, its turn goes on under what is left
/// of the firing's cap, not under the thread's.
#[tokio::test(flavor = "multi_thread")]
async fn a_firings_cap_holds_across_a_midway_compaction() {
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let mut responses = vec![
    tool_use("t1", "echo ONE"),
    too_long(),
    answer("SUMMARY-WORDS"),
    tool_use("t2", "echo TWO"),
  ];
  responses.extend(spare(6));
  let (base, sent) = serve(responses).await;
  let (data, home) = (d.join("data"), d.join("home"));
  setup(&data, &home, &base);
  known_window(&data);
  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();
  let said = match c
    .request(&Request::Schedule {
      input: json!({"action": "create", "name": "capped", "goal": "THE-GOAL-WORDS",
        "every": "@every 1h", "max_steps": 3})
      .to_string(),
      cwd: None,
    })
    .await
    .unwrap()
  {
    Reply::Lines(l) => l.join("\n"),
    other => panic!("{other:?}"),
  };
  let id = said
    .strip_prefix("Made schedule ")
    .and_then(|r| r.split_whitespace().next())
    .unwrap_or_else(|| panic!("{said}"))
    .to_owned();
  c.request(&Request::Schedule {
    input: json!({"action": "run_now", "schedule": id}).to_string(),
    cwd: None,
  })
  .await
  .unwrap();
  let report = nth_report(&home, 0).await;
  assert_eq!(report.fields["outcome"], "stopped", "{:?}", report.fields);
  let thread = refs(&home, &report, "thread").unwrap();
  let first = records(&home, "thread")
    .into_iter()
    .find(|t| compacted_into(&home, t.id.as_str()).as_deref() == Some(thread.as_str()))
    .expect("compacted midway");
  assert_eq!(
    refs(&home, &first, "scheduled-by").as_deref(),
    Some(id.as_str())
  );
  // 1 step and the refused call of 3; the summary; 1 step and the wrap-up.
  assert_eq!(shown_calls(&sent).len(), 5, "{:#?}", shown_calls(&sent));
  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();
}

/// A summary the money left cannot pay for: of $1.10, a step of $1.00
/// spent, the summary may cost more than the $0.10 left (up to 64k tokens out,
/// for each model it may ask), so the thread is not compacted and nothing
/// more is asked of any model; the report says over budget.
#[tokio::test(flavor = "multi_thread")]
async fn a_midway_compaction_the_money_left_cannot_pay_for_is_not_made() {
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let mut responses = vec![tool_use_in("t1", "echo ONE", 250_000), too_long()];
  responses.push(answer("SUMMARY-WORDS"));
  responses.extend(spare(4));
  let (base, sent) = serve(responses).await;
  let (data, home) = (d.join("data"), d.join("home"));
  setup(&data, &home, &base);
  known_window(&data);
  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();
  let Reply::Detached(child) = c
    .request(&detach_with("THE-GOAL-WORDS", None, Some(1.1)))
    .await
    .unwrap()
  else {
    panic!()
  };
  let report = nth_report(&home, 0).await;
  assert_eq!(
    report.fields["outcome"], "over-budget",
    "{:?}",
    report.fields
  );
  assert_eq!(compacted_into(&home, &child), None);
  assert_eq!(shown_calls(&sent).len(), 2, "{:#?}", shown_calls(&sent));
  let body = RecordRoot::open(&home)
    .unwrap()
    .read_record(&report.id)
    .unwrap()
    .body;
  assert!(body.contains("summary"), "{body}");
  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();
}

/// A summary the money left pays for is taken off it: of $2.95, a step of
/// $1.00 and a summary of $1.00 spent, the continuation has $0.95 and
/// stops over budget after one step of $1.00 (without the summary taken
/// off, $1.95 would take it a second). The $1.95 left after the first
/// step covers the summary's bound (each model may write a tenth of its
/// 1M window, at most 64k: about $1.92 for both).
#[tokio::test(flavor = "multi_thread")]
async fn a_midway_compactions_summary_is_taken_off_the_money_left() {
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let mut responses = vec![
    tool_use_in("t1", "echo ONE", 250_000),
    too_long(),
    answer_in("SUMMARY-WORDS", 250_000),
    tool_use_in("t2", "echo TWO", 250_000),
  ];
  responses.extend((0..4).map(|i| tool_use_in(&format!("x{i}"), "echo SPARE", 250_000)));
  let (base, sent) = serve(responses).await;
  let (data, home) = (d.join("data"), d.join("home"));
  setup(&data, &home, &base);
  known_window(&data);
  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();
  let Reply::Detached(child) = c
    .request(&detach_with("THE-GOAL-WORDS", None, Some(2.95)))
    .await
    .unwrap()
  else {
    panic!()
  };
  let report = nth_report(&home, 0).await;
  let new = compacted_into(&home, &child).expect("compacted");
  assert_eq!(
    refs(&home, &report, "thread").as_deref(),
    Some(new.as_str())
  );
  assert_eq!(
    report.fields["outcome"], "over-budget",
    "{:?}",
    report.fields
  );
  assert_eq!(shown_calls(&sent).len(), 4, "{:#?}", shown_calls(&sent));
  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();
}

/// What came after a turn's last written step, before a call refused as
/// too long midway, is written still: a message woven in meanwhile is not
/// lost to the compaction, the new thread has it (its sender was told it
/// went to the model).
#[tokio::test(flavor = "multi_thread")]
async fn a_message_woven_in_before_a_midway_compaction_is_kept() {
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let (base, sent) = serve(vec![
    tool_use("t1", "sleep 1"),
    too_long(),
    answer("SUMMARY-WORDS"),
    answer("Finished after compaction."),
  ])
  .await;
  let (data, home) = (d.join("data"), d.join("home"));
  setup(&data, &home, &base);
  known_window(&data);
  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();
  let Reply::Detached(child) = c
    .request(&detach("THE-GOAL-WORDS", None, None))
    .await
    .unwrap()
  else {
    panic!()
  };
  // Woven in while its first step's call runs (asking first: this node
  // asks for every command but a few).
  let q = until("the question", || {
    records(&home, "question")
      .into_iter()
      .find(|q| refs(&home, q, "thread").as_deref() == Some(child.as_str()))
  })
  .await;
  c.request(&Request::Send {
    thread: child.clone(),
    text: "WOVEN-WORDS".into(),
    from: None,
    keep: false,
    interject: true,
    scopes: Vec::new(),
  })
  .await
  .unwrap();
  answer_when_known(&mut c, q.id.as_str()).await;
  let report = nth_report(&home, 0).await;
  assert_eq!(report.fields["outcome"], "done", "{:?}", report.fields);
  compacted_into(&home, &child).expect("compacted");
  let calls = shown_calls(&sent);
  assert_eq!(calls.len(), 4, "{calls:#?}");
  assert!(calls[1].contains("WOVEN-WORDS"), "woven in: {}", calls[1]);
  assert!(
    calls[2].contains("WOVEN-WORDS") || calls[3].contains("WOVEN-WORDS"),
    "kept across the compaction: {calls:#?}"
  );
  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();
}

/// A step that said nothing, then told to reply (`NO_REPLY`, design §2.30:
/// one more model call), counts against the turn's steps when that call
/// is refused as too long: of 4 steps, 3 taken (a call, the empty step,
/// the refused one), the continuation has 1 and its wrap-up, not 2.
#[tokio::test(flavor = "multi_thread")]
async fn a_step_told_to_reply_counts_across_a_midway_compaction() {
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let mut responses = vec![
    tool_use("t1", "echo ONE"),
    answer(""),
    too_long(),
    answer("SUMMARY-WORDS"),
  ];
  responses.extend(spare(6));
  let (base, sent) = serve(responses).await;
  let (data, home) = (d.join("data"), d.join("home"));
  setup(&data, &home, &base);
  known_window(&data);
  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();
  let Reply::Detached(child) = c
    .request(&detach_with("THE-GOAL-WORDS", Some(4), None))
    .await
    .unwrap()
  else {
    panic!()
  };
  let report = nth_report(&home, 0).await;
  compacted_into(&home, &child).expect("compacted");
  assert_eq!(report.fields["outcome"], "stopped", "{:?}", report.fields);
  let calls = shown_calls(&sent);
  assert!(calls[2].contains("without a reply"), "told: {}", calls[2]);
  // 3 calls, the summary, then 1 step and the wrap-up.
  assert_eq!(calls.len(), 3 + 1 + 2, "{calls:#?}");
  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();
}

/// A thread's total budget holds across its compactions (issue
/// 2026-11-19T193029Z-beast-ijcq, decided with the user 2026-11-20): of
/// $2.50, three turns of $1 each in three threads of one chain (compacted
/// as each turn starts, past its share of a 300k window) spend it, and the
/// fourth turn neither runs nor compacts. Counted per thread, each
/// compaction gave the budget back whole.
#[tokio::test(flavor = "multi_thread")]
async fn a_budget_spent_across_compactions_stops_the_chain_at_its_total() {
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let mut responses = vec![
    answer_in("ONE", 250_000),
    answer("SUMMARY-ONE"),
    answer_in("TWO", 250_000),
    answer("SUMMARY-TWO"),
    answer_in("THREE", 250_000),
  ];
  responses.extend((0..4).map(|i| answer_in(&format!("SPARE-{i}"), 250_000)));
  let (base, sent) = serve(responses).await;
  let (data, home) = (d.join("data"), d.join("home"));
  setup(&data, &home, &base);
  let mut config = Config::load(&data).unwrap();
  config
    .providers
    .get_mut("anthropic")
    .unwrap()
    .context_window = Some(300_000);
  config.save(&data).unwrap();
  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();
  let Reply::Detached(child) = c
    .request(&detach_with("THE-GOAL-WORDS", None, Some(2.5)))
    .await
    .unwrap()
  else {
    panic!()
  };
  nth_report(&home, 0).await;
  for n in 1..4 {
    c.request(&Request::Send {
      thread: child.clone(),
      text: format!("MESSAGE-{n}"),
      from: None,
      keep: false,
      interject: false,
      scopes: Vec::new(),
    })
    .await
    .unwrap();
    nth_report(&home, n).await;
  }
  let chain = {
    let root = RecordRoot::open(&home).unwrap();
    let mut index = Index::open_in_memory().unwrap();
    index.refresh(&root).unwrap();
    index.compaction_lineage(&child.parse().unwrap())
  };
  assert_eq!(chain.len(), 3, "compacted twice: {chain:?}");
  let last = nth_report(&home, 3).await;
  assert_eq!(last.fields["outcome"], "over-budget", "{:?}", last.fields);
  // 3 turns and 2 summaries; nothing for the fourth.
  assert_eq!(shown_calls(&sent).len(), 5, "{:#?}", shown_calls(&sent));
  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();
}

/// A turn compacted midway (a step of $1, the summary $1, then a step of
/// $1), then a turn sent: how much the chain has left of `budget` for it.
async fn midway_then_sent(budget: f64) -> (usize, Value) {
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let mut responses = vec![
    tool_use_in("t1", "echo ONE", 250_000),
    too_long(),
    answer_in("SUMMARY-WORDS", 250_000),
    answer_in("DONE", 250_000),
    answer("SECOND"),
  ];
  responses.extend((0..3).map(|i| answer(&format!("SPARE-{i}"))));
  let (base, sent) = serve(responses).await;
  let (data, home) = (d.join("data"), d.join("home"));
  setup(&data, &home, &base);
  known_window(&data);
  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();
  let Reply::Detached(child) = c
    .request(&detach_with("THE-GOAL-WORDS", None, Some(budget)))
    .await
    .unwrap()
  else {
    panic!()
  };
  nth_report(&home, 0).await;
  compacted_into(&home, &child).expect("compacted midway");
  c.request(&Request::Send {
    thread: child.clone(),
    text: "SECOND-MESSAGE".into(),
    from: None,
    keep: false,
    interject: false,
    scopes: Vec::new(),
  })
  .await
  .unwrap();
  let second = nth_report(&home, 1).await;
  let calls = shown_calls(&sent).len();
  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();
  (calls, second.fields["outcome"].clone())
}

/// Spending across a chain is counted exactly once, a midway summary's
/// included (written on the thread compacted): the chain spent $3, so
/// with $3.50 a turn after it runs (counted twice, nothing would be left),
/// and with $2.50 none does (the summary not counted, $0.50 would be).
#[tokio::test(flavor = "multi_thread")]
async fn a_chains_spending_is_counted_once_its_midway_summary_included() {
  let (calls, outcome) = midway_then_sent(3.5).await;
  assert_eq!(outcome, "done");
  assert_eq!(calls, 5, "the second turn ran");
  // The least that leaves the summary's bound (about $1.92) after the
  // first step, and nothing after the three calls.
  let (calls, outcome) = midway_then_sent(3.0).await;
  assert_eq!(outcome, "over-budget");
  assert_eq!(calls, 4, "no second turn");
}

/// A schedule's daily cap holds across its threads' compactions (issue
/// 2026-11-19T193029Z-beast-ijcq): a firing compacted midway spent $3 over
/// its chain (a step, the summary, a step), past the $3 cap, so the
/// next firing today does not run. Read from the newest thread only (and
/// the summary nowhere), $1 was spent and it ran.
#[tokio::test(flavor = "multi_thread")]
async fn a_schedules_daily_cap_holds_across_a_midway_compaction() {
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let mut responses = vec![
    tool_use_in("t1", "echo ONE", 250_000),
    too_long(),
    answer_in("SUMMARY-WORDS", 250_000),
    answer_in("DONE", 250_000),
  ];
  responses.extend((0..3).map(|i| answer(&format!("SPARE-{i}"))));
  let (base, sent) = serve(responses).await;
  let (data, home) = (d.join("data"), d.join("home"));
  setup(&data, &home, &base);
  known_window(&data);
  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();
  let said = match c
    .request(&Request::Schedule {
      input: json!({"action": "create", "name": "capped", "goal": "THE-GOAL-WORDS",
        "every": "@every 1h", "budget_usd": 3.0, "daily_cap_usd": 3.0})
      .to_string(),
      cwd: None,
    })
    .await
    .unwrap()
  {
    Reply::Lines(l) => l.join("\n"),
    other => panic!("{other:?}"),
  };
  let id = said
    .strip_prefix("Made schedule ")
    .and_then(|r| r.split_whitespace().next())
    .unwrap_or_else(|| panic!("{said}"))
    .to_owned();
  let run_now = Request::Schedule {
    input: json!({"action": "run_now", "schedule": id}).to_string(),
    cwd: None,
  };
  c.request(&run_now).await.unwrap();
  nth_report(&home, 0).await;
  assert_eq!(shown_calls(&sent).len(), 4, "{:#?}", shown_calls(&sent));
  let again = c.request(&run_now).await;
  tokio::time::sleep(Duration::from_secs(3)).await;
  assert_eq!(
    shown_calls(&sent).len(),
    4,
    "no firing past the cap: {again:?}"
  );
  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();
}

/// A turn of $1 past its share of a 300k window, then two turns sent: the
/// first compacted as it starts (its summary $1) and nearly free, the
/// second nearly free too. Their outcomes and the calls made, with
/// `budget` for the chain.
async fn compacted_as_sent(budget: f64) -> (usize, Vec<Value>) {
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let mut responses = vec![
    answer_in("ONE", 250_000),
    answer_in("SUMMARY-ONE", 250_000),
    answer("TWO"),
    answer("THREE"),
  ];
  responses.extend((0..3).map(|i| answer(&format!("SPARE-{i}"))));
  let (base, sent) = serve(responses).await;
  let (data, home) = (d.join("data"), d.join("home"));
  setup(&data, &home, &base);
  let mut config = Config::load(&data).unwrap();
  config
    .providers
    .get_mut("anthropic")
    .unwrap()
    .context_window = Some(300_000);
  config.save(&data).unwrap();
  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();
  let Reply::Detached(child) = c
    .request(&detach_with("THE-GOAL-WORDS", None, Some(budget)))
    .await
    .unwrap()
  else {
    panic!()
  };
  nth_report(&home, 0).await;
  let mut outcomes = Vec::new();
  for n in 1..3 {
    c.request(&Request::Send {
      thread: child.clone(),
      text: format!("MESSAGE-{n}"),
      from: None,
      keep: false,
      interject: false,
      scopes: Vec::new(),
    })
    .await
    .unwrap();
    outcomes.push(nth_report(&home, n).await.fields["outcome"].clone());
  }
  compacted_into(&home, &child).expect("compacted as the second turn started");
  let calls = shown_calls(&sent).len();
  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();
  (calls, outcomes)
}

/// A compaction as a detached turn starts is spent on the chain, exactly
/// once: $2 spent (a turn, the summary), so with $2.50 both turns after it
/// run (counted twice, the second would not), and with $1.90 neither does
/// (not counted, $0.90 would be left for both).
#[tokio::test(flavor = "multi_thread")]
async fn a_compaction_as_a_turn_starts_is_spent_on_the_chain_once() {
  let (calls, outcomes) = compacted_as_sent(2.5).await;
  assert_eq!(outcomes, ["done", "done"]);
  assert_eq!(calls, 4, "both turns ran");
  let (calls, outcomes) = compacted_as_sent(1.9).await;
  assert_eq!(outcomes, ["over-budget", "over-budget"]);
  assert_eq!(calls, 2, "a turn and the summary, nothing after");
}

/// A call of `name` with `input` (the model's whole step).
fn call(id: &str, name: &str, input: Value) -> String {
  sse(vec![
    (
      "message_start",
      json!({"type": "message_start", "message": {"model": "claude-opus-5-5", "usage": {"input_tokens": 50}}}),
    ),
    (
      "content_block_start",
      json!({"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": id, "name": name, "input": {}}}),
    ),
    (
      "content_block_delta",
      json!({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": input.to_string()}}),
    ),
    (
      "content_block_stop",
      json!({"type": "content_block_stop", "index": 0}),
    ),
    (
      "message_delta",
      json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 20}}),
    ),
    ("message_stop", json!({"type": "message_stop"})),
  ])
}

/// The user's own message to an idle detached thread (a client's `Send`
/// with no `from`: the web client's, the app's `interject`) runs as a
/// chat's turn: `[chat] max_steps`, not a spawned thread's 50, and at that
/// limit it asks the user for more, a question any client answers. A
/// thread's message to it keeps the detached limits (asks nothing). Its
/// step after a declined ask runs no tool it calls (`chat::wrap_up` says
/// not to). Thread 2026-11-29T093715Z-gamer-r62s stopped at 50 calls,
/// never asked.
#[tokio::test(flavor = "multi_thread")]
async fn the_users_message_to_an_idle_thread_takes_the_chat_steps_and_asks_for_more() {
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let made = d.join("made-after-wrap-up.txt");
  let jobs = || json!({});
  let (base, sent) = serve(vec![
    answer("A is here."),
    answer("B is here."),
    // A's message to B: three calls, past the chat's 2, asking nothing.
    call("a1", "jobs", jobs()),
    call("a2", "jobs", jobs()),
    call("a3", "jobs", jobs()),
    answer("Done for A."),
    // The user's: two calls, then the question; declined, the wrap-up
    // step calls a tool anyway.
    call("u1", "jobs", jobs()),
    call("u2", "jobs", jobs()),
    call(
      "u3",
      "shell_run",
      json!({"command": format!("touch '{}'", made.display())}),
    ),
  ])
  .await;
  let (data, home) = (d.join("data"), d.join("home"));
  setup(&data, &home, &base);
  let mut config = Config::load(&data).unwrap();
  config.chat = Some(stitch_node::config::ChatSettings { max_steps: Some(2) });
  config.save(&data).unwrap();
  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();
  let reports = |n: usize| {
    let home = home.clone();
    move || (records(&home, "report").len() >= n).then_some(())
  };
  let Reply::Detached(a) = c.request(&detach("Be A", None, None)).await.unwrap() else {
    panic!()
  };
  until("A's report", reports(1)).await;
  let Reply::Detached(b) = c.request(&detach("Be B", None, None)).await.unwrap() else {
    panic!()
  };
  until("B's report", reports(2)).await;

  c.request(&Request::Send {
    thread: b.clone(),
    text: "FROM-A".into(),
    from: Some(a.clone()),
    keep: true,
    interject: true,
    scopes: Vec::new(),
  })
  .await
  .unwrap();
  until("B's answer to A", || {
    (sent.lock().unwrap().len() >= 6).then_some(())
  })
  .await;
  until("B's turn for A ended", reports(3)).await;
  let asked = |home: &Path| {
    records(home, "question")
      .into_iter()
      .find(|q| format!("{q:?}").contains("Continue for 2 more steps"))
  };
  assert!(asked(&home).is_none(), "a thread's message asks nothing");

  c.request(&Request::Send {
    thread: b.clone(),
    text: "FROM-THE-USER".into(),
    from: None,
    keep: false,
    interject: true,
    scopes: Vec::new(),
  })
  .await
  .unwrap();
  let question = until("the question at the chat's step limit", || asked(&home)).await;
  assert!(
    format!("{question:?}").contains("This turn has taken 2 and is not done"),
    "{question:?}"
  );
  assert_eq!(sent.lock().unwrap().len(), 8, "two steps, then the ask");
  // Declined: one last step, told to call no tool.
  for _ in 0..200 {
    let reply = c
      .request(&Request::Answer {
        question: question.id.to_string(),
        allow: false,
        reason: None,
        always: false,
      })
      .await;
    match reply {
      Ok(_) => break,
      Err(e) if e.to_string().contains("no thread") => {
        tokio::time::sleep(Duration::from_millis(50)).await
      }
      Err(e) => panic!("{e}"),
    }
  }
  until("the user's turn ended", reports(4)).await;
  let all: String = std::fs::read_dir(home.join("threads").join(&b))
    .unwrap()
    .filter_map(|e| std::fs::read_to_string(e.ok()?.path()).ok())
    .collect();
  assert!(all.contains("Do not call any tool now"), "{all}");
  assert!(
    all.contains("no tool runs in its last step"),
    "the wrap-up's call refused: {all}"
  );
  tokio::time::sleep(Duration::from_millis(500)).await;
  assert!(!made.exists(), "the wrap-up step's call ran");
  assert_eq!(sent.lock().unwrap().len(), 9, "nothing after the wrap-up");

  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();
}

/// Mid-turn compaction (`compact_midway` in `turn_with`'s retry loop) carries
/// the user's effective read-only/writable mode onto the continuation and runs
/// the continued turn under that mode (issue 2026-12-28T195437Z-gamer-q6sm).
#[tokio::test(flavor = "multi_thread")]
async fn midway_compaction_carries_user_switched_mode_both_directions() {
  let write_tool = |id: &str, path: &str, content: &str| {
    sse(vec![
      (
        "message_start",
        json!({"type": "message_start", "message": {"model": "claude-opus-5-5", "usage": {"input_tokens": 80}}}),
      ),
      (
        "content_block_start",
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": id, "name": "write_file", "input": {}}}),
      ),
      (
        "content_block_delta",
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": json!({"path": path, "content": content}).to_string()}}),
      ),
      (
        "content_block_stop",
        json!({"type": "content_block_stop", "index": 0}),
      ),
      (
        "message_delta",
        json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 5}}),
      ),
      ("message_stop", json!({"type": "message_stop"})),
    ])
  };

  // Direction 1: writable thread switched read-only by the user -> compacts
  // mid-turn -> continued turn MUST stay read-only (refuses write_file).
  {
    let dir = tempfile::tempdir().unwrap();
    let d = std::fs::canonicalize(dir.path()).unwrap();
    let workdir = d.join("work");
    std::fs::create_dir_all(&workdir).unwrap();
    let target = workdir.join("must-not-be-written.txt");
    let (base, sent) = serve(vec![
      answer("First writable turn done."),
      tool_use("t1", "echo STEP-ONE"),
      too_long(),
      answer("SUMMARY-MIDWAY-RO"),
      write_tool("t2", target.to_str().unwrap(), "breach"),
      answer("Done after refusal."),
    ])
    .await;
    let (data, home) = (d.join("data"), d.join("home"));
    setup(&data, &home, &base);
    let mut config = Config::load(&data).unwrap();
    config
      .providers
      .get_mut("anthropic")
      .unwrap()
      .context_window = Some(1_000_000);
    config.save(&data).unwrap();
    let node = stitch_node::start(&data).await.unwrap();
    let mut c = Client::connect(&data).await.unwrap();

    let mut req = detach("Writable then switched read-only", None, None);
    if let Request::Detach { cwd, .. } = &mut req {
      *cwd = Some(workdir.to_str().unwrap().to_owned());
    }
    let Reply::Detached(child) = c.request(&req).await.unwrap() else {
      panic!()
    };
    until("first report", || {
      records(&home, "report").into_iter().next()
    })
    .await;

    c.request(&Request::ReadOnly {
      thread: child.clone(),
      on: Some(true),
    })
    .await
    .unwrap();

    c.request(&Request::Send {
      thread: child.clone(),
      text: "CONTINUE-RO".into(),
      from: None,
      keep: false,
      interject: false,
      scopes: Vec::new(),
    })
    .await
    .unwrap();
    until("second report", || {
      (records(&home, "report").len() >= 2).then_some(())
    })
    .await;

    let index = {
      let root = RecordRoot::open(&home).unwrap();
      let mut index = Index::open_in_memory().unwrap();
      index.refresh(&root).unwrap();
      index
    };
    let new = index
      .compacted_into(&child.parse().unwrap())
      .expect("compacted midway");
    assert!(
      stitch_node::meta::read_only(&index, &new),
      "mid-turn compacted successor of writable->read-only thread must be read-only"
    );
    assert!(
      !target.exists(),
      "write_file must NOT succeed in mid-turn continuation of read-only thread"
    );
    let calls = shown_calls(&sent);
    assert!(
      calls.last().unwrap().contains("read-only"),
      "continued turn should see read-only refusal: {:?}",
      calls.last()
    );

    c.request(&Request::Stop).await.unwrap();
    node.wait().await.unwrap();
  }

  // Direction 2: read-only thread switched writable by the user -> compacts
  // mid-turn -> continued turn MUST stay writable (write_file succeeds).
  {
    let dir = tempfile::tempdir().unwrap();
    let d = std::fs::canonicalize(dir.path()).unwrap();
    let workdir = d.join("work");
    std::fs::create_dir_all(&workdir).unwrap();
    let target = workdir.join("must-be-written.txt");
    let (base, _sent) = serve(vec![
      answer("First read-only turn done."),
      tool_use("t1", "echo STEP-ONE"),
      too_long(),
      answer("SUMMARY-MIDWAY-RW"),
      write_tool("t2", target.to_str().unwrap(), "allowed"),
      answer("Done after write."),
    ])
    .await;
    let (data, home) = (d.join("data"), d.join("home"));
    setup(&data, &home, &base);
    let mut config = Config::load(&data).unwrap();
    config
      .providers
      .get_mut("anthropic")
      .unwrap()
      .context_window = Some(1_000_000);
    config.save(&data).unwrap();
    let node = stitch_node::start(&data).await.unwrap();
    let mut c = Client::connect(&data).await.unwrap();

    let mut req = detach("Read-only then switched writable", None, None);
    if let Request::Detach { cwd, read_only, .. } = &mut req {
      *cwd = Some(workdir.to_str().unwrap().to_owned());
      *read_only = true;
    }
    let Reply::Detached(child) = c.request(&req).await.unwrap() else {
      panic!()
    };
    until("first report", || {
      records(&home, "report").into_iter().next()
    })
    .await;

    c.request(&Request::ReadOnly {
      thread: child.clone(),
      on: Some(false),
    })
    .await
    .unwrap();

    c.request(&Request::Send {
      thread: child.clone(),
      text: "CONTINUE-RW".into(),
      from: None,
      keep: false,
      interject: false,
      scopes: Vec::new(),
    })
    .await
    .unwrap();
    until("second report", || {
      (records(&home, "report").len() >= 2).then_some(())
    })
    .await;

    let index = {
      let root = RecordRoot::open(&home).unwrap();
      let mut index = Index::open_in_memory().unwrap();
      index.refresh(&root).unwrap();
      index
    };
    let new = index
      .compacted_into(&child.parse().unwrap())
      .expect("compacted midway");
    assert!(
      !stitch_node::meta::read_only(&index, &new),
      "mid-turn compacted successor of read-only->writable thread must be writable"
    );
    assert_eq!(
      std::fs::read_to_string(&target).expect("write_file must succeed after mid-turn compaction"),
      "allowed"
    );

    c.request(&Request::Stop).await.unwrap();
    node.wait().await.unwrap();
  }
}
