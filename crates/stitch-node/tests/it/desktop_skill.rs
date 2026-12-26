//! Stitch's own `desktop` skill (design §2.17, §2.33): its group's tools
//! are lazy behind it, none listed before the skill is read;
//! `read_skill("desktop")` lists `desktop_handoff` (discovery only) for
//! the turn's next steps and the thread's next turns, and never where the
//! desktop tools are off for the thread or the node. And the `phone` skill
//! (design §2.37), whose tools are never listed before it is read.

use std::path::Path;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use stitch_node::api::{Reply, Request};
use stitch_node::client::Client;
use stitch_node::config::{AppsSettings, Config, ProviderConfig};
use stitch_node::keys::{self, Store};
use stitch_store::{Index, RecordRoot, Role};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

async fn serve(responses: Vec<String>) -> (String, Arc<Mutex<Vec<Value>>>) {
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

fn tool_call(id: &str, name: &str, input: Value) -> String {
  sse(vec![
    (
      "message_start",
      json!({"type": "message_start", "message": {"model": "claude-opus-5-6", "usage": {"input_tokens": 50}}}),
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
  sse(vec![
    (
      "message_start",
      json!({"type": "message_start", "message": {"model": "claude-opus-5-6", "usage": {"input_tokens": 80}}}),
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

fn setup(data: &Path, home: &Path, anthropic: &str, desktop: bool) {
  setup_with(data, home, anthropic, desktop, false);
}

fn setup_with(data: &Path, home: &Path, anthropic: &str, desktop: bool, phone: bool) {
  let mut c = Config {
    desktop: Some(stitch_node::desktop::DesktopSettings {
      enabled: Some(desktop),
      ..Default::default()
    }),
    phone: Some(stitch_node::phone::PhoneSettings {
      enabled: Some(phone),
    }),
    node: Some("mbp".into()),
    discovery: Some("local".into()),
    sync_interval_secs: Some(0),
    threads: Some(stitch_node::config::ThreadSettings {
      titles: Some(false),
      ..Default::default()
    }),
    shell: Some(stitch_node::config::ShellSettings {
      approval: Some("ask".into()),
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
    attachments: Vec::new(),
    model: None,
    repo: None,
    cwd: None,
    global: true,
    env: vec![("PATH".into(), std::env::var("PATH").unwrap_or_default())],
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

fn tools_of(body: &Value) -> Vec<String> {
  body["tools"]
    .as_array()
    .unwrap()
    .iter()
    .map(|t| t["name"].as_str().unwrap().to_owned())
    .collect()
}

fn desktop_tools(body: &Value) -> Vec<String> {
  tools_of(body)
    .into_iter()
    .filter(|n| n.starts_with("desktop_"))
    .collect()
}

fn phone_tools(body: &Value) -> Vec<String> {
  tools_of(body)
    .into_iter()
    .filter(|n| n.starts_with("phone_"))
    .collect()
}

/// A turn of `request` on a node at `data`: its last reply, and its tool
/// results.
async fn turn(c: &mut Client, request: Request) -> (Reply, Vec<(bool, String)>) {
  let mut results = Vec::new();
  let done = c
    .chat(&request, |r| {
      if let Reply::ToolResult { ok, output } = r {
        results.push((*ok, output.clone()));
      }
      None
    })
    .await
    .unwrap();
  (done, results)
}

#[tokio::test(flavor = "multi_thread")]
async fn reading_the_desktop_skill_lists_only_its_handoff_for_the_thread() {
  let dir = tempfile::tempdir().unwrap();
  let data = dir.path().join("data");
  let (base, sent) = serve(vec![
    tool_call("r1", "read_skill", json!({"name": "desktop"})),
    answer("Read."),
    answer("Still here."),
  ])
  .await;
  setup(&data, &dir.path().join("home"), &base, true);
  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();
  let (done, results) = turn(&mut c, chat(None, "Look at my screen")).await;
  let Reply::ChatDone { thread, .. } = done else {
    panic!("{done:?}")
  };
  {
    let bodies = sent.lock().unwrap();
    // Before the skill is read: none of the group's tools are listed; the
    // skill's line names them.
    assert!(
      desktop_tools(&bodies[0]).is_empty(),
      "{:?}",
      tools_of(&bodies[0])
    );
    let names = tools_of(&bodies[0]);
    assert!(names.iter().any(|n| n == "otter_run") && names.iter().any(|n| n == "read_skill"));
    let system = bodies[0]["system"].to_string();
    assert!(
      system.contains("- desktop: See and act on this machine's screens")
        && system.contains("its tools desktop_act, desktop_capture, desktop_handoff, desktop_list"),
      "{system}"
    );
    // After: desktop_handoff only, for the turn's next step.
    assert_eq!(desktop_tools(&bodies[1]), ["desktop_handoff"]);
  }
  let (ok, skill) = &results[0];
  assert!(*ok, "{skill}");
  assert!(
    skill.contains("## desktop_capture")
      && skill.contains("## desktop_act")
      && skill.contains("## desktop_list")
      && !skill.contains("## desktop_handoff")
      && skill.contains("Now in your tool list: desktop_handoff"),
    "{skill}"
  );
  // The thread's next turn keeps it listed.
  let (done, _) = turn(&mut c, chat(Some(&thread), "And now?")).await;
  assert!(matches!(done, Reply::ChatDone { .. }), "{done:?}");
  assert_eq!(desktop_tools(&sent.lock().unwrap()[2]), ["desktop_handoff"]);
  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();
}

/// Reading the skill never unlocks what the thread's tool set turns off.
#[tokio::test(flavor = "multi_thread")]
async fn reading_the_desktop_skill_unlocks_nothing_the_thread_has_off() {
  let dir = tempfile::tempdir().unwrap();
  let data = dir.path().join("data");
  let (base, sent) = serve(vec![
    tool_call("r1", "read_skill", json!({"name": "desktop"})),
    answer("Read."),
  ])
  .await;
  setup(&data, &dir.path().join("home"), &base, true);
  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();
  let mut request = chat(None, "Look at my screen");
  if let Request::Chat { tools, .. } = &mut request {
    *tools = vec!["-desktop".into()];
  }
  let (done, results) = turn(&mut c, request).await;
  assert!(matches!(done, Reply::ChatDone { .. }), "{done:?}");
  {
    let bodies = sent.lock().unwrap();
    assert!(desktop_tools(&bodies[0]).is_empty());
    assert!(
      desktop_tools(&bodies[1]).is_empty(),
      "{:?}",
      tools_of(&bodies[1])
    );
    assert!(!bodies[0]["system"].to_string().contains("- desktop: "));
  }
  assert!(
    !results[0].1.contains("Now in your tool list"),
    "{}",
    results[0].1
  );
  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();
}

/// A node with its desktop off has no skill to read, and no tools.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_with_its_desktop_off_has_no_desktop_skill() {
  let dir = tempfile::tempdir().unwrap();
  let data = dir.path().join("data");
  let (base, sent) = serve(vec![
    tool_call("r1", "read_skill", json!({"name": "desktop"})),
    answer("Nothing."),
  ])
  .await;
  setup(&data, &dir.path().join("home"), &base, false);
  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();
  let (done, results) = turn(&mut c, chat(None, "Look at my screen")).await;
  assert!(matches!(done, Reply::ChatDone { .. }), "{done:?}");
  {
    let bodies = sent.lock().unwrap();
    assert!(desktop_tools(&bodies[0]).is_empty());
    assert!(desktop_tools(&bodies[1]).is_empty());
    assert!(!bodies[0]["system"].to_string().contains("- desktop: "));
  }
  assert!(!results[0].0, "{}", results[0].1);
  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();
}

/// The phone tools before and after `read_skill("phone")` in a thread with
/// these changes to its tools and skills, the system prompt, and what the
/// skill said.
async fn phone_thread(
  enabled: bool,
  tools: &[&str],
  skills: &[&str],
) -> (Vec<String>, Vec<String>, String, String) {
  let dir = tempfile::tempdir().unwrap();
  let data = dir.path().join("data");
  let (base, sent) = serve(vec![
    tool_call("r1", "read_skill", json!({"name": "phone"})),
    answer("Read."),
  ])
  .await;
  setup_with(&data, &dir.path().join("home"), &base, false, enabled);
  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();
  let mut request = chat(None, "Use my iPhone");
  if let Request::Chat {
    tools: t,
    skills: s,
    ..
  } = &mut request
  {
    *t = tools.iter().map(|x| x.to_string()).collect();
    *s = skills.iter().map(|x| x.to_string()).collect();
  }
  let (done, results) = turn(&mut c, request).await;
  assert!(matches!(done, Reply::ChatDone { .. }), "{done:?}");
  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();
  let bodies = sent.lock().unwrap();
  // Nor does any other definition carry one of them: only the skill's line.
  let elsewhere = bodies[0]["tools"].to_string();
  assert!(
    !elsewhere.contains("phone_act") && !elsewhere.contains("phone_capture"),
    "{elsewhere}"
  );
  (
    phone_tools(&bodies[0]),
    phone_tools(&bodies[1]),
    bodies[0]["system"].to_string(),
    results[0].1.clone(),
  )
}

const PHONE_LINE: &str = "- phone: See and use the user's own iPhone";

/// By default a thread has the skill's line, and no phone tool's definition,
/// `phone_handoff`'s included.
#[tokio::test(flavor = "multi_thread")]
async fn no_phone_tool_is_listed_before_its_skill_is_read() {
  let (before, after, system, skill) = phone_thread(true, &[], &[]).await;
  assert!(before.is_empty(), "{before:?}");
  assert_eq!(system.matches(PHONE_LINE).count(), 1, "{system}");
  assert_eq!(after, ["phone_handoff"]);
  for t in ["phone_list", "phone_capture", "phone_act"] {
    assert!(skill.contains(&format!("## {t}")), "{skill}");
  }
  assert!(skill.contains("Now in your tool list: phone_handoff"));
}

/// Without `otter_run` a lazy group's tools are otherwise listed; these not.
#[tokio::test(flavor = "multi_thread")]
async fn without_otter_reading_the_phone_skill_is_still_what_lists_its_tools() {
  let (before, mut after, _, skill) = phone_thread(true, &[], &["-otter"]).await;
  assert!(before.is_empty(), "{before:?}");
  after.sort();
  assert_eq!(
    after,
    ["phone_act", "phone_capture", "phone_handoff", "phone_list"]
  );
  assert!(skill.contains("Call them directly"), "{skill}");
}

/// Off for the thread, its skill off, or off on the node: nothing at all.
#[tokio::test(flavor = "multi_thread")]
async fn where_the_phone_is_off_neither_its_line_nor_its_tools_show() {
  for (enabled, tools, skills) in [
    (false, &[][..], &[][..]),
    (true, &["-phone"][..], &[][..]),
    (true, &[][..], &["-phone"][..]),
  ] {
    let (before, after, system, _) = phone_thread(enabled, tools, skills).await;
    assert!(
      before.is_empty() && after.is_empty(),
      "{before:?} {after:?}"
    );
    assert!(!system.contains(PHONE_LINE));
  }
}

/// Without its skill (off, or the user's own of that name in its place) a
/// phone tool is not there to be called by name either. The call has no
/// action: were it to pass, it would still reach no phone.
#[tokio::test(flavor = "multi_thread")]
async fn a_phone_tool_called_by_name_needs_its_skill() {
  for (own, skills, there) in [
    (false, vec![], true),
    (false, vec!["-phone".to_owned()], false),
    (true, vec![], false),
  ] {
    let dir = tempfile::tempdir().unwrap();
    let (data, home) = (dir.path().join("data"), dir.path().join("home"));
    let (base, sent) = serve(vec![
      tool_call("r1", "phone_act", json!({})),
      tool_call(
        "r2",
        "otter_run",
        json!({"code": "{} | Tool.Call(\"phone_act\")"}),
      ),
      answer("No."),
    ])
    .await;
    setup_with(&data, &home, &base, false, true);
    if own {
      let skill = home.join("skills/phone");
      std::fs::create_dir_all(&skill).unwrap();
      let text = "---\nname: phone\ndescription: Numbers I call.\n---\nNone.\n";
      std::fs::write(skill.join("SKILL.md"), text).unwrap();
    }
    let node = stitch_node::start(&data).await.unwrap();
    let mut c = Client::connect(&data).await.unwrap();
    let mut request = chat(None, "Use my iPhone");
    if let Request::Chat { skills: s, .. } = &mut request {
      *s = skills;
    }
    let (_, results) = turn(&mut c, request).await;
    c.request(&Request::Stop).await.unwrap();
    node.wait().await.unwrap();
    assert!(phone_tools(&sent.lock().unwrap()[0]).is_empty());
    assert_eq!(results.len(), 2);
    for (ok, said) in results {
      assert!(!ok);
      assert_eq!(said.contains("phone_act needs `action`"), there, "{said}");
    }
  }
}
