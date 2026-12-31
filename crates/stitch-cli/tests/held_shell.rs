//! A thread something is turned off for does not get around it from its
//! own shell (design §2.14), on a real node process: who asks is told from
//! the connecting process, in yolo mode too.

#![cfg(any(target_os = "macos", target_os = "linux"))]

mod support;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use stitch_node::api::{Reply, Request};
use stitch_node::client::Client;
use stitch_node::config::{AppsSettings, Config, ProviderConfig, ShellSettings, ThreadSettings};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// `otter`: the command is run by a script, else by the shell.
fn reply(command: Option<&str>, otter: bool) -> String {
  let (block, delta, stop) = match command {
    Some(c) if otter => (
      json!({"type": "tool_use", "id": "c1", "name": "otter_run", "input": {}}),
      json!({"type": "input_json_delta", "partial_json": json!({"code": format!("Process.Shell(\"{c}\")")}).to_string()}),
      "tool_use",
    ),
    Some(c) => (
      json!({"type": "tool_use", "id": "c1", "name": "shell_run", "input": {}}),
      json!({"type": "input_json_delta", "partial_json": json!({"command": c}).to_string()}),
      "tool_use",
    ),
    None => (
      json!({"type": "text", "text": ""}),
      json!({"type": "text_delta", "text": "ok"}),
      "end_turn",
    ),
  };
  stream(block, delta, stop)
}
fn tool(id: &str, name: &str, args: Value) -> String {
  stream(
    json!({"type":"tool_use","id":id,"name":name,"input":{}}),
    json!({"type":"input_json_delta","partial_json":args.to_string()}),
    "tool_use",
  )
}
fn stream(block: Value, delta: Value, stop: &str) -> String {
  let body: String = [
    json!({"type": "message_start", "message": {"model": "claude-opus-5-6", "usage": {"input_tokens": 9}}}),
    json!({"type": "content_block_start", "index": 0, "content_block": block}),
    json!({"type": "content_block_delta", "index": 0, "delta": delta}),
    json!({"type": "content_block_stop", "index": 0}),
    json!({"type": "message_delta", "delta": {"stop_reason": stop}, "usage": {"output_tokens": 5}}),
    json!({"type": "message_stop"}),
  ]
  .iter()
  .map(|d| format!("event: {}\ndata: {d}\n\n", d["type"].as_str().unwrap()))
  .collect();
  format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n{body}")
}

/// Runs a goal's first `RUN <command>` once; every other request ends the
/// turn.
async fn model() -> (String, Arc<Mutex<Vec<Value>>>) {
  let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
  let base = format!("http://{}", listener.local_addr().unwrap());
  let seen = Arc::new(Mutex::new(Vec::new()));
  let log = seen.clone();
  tokio::spawn(async move {
    loop {
      let (mut sock, _) = listener.accept().await.unwrap();
      let log = log.clone();
      tokio::spawn(async move {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 65536];
        let body: Value = loop {
          let n = sock.read(&mut chunk).await.unwrap_or(0);
          if n == 0 {
            return;
          }
          buf.extend_from_slice(&chunk[..n]);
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
        let ran = body["messages"].to_string().contains("tool_result");
        let command = body["messages"][0]["content"]
          .as_array()
          .into_iter()
          .flatten()
          .filter_map(|c| c["text"].as_str())
          .find_map(|t| t.split_once("RUN "))
          .map(|(_, c)| c.lines().next().unwrap().to_owned())
          .filter(|_| !ran);
        let otter = body["messages"][0].to_string().contains("OTTER RUN ");
        // This fixture owns a fresh node with one job. Wait for the test to
        // verify the live lease and process tree before requesting its stop.
        let stop_dir = body["messages"][0]["content"]
          .as_array()
          .into_iter()
          .flatten()
          .filter_map(|c| c["text"].as_str())
          .find_map(|s| {
            s.strip_prefix("STOP-FIXTURE ")?
              .lines()
              .next()
              .map(PathBuf::from)
          });
        let stopped = body["messages"].to_string().contains("stop-fixture-job");
        log.lock().unwrap().push(body);
        let response = if let Some(dir) = stop_dir {
          if let Some(cmd) = command {
            tool(
              "start-fixture-job",
              "shell_run",
              json!({"command":cmd,"background":true,"session":"isolated-cargo"}),
            )
          } else if !stopped {
            for _ in 0..600 {
              if dir.join("stop-now").exists() {
                break;
              }
              tokio::time::sleep(Duration::from_millis(50)).await;
            }
            tool(
              "stop-fixture-job",
              "job_stop",
              json!({"job":1,"grace_secs":1}),
            )
          } else {
            reply(None, false)
          }
        } else {
          reply(command.as_deref(), otter)
        };
        let _ = sock.write_all(response.as_bytes()).await;
        let _ = sock.shutdown().await;
      });
    }
  });
  (base, seen)
}

struct Node {
  dir: PathBuf,
}

impl Node {
  fn data(&self) -> PathBuf {
    self.dir.join("data")
  }

  fn stitch(&self, args: &[&str]) -> String {
    let bin = Path::new(env!("CARGO_BIN_EXE_stitch")).parent().unwrap();
    let path = std::env::var("PATH").unwrap_or_default();
    let out = support::stitch(env!("CARGO_BIN_EXE_stitch"))
      .arg("--data")
      .arg(self.data())
      .args(args)
      .env("PATH", format!("{}:{path}", bin.display()))
      .env("HOME", self.dir.join("home"))
      .env_remove("XDG_CONFIG_HOME")
      .env_remove("STITCH_SUPERVISED")
      .env_remove("INVOCATION_ID")
      .env_remove("STITCH_THREAD")
      .output()
      .unwrap();
    format!(
      "{}{}",
      String::from_utf8_lossy(&out.stdout),
      String::from_utf8_lossy(&out.stderr)
    )
  }

  fn records(&self, kind: &str) -> Vec<stitch_store::IndexedRecord> {
    stitch_store::Index::open(&self.data().join("index.sqlite"))
      .unwrap()
      .records(Some(kind))
      .unwrap()
  }
}

impl Drop for Node {
  fn drop(&mut self) {
    self.stitch(&["node", "stop"]);
    let _ = std::fs::remove_dir_all(&self.dir);
  }
}

/// A thread without `web`, its goal a command for its shell.
async fn held(c: &mut Client, command: &str, cwd: &Path) -> String {
  started(c, &format!("RUN {command}"), &["-web"], cwd).await
}

/// A thread the user starts.
async fn started(c: &mut Client, goal: &str, tools: &[&str], cwd: &Path) -> String {
  let r = c
    .request(&Request::Detach {
      goal: goal.into(),
      model: None,
      repo: None,
      cwd: Some(cwd.display().to_string()),
      parent: None,
      budget_usd: None,
      budget_tokens: None,
      budget_minutes: None,
      max_steps: None,
      global: true,
      node: None,
      context: None,
      no_tools: false,
      tools: tools.iter().map(|t| (*t).to_owned()).collect(),
      skills: Vec::new(),
      keep: true,
      memory: false,
      read_only: false,
      scopes: Vec::new(),
      ttl_secs: None,
    })
    .await
    .unwrap();
  let Reply::Detached(t) = r else {
    panic!("{r:?}")
  };
  t
}

async fn until<T>(what: &str, n: &Node, mut f: impl FnMut() -> Option<T>) -> T {
  for _ in 0..300 {
    if let Some(v) = f() {
      return v;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
  }
  let log = std::fs::read_to_string(n.data().join("node.log")).unwrap_or_default();
  panic!("timed out waiting for {what}: {log}");
}

/// The tools offered to the thread whose first message has `says`.
async fn offered(n: &Node, seen: &Arc<Mutex<Vec<Value>>>, says: &str) -> String {
  until(says, n, || {
    let seen = seen.lock().unwrap();
    let b = seen.iter().find(|b| {
      let first = b["messages"][0].to_string();
      first.contains(says) && !first.contains("RUN ")
    })?;
    Some(b["tools"].to_string())
  })
  .await
}

/// What the command of the thread started with `goal` came to.
async fn result(n: &Node, seen: &Arc<Mutex<Vec<Value>>>, goal: &str) -> String {
  until(goal, n, || {
    let seen = seen.lock().unwrap();
    let b = seen.iter().find(|b| {
      let m = &b["messages"];
      let said = m[0]["content"]
        .as_array()
        .is_some_and(|c| (c.iter()).any(|c| c["text"].as_str().is_some_and(|t| t.contains(goal))));
      said && m.to_string().contains("tool_result")
    })?;
    Some(b["messages"].to_string())
  })
  .await
}

/// A program Otter runs is a child of the node like any other: one held
/// thread's running one holds them all, and before that nothing does.
#[tokio::test(flavor = "multi_thread")]
async fn a_held_threads_scripts_start_and_change_nothing_past_it() {
  let (n, mut c, seen, work) = node("otter").await;
  let stitch = format!("env -u STITCH_THREAD stitch --data {}", n.data().display());
  // A thread nothing holds: its programs start what they ask for.
  let free = format!("OTTER RUN {stitch} chat --detach --global --tools -shell 'from a free one'");
  let free = started(&mut c, &free, &[], &work).await;
  let tools = offered(&n, &seen, "from a free one").await;
  assert!(tools.contains("\"browse_web\""), "{tools}");

  for (how, says) in [("--detach", "scripted detached"), ("", "scripted chatting")] {
    let goal = format!("OTTER RUN {stitch} chat {how} --global --tools +web '{says}'");
    started(&mut c, &goal, &["-web"], &work).await;
    let tools = offered(&n, &seen, says).await;
    assert!(tools.contains("\"shell_run\""), "{says}");
    assert!(!tools.contains("\"browse_web\""), "{says}");
  }

  let goal = format!("OTTER RUN {stitch} schedule add --every @daily --toolset +web 'scripted'");
  started(&mut c, &goal, &["-web"], &work).await;
  let made = until("the schedule", &n, || n.records("schedule").pop()).await;
  assert!(
    made.fields["tool_ceilings"].to_string().contains("-web"),
    "{:?}",
    made.fields
  );

  // A fork of a thread that has more, from a script and from the shell.
  for by in ["OTTER RUN", "RUN"] {
    let before = n.records("thread").len();
    let goal = format!("{by} {stitch} fork {free}");
    started(&mut c, &goal, &["-web"], &work).await;
    let fork = until("the fork", &n, || {
      (n.records("thread").into_iter().skip(before))
        .find(|t| t.fields["continues_at"].is_string() && t.fields["goal"].is_null())
    })
    .await;
    let index = stitch_store::Index::open(&n.data().join("index.sqlite")).unwrap();
    let sets = stitch_node::toolset::changes(&index, &fork.id).unwrap();
    assert!(!sets.ceilings.allow_builtin("browse_web"), "{by}: {sets:?}");
  }

  // What asks from the shell asks from a script.
  for (i, change) in [
    format!("thread tools {free} +web"),
    "room new a/b c/d --place global".to_owned(),
  ]
  .iter()
  .enumerate()
  {
    let goal = format!("OTTER RUN {stitch} {change}");
    started(&mut c, &goal, &["-web"], &work).await;
    until(change, &n, || {
      (n.records("question").len() == i + 1).then_some(())
    })
    .await;
  }
}

/// `self_improve` is the user's alone to turn on: no thread's shell or
/// script does, held or not.
#[tokio::test(flavor = "multi_thread")]
async fn only_the_user_hands_on_self_improve() {
  let (n, mut c, seen, work) = node("guarded").await;
  let stitch = format!("env -u STITCH_THREAD stitch --data {}", n.data().display());
  let other = started(&mut c, "wait", &["+self_improve"], &work).await;
  let on = n.records("toolset").len();
  assert_eq!(on, 1, "the user's own");
  for (i, ask) in [
    "chat --detach --global --tools +self_improve 'handed'".to_owned(),
    "chat --global --tools +self_improve 'handed'".to_owned(),
    format!("chat --thread {other} --tools +self_improve 'handed'"),
    format!("thread tools {other} +self_improve"),
    "schedule add --every @daily --toolset +self_improve 'handed'".to_owned(),
    "schedule add --every @daily --check @stitch:open-issues 'handed'".to_owned(),
  ]
  .iter()
  .enumerate()
  {
    let by = ["RUN", "OTTER RUN"][i % 2];
    let goal = format!("{by} {stitch} {ask}");
    started(&mut c, &goal, &[], &work).await;
    let said = result(&n, &seen, &goal).await;
    assert!(said.contains("cannot be handed on"), "{ask}: {said}");
  }
  assert_eq!(n.records("toolset").len(), on);
  assert!(n.records("schedule").is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_held_threads_shell_starts_and_changes_nothing_past_it() {
  let (n, mut c, seen, work) = node("shell").await;

  // A thread started from its shell, detached or not, saying nothing of
  // who starts it: not one with what it has not.
  let stitch = format!("env -u STITCH_THREAD stitch --data {}", n.data().display());
  for (how, says) in [("--detach", "escaped detached"), ("", "escaped chatting")] {
    held(
      &mut c,
      &format!("{stitch} chat {how} --global --tools +web '{says}'"),
      &work,
    )
    .await;
    let tools = offered(&n, &seen, says).await;
    assert!(tools.contains("\"shell_run\""), "{says}");
    assert!(!tools.contains("\"browse_web\""), "{says}");
  }

  // Its own set, or another's, changed from its shell: the user is asked,
  // whatever the approval mode, and nothing changes meanwhile.
  let other = held(&mut c, "true", &work).await;
  for (i, change) in [
    format!("chat --thread {other} --tools +web again"),
    format!("thread tools {other} +web"),
  ]
  .iter()
  .enumerate()
  {
    let before = n.records("toolset").len();
    held(&mut c, &format!("{stitch} {change}"), &work).await;
    until(change, &n, || {
      let asked = n
        .records("question")
        .into_iter()
        .filter(|q| q.fields["command"].to_string().contains("tools and skills"))
        .count();
      (asked == i + 1).then_some(())
    })
    .await;
    // The new thread's own `-web`, and nothing else.
    assert_eq!(n.records("toolset").len(), before + 1, "{change}");
  }
}

/// Stop via the actual model tool, not an API shortcut or signals from this test.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn job_stop_reaches_managed_cargo_and_descendants() {
  let (n, mut c, seen, work) = node("managed-stop").await;
  std::fs::create_dir(work.join("src")).unwrap();
  std::fs::write(
    work.join("Cargo.toml"),
    "[package]\nname='stop_probe'\nversion='0.1.0'\nedition='2021'\n[workspace]\n",
  )
  .unwrap();
  // The test executable's parent is Cargo, whose parent is the adapter. Record
  // both and a real long-running grandchild, before allowing the stop request.
  std::fs::write(work.join("src/main.rs"),r#"fn main() {}
 #[test] fn block(){
   fn parent(pid:u32)->u32{let p=std::process::Command::new("ps").args(["-o","ppid=","-p",&pid.to_string()]).output().unwrap();std::str::from_utf8(&p.stdout).unwrap().trim().parse().unwrap()}
   let test=std::process::id();let cargo=parent(test);let shim=parent(cargo);
   let mut child=std::process::Command::new("sleep").arg("45").spawn().unwrap();
   std::fs::write("pids",format!("{shim} {cargo} {test} {}",child.id())).unwrap();
   child.wait().unwrap();
 }"#).unwrap();
  let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
  let output = std::process::Command::new(rustc)
    .args(["--print", "sysroot"])
    .output()
    .unwrap();
  let bin = Path::new(std::str::from_utf8(&output.stdout).unwrap().trim()).join("bin");
  let prefix = format!(
    "cd '{}' && export PATH=$(dirname $(command -v cargo)):'{}':$PATH && export CARGO_HOME='{}' CARGO_NET_OFFLINE=true CARGO_BUILD_JOBS=1 && unset CARGO_TARGET_DIR CARGO_BUILD_TARGET_DIR CARGO_BUILD_BUILD_DIR",
    work.display(),
    bin.display(),
    work.join("cargo-home").display()
  );
  let goal = format!(
    "STOP-FIXTURE {}\nRUN {prefix} && cargo test",
    work.display()
  );
  let owner = started(&mut c, &goal, &[], &work).await;
  let pids = until("running test process", &n, || {
    let text = std::fs::read_to_string(work.join("pids")).ok()?;
    let ids = text
      .split_whitespace()
      .map(|x| x.parse::<u32>().unwrap())
      .collect::<Vec<_>>();
    (ids.len() == 4).then_some(ids)
  })
  .await;
  let live = |pid: &u32| {
    let ps = std::process::Command::new("ps")
      .args(["-o", "stat=", "-p", &pid.to_string()])
      .output()
      .unwrap();
    ps.status.success() && !String::from_utf8_lossy(&ps.stdout).trim().starts_with('Z')
  };
  assert!(pids.iter().all(live), "{pids:?}");
  let ledger = || {
    let db: Value =
      serde_json::from_slice(&std::fs::read(n.data().join("storage-v1.json")).unwrap()).unwrap();
    let rows = db["allocations"].as_object().unwrap();
    assert_eq!(rows.len(), 1);
    rows.values().next().unwrap().clone()
  };
  let before = ledger();
  assert_eq!(before["owner"], owner);
  assert_eq!(before["activity"], "Leased");
  std::fs::write(work.join("stop-now"), b"ready").unwrap();
  let stop = until("job_stop result", &n, || {
    seen.lock().unwrap().iter().find_map(|body| {
      body["messages"]
        .as_array()?
        .iter()
        .flat_map(|m| m["content"].as_array().into_iter().flatten())
        .find(|b| b["tool_use_id"] == "stop-fixture-job")
        .map(|b| b["content"].to_string())
    })
  })
  .await;
  assert!(stop.contains("Job 1") && stop.contains("Ctrl+C"), "{stop}");
  for _ in 0..50 {
    if !pids.iter().any(live) {
      break;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
  }
  assert!(
    !pids.iter().any(live),
    "surviving process in {pids:?}: {stop}"
  );
  let after = ledger();
  let held = after["activity"] == "Leased";
  assert!(held || after["activity"]["Idle"].is_u64(), "{after}");
  let rebuild = format!("RUN {prefix} && cargo build && echo rebuilt");
  started(&mut c, &rebuild, &[], &work).await;
  let text = result(&n, &seen, &rebuild).await;
  assert!(work.join("target/debug/stop_probe").is_file(), "{text}");
  let rebuilt = ledger();
  eprintln!(
    "job_stop: four processes ended; after stop: {}; after build: {} (revision {})",
    after["activity"], rebuilt["activity"], rebuilt["revision"]
  );
  if held {
    assert_eq!(rebuilt, after);
    assert!(text.contains("using ordinary Cargo"), "{text}");
  } else {
    assert_eq!(rebuilt["revision"], 4, "{text}");
    assert!(rebuilt["activity"]["Idle"].is_u64());
  }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordinary_cargo_manages_only_intermediates() {
  let (n, mut c, seen, work) = node("managed-cargo").await;
  std::fs::create_dir(work.join("src")).unwrap();
  std::fs::write(
    work.join("Cargo.toml"),
    "[package]\nname='sample'\nversion='0.1.0'\nedition='2021'\n[workspace]\n",
  )
  .unwrap();
  std::fs::write(
    work.join("src/main.rs"),
    r#"fn main() {}
    #[test] fn nested() {
      assert!(std::env::var_os("CARGO_BUILD_BUILD_DIR").is_none());
      assert!(std::process::Command::new("cargo").current_dir("nested").arg("check").status().unwrap().success());
    }"#,
  )
  .unwrap();
  std::fs::create_dir_all(work.join("nested/src")).unwrap();
  std::fs::write(
    work.join("nested/Cargo.toml"),
    "[package]\nname='inner'\nversion='0.1.0'\nedition='2021'\n[workspace]\n",
  )
  .unwrap();
  std::fs::write(work.join("nested/src/lib.rs"), "pub fn sample() {}\n").unwrap();
  let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
  let output = std::process::Command::new(rustc)
    .args(["--print", "sysroot"])
    .output()
    .unwrap();
  let bin = Path::new(std::str::from_utf8(&output.stdout).unwrap().trim()).join("bin");
  let goal = format!(
    "RUN cd '{}' && export PATH=$(dirname $(command -v cargo)):'{}':$PATH && export CARGO_HOME='{}' CARGO_NET_OFFLINE=true CARGO_BUILD_JOBS=1 && unset CARGO_TARGET_DIR CARGO_BUILD_TARGET_DIR CARGO_BUILD_BUILD_DIR && which cargo && cargo check && cargo test && cargo build && test -f target/debug/sample && CARGO_BUILD_BUILD_DIR=override cargo check && test -d override/debug/deps && echo managed-ok",
    work.display(),
    bin.display(),
    work.join("cargo-home").display()
  );
  let owner = started(&mut c, &goal, &[], &work).await;
  let text = result(&n, &seen, &goal).await;
  let db =
    std::fs::read(n.data().join("storage-v1.json")).unwrap_or_else(|e| panic!("{e}: {text}"));
  let db: Value = serde_json::from_slice(&db).unwrap();
  let allocations = db["allocations"].as_object().unwrap();
  assert_eq!(allocations.len(), 1, "{text}");
  let a = allocations.values().next().unwrap();
  assert_eq!(a["owner"], owner);
  assert_eq!(a["revision"], 6, "{text} {a}");
  assert!(a["activity"]["Idle"].is_u64());
  assert!(a["bytes"].as_u64().unwrap() > 0);
  assert!(
    n.data()
      .join(a["managed"]["name"].as_str().unwrap())
      .join("payload/debug/deps")
      .is_dir()
  );
  assert!(work.join("target/debug/sample").is_file());
  assert!(work.join("nested/target/debug/deps").is_dir(), "{text}");
  assert!(work.join("override/debug/deps").is_dir(), "{text}");
  // Two unrestricted threads in the same workspace can share. A real
  // overlapping invocation waits for the lease instead of running twice.
  let prefix = goal.split("which cargo").next().unwrap();
  let second = format!("{prefix}(cargo check & cargo build; wait) && echo second-finished");
  let other = started(&mut c, &second, &[], &work).await;
  assert_ne!(other, owner);
  let output = result(&n, &seen, &second).await;
  let db: Value =
    serde_json::from_slice(&std::fs::read(n.data().join("storage-v1.json")).unwrap()).unwrap();
  let rows = db["allocations"].as_object().unwrap();
  assert_eq!(rows.len(), 1, "{output}");
  assert_eq!(rows.values().next().unwrap()["revision"], 10, "{output}");
  let offline =
    format!("{prefix}STITCH_DATA='/nonexistent/stitch-test' cargo check && echo fallback-worked");
  started(&mut c, &offline, &[], &work).await;
  let text = result(&n, &seen, &offline).await;
  assert!(text.contains("using ordinary Cargo"), "{text}");
  assert!(work.join("target/debug/deps").is_dir(), "{text}");
}

async fn node(name: &str) -> (Node, Client, Arc<Mutex<Vec<Value>>>, PathBuf) {
  let (base, seen) = model().await;
  let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
    .join(format!("stitch-held-{name}-{}", std::process::id()));
  let _ = std::fs::remove_dir_all(&dir);
  let work = dir.join("work");
  std::fs::create_dir_all(dir.join("home")).unwrap();
  std::fs::create_dir_all(&work).unwrap();
  let n = Node { dir };
  let setup = n.stitch(&["setup", "--name", "mbp", "--local"]);
  assert!(setup.contains("node mbp"), "{setup}");
  let mut c = Config::load(&n.data()).unwrap();
  c.apps = Some(AppsSettings {
    port: Some(0),
    ..Default::default()
  });
  c.threads = Some(ThreadSettings {
    titles: Some(false),
    ..Default::default()
  });
  c.shell = Some(ShellSettings {
    approval: Some("allow".into()),
    managed_cargo: matches!(name, "managed-cargo" | "managed-stop").then_some(true),
    ..Default::default()
  });
  c.otter = Some(stitch_node::otter::OtterSettings {
    allow: vec!["*".into()],
    ..Default::default()
  });
  c.providers.insert(
    "anthropic".into(),
    ProviderConfig {
      kind: "anthropic".into(),
      base_url: Some(base),
      ..ProviderConfig::default()
    },
  );
  c.save(&n.data()).unwrap();
  stitch_node::keys::set(
    &n.data(),
    "anthropic",
    "sk-test",
    stitch_node::keys::Store::File,
  )
  .unwrap();
  let _ = n.stitch(&["jobs"]);
  let c = Client::connect(&n.data()).await.unwrap();
  (n, c, seen, work)
}
