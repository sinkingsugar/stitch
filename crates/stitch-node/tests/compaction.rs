//! Compaction measured and made at any size (issues
//! 2026-12-11T142121Z-gamer-7y8d and 2026-12-11T144251Z-gamer-5qkn), on a
//! running node against a mock model: a thread is compacted by the size
//! of its conversation as Stitch holds it, not only by what the provider
//! reported (a provider keeping its own session reports a small part of
//! it); and a conversation bigger than the summary model's window is
//! summarized in parts, each with the summary of those before it.

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use stitch_node::api::{Reply, Request};
use stitch_node::client::Client;
use stitch_node::config::{AppsSettings, Config, ProviderConfig};
use stitch_node::keys::{self, Store};
use stitch_store::{Index, IndexedRecord, RecordRoot, Role};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

type Answerer = Box<dyn Fn(&Value) -> String + Send + Sync>;

/// A mock model: each request's body goes to `answer`; the bodies are
/// recorded.
async fn serve(answer: Answerer) -> (String, Arc<Mutex<Vec<Value>>>) {
  let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
  let base = format!("http://{}", listener.local_addr().unwrap());
  let seen = Arc::new(Mutex::new(Vec::new()));
  let log = seen.clone();
  let answer = Arc::new(answer);
  tokio::spawn(async move {
    loop {
      let (mut sock, _) = listener.accept().await.unwrap();
      let (log, answer) = (log.clone(), answer.clone());
      tokio::spawn(async move {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 65536];
        let body: Value = loop {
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
            break serde_json::from_slice(&buf[end + 4..end + 4 + len]).unwrap();
          }
        };
        log.lock().unwrap().push(body.clone());
        let response = answer(&body);
        sock.write_all(response.as_bytes()).await.unwrap();
        sock.shutdown().await.unwrap();
      });
    }
  });
  (base, seen)
}

fn sse(events: Vec<(&str, Value)>) -> String {
  let body: String = events
    .iter()
    .map(|(n, d)| format!("event: {n}\ndata: {d}\n\n"))
    .collect();
  format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n{body}")
}

/// An answer whose prompt the provider reports as 80 tokens.
fn answer(text: &str) -> String {
  answer_as("claude-opus-5-5", text)
}

/// `answer`, reported by `model`.
fn answer_as(model: &str, text: &str) -> String {
  sse(vec![
    (
      "message_start",
      json!({"type": "message_start", "message": {"model": model, "usage": {"input_tokens": 80}}}),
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

const TOO_LONG: &str = "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\nconnection: close\r\n\r\n{\"type\":\"error\",\"error\":{\"type\":\"invalid_request_error\",\"message\":\"prompt is too long: 1114196 tokens > 1000000 maximum\"}}";

fn setup(data: &Path, home: &Path, anthropic: &str, window: u64) {
  let mut c = Config {
    node: Some("mbp".into()),
    discovery: Some("local".into()),
    sync_interval_secs: Some(0),
    threads: Some(stitch_node::config::ThreadSettings {
      titles: Some(false),
      compact_at: Some(80),
      compact_keep: Some(2),
      ..Default::default()
    }),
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
      context_window: Some(window),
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

fn chat(thread: Option<&str>, text: &str) -> Request {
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

async fn chat_done(c: &mut Client, thread: Option<&str>, text: &str) -> String {
  match c.chat(&chat(thread, text), |_| None).await.unwrap() {
    Reply::ChatDone { thread, .. } => thread,
    other => panic!("{other:?}"),
  }
}

fn records(home: &Path, kind: &str) -> Vec<IndexedRecord> {
  let root = RecordRoot::open(home).unwrap();
  let mut index = Index::open_in_memory().unwrap();
  index.refresh(&root).unwrap();
  index.records(Some(kind)).unwrap()
}

/// Whether a request asks for a summary.
fn is_summary(body: &Value) -> bool {
  body["system"]
    .to_string()
    .contains("generates a summary of a conversation")
}

/// A long user message: `words` words, about 6 bytes each.
fn long_text(tag: &str, words: usize) -> String {
  format!("{tag} {}", "lorem ipsum ".repeat(words / 2))
}

/// The summary calls' messages, as text.
fn summary_calls(sent: &Arc<Mutex<Vec<Value>>>) -> Vec<String> {
  sent
    .lock()
    .unwrap()
    .iter()
    .filter(|b| is_summary(b))
    .map(|b| b["messages"].to_string())
    .collect()
}

/// A thread whose last step another model reported small (80 tokens, as
/// a provider keeping its own session does) but whose conversation, as
/// Stitch holds it, is past its share of the turn's model's window is
/// compacted before its next turn; and, bigger than the summary
/// model reads at once, it is summarized in parts, each within the
/// window and carrying the summary of those before it.
#[tokio::test(flavor = "multi_thread")]
async fn a_conversation_bigger_than_reported_is_compacted_in_parts() {
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let summaries = Arc::new(AtomicUsize::new(0));
  let n = summaries.clone();
  let (base, sent) = serve(Box::new(move |body| {
    if is_summary(body) {
      let k = n.fetch_add(1, Ordering::SeqCst) + 1;
      return answer(&format!("SUMMARY-{k}"));
    }
    if body["messages"].to_string().contains("SECOND-QUESTION") {
      answer("Second done.")
    } else {
      // Reported by another model than the turn's, of its own session:
      // 80 tokens, however long the conversation (as Antigravity's
      // session reported 114k of a 1.1M-token thread).
      answer_as("gemini-4-neon", "First done.")
    }
  }))
  .await;
  let (data, home) = (d.join("data"), d.join("home"));
  // 40k tokens: compacted past 32k; a summary writes up to 8k.
  setup(&data, &home, &base, 40_000);
  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();

  // About 132 kB: some 44k tokens, more than the window, reported as 80.
  let first = chat_done(&mut c, None, &long_text("FIRST-WORDS", 22_000)).await;
  let second = chat_done(&mut c, Some(&first), "SECOND-QUESTION").await;
  assert_ne!(second, first, "compacted into a new thread");

  let calls = summary_calls(&sent);
  assert!(
    calls.len() >= 2,
    "summarized in parts: {} summary calls",
    calls.len()
  );
  for (i, call) in calls.iter().enumerate() {
    // Clearly past the window: not asked whole only to be refused.
    assert!(call.contains("summarized in parts"), "part {i}");
    // Each part within the window (bytes, at most a token each).
    assert!(call.len() < 40_000 * 2, "part {i}: {} bytes", call.len());
    if i > 0 {
      assert!(
        call.contains(&format!("SUMMARY-{i}")),
        "part {} carries the summary before it",
        i + 1
      );
    }
  }
  assert!(calls[0].contains("FIRST-WORDS"), "in order");
  // The turn on the new thread reads the last summary, not the conversation.
  let turn = sent
    .lock()
    .unwrap()
    .iter()
    .rev()
    .find(|b| !is_summary(b))
    .map(|b| b["messages"].to_string())
    .unwrap();
  assert!(turn.contains(&format!("SUMMARY-{}", calls.len())), "{turn}");
  assert!(turn.len() < 20_000, "{} bytes", turn.len());
  assert!(
    records(&home, "thread")
      .iter()
      .any(|t| t.id.to_string() == second && t.fields.get("compacted").is_some())
  );

  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();
}

/// A summary refused as too long for the model (the issue's "prompt is
/// too long: 1114196 tokens > 1000000 maximum") goes on in parts instead
/// of failing the compaction: the thread can always be compacted.
#[tokio::test(flavor = "multi_thread")]
async fn a_summary_refused_as_too_long_is_made_in_parts() {
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let summaries = Arc::new(AtomicUsize::new(0));
  let n = summaries.clone();
  let (base, sent) = serve(Box::new(move |body| {
    if is_summary(body) {
      if !body["messages"].to_string().contains("summarized in parts") {
        return TOO_LONG.to_owned();
      }
      let k = n.fetch_add(1, Ordering::SeqCst) + 1;
      return answer(&format!("SUMMARY-{k}"));
    }
    answer("Done.")
  }))
  .await;
  let (data, home) = (d.join("data"), d.join("home"));
  // 100k tokens: about 50k of conversation is tried whole, and refused.
  setup(&data, &home, &base, 100_000);
  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();

  let thread = chat_done(&mut c, None, &long_text("FIRST-WORDS", 33_000)).await;
  let thread = chat_done(&mut c, Some(&thread), "a short one").await;
  let reply = c
    .request(&Request::Fork {
      thread: thread.clone(),
      upto: None,
      last: Some(2),
      no_attachments: false,
      no_tools: false,
      summarize: true,
      as_chat: false,
    })
    .await
    .unwrap();
  let Reply::Forked(new) = reply else {
    panic!("{reply:?}")
  };
  let made = summaries.load(Ordering::SeqCst);
  assert!(made >= 2, "in parts: {made}");
  let calls = summary_calls(&sent);
  assert_eq!(calls.len(), made + 1, "one refused whole, then the parts");
  let record = records(&home, "thread")
    .into_iter()
    .find(|t| t.id.to_string() == new)
    .unwrap();
  assert_eq!(record.fields["summary"], format!("SUMMARY-{made}"));
  assert_eq!(record.fields["compacted"], true);

  // Settled: nothing more is asked.
  tokio::time::sleep(Duration::from_millis(100)).await;
  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();
}

/// The model calls one tool.
fn call(id: &str, name: &str, input: Value) -> String {
  sse(vec![
    (
      "message_start",
      json!({"type": "message_start", "message": {"model": "claude-opus-5-5", "usage": {"input_tokens": 80}}}),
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

/// A thread's context size is Stitch's own measure of its conversation,
/// written with each step (`Usage::context_tokens`, indexed for lists),
/// never the provider's count (80 here, as Antigravity's session reported
/// 114k of a 1.1M-token thread); `read_thread` says it beside the model's
/// window.
#[tokio::test(flavor = "multi_thread")]
async fn a_threads_context_is_its_conversation_as_stitch_holds_it() {
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let first_id = Arc::new(Mutex::new(String::new()));
  let id = first_id.clone();
  let (base, sent) = serve(Box::new(move |body| {
    let said = body["messages"].to_string();
    if said.contains("READ-IT") && !said.contains("tool_result") {
      let thread = id.lock().unwrap().clone();
      return call(
        "toolu_1",
        "read_thread",
        json!({"thread": thread, "limit": 1}),
      );
    }
    answer("Done.")
  }))
  .await;
  let (data, home) = (d.join("data"), d.join("home"));
  setup(&data, &home, &base, 1_000_000);
  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();

  // 180 kB of words: some 60k tokens, reported as 80.
  let first = chat_done(&mut c, None, &long_text("FIRST-WORDS", 30_000)).await;
  *first_id.lock().unwrap() = first.clone();
  let root = RecordRoot::open(&home).unwrap();
  let mut index = Index::open_in_memory().unwrap();
  index.refresh(&root).unwrap();
  let measured = index
    .context_tokens(&first.parse().unwrap())
    .unwrap()
    .expect("measured with the step");
  assert!(
    (59_000..62_000).contains(&measured),
    "about 60k: {measured}"
  );
  // The window this node measures it against goes with the step
  // (`Usage::context_window`), so every client says the same.
  assert_eq!(
    index.context_window(&first.parse().unwrap()).unwrap(),
    Some(1_000_000)
  );

  let other = chat_done(&mut c, None, "READ-IT").await;
  let result = sent
    .lock()
    .unwrap()
    .iter()
    .map(|b| b["messages"].to_string())
    .find(|m| m.contains("READ-IT") && m.contains("tool_result"))
    .expect("read_thread's result sent back");
  assert!(
    result.contains("context ~60k / 1M tokens"),
    "{}",
    &result[..result.len().min(2000)]
  );
  // The reading thread's own step measured its conversation too.
  index.refresh(&root).unwrap();
  let own = index
    .context_tokens(&other.parse().unwrap())
    .unwrap()
    .unwrap();
  assert!(own < 59_000 && own > 10, "{own}");

  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();
}

async fn read_only_state(c: &mut Client, thread: &str) -> bool {
  match c
    .request(&Request::ReadOnly {
      thread: thread.to_owned(),
      on: None,
    })
    .await
    .unwrap()
  {
    Reply::Lines(lines) => lines.iter().any(|l| l.contains("read-only")),
    other => panic!("unexpected ReadOnly reply: {other:?}"),
  }
}

fn find_file(dir: &Path, name: &str) -> Option<std::path::PathBuf> {
  for e in std::fs::read_dir(dir).ok()?.flatten() {
    let p = e.path();
    if p.is_dir() {
      if let Some(f) = find_file(&p, name) {
        return Some(f);
      }
    } else if p.file_name().and_then(|n| n.to_str()) == Some(name) {
      return Some(p);
    }
  }
  None
}

/// Compaction between turns carries the user's effective read-only/writable
/// switch in both directions, and ignores agent-authored `set` records of
/// `approval` (issue 2026-12-28T195437Z-gamer-q6sm).
#[tokio::test(flavor = "multi_thread")]
async fn compaction_carries_user_switched_mode_both_directions() {
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let (base, sent) = serve(Box::new(|body| {
    if is_summary(body) {
      return answer("SUMMARY-TEXT");
    }
    let msgs = body["messages"].to_string();
    if msgs.contains("TRY-WRITE-RO") && !msgs.contains("tool_result") {
      return call(
        "toolu_ro",
        "write_file",
        json!({"path": "must-not-exist.txt", "content": "nope"}),
      );
    }
    if msgs.contains("TRY-WRITE-RW") && !msgs.contains("tool_result") {
      return call(
        "toolu_rw",
        "write_file",
        json!({"path": "must-exist.txt", "content": "ok"}),
      );
    }
    answer("Ack.")
  }))
  .await;
  let (data, home) = (d.join("data"), d.join("home"));
  setup(&data, &home, &base, 1_000_000);
  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();

  // Direction 1: writable thread switched read-only by the user -> compacted.
  let w = chat_done(&mut c, None, "First writable message").await;
  let w = chat_done(&mut c, Some(&w), "Second writable message").await;
  assert!(!read_only_state(&mut c, &w).await);
  c.request(&Request::ReadOnly {
    thread: w.clone(),
    on: Some(true),
  })
  .await
  .unwrap();
  assert!(read_only_state(&mut c, &w).await);
  let Reply::Forked(w_compacted) = c
    .request(&Request::Fork {
      thread: w.clone(),
      upto: None,
      last: Some(2),
      no_attachments: false,
      no_tools: false,
      summarize: true,
      as_chat: false,
    })
    .await
    .unwrap()
  else {
    panic!("expected Forked");
  };
  assert!(
    read_only_state(&mut c, &w_compacted).await,
    "writable thread switched read-only must stay read-only after compaction"
  );
  let _ = chat_done(&mut c, Some(&w_compacted), "TRY-WRITE-RO").await;
  assert!(
    find_file(&data, "must-not-exist.txt").is_none(),
    "write_file must be refused on read-only compacted successor"
  );
  let ro_tool_reply = sent
    .lock()
    .unwrap()
    .iter()
    .map(|b| b["messages"].to_string())
    .find(|m| m.contains("TRY-WRITE-RO") && m.contains("tool_result"))
    .expect("tool result returned");
  assert!(
    ro_tool_reply.contains("read-only"),
    "expected read-only refusal, got: {ro_tool_reply}"
  );

  // Direction 2: read-only thread switched writable by the user -> compacted.
  let Reply::Detached(r) = c
    .request(&Request::Detach {
      goal: "Start read-only".into(),
      model: None,
      repo: None,
      cwd: None,
      parent: None,
      budget_usd: None,
      budget_tokens: None,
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
      read_only: true,
      scopes: Vec::new(),
      ttl_secs: None,
    })
    .await
    .unwrap()
  else {
    panic!("expected Detached");
  };
  for _ in 0..200 {
    if !records(&home, "report").is_empty() {
      break;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
  }
  let _ = chat_done(&mut c, Some(&r), "Second message on read-only").await;
  assert!(read_only_state(&mut c, &r).await);
  c.request(&Request::ReadOnly {
    thread: r.clone(),
    on: Some(false),
  })
  .await
  .unwrap();
  assert!(!read_only_state(&mut c, &r).await);
  let Reply::Forked(r_compacted) = c
    .request(&Request::Fork {
      thread: r.clone(),
      upto: None,
      last: Some(2),
      no_attachments: false,
      no_tools: false,
      summarize: true,
      as_chat: false,
    })
    .await
    .unwrap()
  else {
    panic!("expected Forked");
  };
  assert!(
    !read_only_state(&mut c, &r_compacted).await,
    "read-only thread switched writable must stay writable after compaction"
  );
  let _ = chat_done(&mut c, Some(&r_compacted), "TRY-WRITE-RW").await;
  assert!(
    find_file(&data, "must-exist.txt").is_some(),
    "write_file must succeed on writable compacted successor"
  );

  // Direction 3: agent-authored `set` of `approval = "default"` on a read-only
  // thread must NOT make its compacted successor writable.
  let Reply::Detached(ro_agent) = c
    .request(&Request::Detach {
      goal: "Stay read-only despite agent set".into(),
      model: None,
      repo: None,
      cwd: None,
      parent: None,
      budget_usd: None,
      budget_tokens: None,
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
      read_only: true,
      scopes: Vec::new(),
      ttl_secs: None,
    })
    .await
    .unwrap()
  else {
    panic!("expected Detached");
  };
  for _ in 0..200 {
    if records(&home, "report").len() >= 2 {
      break;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
  }
  let _ = chat_done(&mut c, Some(&ro_agent), "More history for agent-set test").await;
  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();

  let root = RecordRoot::open(&home).unwrap();
  let node_name: stitch_records::NodeName = "mbp".parse().unwrap();
  let ro_id: stitch_records::RecordId = ro_agent.parse().unwrap();
  root
    .publish(
      &node_name,
      stitch_records::Draft::new(
        stitch_records::kinds::SET,
        stitch_records::Author::run(node_name.clone(), ro_id.clone()),
      )
      .unwrap()
      .field("field", "approval")
      .unwrap()
      .field("value", "default")
      .unwrap()
      .reference("target", stitch_records::Ref::to(ro_id.clone()))
      .unwrap()
      .reference("supersedes", stitch_records::Ref::to(ro_id))
      .unwrap(),
    )
    .unwrap();
  Index::open(&data.join("index.sqlite"))
    .unwrap()
    .refresh(&root)
    .unwrap();

  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();
  let Reply::Forked(ro_agent_compacted) = c
    .request(&Request::Fork {
      thread: ro_agent.clone(),
      upto: None,
      last: Some(2),
      no_attachments: false,
      no_tools: false,
      summarize: true,
      as_chat: false,
    })
    .await
    .unwrap()
  else {
    panic!("expected Forked");
  };
  assert!(
    read_only_state(&mut c, &ro_agent_compacted).await,
    "agent-authored approval set must not make compacted successor writable"
  );

  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();
}

/// Summarized forks carry the effective read-only/writable mode in both
/// directions (and ignore agent-authored sets), while plain forks keep their
/// existing rule (issue 2026-12-28T195437Z-gamer-q6sm).
#[tokio::test(flavor = "multi_thread")]
async fn summarized_fork_carries_mode_and_plain_fork_keeps_its_rule() {
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let (base, _sent) = serve(Box::new(|body| {
    if is_summary(body) {
      answer("SUMMARY-FORK")
    } else {
      answer("Ack.")
    }
  }))
  .await;
  let (data, home) = (d.join("data"), d.join("home"));
  setup(&data, &home, &base, 1_000_000);
  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();

  // 1. Writable thread switched read-only -> summarized fork must be read-only;
  //    plain fork keeps its own rule (writable).
  let w = chat_done(&mut c, None, "Writable turned read-only").await;
  c.request(&Request::ReadOnly {
    thread: w.clone(),
    on: Some(true),
  })
  .await
  .unwrap();
  let Reply::Forked(w_sum) = c
    .request(&Request::Fork {
      thread: w.clone(),
      upto: None,
      last: None,
      no_attachments: false,
      no_tools: false,
      summarize: true,
      as_chat: false,
    })
    .await
    .unwrap()
  else {
    panic!("expected Forked");
  };
  assert!(
    read_only_state(&mut c, &w_sum).await,
    "summarized fork of writable->read-only thread must be read-only"
  );
  let Reply::Forked(w_plain) = c
    .request(&Request::Fork {
      thread: w.clone(),
      upto: None,
      last: None,
      no_attachments: false,
      no_tools: false,
      summarize: false,
      as_chat: false,
    })
    .await
    .unwrap()
  else {
    panic!("expected Forked");
  };
  assert!(
    !read_only_state(&mut c, &w_plain).await,
    "plain fork keeps its existing rule (writable)"
  );

  // 2. Created read-only -> summarized fork must be read-only; plain fork
  //    keeps its existing rule (writable); after switching writable, summarized
  //    fork must be writable.
  let Reply::Detached(r) = c
    .request(&Request::Detach {
      goal: "Created read-only".into(),
      model: None,
      repo: None,
      cwd: None,
      parent: None,
      budget_usd: None,
      budget_tokens: None,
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
      read_only: true,
      scopes: Vec::new(),
      ttl_secs: None,
    })
    .await
    .unwrap()
  else {
    panic!("expected Detached");
  };
  for _ in 0..200 {
    if !records(&home, "report").is_empty() {
      break;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
  }
  let Reply::Forked(r_sum_ro) = c
    .request(&Request::Fork {
      thread: r.clone(),
      upto: None,
      last: None,
      no_attachments: false,
      no_tools: false,
      summarize: true,
      as_chat: false,
    })
    .await
    .unwrap()
  else {
    panic!("expected Forked");
  };
  assert!(
    read_only_state(&mut c, &r_sum_ro).await,
    "summarized fork of read-only thread must stay read-only"
  );
  let Reply::Forked(r_plain) = c
    .request(&Request::Fork {
      thread: r.clone(),
      upto: None,
      last: None,
      no_attachments: false,
      no_tools: false,
      summarize: false,
      as_chat: false,
    })
    .await
    .unwrap()
  else {
    panic!("expected Forked");
  };
  assert!(
    !read_only_state(&mut c, &r_plain).await,
    "plain fork of read-only thread keeps its existing rule (writable)"
  );

  // Switch `r` writable -> summarized fork must now be writable.
  c.request(&Request::ReadOnly {
    thread: r.clone(),
    on: Some(false),
  })
  .await
  .unwrap();
  let Reply::Forked(r_sum_rw) = c
    .request(&Request::Fork {
      thread: r.clone(),
      upto: None,
      last: None,
      no_attachments: false,
      no_tools: false,
      summarize: true,
      as_chat: false,
    })
    .await
    .unwrap()
  else {
    panic!("expected Forked");
  };
  assert!(
    !read_only_state(&mut c, &r_sum_rw).await,
    "summarized fork of read-only->writable thread must be writable"
  );

  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();
}

/// Interactive mid-turn compaction (`node.rs`) rebuilds `tools`, `selection`
/// and `context` for the compacted successor so the continued turn runs under
/// the successor's mode and honors a live read-only switch on the successor
/// (issue 2026-12-28T195437Z-gamer-q6sm).
#[tokio::test(flavor = "multi_thread")]
async fn interactive_midway_compaction_rebuilds_tools_for_successor() {
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let (switched_tx, switched_rx) = std::sync::mpsc::channel::<()>();
  let switched_rx = Arc::new(Mutex::new(switched_rx));
  let too_long_ro = Arc::new(AtomicUsize::new(0));
  let too_long_switch = Arc::new(AtomicUsize::new(0));
  let (ro_c, sw_c, rx_c) = (
    too_long_ro.clone(),
    too_long_switch.clone(),
    switched_rx.clone(),
  );
  let (base, sent) = serve(Box::new(move |body| {
    if is_summary(body) {
      return answer("SUMMARY-INTERACTIVE");
    }
    let msgs = body["messages"].to_string();
    if msgs.contains("MIDWAY-RO-CHAT") {
      if ro_c.fetch_add(1, Ordering::SeqCst) == 0 {
        return TOO_LONG.to_owned();
      }
      if !msgs.contains("tool_result") {
        return call(
          "toolu_iro",
          "write_file",
          json!({"path": "interactive-ro.txt", "content": "nope"}),
        );
      }
      return answer("Done RO.");
    }
    if msgs.contains("MIDWAY-SWITCH-NEW") {
      if sw_c.fetch_add(1, Ordering::SeqCst) == 0 {
        return TOO_LONG.to_owned();
      }
      if !msgs.contains("tool_result") {
        rx_c
          .lock()
          .unwrap()
          .recv_timeout(Duration::from_secs(15))
          .expect("new successor switched to read-only");
        return call(
          "toolu_isw",
          "write_file",
          json!({"path": "interactive-switched-new.txt", "content": "breach"}),
        );
      }
      return answer("Done switched.");
    }
    answer("Ack.")
  }))
  .await;
  let (data, home) = (d.join("data"), d.join("home"));
  setup(&data, &home, &base, 1_000_000);
  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();

  // Case A: writable interactive chat switched read-only before mid-turn
  // compaction -> continued turn on successor refuses write_file.
  let a = chat_done(&mut c, None, "Seed interactive A").await;
  c.request(&Request::ReadOnly {
    thread: a.clone(),
    on: Some(true),
  })
  .await
  .unwrap();
  let a_new = chat_done(&mut c, Some(&a), "MIDWAY-RO-CHAT").await;
  assert_ne!(a_new, a, "should have compacted mid-turn");
  assert!(read_only_state(&mut c, &a_new).await);
  assert!(
    find_file(&data, "interactive-ro.txt").is_none(),
    "write_file must be refused on read-only interactive mid-turn successor"
  );

  // Case B: writable interactive chat compacts mid-turn into `b_new`; the user
  // switches `b_new` (not `b`) to read-only before the continued turn writes ->
  // rebuilt tools watch `b_new`'s live mode and refuse write_file.
  let b = chat_done(&mut c, None, "Seed interactive B").await;
  let (compacted_tx, mut compacted_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
  let data_for_switch = data.clone();
  let switcher = tokio::spawn(async move {
    let new_id = compacted_rx.recv().await.expect("compacted event");
    let mut c2 = Client::connect(&data_for_switch).await.unwrap();
    c2.request(&Request::ReadOnly {
      thread: new_id,
      on: Some(true),
    })
    .await
    .unwrap();
    let _ = switched_tx.send(());
  });
  let reply = c
    .chat(&chat(Some(&b), "MIDWAY-SWITCH-NEW"), move |r| {
      if let Reply::Compacted(said) = r {
        let _ = compacted_tx.send(said.to.clone());
      }
      None
    })
    .await
    .unwrap();
  switcher.await.unwrap();
  let Reply::ChatDone { thread: b_new, .. } = reply else {
    panic!("expected ChatDone: {reply:?}");
  };
  assert_ne!(b_new, b, "should have compacted mid-turn");
  assert!(read_only_state(&mut c, &b_new).await);
  assert!(
    find_file(&data, "interactive-switched-new.txt").is_none(),
    "rebuilt tools must honor live read-only switch on the new successor"
  );
  let sw_reply = sent
    .lock()
    .unwrap()
    .iter()
    .map(|b| b["messages"].to_string())
    .find(|m| m.contains("MIDWAY-SWITCH-NEW") && m.contains("tool_result"))
    .expect("tool result returned for switched successor");
  assert!(
    sw_reply.contains("read-only"),
    "expected read-only refusal on switched successor, got: {sw_reply}"
  );

  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();
}
