//! An embedded node (design §2.35) beside a user's node, in a poisoned
//! process: `STITCH_DATA` names a guarded decoy of a user's data
//! directory, provider keys are in the environment, and the user's node
//! runs. The embedded node asks its supplied mock provider only, runs its
//! host's tools only, opens no listener, and leaves the decoy, the home
//! directory and the running node as they were.

#[cfg(target_os = "linux")]
use std::collections::HashSet;
use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use stitch_node::api::{Reply, Request};
use stitch_node::client::Client;
use stitch_node::config::{AppsSettings, Config, ProviderConfig};
use stitch_node::embedded::{Options, Services, Supplied};
use stitch_node::tools::{BoxFuture, ToolOutcome, ToolRunner};
use stitch_providers::{Content, Event, External, Provider, Response, StopReason, ToolDef, Usage};
use stitch_records::RecordId;

/// A model in the test's process: answers from a script, keeps what it
/// was asked.
#[derive(Debug, Default)]
struct Mock {
  script: Mutex<VecDeque<Response>>,
  seen: Mutex<Vec<stitch_providers::Request>>,
}

impl External for Mock {
  fn kind(&self) -> &'static str {
    "mock"
  }
  fn label(&self) -> String {
    "mock".into()
  }
  fn is_subscription(&self) -> bool {
    false
  }
  fn has_key(&self) -> bool {
    true
  }
  fn models(&self) -> stitch_providers::BoxFuture<'_, stitch_providers::Result<Vec<String>>> {
    Box::pin(async { Ok(vec!["mock-model".to_owned()]) })
  }
  fn context_window<'a>(
    &'a self,
    _model: &'a str,
  ) -> stitch_providers::BoxFuture<'a, stitch_providers::Result<Option<u64>>> {
    Box::pin(async { Ok(Some(200_000)) })
  }
  fn stream<'a>(
    &'a self,
    request: &'a stitch_providers::Request,
    on_event: &'a mut (dyn FnMut(Event) + Send),
  ) -> stitch_providers::BoxFuture<'a, stitch_providers::Result<Response>> {
    Box::pin(async move {
      self.seen.lock().unwrap().push(request.clone());
      let r = self
        .script
        .lock()
        .unwrap()
        .pop_front()
        .unwrap_or_else(|| said("(the script is over)"));
      for c in &r.content {
        if let Content::Text(t) = c {
          on_event(Event::Text(t.clone()));
        }
      }
      Ok(r)
    })
  }
}

fn usage() -> Usage {
  Usage {
    input_tokens: 100,
    output_tokens: 20,
    ..Usage::default()
  }
}

fn said(text: &str) -> Response {
  Response {
    model: "mock-model".into(),
    content: vec![Content::Text(text.into())],
    native: None,
    stop: StopReason::EndTurn,
    usage: usage(),
    cost: None,
  }
}

fn calls(id: &str, name: &str, input: Value) -> Response {
  Response {
    model: "mock-model".into(),
    content: vec![Content::ToolCall {
      id: id.into(),
      name: name.into(),
      input,
    }],
    native: None,
    stop: StopReason::ToolUse,
    usage: usage(),
    cost: None,
  }
}

/// The host's tools: one, `dim_lights`; what the loop asked of them kept.
#[derive(Default)]
struct Host {
  calls: Mutex<Vec<(String, String, Value)>>,
  admitted: AtomicUsize,
  metered: Mutex<Vec<(String, Usage)>>,
}

impl ToolRunner for Host {
  fn definitions(&self) -> Vec<ToolDef> {
    vec![ToolDef {
      name: "dim_lights".into(),
      description: "Dims the room's lights to a level, 0 to 100.".into(),
      input_schema: json!({
        "type": "object",
        "properties": {"level": {"type": "integer"}},
        "required": ["level"]
      }),
    }]
  }

  fn call<'a>(
    &'a self,
    thread: &'a RecordId,
    _call: &'a str,
    name: &'a str,
    input: &'a Value,
  ) -> BoxFuture<'a, ToolOutcome> {
    Box::pin(async move {
      self
        .calls
        .lock()
        .unwrap()
        .push((thread.to_string(), name.to_owned(), input.clone()));
      ToolOutcome::ok(format!("lights at {}%", input["level"]))
    })
  }

  fn admit<'a>(&'a self, _thread: &'a RecordId) -> BoxFuture<'a, Option<String>> {
    self.admitted.fetch_add(1, Ordering::SeqCst);
    Box::pin(async { None })
  }

  fn metered(&self, _thread: &RecordId, model: &str, usage: &Usage, _usd: Option<f64>) {
    self
      .metered
      .lock()
      .unwrap()
      .push((model.to_owned(), *usage));
  }
}

fn chat(text: &str, thread: Option<&str>, model: Option<&str>) -> Request {
  Request::Chat {
    thread: thread.map(str::to_owned),
    text: text.into(),
    attachments: Vec::new(),
    model: model.map(str::to_owned),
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
  }
}

/// Every file under `dir`: its bytes and modification time.
fn snapshot(dir: &Path) -> BTreeMap<PathBuf, (Vec<u8>, std::time::SystemTime)> {
  let mut out = BTreeMap::new();
  let mut todo = vec![dir.to_owned()];
  while let Some(d) = todo.pop() {
    for e in std::fs::read_dir(&d).unwrap() {
      let p = e.unwrap().path();
      let meta = std::fs::symlink_metadata(&p).unwrap();
      if meta.is_dir() {
        todo.push(p.clone());
        out.insert(p, (Vec::new(), meta.modified().unwrap()));
      } else {
        out.insert(
          p.clone(),
          (std::fs::read(&p).unwrap(), meta.modified().unwrap()),
        );
      }
    }
  }
  out
}

/// Read-only, all of it (`on`), or writable again for the cleanup.
fn guard(dir: &Path, on: bool) {
  use std::os::unix::fs::PermissionsExt;
  for (p, _) in snapshot(dir) {
    let mode = match (p.is_dir(), on) {
      (true, true) => 0o555,
      (false, true) => 0o444,
      (true, false) => 0o755,
      (false, false) => 0o644,
    };
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
  }
  let mode = if on { 0o555 } else { 0o755 };
  std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// The inodes of this process's sockets.
#[cfg(target_os = "linux")]
fn own_sockets() -> HashSet<u64> {
  std::fs::read_dir("/proc/self/fd")
    .unwrap()
    .filter_map(|e| std::fs::read_link(e.ok()?.path()).ok())
    .filter_map(|l| {
      l.to_str()?
        .strip_prefix("socket:[")?
        .strip_suffix(']')?
        .parse()
        .ok()
    })
    .collect()
}

/// The inodes of the machine's sockets that take connections or datagrams
/// from others: TCP listening, UDP bound, Unix listening.
#[cfg(target_os = "linux")]
fn listening() -> HashSet<u64> {
  let mut out = HashSet::new();
  for (file, listen) in [
    ("/proc/net/tcp", Some("0A")),
    ("/proc/net/tcp6", Some("0A")),
    ("/proc/net/udp", None),
    ("/proc/net/udp6", None),
  ] {
    let Ok(text) = std::fs::read_to_string(file) else {
      continue;
    };
    for l in text.lines().skip(1) {
      let f: Vec<&str> = l.split_whitespace().collect();
      if f.len() > 9 && listen.is_none_or(|s| f[3] == s) {
        out.extend(f[9].parse::<u64>().ok());
      }
    }
  }
  if let Ok(text) = std::fs::read_to_string("/proc/net/unix") {
    for l in text.lines().skip(1) {
      let f: Vec<&str> = l.split_whitespace().collect();
      // Flags `00010000`: __SO_ACCEPTCON, a listening socket.
      if f.len() > 6 && f[3] == "00010000" {
        out.extend(f[6].parse::<u64>().ok());
      }
    }
  }
  out
}

/// Takes connections and counts them: where the decoy's providers point,
/// so any request made with them is seen.
async fn canary() -> (String, Arc<AtomicUsize>) {
  let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
  let base = format!("http://{}", listener.local_addr().unwrap());
  let hits = Arc::new(AtomicUsize::new(0));
  let h = hits.clone();
  tokio::spawn(async move {
    while let Ok((_sock, _)) = listener.accept().await {
      h.fetch_add(1, Ordering::SeqCst);
    }
  });
  (base, hits)
}

const DECOY_KEY: &str = "sk-ant-decoy-must-never-be-used";

/// A user's data directory as it would look, its providers at the canary.
fn decoy(dir: &Path, base: &str) {
  std::fs::create_dir_all(dir.join("home")).unwrap();
  let mut c = Config {
    node: Some("personal".into()),
    default_model: Some("anthropic/claude-decoy".into()),
    ..Config::default()
  };
  c.providers.insert(
    "anthropic".into(),
    ProviderConfig {
      kind: "anthropic".into(),
      base_url: Some(base.into()),
      ..ProviderConfig::default()
    },
  );
  c.save(dir).unwrap();
  std::fs::write(
    dir.join("credentials.toml"),
    format!("anthropic = \"{DECOY_KEY}\"\n"),
  )
  .unwrap();
  std::fs::write(dir.join("node.key"), "decoy").unwrap();
  std::fs::write(dir.join("peers.toml"), "").unwrap();
  std::fs::write(dir.join("home/AGENTS.md"), "DECOY INSTRUCTIONS").unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[allow(unsafe_code)]
async fn an_embedded_node_beside_the_users_takes_nothing_ambient() {
  let tmp = tempfile::tempdir().unwrap();
  let t = std::fs::canonicalize(tmp.path()).unwrap();
  let (base, hits) = canary().await;

  // The poisoned process: a decoy of the user's data directory, guarded
  // read-only, named by STITCH_DATA; provider keys in the environment; a
  // home directory of the test's own (nothing reaches the real one).
  let decoy_dir = t.join("decoy");
  decoy(&decoy_dir, &base);
  guard(&decoy_dir, true);
  let before = snapshot(&decoy_dir);
  let home = t.join("fake-home");
  std::fs::create_dir_all(&home).unwrap();
  // SAFETY: the only test of this binary, before any thread reads them.
  unsafe {
    std::env::set_var("HOME", &home);
    std::env::set_var("STITCH_DATA", &decoy_dir);
    for k in [
      "ANTHROPIC_API_KEY",
      "STITCH_ANTHROPIC_API_KEY",
      "STITCH_MOCK_API_KEY",
      "OPENAI_API_KEY",
      "GEMINI_API_KEY",
    ] {
      std::env::set_var(k, DECOY_KEY);
    }
    std::env::set_var("ANTHROPIC_BASE_URL", &base);
    std::env::set_var("OPENAI_BASE_URL", &base);
  }

  // The user's node, running beside it.
  let personal = t.join("personal");
  let mut pc = Config {
    node: Some("desk".into()),
    discovery: Some("local".into()),
    sync_interval_secs: Some(0),
    apps: Some(AppsSettings {
      port: Some(0),
      ..Default::default()
    }),
    ..Config::default()
  };
  pc.providers.insert(
    "anthropic".into(),
    ProviderConfig {
      kind: "anthropic".into(),
      base_url: Some(base.clone()),
      ..ProviderConfig::default()
    },
  );
  pc.save(&personal).unwrap();
  let user_node = stitch_node::start(&personal).await.unwrap();
  let mut uc = Client::connect(&personal).await.unwrap();
  let Reply::Status {
    endpoint: user_endpoint,
    ..
  } = uc.request(&Request::Status).await.unwrap()
  else {
    panic!()
  };
  assert!(!user_endpoint.is_empty());

  // An embedded node is refused another node's directory, and a relative
  // one: nothing taken from where it is run.
  let mock = Arc::new(Mock::default());
  let host = Arc::new(Host::default());
  let options_with = |data: PathBuf, services: Services| Options {
    data,
    node: "wisp".into(),
    provider: Supplied::new("mock", Provider::External(mock.clone()), "mock-model"),
    tools: host.clone(),
    system: "You are the wisp. Use your tools.".into(),
    services,
  };
  let options = |data: PathBuf| options_with(data, Services::default());
  let refused = stitch_node::embedded::start(options(decoy_dir.clone()))
    .await
    .err()
    .expect("the decoy's directory is refused");
  assert!(
    refused.to_string().contains("another node's data"),
    "{refused}"
  );
  assert!(
    stitch_node::embedded::start(options("relative/wisp".into()))
      .await
      .is_err()
  );
  assert!(!Path::new("relative").exists());

  #[cfg(target_os = "linux")]
  let (sockets, listeners) = (own_sockets(), listening());

  // The embedded node: its data where the application says.
  let data = t.join("app-data/stitch");
  mock.script.lock().unwrap().extend([
    calls("c1", "dim_lights", json!({"level": 30})),
    said("The lights are at 30%."),
  ]);
  let node = stitch_node::embedded::start(options(data.clone()))
    .await
    .unwrap();
  let mut c = node.client().await.unwrap();
  let Reply::ChatDone { thread, model, .. } = c
    .chat(&chat("Dim the lights a little.", None, None), |_| None)
    .await
    .unwrap()
  else {
    panic!("no ChatDone")
  };
  assert_eq!(model, "mock-model");

  // The host's tool ran, with the model's input, for the thread.
  let ran = host.calls.lock().unwrap().clone();
  assert_eq!(ran.len(), 1);
  assert_eq!(ran[0].0, thread);
  assert_eq!(ran[0].1, "dim_lights");
  assert_eq!(ran[0].2, json!({"level": 30}));
  // Admitted before each model call, metered after each.
  assert!(host.admitted.load(Ordering::SeqCst) >= 2);
  let metered = host.metered.lock().unwrap().clone();
  assert_eq!(metered.len(), 2, "{metered:?}");
  assert!(
    metered
      .iter()
      .all(|(m, u)| m.ends_with("mock-model") && u.input_tokens == 100)
  );

  // The model was asked with the host's prompt and tools alone, and got
  // the tool's result.
  let seen = mock.seen.lock().unwrap().clone();
  assert_eq!(seen.len(), 2);
  for r in &seen {
    assert_eq!(
      r.system.as_deref(),
      Some("You are the wisp. Use your tools.")
    );
    let names: Vec<&str> = r.tools.iter().map(|d| d.name.as_str()).collect();
    assert_eq!(names, ["dim_lights"]);
    let text = format!("{:?}", r.messages);
    assert!(
      !text.contains("DECOY"),
      "the user's instructions reached it"
    );
  }
  assert!(
    seen[1]
      .messages
      .iter()
      .any(|m| m.content.iter().any(|c| matches!(
        c,
        Content::ToolResult { output, is_error: false, .. } if output.contains("lights at 30%")
      )))
  );

  // The thread goes on, from its records.
  mock.script.lock().unwrap().push_back(said("Still at 30%."));
  let Reply::ChatDone { thread: again, .. } = c
    .chat(&chat("And now?", Some(&thread), None), |_| None)
    .await
    .unwrap()
  else {
    panic!()
  };
  assert_eq!(again, thread);
  assert_eq!(mock.seen.lock().unwrap().len(), 3);

  // No other provider, whatever the environment holds.
  let other = c
    .chat(
      &chat("Use Claude.", None, Some("anthropic/claude-opus-5-5")),
      |_| None,
    )
    .await;
  assert!(other.is_err(), "{other:?}");
  // A tool the host does not list is not run.
  assert_eq!(host.calls.lock().unwrap().len(), 1);

  // What is not about its threads is refused, schedules too (not named).
  for req in [
    Request::Invite { ttl_secs: 60 },
    Request::Yolo { on: Some(true) },
    Request::Schedule {
      input: json!({"action": "list"}).to_string(),
      cwd: None,
    },
  ] {
    let e = c.request(&req).await.unwrap_err().to_string();
    assert!(e.contains("embedded node"), "{e}");
  }
  let Reply::Status {
    endpoint, peers, ..
  } = c.request(&Request::Status).await.unwrap()
  else {
    panic!()
  };
  assert!(endpoint.is_empty() && peers.is_empty());

  // No listener, no socket at all: the mock is in process.
  #[cfg(target_os = "linux")]
  {
    let new: HashSet<u64> = own_sockets().difference(&sockets).copied().collect();
    let now = listening();
    let opened: Vec<&u64> = new
      .iter()
      .filter(|i| now.contains(i) && !listeners.contains(i))
      .collect();
    assert!(opened.is_empty(), "listening sockets opened: {opened:?}");
  }
  // Nothing of a networked node in its directory.
  for f in ["node.key", "node.sock", "peers.toml", "identity"] {
    assert!(!data.join(f).exists(), "{f} made");
  }
  let written = Config::load(&data).unwrap();
  assert_eq!(written.providers.keys().collect::<Vec<_>>(), ["mock"]);

  node.stop().await.unwrap();

  // Started again with schedules named: its thread is still there, and a
  // schedule's pure check wakes a thread that runs the host's tools; a
  // check with an effect (a file read) does not compile there.
  let node = stitch_node::embedded::start(options_with(
    data.clone(),
    Services {
      schedules: true,
      ..Services::default()
    },
  ))
  .await
  .unwrap();
  let mut c = node.client().await.unwrap();
  let Reply::Lines(made) = c
    .request(&Request::Schedule {
      input: json!({"action": "create", "name": "visitor", "goal": "Greet the visitor",
        "every": "@every 1h", "check": "\"a visitor\""})
      .to_string(),
      cwd: None,
    })
    .await
    .unwrap()
  else {
    panic!()
  };
  let made = made.join("\n");
  let id = made
    .strip_prefix("Made schedule ")
    .and_then(|r| r.split_whitespace().next())
    .unwrap_or_else(|| panic!("{made}"))
    .to_owned();
  mock.script.lock().unwrap().extend([
    calls("c2", "dim_lights", json!({"level": 10})),
    said("Greeted, lights low."),
  ]);
  let Reply::Lines(ran) = c
    .request(&Request::Schedule {
      input: json!({"action": "run_now", "schedule": id}).to_string(),
      cwd: None,
    })
    .await
    .unwrap()
  else {
    panic!()
  };
  assert!(ran.join(" ").contains("woke thread"), "{ran:?}");
  for _ in 0..200 {
    if host.calls.lock().unwrap().len() == 2 {
      break;
    }
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
  }
  let ran = host.calls.lock().unwrap().clone();
  assert_eq!(ran.len(), 2, "the schedule's thread ran no tool");
  assert_eq!(ran[1].2, json!({"level": 10}));
  let woke = mock.seen.lock().unwrap().last().cloned().unwrap();
  assert_eq!(
    woke.system.as_deref(),
    Some("You are the wisp. Use your tools.")
  );
  assert!(format!("{:?}", woke.messages).contains("a visitor"));

  let effectful = c
    .request(&Request::Schedule {
      input: json!({"action": "create", "name": "peek", "goal": "Peek",
        "every": "@every 1h", "check": "\"x\" | FS.Exists"})
      .to_string(),
      cwd: None,
    })
    .await;
  let peeked = match effectful {
    Ok(Reply::Lines(l)) => {
      let peek = l
        .join("\n")
        .strip_prefix("Made schedule ")
        .and_then(|r| r.split_whitespace().next())
        .unwrap()
        .to_owned();
      let mut c2 = node.client().await.unwrap();
      match c2
        .request(&Request::Schedule {
          input: json!({"action": "run_now", "schedule": peek}).to_string(),
          cwd: None,
        })
        .await
      {
        Ok(Reply::Lines(l)) => l.join(" "),
        other => format!("{other:?}"),
      }
    }
    other => format!("{other:?}"),
  };
  assert!(peeked.contains("pure shards only"), "{peeked}");
  assert_eq!(host.calls.lock().unwrap().len(), 2);
  node.stop().await.unwrap();

  // The canary was never asked: no key of the environment's nor the
  // decoy's was used.
  assert_eq!(hits.load(Ordering::SeqCst), 0);
  // The decoy is as it was, and nothing went to the home directory.
  assert_eq!(snapshot(&decoy_dir), before);
  assert!(!home.join(".stitch").exists());
  // The user's node runs on as it was, none of the embedded one's
  // threads in it.
  let Reply::Status {
    endpoint: still, ..
  } = uc.request(&Request::Status).await.unwrap()
  else {
    panic!()
  };
  assert_eq!(still, user_endpoint);
  assert!(
    !personal.join("home").exists() || {
      let index = stitch_store::Index::open(&personal.join("index.sqlite")).unwrap();
      index
        .records(None)
        .unwrap()
        .iter()
        .all(|r| r.id.to_string() != thread)
    }
  );
  user_node.stop().await.unwrap();
  guard(&decoy_dir, false);
}
