//! Worktree affinity, fallback notices, and compacted-successor continuation
//! headers + verbatim goal (issue 2026-12-23T182906Z-beast-c7vz).

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[path = "support/restart.rs"]
mod restart_support;
use restart_support::restart;

use serde_json::{Value, json};
use stitch_node::api::{Reply, Request};
use stitch_node::client::Client;
use stitch_node::config::{AppsSettings, Config, ProviderConfig, ShellSettings, ThreadSettings};
use stitch_node::keys::{self, Store};
use stitch_records::{Author, Draft, RecordId, kinds};
use stitch_store::{Index, IndexedRecord, RecordRoot, Role};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

type Answerer = Box<dyn Fn(&Value, usize) -> String + Send + Sync>;

async fn serve(answer: Answerer) -> (String, Arc<Mutex<Vec<Value>>>) {
  let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
  let base = format!("http://{}", listener.local_addr().unwrap());
  let seen = Arc::new(Mutex::new(Vec::new()));
  let log = seen.clone();
  let answer = Arc::new(answer);
  tokio::spawn(async move {
    let seq = Arc::new(AtomicUsize::new(0));
    while let Ok((mut sock, _)) = listener.accept().await {
      let (log, answer, seq) = (log.clone(), answer.clone(), seq.clone());
      tokio::spawn(async move {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 65536];
        let body: Value = loop {
          let n = sock.read(&mut chunk).await.unwrap();
          if n == 0 {
            return;
          }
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
        let idx = seq.fetch_add(1, Ordering::SeqCst);
        log.lock().unwrap().push(body.clone());
        let response = answer(&body, idx);
        if response == HANG {
          let _held = sock;
          std::future::pending::<()>().await;
          return;
        }
        sock.write_all(response.as_bytes()).await.unwrap();
        sock.shutdown().await.unwrap();
      });
    }
  });
  (base, seen)
}

const HANG: &str = "HANG";

const TOO_LONG: &str = "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\nconnection: close\r\n\r\n{\"type\":\"error\",\"error\":{\"type\":\"invalid_request_error\",\"message\":\"prompt is too long: 1012940 tokens > 1000000 maximum\"}}";

fn sse(events: Vec<(&str, Value)>) -> String {
  let body: String = events
    .iter()
    .map(|(n, d)| format!("event: {n}\ndata: {d}\n\n"))
    .collect();
  format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n{body}")
}

fn call_tool(id: &str, name: &str, input: Value) -> String {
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

fn answer(text: &str) -> String {
  answer_tokens(text, 80)
}

fn answer_tokens(text: &str, input_tokens: u64) -> String {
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

fn setup(data: &Path, home: &Path, anthropic: &str, approval: &str, window: u64) {
  let mut c = Config {
    node: Some("beast".into()),
    discovery: Some("local".into()),
    sync_interval_secs: Some(0),
    threads: Some(ThreadSettings {
      titles: Some(false),
      compact_at: Some(80),
      compact_keep: Some(2),
      ..Default::default()
    }),
    shell: Some(ShellSettings {
      approval: Some(approval.into()),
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

fn git(dir: &Path, args: &[&str]) {
  let out = Command::new("git")
    .arg("-C")
    .arg(dir)
    .args(args)
    .output()
    .unwrap();
  assert!(
    out.status.success(),
    "git {:?} in {}: {}",
    args,
    dir.display(),
    String::from_utf8_lossy(&out.stderr)
  );
}

fn init_repo(dir: &Path, msg: &str) {
  std::fs::create_dir_all(dir).unwrap();
  git(dir, &["init", "--quiet"]);
  git(
    dir,
    &[
      "-c",
      "user.name=Test",
      "-c",
      "user.email=test@example.com",
      "commit",
      "--quiet",
      "--allow-empty",
      "-m",
      msg,
    ],
  );
}

fn add_worktree(main: &Path, wt: &Path, branch: &str) {
  git(
    main,
    &[
      "worktree",
      "add",
      "--quiet",
      "-b",
      branch,
      wt.to_str().unwrap(),
    ],
  );
}

fn project_root_dir(data: &Path) -> PathBuf {
  std::fs::read_dir(data.join("projects"))
    .unwrap()
    .flatten()
    .map(|e| e.path())
    .find(|p| p.is_dir())
    .expect("project record store created")
}

fn records_in(store: &Path, kind: &str) -> Vec<IndexedRecord> {
  let root = RecordRoot::open(store).unwrap();
  let mut index = Index::open_in_memory().unwrap();
  index.refresh(&root).unwrap();
  index.records(Some(kind)).unwrap()
}

fn all_text(req: &Value) -> String {
  format!(
    "{}\n{}",
    req.get("system").map(Value::to_string).unwrap_or_default(),
    req
      .get("messages")
      .map(Value::to_string)
      .unwrap_or_default(),
  )
}

fn is_summary(req: &Value) -> bool {
  req
    .get("system")
    .map(Value::to_string)
    .unwrap_or_default()
    .contains("generates a summary of a conversation")
}

async fn until<T>(what: &str, mut f: impl FnMut() -> Option<T>) -> T {
  for _ in 0..240 {
    if let Some(v) = f() {
      return v;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
  }
  panic!("timed out waiting for {what}");
}

async fn decline_question(c: &mut Client, store: &Path, path: &Path) {
  // The display title can truncate even the filename under a long temporary root.
  let command = format!("write_file {}", path.display());
  let q = until(&format!("approval for {command}"), || {
    records_in(store, kinds::QUESTION).into_iter().find(|r| {
      let root = RecordRoot::open(store).unwrap();
      root
        .read_record(&r.id)
        .map(|rec| rec.field_str("command") == Some(command.as_str()))
        .unwrap_or(false)
    })
  })
  .await;
  for _ in 0..100 {
    match c
      .request(&Request::Answer {
        question: q.id.to_string(),
        allow: false,
        reason: Some("wrong checkout".into()),
        always: false,
      })
      .await
    {
      Ok(_) => return,
      Err(e) if e.to_string().contains("no thread") => {
        tokio::time::sleep(Duration::from_millis(30)).await;
      }
      Err(e) => panic!("{e}"),
    }
  }
  panic!("node never knew question {}", q.id);
}

async fn chat_done(c: &mut Client, thread: Option<&str>, text: &str, cwd: Option<&str>) -> String {
  let req = Request::Chat {
    thread: thread.map(str::to_owned),
    text: text.into(),
    attachments: Vec::new(),
    model: None,
    repo: None,
    cwd: cwd.map(str::to_owned),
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
  match c.chat(&req, |_| None).await.unwrap() {
    Reply::ChatDone { thread, .. } => thread,
    other => panic!("{other:?}"),
  }
}

fn detach(goal: &str, cwd: Option<&str>, parent: Option<&str>, context: Option<&str>) -> Request {
  Request::Detach {
    goal: goal.into(),
    model: None,
    repo: None,
    cwd: cwd.map(str::to_owned),
    parent: parent.map(str::to_owned),
    budget_usd: None,
    budget_tokens: None,
    budget_minutes: None,
    max_steps: None,
    global: false,
    node: None,
    context: context.map(str::to_owned),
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

/// 1. Mid-turn compaction of a spawned thread in worktree A after worktree B
///    is seen: keeps worktree A (prompt, `pwd`, `write_file` unasked in A while
///    asking in B), receives original goal verbatim, is told it is the same
///    thread continued, and never says `"it is not yours"`.
#[tokio::test(flavor = "multi_thread")]
async fn compacted_spawned_thread_keeps_worktree_and_verbatim_goal() {
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let (data, home) = (d.join("data"), d.join("home"));
  let main_wt = d.join("repo");
  let wt_a = d.join("repo-wt-a");
  let wt_b = d.join("repo-wt-b");
  init_repo(&main_wt, "root");
  add_worktree(&main_wt, &wt_a, "branch-a");
  add_worktree(&main_wt, &wt_b, "branch-b");

  let wt_a_clone = wt_a.clone();
  let wt_b_clone = wt_b.clone();
  let (base, sent) = serve(Box::new(move |body, _idx| {
    let text = all_text(body);
    if text.contains("PARENT-SEED") {
      return answer("Parent ready.");
    }
    if text.contains("TOUCH-WT-B") {
      return answer("Touched B.");
    }
    if is_summary(body) {
      return answer("SUMMARY-WITHOUT-GOAL-TEXT");
    }
    if text.contains("TURN-ONE-ONLY") && !text.contains("TRIGGER-MIDWAY") {
      return answer("Turn one done.");
    }
    if text.contains("STEP-ONE-OUT") && !text.contains("SUMMARY-WITHOUT-GOAL-TEXT") {
      return TOO_LONG.to_owned();
    }
    if text.contains("SUMMARY-WITHOUT-GOAL-TEXT") {
      if !text.contains("after-compact-pwd") {
        return call_tool(
          "c_pwd",
          "shell_run",
          json!({"command": "echo after-compact-pwd && pwd"}),
        );
      }
      if !text.contains("probe-a.txt") {
        return call_tool(
          "c_write_a",
          "write_file",
          json!({"path": wt_a_clone.join("probe-a.txt").display().to_string(), "content": "in-a"}),
        );
      }
      if !text.contains("probe-b.txt") {
        return call_tool(
          "c_write_b",
          "write_file",
          json!({"path": wt_b_clone.join("probe-b.txt").display().to_string(), "content": "in-b"}),
        );
      }
      return answer("Finished after compaction in A.");
    }
    if text.contains("TRIGGER-MIDWAY") {
      return call_tool(
        "c_step1",
        "shell_run",
        json!({"command": "echo STEP-ONE-OUT"}),
      );
    }
    answer("Turn one done.")
  }))
  .await;

  setup(&data, &home, &base, "ask", 1_000_000);
  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();

  let parent = chat_done(&mut c, None, "PARENT-SEED", Some(wt_a.to_str().unwrap())).await;
  let proj_store = project_root_dir(&data);

  let goal = "EXACT-VERBATIM-GOAL-42: fix [brackets] and keep worktree A (TURN-ONE-ONLY)";
  let Reply::Detached(child) = c
    .request(&detach(
      goal,
      Some(wt_a.to_str().unwrap()),
      Some(&parent),
      None,
    ))
    .await
    .unwrap()
  else {
    panic!("expected Detached")
  };

  until("first child report", || {
    records_in(&proj_store, kinds::REPORT).into_iter().next()
  })
  .await;

  // Now note worktree B on the running node so B becomes most-recently-seen.
  let _ = chat_done(&mut c, None, "TOUCH-WT-B", Some(wt_b.to_str().unwrap())).await;

  // Send a follow-up that runs a tool then hits TOO_LONG mid-turn.
  c.request(&Request::Send {
    thread: child.clone(),
    text: "TRIGGER-MIDWAY".into(),
    from: None,
    keep: false,
    interject: false,
    scopes: Vec::new(),
  })
  .await
  .unwrap();

  decline_question(&mut c, &proj_store, &wt_b.join("probe-b.txt")).await;

  until("second child report", || {
    let reps = records_in(&proj_store, kinds::REPORT);
    (reps.len() >= 2).then_some(reps)
  })
  .await;

  assert_eq!(
    std::fs::read_to_string(wt_a.join("probe-a.txt")).unwrap(),
    "in-a",
    "write_file in wt_a must succeed unasked"
  );
  assert!(
    !wt_b.join("probe-b.txt").exists(),
    "write_file in wt_b must have asked and been declined"
  );

  let calls = sent.lock().unwrap().clone();
  let successor_first = calls
    .iter()
    .find(|b| !is_summary(b) && all_text(b).contains("SUMMARY-WITHOUT-GOAL-TEXT"))
    .expect("successor call");
  let prompt = all_text(successor_first);

  assert!(
    prompt.contains(&format!("is at {} here", wt_a.display())),
    "successor where_note must name wt_a ({}):\n{prompt}",
    wt_a.display()
  );
  assert!(
    !prompt.contains(&format!("is at {} here", wt_b.display())),
    "successor where_note must NOT name wt_b ({}):\n{prompt}",
    wt_b.display()
  );

  let after_pwd = calls
    .iter()
    .map(all_text)
    .find(|t| t.contains("after-compact-pwd") && t.contains("tool_result"))
    .expect("pwd tool_result");
  assert!(
    after_pwd.contains(&wt_a.display().to_string()),
    "pwd after compaction must be wt_a ({}):\n{after_pwd}",
    wt_a.display()
  );

  assert!(
    prompt.contains(goal),
    "successor must receive original goal verbatim:\n{prompt}"
  );
  assert!(
    prompt.contains("same thread as"),
    "successor must be told it is the same thread continued:\n{prompt}"
  );
  assert!(
    !prompt.contains("it is not yours"),
    "compacted successor must NOT say 'it is not yours':\n{prompt}"
  );
  assert!(
    !prompt.contains("copied so you have its context"),
    "compacted successor must NOT say 'copied so you have its context':\n{prompt}"
  );

  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();
}

/// 2. Between-turn compaction AND compaction of a compaction: both preserve
///    worktree A (after B is seen), preserve `cwd_node`, deliver the original
///    verbatim goal, and never emit `"it is not yours"`.
#[tokio::test(flavor = "multi_thread")]
async fn between_turn_compaction_and_compaction_of_compaction_keep_worktree_and_goal() {
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let (data, home) = (d.join("data"), d.join("home"));
  let main_wt = d.join("repo");
  let wt_a = d.join("repo-wt-a");
  let wt_b = d.join("repo-wt-b");
  init_repo(&main_wt, "root");
  add_worktree(&main_wt, &wt_a, "branch-a");
  add_worktree(&main_wt, &wt_b, "branch-b");

  let summaries = Arc::new(AtomicUsize::new(0));
  let summaries_cb = summaries.clone();
  let (base, sent) = serve(Box::new(move |body, _idx| {
    let text = all_text(body);
    if text.contains("PARENT-SEED") || text.contains("TOUCH-WT-B") {
      return answer("Ok.");
    }
    if is_summary(body) {
      let n = summaries_cb.fetch_add(1, Ordering::SeqCst) + 1;
      return answer(&format!("COMPACT-SUMMARY-{n}"));
    }
    // Report high token count (900 >= 80% of 1000 window) so the next turn
    // triggers between-turn compaction.
    answer_tokens("Turn completed.", 900)
  }))
  .await;

  setup(&data, &home, &base, "ask", 1000);
  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();

  let parent = chat_done(&mut c, None, "PARENT-SEED", Some(wt_a.to_str().unwrap())).await;
  let proj_store = project_root_dir(&data);

  let goal = "ORIGINAL-CHAIN-GOAL-99: survive double compaction";
  let Reply::Detached(child) = c
    .request(&detach(
      goal,
      Some(wt_a.to_str().unwrap()),
      Some(&parent),
      None,
    ))
    .await
    .unwrap()
  else {
    panic!()
  };

  until("turn 1 report", || {
    records_in(&proj_store, kinds::REPORT).into_iter().next()
  })
  .await;

  // Touch wt_b, then Send -> triggers between-turn compaction #1.
  let _ = chat_done(&mut c, None, "TOUCH-WT-B", Some(wt_b.to_str().unwrap())).await;
  c.request(&Request::Send {
    thread: child.clone(),
    text: "SECOND-TURN".into(),
    from: None,
    keep: false,
    interject: false,
    scopes: Vec::new(),
  })
  .await
  .unwrap();
  until("turn 2 report", || {
    let reps = records_in(&proj_store, kinds::REPORT);
    (reps.len() >= 2).then_some(reps)
  })
  .await;

  // Touch wt_b again, then Send -> triggers compaction #2 (compaction of a compaction).
  let _ = chat_done(&mut c, None, "TOUCH-WT-B", Some(wt_b.to_str().unwrap())).await;
  c.request(&Request::Send {
    thread: child.clone(),
    text: "THIRD-TURN".into(),
    from: None,
    keep: false,
    interject: false,
    scopes: Vec::new(),
  })
  .await
  .unwrap();
  until("turn 3 report", || {
    let reps = records_in(&proj_store, kinds::REPORT);
    (reps.len() >= 3).then_some(reps)
  })
  .await;

  assert_eq!(summaries.load(Ordering::SeqCst), 2, "compacted twice");

  let calls = sent.lock().unwrap().clone();
  for (label, marker) in [
    ("compaction #1", "COMPACT-SUMMARY-1"),
    ("compaction #2", "COMPACT-SUMMARY-2"),
  ] {
    let req = calls
      .iter()
      .find(|b| !is_summary(b) && all_text(b).contains(marker))
      .unwrap_or_else(|| panic!("missing model call for {label}"));
    let prompt = all_text(req);
    assert!(
      prompt.contains(&format!("is at {} here", wt_a.display())),
      "{label} must keep wt_a:\n{prompt}"
    );
    assert!(
      !prompt.contains(&format!("is at {} here", wt_b.display())),
      "{label} must NOT drift to wt_b:\n{prompt}"
    );
    assert!(
      prompt.contains(goal),
      "{label} must carry original goal verbatim:\n{prompt}"
    );
    assert!(
      prompt.contains("same thread as"),
      "{label} must say same thread continued:\n{prompt}"
    );
    assert!(
      !prompt.contains("it is not yours"),
      "{label} must NOT say 'it is not yours':\n{prompt}"
    );
  }

  // Verify final compacted record carries both `cwd` and `cwd_node`.
  let root = RecordRoot::open(&proj_store).unwrap();
  let mut idx = Index::open_in_memory().unwrap();
  idx.refresh(&root).unwrap();
  let c1 = idx.compacted_into(&child.parse().unwrap()).unwrap();
  let c2 = idx.compacted_into(&c1).unwrap();
  let rec2 = root.read_record(&c2).unwrap();
  assert_eq!(rec2.field_str("cwd"), Some(wt_a.to_str().unwrap()));
  assert_eq!(rec2.field_str("cwd_node"), Some("beast"));

  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();
}

/// 3. Worktree affinity across wake-up (`send`), plain fork (`Request::Fork`),
///    interactive continuation from outside the project (`cwd: None`), and
///    plain resume after a node restart (`detached::resume_all`).
#[tokio::test(flavor = "multi_thread")]
async fn worktree_affinity_across_plain_resume_fork_wakeup_and_restart() {
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let (data, home) = (d.join("data"), d.join("home"));
  let main_wt = d.join("repo");
  let wt_a = d.join("repo-wt-a");
  let wt_b = d.join("repo-wt-b");
  init_repo(&main_wt, "root");
  add_worktree(&main_wt, &wt_a, "branch-a");
  add_worktree(&main_wt, &wt_b, "branch-b");

  let wt_a_cb = wt_a.clone();
  let wt_b_cb = wt_b.clone();
  let hang_once = Arc::new(AtomicBool::new(true));
  let hang_cb = hang_once.clone();
  let hung = Arc::new(AtomicBool::new(false));
  let hung_cb = hung.clone();

  let (base, sent) = serve(Box::new(move |body, _idx| {
    let text = all_text(body);
    if text.contains("TOUCH-WT-B") {
      return answer("Touched B.");
    }
    // Fork check: run pwd (checked before WAKE-VERIFY since fork inherits wake_tid's history).
    if text.contains("FORK-VERIFY") {
      if !text.contains("fork-pwd") {
        return call_tool(
          "f_pwd",
          "shell_run",
          json!({"command": "echo fork-pwd && pwd"}),
        );
      }
      return answer("Fork verified.");
    }
    // Wake-up check: pwd + write_file A (unasked) + write_file B (asks).
    if text.contains("WAKE-VERIFY") {
      if !text.contains("wake-pwd") {
        return call_tool(
          "w_pwd",
          "shell_run",
          json!({"command": "echo wake-pwd && pwd"}),
        );
      }
      if !text.contains("wake-a.txt") {
        return call_tool(
          "w_a",
          "write_file",
          json!({"path": wt_a_cb.join("wake-a.txt").display().to_string(), "content": "w-a"}),
        );
      }
      if !text.contains("wake-b.txt") {
        return call_tool(
          "w_b",
          "write_file",
          json!({"path": wt_b_cb.join("wake-b.txt").display().to_string(), "content": "w-b"}),
        );
      }
      return answer("Wake verified.");
    }
    // Interactive outside-cwd check: run pwd.
    if text.contains("INTERACTIVE-CONTINUE") {
      if !text.contains("chat-pwd") {
        return call_tool(
          "i_pwd",
          "shell_run",
          json!({"command": "echo chat-pwd && pwd"}),
        );
      }
      return answer("Interactive verified.");
    }
    // Restart plain-resume thread: step 1 runs a command, step 2 hangs before
    // restart, then after restart resumes and checks pwd + write_file A/B!
    if text.contains("RESTART-THREAD") {
      if !text.contains("before-restart") {
        return call_tool(
          "r_step1",
          "shell_run",
          json!({"command": "echo before-restart"}),
        );
      }
      if hang_cb.swap(false, Ordering::SeqCst) {
        hung_cb.store(true, Ordering::SeqCst);
        return HANG.to_owned();
      }
      if !text.contains("resumed-pwd") {
        return call_tool(
          "r_pwd",
          "shell_run",
          json!({"command": "echo resumed-pwd && pwd"}),
        );
      }
      if !text.contains("resume-a.txt") {
        return call_tool(
          "r_a",
          "write_file",
          json!({"path": wt_a_cb.join("resume-a.txt").display().to_string(), "content": "r-a"}),
        );
      }
      if !text.contains("resume-b.txt") {
        return call_tool(
          "r_b",
          "write_file",
          json!({"path": wt_b_cb.join("resume-b.txt").display().to_string(), "content": "r-b"}),
        );
      }
      return answer("Resumed in A.");
    }
    answer("Ready.")
  }))
  .await;

  setup(&data, &home, &base, "ask", 1_000_000);
  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();

  // (a) Interactive chat in wt_a, then touch wt_b, then continue with cwd=None.
  let chat_id = chat_done(&mut c, None, "CHAT-SEED", Some(wt_a.to_str().unwrap())).await;
  let proj_store = project_root_dir(&data);

  // (b) Detached thread in wt_a for wake-up & plain fork.
  let Reply::Detached(wake_tid) = c
    .request(&detach(
      "DETACHED-SEED",
      Some(wt_a.to_str().unwrap()),
      None,
      None,
    ))
    .await
    .unwrap()
  else {
    panic!()
  };
  until("detached seed report", || {
    records_in(&proj_store, kinds::REPORT).into_iter().next()
  })
  .await;

  // (c) Detached thread in wt_a that hangs on step 2 so we can restart & resume it.
  let Reply::Detached(restart_tid) = c
    .request(&detach(
      "RESTART-THREAD",
      Some(wt_a.to_str().unwrap()),
      None,
      None,
    ))
    .await
    .unwrap()
  else {
    panic!()
  };
  until("restart thread reached step 2 hang", || {
    hung.load(Ordering::SeqCst).then_some(())
  })
  .await;

  // Now touch wt_b so wt_b is most-recently-seen in checkouts.toml!
  let _ = chat_done(&mut c, None, "TOUCH-WT-B", Some(wt_b.to_str().unwrap())).await;

  // Verify (a): interactive chat continued with cwd=None stays in wt_a.
  let _ = chat_done(&mut c, Some(&chat_id), "INTERACTIVE-CONTINUE", None).await;

  // Verify (b1): wake-up via Send stays in wt_a (prompt, pwd, write_file A unasked, B asks).
  c.request(&Request::Send {
    thread: wake_tid.clone(),
    text: "WAKE-VERIFY".into(),
    from: None,
    keep: false,
    interject: false,
    scopes: Vec::new(),
  })
  .await
  .unwrap();
  decline_question(&mut c, &proj_store, &wt_b.join("wake-b.txt")).await;
  until("wake verify report", || {
    let reps = records_in(&proj_store, kinds::REPORT);
    (reps.len() >= 2).then_some(reps)
  })
  .await;
  assert_eq!(
    std::fs::read_to_string(wt_a.join("wake-a.txt")).unwrap(),
    "w-a"
  );
  assert!(!wt_b.join("wake-b.txt").exists());

  // Verify (b2): plain fork carries cwd + cwd_node and stays in wt_a when
  // continued with cwd=None.
  let Reply::Forked(fork_id) = c
    .request(&Request::Fork {
      thread: wake_tid.clone(),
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
    panic!("expected Forked")
  };
  let fork_rec = RecordRoot::open(&proj_store)
    .unwrap()
    .read_record(&fork_id.parse().unwrap())
    .unwrap();
  assert_eq!(fork_rec.field_str("cwd"), Some(wt_a.to_str().unwrap()));
  assert_eq!(fork_rec.field_str("cwd_node"), Some("beast"));
  let _ = chat_done(&mut c, Some(&fork_id), "FORK-VERIFY", None).await;

  // Verify (c): restart the node while `restart_tid` is unfinished (and wt_b is
  // head of checkouts.toml on disk) -> `resume_all` resumes it in wt_a!
  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();
  let node = restart(&data).await;
  let mut c = Client::connect(&data).await.unwrap();
  decline_question(&mut c, &proj_store, &wt_b.join("resume-b.txt")).await;
  until("resumed thread report", || {
    records_in(&proj_store, kinds::REPORT)
      .into_iter()
      .find(|r| {
        let root = RecordRoot::open(&proj_store).unwrap();
        root
          .read_record(&r.id)
          .ok()
          .and_then(|rec| rec.refs.first("thread").map(|t| t.id.to_string()))
          .as_deref()
          == Some(restart_tid.as_str())
      })
  })
  .await;
  assert_eq!(
    std::fs::read_to_string(wt_a.join("resume-a.txt")).unwrap(),
    "r-a",
    "resumed thread must write unasked in wt_a"
  );
  assert!(
    !wt_b.join("resume-b.txt").exists(),
    "resumed thread must NOT have wt_b as write root"
  );

  let calls: Vec<String> = sent.lock().unwrap().iter().map(all_text).collect();
  for (label, marker) in [
    ("interactive continue", "chat-pwd"),
    ("wake-up send", "wake-pwd"),
    ("plain fork", "fork-pwd"),
    ("plain resume after restart", "resumed-pwd"),
  ] {
    let found = calls
      .iter()
      .find(|t| t.contains(marker) && t.contains("tool_result"))
      .unwrap_or_else(|| panic!("missing pwd tool_result for {label}"));
    assert!(
      found.contains(&wt_a.display().to_string()),
      "{label} pwd must be wt_a ({}):\n{found}",
      wt_a.display()
    );
  }
  for (label, marker) in [
    ("wake-up send", "WAKE-VERIFY"),
    ("plain fork", "FORK-VERIFY"),
    ("interactive continue", "INTERACTIVE-CONTINUE"),
  ] {
    let found = calls
      .iter()
      .find(|t| t.contains(marker))
      .unwrap_or_else(|| panic!("missing call for {label}"));
    assert!(
      found.contains(&format!("is at {} here", wt_a.display())),
      "{label} prompt must name wt_a:\n{found}"
    );
    assert!(
      !found.contains(&format!("is at {} here", wt_b.display())),
      "{label} prompt must NOT name wt_b:\n{found}"
    );
  }

  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();
}

/// 4. Fallback cases + thread is told so in `where_note`:
///    (a) gone (deleted worktree)
///    (b) belongs to another project
///    (b2) unknown checkout of the same project (not in checkouts.toml)
///    (c) recorded on another node (`cwd_node != me`), even if that path exists here
#[tokio::test(flavor = "multi_thread")]
async fn worktree_fallback_notices_for_gone_other_project_unknown_and_other_node() {
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let (data, home) = (d.join("data"), d.join("home"));
  let main_wt = d.join("repo");
  let wt_a = d.join("repo-wt-a");
  let wt_b = d.join("repo-wt-b");
  let wt_gone = d.join("repo-wt-gone");
  let unknown_c = d.join("repo-unknown-c");
  let other_proj = d.join("other-proj");
  init_repo(&main_wt, "root");
  add_worktree(&main_wt, &wt_a, "branch-a");
  add_worktree(&main_wt, &wt_b, "branch-b");
  add_worktree(&main_wt, &wt_gone, "branch-gone");
  add_worktree(&main_wt, &unknown_c, "branch-unknown");
  init_repo(&other_proj, "other-root");

  let (base, sent) = serve(Box::new(|_body, _idx| answer("Noted."))).await;

  setup(&data, &home, &base, "ask", 1_000_000);
  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();

  // Register wt_a and wt_gone, then touch wt_b last so wt_b is fallback.
  let _ = chat_done(&mut c, None, "SEED-A", Some(wt_a.to_str().unwrap())).await;
  let _ = chat_done(&mut c, None, "SEED-GONE", Some(wt_gone.to_str().unwrap())).await;
  let _ = chat_done(&mut c, None, "SEED-B", Some(wt_b.to_str().unwrap())).await;
  let proj_store = project_root_dir(&data);

  // Remove wt_gone from disk!
  std::fs::remove_dir_all(&wt_gone).unwrap();

  // Publish 4 synthetic thread records in the project store covering each fallback case.
  let root = RecordRoot::open(&proj_store).unwrap();
  let beast: stitch_records::NodeName = "beast".parse().unwrap();
  let make_thread = |cwd: &Path, cwd_node: &str| -> RecordId {
    root
      .publish(
        &beast,
        Draft::new(kinds::THREAD, Author::user(beast.clone()))
          .unwrap()
          .body("# test\n")
          .field("cwd", cwd.to_str().unwrap())
          .unwrap()
          .field("cwd_node", cwd_node)
          .unwrap(),
      )
      .unwrap()
      .id
  };
  let t_gone = make_thread(&wt_gone, "beast");
  let t_other_proj = make_thread(&other_proj, "beast");
  let t_unknown = make_thread(&unknown_c, "beast");
  let t_other_node = make_thread(&wt_a, "mbp"); // wt_a EXISTS and IS in checkouts.toml here!

  // Restart so the node's index sees the 4 published records cleanly.
  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();
  let node = restart(&data).await;
  let mut c = Client::connect(&data).await.unwrap();

  let _ = chat_done(&mut c, Some(t_gone.as_str()), "CASE-GONE", None).await;
  let _ = chat_done(&mut c, Some(t_other_proj.as_str()), "CASE-OTHER-PROJ", None).await;
  let _ = chat_done(&mut c, Some(t_unknown.as_str()), "CASE-UNKNOWN", None).await;
  let _ = chat_done(&mut c, Some(t_other_node.as_str()), "CASE-OTHER-NODE", None).await;

  let calls: Vec<String> = sent.lock().unwrap().iter().map(all_text).collect();
  let check = |marker: &str, expected_dir: &Path, expected_reason: &str| {
    let prompt = calls
      .iter()
      .find(|t| t.contains(marker))
      .unwrap_or_else(|| panic!("missing call for {marker}"));
    assert!(
      prompt.contains(&format!("is at {} here", wt_b.display())),
      "{marker} must fall back to wt_b ({}):\n{prompt}",
      wt_b.display()
    );
    assert!(
      prompt.contains(&expected_dir.display().to_string())
        && prompt.contains(expected_reason)
        && prompt.contains(&format!("fell back to {}", wt_b.display())),
      "{marker} must tell thread why it fell back ({expected_reason}):\n{prompt}"
    );
  };

  check("CASE-GONE", &wt_gone, "is gone on beast");
  check("CASE-OTHER-PROJ", &other_proj, "belongs to another project");
  check(
    "CASE-UNKNOWN",
    &unknown_c,
    "is not a known checkout of this project on this node",
  );
  check(
    "CASE-OTHER-NODE",
    &wt_a,
    "was recorded on node mbp, not beast",
  );

  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();
}

/// 5. A thread spawned with another thread's context keeps `"copied so you
///    have its context; it is not yours"`, and a compacted regular user chat
///    (no `goal`) emits neither `spawned_header` nor `continued_header`.
#[tokio::test(flavor = "multi_thread")]
async fn spawn_with_context_and_compacted_user_chat_headers() {
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let (data, home) = (d.join("data"), d.join("home"));

  let (base, sent) = serve(Box::new(|body, _idx| {
    let text = all_text(body);
    if is_summary(body) {
      return answer("USER-CHAT-SUMMARY");
    }
    if text.contains("USER-CHAT-FIRST") {
      // High tokens to trigger between-turn compaction on the user chat.
      return answer_tokens("User answer 1.", 900);
    }
    answer("Done.")
  }))
  .await;

  setup(&data, &home, &base, "ask", 1000);
  let node = stitch_node::start(&data).await.unwrap();
  let mut c = Client::connect(&data).await.unwrap();

  // (a) Regular user chat -> compacts on second message -> NO spawned_header or continued_header.
  let user_chat = chat_done(&mut c, None, "USER-CHAT-FIRST", None).await;
  let _ = chat_done(&mut c, Some(&user_chat), "USER-CHAT-SECOND", None).await;

  // (b) Spawn a child with `context: <user_chat>` and `parent: <user_chat>` ->
  // MUST retain `"copied so you have its context; it is not yours"`.
  let Reply::Detached(_child) = c
    .request(&detach(
      "CHILD-WITH-CONTEXT-GOAL",
      None,
      Some(&user_chat),
      Some(&user_chat),
    ))
    .await
    .unwrap()
  else {
    panic!()
  };
  until("child report", || {
    records_in(&home, kinds::REPORT).into_iter().next()
  })
  .await;

  let calls: Vec<String> = sent.lock().unwrap().iter().map(all_text).collect();

  let compacted_user = calls
    .iter()
    .find(|t| t.contains("USER-CHAT-SECOND") && t.contains("USER-CHAT-SUMMARY"))
    .expect("compacted user chat turn");
  assert!(
    !compacted_user.contains("it is not yours"),
    "compacted user chat must not get spawned_header:\n{compacted_user}"
  );
  assert!(
    !compacted_user.contains("The goal you were started with"),
    "compacted user chat has no goal:\n{compacted_user}"
  );

  let spawned_ctx = calls
    .iter()
    .find(|t| t.contains("CHILD-WITH-CONTEXT-GOAL"))
    .expect("spawned child with context call");
  assert!(
    spawned_ctx.contains("copied so you have its context; it is not yours"),
    "spawn(context:) must keep 'it is not yours':\n{spawned_ctx}"
  );

  c.request(&Request::Stop).await.unwrap();
  node.wait().await.unwrap();
}
