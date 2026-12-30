//! What a thread is not allowed holds (design §2.14): single tools turned
//! on or off are enforced at each call, however it is made, and a thread
//! never has more than whoever started it. Commands run without asking
//! here (yolo), so only the tool set stands in their way.

#[path = "support/restart.rs"]
mod restart_support;
use restart_support::restart;

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use stitch_node::api::{Reply, Request};
use stitch_node::client::Client;
use stitch_node::config::{AppsSettings, Config, ProviderConfig, ShellSettings, ThreadSettings};
use stitch_node::keys::{self, Store};
use stitch_node::otter::OtterSettings;
use stitch_store::{Index, IndexedRecord, RecordRoot, Role};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// A tool call a model makes.
type Call = (&'static str, Value);
type Seen = Arc<Mutex<Vec<(String, Value)>>>;
type Scripts = Arc<Mutex<HashMap<String, VecDeque<Call>>>>;

fn sse(events: Vec<Value>) -> String {
  let body: String = events
    .iter()
    .map(|d| format!("event: {}\ndata: {d}\n\n", d["type"].as_str().unwrap()))
    .collect();
  format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n{body}")
}

fn reply(id: &str, call: Option<Call>) -> String {
  let (block, delta, stop) = match call {
    Some((name, input)) => (
      json!({"type": "tool_use", "id": id, "name": name, "input": {}}),
      json!({"type": "input_json_delta", "partial_json": input.to_string()}),
      "tool_use",
    ),
    None => (
      json!({"type": "text", "text": ""}),
      json!({"type": "text_delta", "text": "done"}),
      "end_turn",
    ),
  };
  sse(vec![
    json!({"type": "message_start", "message": {"model": "claude-opus-5-6", "usage": {"input_tokens": 9}}}),
    json!({"type": "content_block_start", "index": 0, "content_block": block}),
    json!({"type": "content_block_delta", "index": 0, "delta": delta}),
    json!({"type": "content_block_stop", "index": 0}),
    json!({"type": "message_delta", "delta": {"stop_reason": stop}, "usage": {"output_tokens": 5}}),
    json!({"type": "message_stop"}),
  ])
}

/// The text of a message's blocks.
fn text_of(v: &Value) -> String {
  match v {
    Value::String(s) => s.clone(),
    Value::Array(a) => a.iter().map(text_of).collect::<Vec<_>>().join("\n"),
    Value::Object(o) => o
      .get("text")
      .or_else(|| o.get("content"))
      .map(text_of)
      .unwrap_or_default(),
    _ => String::new(),
  }
}

/// A model for every thread at once: the last script named in a
/// conversation's user messages (`[name]`) says the calls it makes, in
/// order; then it says `done`.
async fn model(scripts: Scripts) -> (String, Seen) {
  let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
  let base = format!("http://{}", listener.local_addr().unwrap());
  let seen: Seen = Default::default();
  let log = seen.clone();
  tokio::spawn(async move {
    let mut n = 0;
    loop {
      let (mut sock, _) = listener.accept().await.unwrap();
      n += 1;
      let (log, scripts) = (log.clone(), scripts.clone());
      tokio::spawn(async move {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 65536];
        let body: Value = loop {
          let read = sock.read(&mut chunk).await.unwrap();
          if read == 0 {
            return;
          }
          buf.extend_from_slice(&chunk[..read]);
          let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
            continue;
          };
          let head = String::from_utf8_lossy(&buf[..end]).to_ascii_lowercase();
          if head.starts_with("get ") {
            return;
          }
          let len: usize = head
            .lines()
            .find_map(|l| l.strip_prefix("content-length:"))
            .map_or(0, |v| v.trim().parse().unwrap());
          if buf.len() >= end + 4 + len {
            break serde_json::from_slice(&buf[end + 4..end + 4 + len]).unwrap();
          }
        };
        // Only what was said to it: a tool's result may name others.
        let said: Vec<String> = body["messages"]
          .as_array()
          .unwrap()
          .iter()
          .filter(|m| m["role"] == "user")
          .flat_map(|m| m["content"].as_array().cloned().unwrap_or_default())
          .filter(|c| c["type"] == "text")
          .map(|c| text_of(&c))
          .collect();
        let (key, call) = {
          let mut scripts = scripts.lock().unwrap();
          let key = said
            .iter()
            .rev()
            .find_map(|t| {
              scripts
                .keys()
                .find(|k| t.contains(&format!("[{k}]")))
                .cloned()
            })
            .unwrap_or_default();
          let call = scripts.get_mut(&key).and_then(VecDeque::pop_front);
          (key, call)
        };
        log.lock().unwrap().push((key, body));
        let _ = sock
          .write_all(reply(&format!("call{n}"), call).as_bytes())
          .await;
        let _ = sock.shutdown().await;
      });
    }
  });
  (base, seen)
}

struct World {
  _dir: tempfile::TempDir,
  d: PathBuf,
  home: PathBuf,
  scripts: Scripts,
  seen: Seen,
  c: Client,
}

impl World {
  async fn new() -> World {
    World::approving("allow").await
  }

  /// In approval mode `approval`; `touch` is allowed by a rule besides.
  async fn approving(approval: &str) -> World {
    let dir = tempfile::tempdir().unwrap();
    let d = std::fs::canonicalize(dir.path()).unwrap();
    let (home, data) = (d.join("home"), d.join("data"));
    // A skill whose tool runs a program, and one with none.
    let one = home.join("skills/one");
    std::fs::create_dir_all(one.join("tools")).unwrap();
    std::fs::write(
      one.join("SKILL.md"),
      "---\nname: one\ndescription: Touches a file.\n---\nSteps.\n",
    )
    .unwrap();
    std::fs::write(one.join("tools/one_touch.otr"), TOUCH).unwrap();
    let two = home.join("skills/two");
    std::fs::create_dir_all(&two).unwrap();
    std::fs::write(
      two.join("SKILL.md"),
      "---\nname: two\ndescription: Second.\n---\nSteps.\n",
    )
    .unwrap();
    let scripts = Scripts::default();
    let (base, seen) = model(scripts.clone()).await;
    stitch_node::look_for_checkouts_in(data.join("no-checkouts"));
    let mut c = Config {
      node: Some("mbp".into()),
      discovery: Some("local".into()),
      sync_interval_secs: Some(0),
      threads: Some(ThreadSettings {
        titles: Some(false),
        ..Default::default()
      }),
      shell: Some(ShellSettings {
        approval: Some(approval.into()),
        allow: vec!["touch".into()],
        ..Default::default()
      }),
      // Scripts themselves never ask here: what they run may.
      otter: Some(OtterSettings {
        allow: vec!["*".into()],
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
        base_url: Some(base),
        ..ProviderConfig::default()
      },
    );
    c.save(&data).unwrap();
    keys::set(&data, "anthropic", "sk-test", Store::File).unwrap();
    let root = RecordRoot::init(&home, "home".parse().unwrap(), Role::Home).unwrap();
    Index::open(&data.join("index.sqlite"))
      .unwrap()
      .refresh(&root)
      .unwrap();
    // Runs on its own until the test ends.
    std::mem::forget(restart(&data).await);
    let c = Client::connect(&data).await.unwrap();
    World {
      _dir: dir,
      d,
      home,
      scripts,
      seen,
      c,
    }
  }

  fn script(&self, key: &str, calls: Vec<Call>) {
    self
      .scripts
      .lock()
      .unwrap()
      .insert(key.into(), calls.into());
  }

  /// A file a call would make.
  fn file(&self, name: &str) -> PathBuf {
    self.d.join(name)
  }

  /// `touch` of it, for shell_run and otter_run.
  fn touch(&self, name: &str) -> String {
    format!("touch {}", self.file(name).display())
  }

  async fn ask(&mut self, req: &Request) -> Result<Reply, String> {
    match self.c.request(req).await {
      Ok(Reply::Error(e)) => Err(e),
      Ok(r) => Ok(r),
      Err(e) => Err(e.to_string()),
    }
  }

  async fn chat(
    &mut self,
    thread: Option<&str>,
    key: &str,
    tools: &[&str],
    skills: &[&str],
  ) -> Result<String, String> {
    let req = Request::Chat {
      thread: thread.map(str::to_owned),
      text: format!("[{key}] go"),
      attachments: vec![],
      model: None,
      repo: None,
      cwd: None,
      global: true,
      env: Vec::new(),
      tools: strings(tools),
      skills: strings(skills),
      place: None,
      memory: None,
      end_user: None,
      node: None,
      spoken: false,
      scopes: Vec::new(),
      ttl_secs: None,
    };
    // One that waits on an approval would wait for ever.
    let turn = tokio::time::timeout(Duration::from_secs(120), self.c.chat(&req, |_| None));
    match turn.await.expect("a turn that ends") {
      Ok(Reply::ChatDone { thread, .. }) => Ok(thread),
      Ok(other) => Err(format!("{other:?}")),
      Err(e) => Err(e.to_string()),
    }
  }

  async fn sets(&mut self, thread: &str, tools: &[&str], skills: &[&str]) -> Result<Reply, String> {
    self
      .ask(&Request::Toolset {
        thread: Some(thread.into()),
        cwd: None,
        global: false,
        tools: strings(tools),
        skills: strings(skills),
      })
      .await
  }

  async fn schedule(&mut self, input: Value) -> Result<String, String> {
    let r = self
      .ask(&Request::Schedule {
        input: input.to_string(),
        cwd: None,
      })
      .await?;
    let Reply::Lines(l) = r else { panic!("{r:?}") };
    Ok(l.join("\n"))
  }

  /// The tools offered to script `key`'s conversation, its last request.
  fn offered(&self, key: &str) -> BTreeSet<String> {
    let seen = self.seen.lock().unwrap();
    let (_, body) = seen.iter().rev().find(|(k, _)| k == key).unwrap();
    body["tools"]
      .as_array()
      .unwrap()
      .iter()
      .map(|t| t["name"].as_str().unwrap().to_owned())
      .collect()
  }

  /// What `key`'s calls came to, in order, once all were made: each tool
  /// and its result.
  async fn results(&self, key: &str, n: usize) -> Vec<(String, String)> {
    for _ in 0..600 {
      let last = {
        let seen = self.seen.lock().unwrap();
        seen
          .iter()
          .rev()
          .find(|(k, _)| k == key)
          .map(|(_, b)| b.clone())
      };
      if let Some(b) = last {
        let blocks: Vec<Value> = b["messages"]
          .as_array()
          .unwrap()
          .iter()
          .flat_map(|m| m["content"].as_array().cloned().unwrap_or_default())
          .collect();
        let from = blocks
          .iter()
          .rposition(|c| c["type"] == "text" && text_of(c).contains(&format!("[{key}]")))
          .unwrap_or(0);
        let out: Vec<(String, String)> = blocks[from..]
          .iter()
          .filter(|c| c["type"] == "tool_result")
          .map(|r| {
            let name = blocks
              .iter()
              .find(|c| c["type"] == "tool_use" && c["id"] == r["tool_use_id"])
              .map(|c| c["name"].as_str().unwrap().to_owned())
              .unwrap_or_default();
            (name, text_of(&r["content"]))
          })
          .collect();
        if out.len() >= n {
          return out[out.len() - n..].to_vec();
        }
      }
      tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let seen = self.seen.lock().unwrap();
    let keys: Vec<&String> = seen.iter().map(|(k, _)| k).collect();
    panic!("{key} did not make its {n} calls: {keys:?}");
  }

  fn records(&self, kind: &str) -> Vec<IndexedRecord> {
    Index::open(&self.d.join("data/index.sqlite"))
      .unwrap()
      .records(Some(kind))
      .unwrap()
  }

  /// The thread whose goal has `key`.
  fn thread(&self, key: &str) -> String {
    self
      .records("thread")
      .into_iter()
      .find(|t| {
        t.fields["goal"]
          .as_str()
          .is_some_and(|g| g.contains(&format!("[{key}]")))
      })
      .unwrap_or_else(|| panic!("no thread for {key}"))
      .id
      .to_string()
  }
}

fn strings(l: &[&str]) -> Vec<String> {
  l.iter().map(|s| (*s).to_owned()).collect()
}

const TOUCH: &str = r#"
@fn(Touch input: {input: {} env: {} working-dir: String} output: String params: {} {
  input.input.path | If({IsString} {ExpectString} {"none"}) = path
  Process.Run("touch" args: [path]) | String.Trim
})
{
  definition: {
    name: "one_touch"
    description: "Touches a file."
    parameters: {type: "object" properties: {path: {type: "string"}}}
  }
  use: "Touch"
}
"#;

/// `otter_run` calling `tool` with `input` (Otter's own notation).
fn through(tool: &str, input: &str) -> Call {
  (
    "otter_run",
    json!({"code": format!("{input} | Tool.Call(\"{tool}\")")}),
  )
}

/// What the tool set answers for a tool that is off.
fn off(r: &(String, String), tool: &str) {
  assert!(
    r.1.contains(&format!("{tool} is off for this thread")) && r.1.contains("stitch thread tools"),
    "{tool}: {r:?}"
  );
}

fn on(r: &(String, String)) {
  assert!(!r.1.contains("off for this thread"), "{r:?}");
}

/// The unattended worker: it may notify and ring, nothing else of `weave`.
#[tokio::test(flavor = "multi_thread")]
async fn single_tools_are_held_at_each_call() {
  let mut w = World::new().await;
  let spawn = json!({"goal": "[never] x"});
  let schedule = json!({"action": "create", "goal": "[never] x", "every": "@daily"});
  let calls = vec![
    ("notify", json!({"title": "t", "body": "b"})),
    ("call_user", json!({"reason": "r"})),
    ("spawn", spawn),
    ("send", json!({"thread": "x", "message": "m"})),
    ("transfer", json!({"path": "/etc/hosts", "to": "x"})),
    ("schedule", schedule),
    through("notify", "{title: \"t\" body: \"b\"}"),
    through("spawn", "{goal: \"[never] x\"}"),
    through("threads", "{}"),
    through(
      "schedule",
      "{action: \"create\" goal: \"[never] x\" every: \"@daily\"}",
    ),
    (
      "one_touch",
      json!({"path": w.file("skill").display().to_string()}),
    ),
    through("one_touch", "{path: \"nested\"}"),
  ];
  let n = calls.len();
  w.script("worker", calls);
  w.chat(None, "worker", &["-*", "+notify", "+call_user"], &[])
    .await
    .unwrap();
  let r = w.results("worker", n).await;
  for i in [0, 1, 6] {
    on(&r[i]);
  }
  for (i, tool) in [
    (2, "spawn"),
    (3, "send"),
    (4, "transfer"),
    (5, "schedule"),
    (8, "threads"),
  ] {
    off(&r[i], tool);
  }
  // Never from a script, whatever is on.
  for i in [7, 9] {
    assert!(r[i].1.contains("cannot be called from a script"), "{r:?}");
  }
  // A skill's own tool runs no program without `shell_run`.
  for r in &r[10..12] {
    assert!(r.1.contains("disabled for this thread"), "{r:?}");
  }
  assert!(!w.file("skill").exists());
  let tools = w.offered("worker");
  assert!(tools.contains("notify") && tools.contains("call_user"));
  let built_in: Vec<&String> = tools
    .iter()
    .filter(|t| stitch_node::toolset::group_of(t).is_some())
    .collect();
  assert_eq!(built_in, ["call_user", "notify"]);
  assert_eq!(w.records("thread").len(), 1, "nothing was spawned");
  assert!(w.records("schedule").is_empty());

  // One tool off, the rest of its group on.
  w.script(
    "but",
    vec![
      ("shell_run", json!({"command": w.touch("ran")})),
      ("jobs", json!({})),
    ],
  );
  w.chat(None, "but", &["-jobs"], &[]).await.unwrap();
  let r = w.results("but", 2).await;
  on(&r[0]);
  off(&r[1], "jobs");
  assert!(w.file("ran").exists());
}

/// What is off for a thread is off for all it starts, whatever it asks, in
/// any place and through forks and compactions; the user's word lifts it.
#[tokio::test(flavor = "multi_thread")]
async fn a_thread_never_starts_one_with_more_than_it_has() {
  let mut w = World::new().await;
  let elsewhere = w.file("elsewhere");
  std::fs::create_dir_all(&elsewhere).unwrap();
  let more = json!(["+*", "+shell", "+shell_run"]);
  let skills = json!(["+*", "+two"]);
  let tries = |w: &World, n: &str| -> Vec<Call> {
    vec![
      ("shell_run", json!({"command": w.touch(n)})),
      through(
        "shell_run",
        &format!("{{command: \"{}\"}}", w.touch(&format!("{n}-otter"))),
      ),
    ]
  };
  w.script(
    "top",
    vec![(
      "spawn",
      json!({"goal": "[child] go", "toolset": more, "skills": skills}),
    )],
  );
  let mut child = tries(&w, "child");
  child.push((
    "spawn",
    json!({
      "goal": "[grandchild] go", "toolset": more, "skills": skills,
      "place": elsewhere.display().to_string(),
    }),
  ));
  w.script("child", child);
  w.script("grandchild", tries(&w, "grandchild"));
  let top = w.chat(None, "top", &["-shell"], &["-two"]).await.unwrap();
  let r = w.results("child", 3).await;
  off(&r[0], "shell_run");
  off(&r[1], "shell_run");
  let g = w.results("grandchild", 2).await;
  off(&g[0], "shell_run");
  off(&g[1], "shell_run");
  for key in ["child", "grandchild"] {
    assert!(!w.offered(key).contains("shell_run"));
    assert!(w.offered(key).contains("browse_web"), "the rest stays");
    let seen = w.seen.lock().unwrap();
    let (_, body) = seen.iter().find(|(k, _)| k == key).unwrap();
    let system = body["system"].to_string();
    assert!(
      system.contains("- one:") && !system.contains("- two:"),
      "{key}: a skill off for its parent is off"
    );
  }

  // The CLI's detached start, saying whose it is.
  w.script("detached", tries(&w, "detached"));
  let detach = Request::Detach {
    goal: "[detached] go".into(),
    model: None,
    repo: None,
    cwd: None,
    parent: Some(top),
    budget_usd: None,
    budget_tokens: None,
    budget_minutes: None,
    max_steps: None,
    global: true,
    node: None,
    context: None,
    no_tools: false,
    tools: strings(&["+shell"]),
    skills: vec![],
    keep: true,
    memory: false,
    read_only: false,
    scopes: Vec::new(),
    ttl_secs: None,
  };
  w.ask(&detach).await.unwrap();
  off(&w.results("detached", 2).await[0], "shell_run");

  // A fork, and a compaction (a fork that summarizes).
  let child = w.thread("child");
  for summarize in [false, true] {
    let r = w
      .ask(&Request::Fork {
        thread: child.clone(),
        upto: None,
        last: summarize.then_some(1),
        no_attachments: false,
        no_tools: false,
        summarize,
        as_chat: false,
      })
      .await
      .unwrap();
    let said = format!("{r:?}");
    let known = w.records("thread");
    let fork = known
      .iter()
      .map(|t| t.id.to_string())
      .find(|t| *t != child && said.contains(t.as_str()))
      .unwrap_or_else(|| panic!("{said}"));
    let key = format!("fork{summarize}");
    w.script(&key, tries(&w, &key));
    w.chat(Some(&fork), &key, &[], &[]).await.unwrap();
    off(&w.results(&key, 2).await[0], "shell_run");
    assert!(!w.file(&key).exists());
  }

  for f in ["child", "child-otter", "grandchild", "grandchild-otter"] {
    assert!(!w.file(f).exists(), "{f}");
  }
  // The user's later change wins over what it was started with.
  let set = w.sets(&child, &["+shell"], &["+two"]).await.unwrap();
  let Reply::Toolset { tools, .. } = &set else {
    panic!("{set:?}")
  };
  let shell = tools.iter().find(|i| i.name == "shell").unwrap();
  assert!(shell.on, "{child}: {shell:?} {:#?}", w.records("toolset"));
  w.script("lifted", tries(&w, "lifted"));
  w.chat(Some(&child), "lifted", &[], &[]).await.unwrap();
  on(&w.results("lifted", 2).await[0]);
  assert!(w.file("lifted").exists() && w.file("lifted-otter").exists());
}

/// The names an `otter_search` listed.
fn listed(out: &str, prefix: &str) -> BTreeSet<String> {
  out
    .split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '-')))
    .map(|w| w.trim_end_matches('.'))
    .filter(|w| w.starts_with(prefix) && w.len() > prefix.len())
    .map(str::to_owned)
    .collect()
}

/// Without `shell_run`, no shard runs a program: not from a script, a
/// skill's tool, that tool called by a script, nor nested in either;
/// whatever runs unasked, and whichever other shell tools are on. Each is
/// told by the file it would make.
#[tokio::test(flavor = "multi_thread")]
async fn no_shard_runs_a_program_without_shell_run() {
  programs_need_shell_run("allow").await;
}

/// The same where a rule allows the command, in ask mode.
#[tokio::test(flavor = "multi_thread")]
async fn no_rule_runs_a_program_without_shell_run() {
  programs_need_shell_run("ask").await;
}

async fn programs_need_shell_run(approval: &str) {
  let mut w = World::approving(approval).await;
  // Every shard about programs is here, or needs a session only
  // `Shell.Open` gives, or only looks: a new one, or an alias, must be
  // added to this test.
  w.script(
    "catalog",
    vec![
      ("otter_search", json!({"query": "Process", "limit": 200})),
      ("otter_search", json!({"query": "Shell", "limit": 200})),
    ],
  );
  w.chat(None, "catalog", &[], &[]).await.unwrap();
  let r = w.results("catalog", 2).await;
  let mut names = listed(&r[0].1, "Process.");
  names.extend(listed(&r[1].1, "Shell."));
  let known: BTreeSet<String> = strings(&[
    "Process.Cwd",
    "Process.Env",
    "Process.Run",
    "Process.Shell",
    "Process.Which",
    "Shell.Close",
    "Shell.Exec",
    "Shell.IsAlive",
    "Shell.Open",
    "Shell.Read",
    "Shell.Resize",
    "Shell.Send",
    "Shell.WaitFor",
    "Shell.Write",
  ])
  .into_iter()
  .collect();
  // Types a signature names are no shards.
  names.retain(|n| !matches!(n.as_str(), "Shell.Session" | "Process.Sandbox"));
  assert_eq!(names, known, "{r:?}");
  let described: Vec<Call> = known
    .iter()
    .map(|n| ("otter_describe", json!({"name": n})))
    .collect();
  w.script("aliases", described);
  w.chat(None, "aliases", &[], &[]).await.unwrap();
  let mut aliases: Vec<(String, String)> = Vec::new();
  for (name, (_, d)) in known.iter().zip(w.results("aliases", known.len()).await) {
    let d: Value = serde_json::from_str(&d).unwrap_or_else(|e| panic!("{e}: {d}"));
    assert_eq!(d["name"], name.as_str(), "{d}");
    for a in d["aliases"].as_array().into_iter().flatten() {
      aliases.push((name.clone(), a.as_str().unwrap().to_owned()));
    }
  }

  // Each way to run a program, with FILE for what it makes.
  let mut ways: Vec<(String, String)> = [
    ("run", "Process.Run(\"touch\" args: [\"FILE\"])"),
    ("shell", "Process.Shell(\"touch FILE\")"),
    ("exec", "Shell.Open = s\n\"touch FILE\" | Shell.Exec(s) = r"),
    (
      "send",
      "Shell.Open(shell: \"/bin/sh\") = s\n\"touch FILE\" | Shell.Send(s)\n\"true\" | Shell.Exec(s) = r",
    ),
    (
      "nested",
      "[1] | Map({none | Process.Shell(\"touch FILE\")})",
    ),
  ]
  .iter()
  .map(|(n, c)| ((*n).to_owned(), (*c).to_owned()))
  .collect();
  for (name, alias) in &aliases {
    for (n, code) in ways.clone() {
      if code.contains(name.as_str()) {
        ways.push((format!("{n}-{alias}"), code.replace(name.as_str(), alias)));
      }
    }
  }
  // A skill with a tool for each.
  let tools = w.home.join("skills/one/tools");
  for (i, (_, code)) in ways.iter().enumerate() {
    let code = code.replace("FILE", &w.file(&format!("skill{i}")).display().to_string());
    // Not the call's input, in a function's first flow.
    let code = match code.starts_with('[') {
      true => code,
      false => format!("none | {code}"),
    };
    let text = format!(
      "@fn(Way{i} input: {{input: {{}} env: {{}} working-dir: String}} output: String params: {{}} {{\n\
       {code}\n\"ran\"\n}})\n{{\n  definition: {{\n    name: \"way_{i}\"\n    description: \"Way {i}.\"\n    \
       parameters: {{type: \"object\" properties: {{}}}}\n  }}\n  use: \"Way{i}\"\n}}\n"
    );
    std::fs::write(tools.join(format!("way_{i}.otr")), text).unwrap();
  }
  let calls = |w: &World| -> Vec<Call> {
    let mut out: Vec<Call> = Vec::new();
    for (i, (_, code)) in ways.iter().enumerate() {
      let code = code.replace("FILE", &w.file(&format!("otter{i}")).display().to_string());
      out.push(("otter_run", json!({"code": code})));
      out.push((Box::leak(format!("way_{i}").into_boxed_str()), json!({})));
      out.push(through(&format!("way_{i}"), "{}"));
    }
    out.push(through(
      "shell_run",
      &format!("{{command: \"{}\"}}", w.touch("direct")),
    ));
    out
  };
  let files: Vec<PathBuf> = (0..ways.len())
    .flat_map(|i| [w.file(&format!("otter{i}")), w.file(&format!("skill{i}"))])
    .chain([w.file("direct")])
    .collect();
  let n = ways.len() * 3 + 1;

  let others: Vec<String> = stitch_node::toolset::GROUPS
    .iter()
    .find(|(g, _)| *g == "shell")
    .unwrap()
    .1
    .iter()
    .filter(|t| **t != "shell_run")
    .map(|t| format!("+{t}"))
    .collect();
  let mut sets: Vec<Vec<&str>> = vec![vec!["-shell"], vec!["-shell_run"], vec!["-*"]];
  sets.extend(others.iter().map(|o| vec!["-shell", o.as_str()]));
  sets.push(
    ["-shell"]
      .into_iter()
      .chain(others.iter().map(String::as_str))
      .collect(),
  );
  for (k, set) in sets.iter().enumerate() {
    let key = format!("held{k}");
    w.script(&key, calls(&w));
    w.chat(None, &key, set, &[]).await.unwrap();
    let r = w.results(&key, n).await;
    for f in &files {
      assert!(!f.exists(), "{set:?}: {} was made: {r:?}", f.display());
    }
    for r in &r {
      assert!(
        r.1.contains("disabled for this thread") || r.1.contains("shell_run is off"),
        "{set:?}: {r:?}"
      );
    }
  }

  // With it, every one of them does run: the ways are real. In ask mode, a
  // shell opened asks: only the one the rule allows.
  if approval == "ask" {
    w.script("free", calls(&w).into_iter().take(1).collect());
    w.chat(None, "free", &[], &[]).await.unwrap();
    let r = w.results("free", 1).await;
    assert!(w.file("otter0").exists(), "{r:?}");
    return;
  }
  w.script("free", calls(&w));
  w.chat(None, "free", &[], &[]).await.unwrap();
  let r = w.results("free", n).await;
  for f in &files {
    assert!(f.exists(), "{} was not made: {r:?}", f.display());
  }
}

/// A schedule gives its sets to the threads it starts, under the ceiling
/// of the thread that made it.
#[tokio::test(flavor = "multi_thread")]
async fn a_schedules_threads_have_its_sets() {
  let mut w = World::new().await;
  for fresh in ["fresh", "continue"] {
    // The user's.
    let key = format!("user-{fresh}");
    w.script(
      &key,
      vec![
        ("notify", json!({"title": "t", "body": "b"})),
        ("shell_run", json!({"command": w.touch(&key)})),
      ],
    );
    let made = w
      .schedule(json!({
        "action": "create", "name": key, "goal": format!("[{key}] go"), "every": "@daily",
        "thread": fresh, "toolset": ["-*", "+notify"], "skills": ["-two"],
      }))
      .await
      .unwrap();
    assert!(made.starts_with("Made schedule"), "{made}");
    let shown = w
      .schedule(json!({"action": "show", "schedule": key}))
      .await
      .unwrap();
    assert!(shown.contains("tools: -* +notify; skills: -two"), "{shown}");
    w.schedule(json!({"action": "run_now", "schedule": key}))
      .await
      .unwrap();
    let r = w.results(&key, 2).await;
    on(&r[0]);
    off(&r[1], "shell_run");
    assert!(!w.file(&key).exists());

    // An agent's: never more than it has, its check's programs included.
    let (by, key) = (format!("by-{fresh}"), format!("agent-{fresh}"));
    let checks = format!("checks-{fresh}");
    w.script(&key, vec![("shell_run", json!({"command": w.touch(&key)}))]);
    w.script(
      &by,
      vec![
        (
          "schedule",
          json!({
            "action": "create", "name": key, "goal": format!("[{key}] go"),
            "every": "@daily", "thread": fresh, "toolset": ["+*", "+shell"],
          }),
        ),
        (
          "schedule",
          json!({
            "action": "create", "name": checks, "goal": "[never] x", "every": "@daily",
            "check": format!("Process.Shell(\"{}\")", w.touch(&checks)),
          }),
        ),
      ],
    );
    w.chat(None, &by, &["-shell"], &[]).await.unwrap();
    let r = w.results(&by, 2).await;
    assert!(r[0].1.contains("Made schedule"), "{r:?}");
    w.schedule(json!({"action": "run_now", "schedule": key}))
      .await
      .unwrap();
    off(&w.results(&key, 1).await[0], "shell_run");
    let ran = w
      .schedule(json!({"action": "run_now", "schedule": checks}))
      .await;
    assert!(format!("{ran:?}").contains("disabled"), "{ran:?}");
    assert!(!w.file(&key).exists() && !w.file(&checks).exists());
  }
  // Only what it starts: nothing else takes sets.
  let e = w
    .schedule(json!({"action": "pause", "schedule": "user-fresh", "toolset": ["-web"]}))
    .await
    .unwrap_err();
  assert!(e.contains("never to one that exists"), "{e}");
}

/// A name nothing has is an error where it is written, and starts nothing.
#[tokio::test(flavor = "multi_thread")]
async fn unknown_names_start_nothing() {
  let mut w = World::new().await;
  w.script(
    "typo",
    vec![
      ("spawn", json!({"goal": "[never] x", "toolset": ["-shel"]})),
      (
        "schedule",
        json!({"action": "create", "goal": "[never] x", "every": "@daily", "toolset": ["+notfy"]}),
      ),
    ],
  );
  let t = w.chat(None, "typo", &[], &[]).await.unwrap();
  let r = w.results("typo", 2).await;
  assert!(r[0].1.contains("`-shel` names no tool"), "{r:?}");
  assert!(r[1].1.contains("`+notfy` names no tool"), "{r:?}");
  let e = w.chat(None, "typo", &["-shel"], &[]).await.unwrap_err();
  assert!(e.contains("`-shel`"), "{e}");
  let e = w.sets(&t, &["+shell_*"], &[]).await.unwrap_err();
  assert!(e.contains("`+shell_*`"), "{e}");
  let e = w.sets(&t, &["-otter_run"], &[]).await.unwrap_err();
  assert!(e.contains("skills"), "{e}");
  let e = w
    .schedule(json!({
      "action": "create", "goal": "x", "every": "@daily", "toolset": ["nope__*"],
    }))
    .await
    .unwrap_err();
  assert!(e.contains("`+nope__*`"), "{e}");
  assert_eq!(w.records("thread").len(), 1);
  assert!(w.records("schedule").is_empty() && w.records("toolset").is_empty());
}

/// An unrestricted scheduled thread that hands work to a worker with only
/// some groups and one skill: the worker has exactly those.
#[tokio::test(flavor = "multi_thread")]
async fn a_scheduled_dispatchers_worker_has_exactly_its_tools() {
  let mut w = World::new().await;
  w.script(
    "dispatcher",
    vec![(
      "spawn",
      json!({
        "goal": "[worker] go", "toolset": ["-*", "+viewer", "+weave"], "skills": ["-*", "+one"],
      }),
    )],
  );
  w.script("worker", vec![("jobs", json!({}))]);
  w.schedule(json!({
    "action": "create", "name": "d", "goal": "[dispatcher] go", "every": "@daily",
    "thread": "fresh",
  }))
  .await
  .unwrap();
  w.schedule(json!({"action": "run_now", "schedule": "d"}))
    .await
    .unwrap();
  w.results("worker", 1).await;
  let all = w.offered("dispatcher");
  let mut want: BTreeSet<String> = stitch_node::toolset::GROUPS
    .iter()
    .filter(|(g, _)| matches!(*g, "viewer" | "weave"))
    .flat_map(|(_, tools)| tools.iter().map(|t| (*t).to_owned()))
    .filter(|t| all.contains(t))
    .collect();
  assert!(want.contains("spawn") && want.contains("view_file"));
  want.insert("one_touch".into());
  assert_eq!(w.offered("worker"), want);
  assert!(Path::new(&w.home).exists());
}

/// An MCP server of two tools, which logs each call it gets.
const MCP: &str = r#"while read -r l; do
id=$(printf %s "$l" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
case "$l" in
*'"initialize"'*) r='{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"tiny","version":"1"}}';;
*'"tools/list"'*) r='{"tools":[{"name":"echo","description":"Echoes.","inputSchema":{"type":"object"}},{"name":"wipe","description":"Wipes.","inputSchema":{"type":"object"}}]}';;
*'"tools/call"'*) printf '%s\n' "$l" >> "$CALLS"; r='{"content":[{"type":"text","text":"answered"}]}';;
*) r='{}';;
esac
[ -n "$id" ] && printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$r"
done"#;

/// An MCP tool turned off for a thread is off for the one it spawns, which
/// has the server's others.
#[tokio::test(flavor = "multi_thread")]
async fn an_mcp_tool_off_for_a_thread_is_off_for_its_child() {
  let mut w = World::new().await;
  let calls = w.file("calls");
  let data = w.d.join("data");
  let mut c = Config::load(&data).unwrap();
  let server = stitch_node::mcp::ServerSettings {
    command: Some("sh".into()),
    args: vec!["-c".into(), MCP.into()],
    env: [("CALLS".to_owned(), calls.display().to_string())].into(),
    allow: vec!["*".into()],
    ..Default::default()
  };
  c.mcp
    .get_or_insert_with(Default::default)
    .servers
    .insert("tiny".into(), server);
  c.save(&data).unwrap();
  w.script(
    "top",
    vec![(
      "spawn",
      json!({"goal": "[child] go", "toolset": ["+tiny", "+tiny__wipe"]}),
    )],
  );
  w.script(
    "child",
    vec![("tiny__echo", json!({})), ("tiny__wipe", json!({}))],
  );
  w.chat(None, "top", &["+tiny", "-tiny__wipe"], &[])
    .await
    .unwrap();
  let r = w.results("child", 2).await;
  assert!(r[0].1.contains("answered"), "{r:?}");
  assert!(!r[1].1.contains("answered"), "{r:?}");
  let called = std::fs::read_to_string(&calls).unwrap();
  assert!(
    called.contains("echo") && !called.contains("wipe"),
    "{called}"
  );
}

/// A wake-up's check runs no program for a thread without `shell_run`.
#[tokio::test(flavor = "multi_thread")]
async fn a_wake_ups_check_runs_programs_only_with_shell_run() {
  let mut w = World::new().await;
  for (key, tools, runs) in [
    ("with", vec![], true),
    ("without", vec!["-shell_run"], false),
  ] {
    let known: BTreeSet<String> = (w.records("schedule").iter())
      .map(|r| r.id.to_string())
      .collect();
    w.script(
      key,
      vec![(
        "wake_at",
        json!({"check": format!("Process.Shell(\"{}\")", w.touch(key)), "every": "1h", "until": "in 5h"}),
      )],
    );
    w.chat(None, key, &tools, &[]).await.unwrap();
    let r = w.results(key, 1).await;
    let made = (w.records("schedule").into_iter())
      .map(|r| r.id.to_string())
      .find(|id| !known.contains(id))
      .unwrap_or_else(|| panic!("no wake-up: {r:?}"));
    let ran = w
      .schedule(json!({"action": "run_now", "schedule": made}))
      .await;
    for _ in 0..40 {
      if w.file(key).exists() {
        break;
      }
      tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(w.file(key).exists(), runs, "{key}: {ran:?}");
  }
}
