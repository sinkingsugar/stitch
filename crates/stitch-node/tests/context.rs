//! A thread is told the instruction files that apply where it works and
//! the skills it can use: in its system prompt when it starts, and with
//! the next message when they change.

use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use stitch_node::api::{Reply, Request, RoomParticipantSpec};
use stitch_node::client::Client;
use stitch_node::config::{AppsSettings, Config, ProviderConfig};
use stitch_node::keys::{self, Store};
use stitch_store::{Index, ItemPath, RecordRoot, Role};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

async fn serve(responses: Vec<String>) -> (String, Arc<Mutex<Vec<Value>>>) {
  let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
  let base = format!("http://{}", listener.local_addr().unwrap());
  let seen = Arc::new(Mutex::new(Vec::new()));
  let log = seen.clone();
  tokio::spawn(async move {
    let mut responses = responses.into_iter();
    loop {
      let Ok((mut sock, _)) = listener.accept().await else {
        break;
      };
      let mut buf = Vec::new();
      let mut chunk = [0u8; 65536];
      let mut is_get = false;
      loop {
        let n = sock.read(&mut chunk).await.unwrap();
        if n == 0 {
          break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
          let head = String::from_utf8_lossy(&buf[..end]).to_ascii_lowercase();
          is_get = head.starts_with("get ");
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
          if !is_get {
            log
              .lock()
              .unwrap()
              .push(serde_json::from_slice(&buf[end + 4..end + 4 + len]).unwrap());
          }
          break;
        }
      }
      if is_get {
        let body = r#"{"data":[]}"#;
        let reply = format!(
          "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
          body.len()
        );
        sock.write_all(reply.as_bytes()).await.unwrap();
        sock.shutdown().await.unwrap();
        continue;
      }
      let Some(response) = responses.next() else {
        break;
      };
      sock.write_all(response.as_bytes()).await.unwrap();
      sock.shutdown().await.unwrap();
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

/// The model asks for one shell command.
#[allow(dead_code)]
fn tool_use(id: &str, command: &str) -> String {
  let input = json!({"command": command}).to_string();
  let (a, b) = input.split_at(input.len() / 2);
  sse(vec![
    (
      "message_start",
      json!({"type": "message_start", "message": {"model": "claude-opus-5-5", "usage": {"input_tokens": 50}}}),
    ),
    (
      "content_block_start",
      json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
    ),
    (
      "content_block_delta",
      json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "Let me check."}}),
    ),
    (
      "content_block_stop",
      json!({"type": "content_block_stop", "index": 0}),
    ),
    (
      "content_block_start",
      json!({"type": "content_block_start", "index": 1, "content_block": {"type": "tool_use", "id": id, "name": "shell_run", "input": {}}}),
    ),
    (
      "content_block_delta",
      json!({"type": "content_block_delta", "index": 1, "delta": {"type": "input_json_delta", "partial_json": a}}),
    ),
    (
      "content_block_delta",
      json!({"type": "content_block_delta", "index": 1, "delta": {"type": "input_json_delta", "partial_json": b}}),
    ),
    (
      "content_block_stop",
      json!({"type": "content_block_stop", "index": 1}),
    ),
    (
      "message_delta",
      json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 20}}),
    ),
    ("message_stop", json!({"type": "message_stop"})),
  ])
}

/// The model calls `view_file`.
fn view(id: &str, input: Value) -> String {
  sse(vec![
    (
      "message_start",
      json!({"type": "message_start", "message": {"model": "claude-opus-5-5", "usage": {"input_tokens": 50}}}),
    ),
    (
      "content_block_start",
      json!({"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": id, "name": "view_file", "input": {}}}),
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
  sse(vec![
    (
      "message_start",
      json!({"type": "message_start", "message": {"model": "claude-opus-5-5", "usage": {"input_tokens": 80}}}),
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

fn chat(thread: Option<&str>, text: &str, cwd: &Path) -> Request {
  Request::Chat {
    thread: thread.map(str::to_owned),
    text: text.into(),
    attachments: vec![],
    model: None,
    repo: None,
    cwd: Some(cwd.display().to_string()),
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

fn git(dir: &Path, args: &[&str]) {
  let ok = Command::new("git")
    .arg("-C")
    .arg(dir)
    .args(args)
    .output()
    .unwrap()
    .status
    .success();
  assert!(ok, "git {args:?}");
}

/// The text of the last message sent.
fn last_user(body: &Value) -> Vec<String> {
  body["messages"].as_array().unwrap().last().unwrap()["content"]
    .as_array()
    .unwrap()
    .iter()
    .filter_map(|c| c["text"].as_str().map(str::to_owned))
    .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn threads_are_told_their_instructions_and_skills() {
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let app = d.join("app");
  std::fs::create_dir_all(app.join("src")).unwrap();
  git(&app, &["init", "--quiet"]);
  git(
    &app,
    &[
      "-c",
      "user.name=T",
      "-c",
      "user.email=t@example.com",
      "commit",
      "--quiet",
      "--allow-empty",
      "-m",
      "first",
    ],
  );
  std::fs::write(app.join("CLAUDE.md"), "@AGENTS-shared.md\n").unwrap();
  std::fs::write(
    app.join("AGENTS-shared.md"),
    "Run cargo test before committing.",
  )
  .unwrap();
  let home = d.join("home");
  std::fs::create_dir_all(home.join("skills/release")).unwrap();
  std::fs::write(home.join("AGENTS.md"), "Never push unless asked.").unwrap();
  std::fs::write(
    home.join("skills/release/SKILL.md"),
    "---\nname: release\ndescription: Cut a release.\n---\nTag it.\n",
  )
  .unwrap();

  let (base, sent) = serve(vec![answer("one"), answer("two"), answer("three")]).await;
  let data = d.join("data");
  setup(&data, &home, &base);
  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();

  let done = c
    .chat(&chat(None, "hello", &app.join("src")), |_| None)
    .await
    .unwrap();
  let Reply::ChatDone { thread, .. } = done else {
    panic!("{done:?}")
  };
  let system = sent.lock().unwrap()[0]["system"][0]["text"]
    .as_str()
    .unwrap()
    .to_owned();
  assert!(
    system.contains(
      "## Yours (AGENTS.md in the home workspace) (24 bytes)\n\nNever push unless asked."
    ),
    "{system}"
  );
  assert!(
    system.contains("## CLAUDE.md (33 bytes)\n\nRun cargo test before committing."),
    "{system}"
  );
  assert!(system.contains("- release: Cut a release. ("), "{system}");

  // The project's instructions change: the next message carries them,
  // once; the system prompt stays as it was.
  std::fs::write(app.join("AGENTS.md"), "Use rustfmt with two spaces.").unwrap();
  c.chat(&chat(Some(&thread), "again", &app), |_| None)
    .await
    .unwrap();
  c.chat(&chat(Some(&thread), "and again", &app), |_| None)
    .await
    .unwrap();
  {
    let bodies = sent.lock().unwrap();
    assert_eq!(bodies[1]["system"][0]["text"].as_str().unwrap(), system);
    let second = last_user(&bodies[1]);
    assert_eq!(second.len(), 2, "{second:?}");
    assert!(second[0].starts_with("[Stitch: the instructions and skills for this thread changed"));
    assert!(second[0].contains("## AGENTS.md (28 bytes)\n\nUse rustfmt with two spaces."));
    assert!(
      !second[0].contains("CLAUDE.md"),
      "AGENTS.md wins over CLAUDE.md"
    );
    assert_eq!(second[1], "again");
    assert_eq!(last_user(&bodies[2]), ["and again"]);
  }
  assert!(matches!(
    c.request(&Request::Stop).await.unwrap(),
    Reply::Ok
  ));
  node.wait().await.unwrap();

  // The transcript marks the update, without the files.
  let index = std::sync::Mutex::new(Index::open(&data.join("index.sqlite")).unwrap());
  let blobs = stitch_store::BlobStore::open(&data.join("blobs")).unwrap();
  let node_name = "mbp".parse().unwrap();
  // The thread lives in the project's store.
  let repo = index
    .lock()
    .unwrap()
    .record(&thread.parse().unwrap())
    .unwrap()
    .unwrap()
    .repo;
  let root = RecordRoot::open(&data.join("projects").join(repo.as_str())).unwrap();
  let ctx = stitch_node::chat::ChatContext {
    node: &node_name,
    root: &root,
    index: &index,
    blobs: &blobs,
  };
  let entries = stitch_node::chat::transcript(&ctx, &thread.parse().unwrap()).unwrap();
  let again = entries
    .iter()
    .find(|(_, t)| t.ends_with("again") && t.starts_with('['))
    .unwrap();
  assert_eq!(again.1, "[instructions updated]\nagain");
  // What a client shows says the update; what it matches a message it
  // sent by is the text alone (issue 2026-11-02T102522Z-mbp-2fkd: the
  // app's bubble for a message sent to another node's turn stayed, its
  // entry never equal to the text typed).
  let shown = stitch_node::chat::transcript_shown(&ctx, &thread.parse().unwrap(), None).unwrap();
  let again = shown
    .iter()
    .find(|e| e.who == "you" && e.said.ends_with("again") && e.said.starts_with('['))
    .unwrap();
  assert_eq!(again.said, "[instructions updated]\nagain");
  assert_eq!(again.typed, "again");
  assert!(again.id.is_some());
}

/// `view_file` of a file the instructions hold says so instead of sending it
/// again, after an update of them too; lines asked for are printed.
#[tokio::test(flavor = "multi_thread")]
async fn instructions_already_told_are_not_read_again() {
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let home = d.join("home");
  std::fs::create_dir_all(&home).unwrap();
  let file = home.join("AGENTS.md");
  let old = "Never push unless asked.\n".repeat(40);
  let new = "Always push when done.\n".repeat(40);
  std::fs::write(&file, &old).unwrap();
  let whole = json!({"path": file});
  let (base, sent) = serve(vec![
    view("v1", whole.clone()),
    view("v2", json!({"path": file, "start_line": 1})),
    answer("one"),
    view("v3", whole.clone()),
    answer("two"),
  ])
  .await;
  let data = d.join("data");
  setup(&data, &home, &base);
  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();
  let done = c.chat(&chat(None, "hello", &d), |_| None).await.unwrap();
  let Reply::ChatDone { thread, .. } = done else {
    panic!("{done:?}")
  };
  std::fs::write(&file, &new).unwrap();
  c.chat(&chat(Some(&thread), "again", &d), |_| None)
    .await
    .unwrap();
  {
    let bodies = sent.lock().unwrap();
    let result =
      |n: usize| bodies[n]["messages"].as_array().unwrap().last().unwrap()["content"].to_string();
    assert!(result(1).contains("not repeated here"), "{}", result(1));
    assert!(!result(1).contains("Never push"), "{}", result(1));
    assert!(result(2).contains("Never push"), "{}", result(2));
    // The updated file, told with the message, is not repeated either.
    assert!(result(4).contains("not repeated here"), "{}", result(4));
  }
  assert!(matches!(
    c.request(&Request::Stop).await.unwrap(),
    Reply::Ok
  ));
  node.wait().await.unwrap();
}

/// A message said in a voice call (design §2.26) tells the model, after
/// its text, that the reply is read aloud; the note is written with it, so
/// the next turn sends the same history (the provider's cache holds), and
/// the system prompt is untouched. The transcript shows the text alone.
#[tokio::test(flavor = "multi_thread")]
async fn a_spoken_message_asks_for_a_reply_to_read_aloud() {
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let home = d.join("home");
  std::fs::create_dir_all(&home).unwrap();
  let (base, sent) = serve(vec![answer("Sure."), answer("Done.")]).await;
  let data = d.join("data");
  setup(&data, &home, &base);
  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();

  let mut spoken = chat(None, "what time is it", &d);
  if let Request::Chat { spoken: s, .. } = &mut spoken {
    *s = true;
  }
  let done = c.chat(&spoken, |_| None).await.unwrap();
  let Reply::ChatDone { thread, .. } = done else {
    panic!("{done:?}")
  };
  c.chat(&chat(Some(&thread), "thanks", &d), |_| None)
    .await
    .unwrap();
  {
    let bodies = sent.lock().unwrap();
    let first = last_user(&bodies[0]);
    assert_eq!(first[0], "what time is it", "{first:?}");
    assert_eq!(first[1], stitch_node::chat::SPOKEN_NOTE);
    assert!(first[1].contains("transcription"));
    assert!(
      !bodies[0]["system"][0]["text"]
        .as_str()
        .unwrap()
        .contains("voice call")
    );
    // The next turn's history holds the same message, note and all; the
    // typed message gets none.
    let messages = bodies[1]["messages"].as_array().unwrap();
    assert_eq!(
      messages[0]["content"], bodies[0]["messages"][0]["content"],
      "the spoken message is sent again as it was"
    );
    assert_eq!(last_user(&bodies[1]), ["thanks"]);
  }
  assert!(matches!(
    c.request(&Request::Stop).await.unwrap(),
    Reply::Ok
  ));
  node.wait().await.unwrap();

  let index = std::sync::Mutex::new(Index::open(&data.join("index.sqlite")).unwrap());
  let blobs = stitch_store::BlobStore::open(&data.join("blobs")).unwrap();
  let node_name = "mbp".parse().unwrap();
  let repo = index
    .lock()
    .unwrap()
    .record(&thread.parse().unwrap())
    .unwrap()
    .unwrap()
    .repo;
  let root = RecordRoot::open(&data.join("projects").join(repo.as_str()))
    .or_else(|_| RecordRoot::open(&home))
    .unwrap();
  let ctx = stitch_node::chat::ChatContext {
    node: &node_name,
    root: &root,
    index: &index,
    blobs: &blobs,
  };
  let shown = stitch_node::chat::transcript_shown(&ctx, &thread.parse().unwrap(), None).unwrap();
  let said = shown.iter().find(|e| e.who == "you").unwrap();
  assert_eq!(said.said, "what time is it");
  assert_eq!(said.typed, "what time is it");
  assert!(said.spoken, "the app marks it as said");
  let typed = shown
    .iter()
    .find(|e| e.who == "you" && e.typed == "thanks")
    .unwrap();
  assert!(!typed.spoken);
}

fn responses_answer(text: &str) -> String {
  sse(vec![
    (
      "response.output_text.delta",
      json!({"type": "response.output_text.delta", "delta": text}),
    ),
    (
      "response.completed",
      json!({
        "type": "response.completed",
        "response": {
          "status": "completed",
          "model": "gpt-5",
          "output": [{"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": text}]}],
          "usage": {"input_tokens": 20, "output_tokens": 5}
        }
      }),
    ),
  ])
}

#[tokio::test(flavor = "multi_thread")]
async fn changed_instructions_use_developer_role_on_responses_and_refresh_on_compaction() {
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let home = d.join("home");
  let app = d.join("app");
  std::fs::create_dir_all(&home).unwrap();
  std::fs::create_dir_all(&app).unwrap();
  assert!(
    Command::new("git")
      .args(["init", "-q"])
      .current_dir(&app)
      .status()
      .unwrap()
      .success()
  );
  std::fs::write(
    app.join("AGENTS.md"),
    "Local only: no pushes, no other repositories.\n",
  )
  .unwrap();

  let (base, sent) = serve(vec![
    responses_answer("one"),
    responses_answer("two"),
    responses_answer("summary of earlier work"),
    responses_answer("three"),
  ])
  .await;
  let data = d.join("data");
  let mut c_cfg = Config {
    node: Some("mbp".into()),
    discovery: Some("local".into()),
    sync_interval_secs: Some(0),
    default_model: Some("openai/gpt-5".into()),
    quick_model: Some("openai/gpt-5".into()),
    threads: Some(stitch_node::config::ThreadSettings {
      titles: Some(false),
      ..Default::default()
    }),
    apps: Some(AppsSettings {
      port: Some(0),
      ..Default::default()
    }),
    ..Config::default()
  };
  c_cfg.providers.insert(
    "openai".into(),
    ProviderConfig {
      kind: "responses".into(),
      base_url: Some(base.clone()),
      ..ProviderConfig::default()
    },
  );
  c_cfg.save(&data).unwrap();
  keys::set(&data, "openai", "sk-test", Store::File).unwrap();
  let root = RecordRoot::init(&home, "home".parse().unwrap(), Role::Home).unwrap();
  Index::open(&data.join("index.sqlite"))
    .unwrap()
    .refresh(&root)
    .unwrap();

  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();

  let Reply::ChatDone { thread, .. } = c.chat(&chat(None, "hello", &app), |_| None).await.unwrap()
  else {
    panic!("expected ChatDone");
  };

  // Replace the obsolete AGENTS.md rule mid-thread.
  std::fs::write(
    app.join("AGENTS.md"),
    "Work locally by default; cross-project work allowed when asked.\n",
  )
  .unwrap();
  c.chat(&chat(Some(&thread), "updated?", &app), |_| None)
    .await
    .unwrap();

  // Compact the thread: the compacted successor must rebuild its system prompt
  // fresh so the obsolete rule is no longer carried in `instructions`.
  let Reply::Forked(compacted) = c
    .request(&Request::Fork {
      thread: thread.clone(),
      upto: None,
      last: Some(0),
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
  c.chat(&chat(Some(&compacted), "go", &app), |_| None)
    .await
    .unwrap();

  {
    let bodies = sent.lock().unwrap();
    // Turn 1: initial instructions contain the old rule and user-override clause.
    let first_sys = bodies[0]["instructions"].as_str().unwrap();
    assert!(first_sys.contains("no other repositories"), "{first_sys}");
    assert!(
      first_sys.contains("an explicit override directly from the user in this conversation"),
      "{first_sys}"
    );

    // Turn 2: updated instructions arrive as a `role: "developer"` input item,
    // ahead of the user message, not inside `role: "user"`.
    let second_input = bodies[1]["input"].as_array().unwrap();
    let dev = second_input
      .iter()
      .find(|item| item["role"] == "developer")
      .expect("updated instructions sent as role: developer");
    let dev_text = dev["content"][0]["text"].as_str().unwrap();
    assert!(
      dev_text.starts_with("[Stitch: the instructions and skills for this thread changed"),
      "{dev_text}"
    );
    assert!(
      dev_text.contains("cross-project work allowed"),
      "{dev_text}"
    );
    let last_item = second_input.last().unwrap();
    assert_eq!(last_item["role"], "user");
    assert_eq!(last_item["content"][0]["text"], "updated?");

    // Turn 3 (after compaction; bodies[2] is the summary call): the compacted
    // thread's `instructions` were rebuilt fresh with the successor's new ID,
    // no longer contain the old rule, and need no redundant developer context update.
    let after_sys = bodies[3]["instructions"].as_str().unwrap();
    assert!(
      after_sys.contains("cross-project work allowed"),
      "{after_sys}"
    );
    assert!(
      after_sys.contains(&format!("This thread is {compacted}")),
      "rebuilt prompt must carry successor thread ID: {after_sys}"
    );
    assert!(
      !after_sys.contains("no other repositories"),
      "compaction must not carry stale AGENTS.md rules: {after_sys}"
    );
    let third_input = bodies[3]["input"].as_array().unwrap();
    assert!(
      !third_input.iter().any(|item| item["role"] == "developer"),
      "first turn after compaction on same node should not resend context: {third_input:?}"
    );
  }

  assert!(matches!(
    c.request(&Request::Stop).await.unwrap(),
    Reply::Ok
  ));
  node.wait().await.unwrap();
}

/// Issue 2026-12-22T210031Z-gamer-pf82: a room participant on OpenAI
/// Responses whose stored system prompt predates the clause saying later
/// instruction updates supersede it.
#[tokio::test(flavor = "multi_thread")]
async fn a_room_participant_with_an_old_prompt_follows_changed_instructions() {
  const OLD_RULE: &str = "Local only: no pushes, no other repositories, no network services.";
  const NEW_RULE: &str = "Work locally by default; approved cross-repo tasks allowed.";
  const CHANGED: &str = "[Stitch: the instructions and skills for this thread changed";

  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let home = d.join("home");
  let app = d.join("app");
  std::fs::create_dir_all(&home).unwrap();
  std::fs::create_dir_all(&app).unwrap();
  std::fs::write(app.join("AGENTS.md"), format!("{OLD_RULE}\n")).unwrap();
  git(&app, &["init", "--quiet"]);
  git(&app, &["add", "AGENTS.md"]);
  git(
    &app,
    &[
      "-c",
      "user.name=T",
      "-c",
      "user.email=t@example.com",
      "commit",
      "--quiet",
      "-m",
      "first",
    ],
  );

  let (base, sent) = serve(vec![
    responses_answer("listed"),
    responses_answer("one"),
    responses_answer("two"),
    responses_answer("summary of earlier work"),
    responses_answer("three"),
  ])
  .await;
  let data = d.join("data");
  let mut c_cfg = Config {
    node: Some("mbp".into()),
    discovery: Some("local".into()),
    sync_interval_secs: Some(0),
    default_model: Some("openai/gpt-5".into()),
    quick_model: Some("openai/gpt-5".into()),
    threads: Some(stitch_node::config::ThreadSettings {
      titles: Some(false),
      ..Default::default()
    }),
    digests: Some(stitch_node::config::DigestSettings {
      enabled: Some(false),
      ..Default::default()
    }),
    apps: Some(AppsSettings {
      port: Some(0),
      ..Default::default()
    }),
    ..Config::default()
  };
  c_cfg.providers.insert(
    "openai".into(),
    ProviderConfig {
      kind: "responses".into(),
      base_url: Some(base.clone()),
      ..ProviderConfig::default()
    },
  );
  c_cfg.save(&data).unwrap();
  keys::set(&data, "openai", "sk-test", Store::File).unwrap();
  let root = RecordRoot::init(&home, "home".parse().unwrap(), Role::Home).unwrap();
  Index::open(&data.join("index.sqlite"))
    .unwrap()
    .refresh(&root)
    .unwrap();

  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();

  // A first chat in the checkout lists the project the room is opened in.
  let Reply::ChatDone { thread, .. } = c.chat(&chat(None, "hello", &app), |_| None).await.unwrap()
  else {
    panic!("expected ChatDone");
  };
  let repo = Index::open(&data.join("index.sqlite"))
    .unwrap()
    .record(&thread.parse().unwrap())
    .unwrap()
    .unwrap()
    .repo;
  assert_ne!(repo.as_str(), "home", "the room must be a project's");

  let Reply::Lines(lines) = c
    .request(&Request::RoomCreate {
      title: Some("Review".into()),
      place: Some(format!("project:{repo}")),
      from_thread: None,
      participants: vec![RoomParticipantSpec {
        model: Some("openai/gpt-5".into()),
        thread: None,
        name: None,
        slug: None,
        node: None,
        tools: true,
        read_only: true,
        reserved_ok: false,
      }],
      scopes: Vec::new(),
      mode: None,
      hop_cap: None,
      budget_usd: None,
    })
    .await
    .unwrap()
  else {
    panic!("expected Lines");
  };
  let info: Value = serde_json::from_str(&lines[0]).unwrap();
  let room = info["room"].as_str().unwrap().to_owned();
  let participant: stitch_records::RecordId = info["participants"][0]["thread"]
    .as_str()
    .unwrap()
    .parse()
    .unwrap();

  // Give the participant the prompt an older Stitch would have stored: the
  // old rule, and nothing about later updates replacing it.
  let old_prompt = format!(
    "You are Stitch.\n\n# This node\n- name: mbp\n\n# Instructions\n\n## AGENTS.md\n\n{OLD_RULE}\n"
  );
  assert!(!old_prompt.contains("instructions and skills for this thread changed"));
  let project = RecordRoot::open(&data.join("projects").join(repo.as_str())).unwrap();
  let mut record = project.read_record(&participant).unwrap();
  let hash = stitch_store::BlobStore::open(&data.join("blobs"))
    .unwrap()
    .put_bytes(old_prompt.as_bytes())
    .unwrap();
  let prompt = record
    .attachments
    .iter_mut()
    .find(|a| a.name.as_deref() == Some("system-prompt.md"))
    .expect("the participant has a stored system prompt");
  prompt.hash = hash;
  prompt.bytes = old_prompt.len() as u64;
  record
    .fields
    .insert("system_prompt".into(), hash.to_string().into());
  std::fs::write(
    project.path_of(&ItemPath::Record(participant.clone())),
    record.to_text(),
  )
  .unwrap();

  std::fs::write(app.join("AGENTS.md"), format!("{NEW_RULE}\n")).unwrap();
  c.chat(&chat(Some(&room), "may we go cross-repo?", &app), |_| None)
    .await
    .unwrap();
  c.chat(&chat(Some(&room), "and now?", &app), |_| None)
    .await
    .unwrap();

  let Reply::Forked(compacted) = c
    .request(&Request::Fork {
      thread: room.clone(),
      upto: None,
      last: Some(0),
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
  c.chat(&chat(Some(&compacted), "go", &app), |_| None)
    .await
    .unwrap();

  {
    let bodies = sent.lock().unwrap();
    assert_eq!(bodies.len(), 5, "{bodies:#?}");
    let with_role = |body: &Value, role: &str| -> Vec<String> {
      body["input"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["role"] == role)
        .map(Value::to_string)
        .collect()
    };

    // Turns 1 and 2 (bodies[0] is the listing chat): the old prompt as
    // stored, superseded by the request's final section, and the update in
    // the developer role, once: sent, then replayed from history.
    for body in &bodies[1..3] {
      let sys = body["instructions"].as_str().unwrap();
      assert!(sys.starts_with(old_prompt.trim_end()), "{sys}");
      assert!(sys.contains(CHANGED), "{sys}");
      assert!(
        sys.contains("supersede the earlier ones with the same authority"),
        "{sys}"
      );
      let input = body["input"].as_array().unwrap();
      let dev: Vec<usize> = (0..input.len())
        .filter(|&i| input[i]["role"] == "developer")
        .collect();
      assert_eq!(dev.len(), 1, "{input:#?}");
      let text = input[dev[0]]["content"][0]["text"].as_str().unwrap();
      assert!(text.starts_with(CHANGED), "{text}");
      assert!(text.contains(NEW_RULE), "{text}");
      // Ahead of the message it came with.
      assert_eq!(input[dev[0] + 1]["role"], "user", "{input:#?}");
      let user = with_role(body, "user");
      assert!(
        !user
          .iter()
          .any(|u| u.contains(NEW_RULE) || u.contains(CHANGED)),
        "{user:#?}"
      );
    }

    // Turn 3, after compaction (bodies[3] is the summary call): the
    // participant's prompt was rebuilt from the current instructions.
    let sys = bodies[4]["instructions"].as_str().unwrap();
    assert!(sys.contains(NEW_RULE), "{sys}");
    assert!(!sys.contains("Local only: no pushes"), "{sys}");
    let dev = with_role(&bodies[4], "developer");
    assert!(dev.is_empty(), "{dev:#?}");
  }

  assert!(matches!(
    c.request(&Request::Stop).await.unwrap(),
    Reply::Ok
  ));
  node.wait().await.unwrap();
}
