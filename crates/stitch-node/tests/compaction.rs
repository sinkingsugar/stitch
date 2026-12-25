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
