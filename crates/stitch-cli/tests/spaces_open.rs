//! Working in the open (docs/spaces.md): one member's thread is read by
//! another as it goes, and by the other's agent, with what tools printed
//! left out; and what the other writes in it comes into the thread itself,
//! under their name, answered by its owner's agent only when they let it.

#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use stitch_node::api::{Reply, Request, SpaceChange, SpaceOp};
use stitch_node::chat::ChatContext;
use stitch_node::client::Client;
use stitch_node::config::{AppsSettings, Config, ProviderConfig, ThreadSettings};
use stitch_node::spaces::{
  ChangePreview, Changed, Invited, JoinRequest, JoinState, Joining, OpenMessage, OpenRead,
  OpenThread, Sharing,
};
use stitch_space::store::Local;
use stitch_space::{Caps, LogId, MemberId, Payload, Post, RecordHash, SecretBundle, Store, kind};
use stitch_space_net::SpaceInvite;
use stitch_store::{BlobStore, Index, RecordRoot};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const SPACE: &str = "Night race";

/// A mock model answering each request with the next response; the bodies
/// it was sent, recorded.
async fn serve_model(responses: Vec<String>) -> (String, Arc<Mutex<Vec<Value>>>) {
  let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
  let base = format!("http://{}", listener.local_addr().unwrap());
  let seen = Arc::new(Mutex::new(Vec::new()));
  tokio::spawn(serve(listener, responses, seen.clone()));
  (base, seen)
}

async fn serve(listener: TcpListener, responses: Vec<String>, log: Arc<Mutex<Vec<Value>>>) {
  for response in responses {
    let (mut sock, _) = listener.accept().await.unwrap();
    let mut buf = Vec::new();
    let mut chunk = [0u8; 65536];
    loop {
      let n = sock.read(&mut chunk).await.unwrap();
      if n == 0 {
        break;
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
}

fn sse(events: Vec<(&str, Value)>) -> String {
  let body: String = events
    .iter()
    .map(|(n, d)| format!("event: {n}\ndata: {d}\n\n"))
    .collect();
  format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n{body}")
}

fn turn(block: Value, delta: Value, stop: &str) -> String {
  sse(vec![
    (
      "message_start",
      json!({"type": "message_start", "message": {"model": "claude-opus-5-5", "usage": {"input_tokens": 50}}}),
    ),
    (
      "content_block_start",
      json!({"type": "content_block_start", "index": 0, "content_block": block}),
    ),
    (
      "content_block_delta",
      json!({"type": "content_block_delta", "index": 0, "delta": delta}),
    ),
    (
      "content_block_stop",
      json!({"type": "content_block_stop", "index": 0}),
    ),
    (
      "message_delta",
      json!({"type": "message_delta", "delta": {"stop_reason": stop}, "usage": {"output_tokens": 20}}),
    ),
    ("message_stop", json!({"type": "message_stop"})),
  ])
}

fn shell(command: &str) -> String {
  turn(
    json!({"type": "tool_use", "id": "t1", "name": "shell_run", "input": {}}),
    json!({"type": "input_json_delta", "partial_json": json!({"command": command}).to_string()}),
    "tool_use",
  )
}

fn answer(text: &str) -> String {
  turn(
    json!({"type": "text", "text": ""}),
    json!({"type": "text_delta", "text": text}),
    "end_turn",
  )
}

fn call(name: &str, input: Value) -> String {
  turn(
    json!({"type": "tool_use", "id": "t1", "name": name, "input": {}}),
    json!({"type": "input_json_delta", "partial_json": input.to_string()}),
    "tool_use",
  )
}

struct World {
  dir: PathBuf,
  data: PathBuf,
}

impl World {
  /// Another node of `of`'s user.
  fn paired(name: &str, model: String, of: &World) -> World {
    World::made(name, model, Some(of))
  }

  fn new(name: &str, model: String) -> World {
    World::made(name, model, None)
  }

  fn made(name: &str, model: String, of: Option<&World>) -> World {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
      .join(format!("stitch-spaces-open-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("home")).unwrap();
    let w = World {
      data: dir.join("data"),
      dir,
    };
    let mut setup = vec!["setup", "--name", name, "--local"];
    if of.is_some() {
      setup.push("--no-home");
    }
    let setup = w.stitch(&setup);
    assert!(setup.contains(&format!("node {name}")), "{setup}");
    if let Some(of) = of {
      let invited = of.stitch(&["invite"]);
      let ticket = invited
        .split_whitespace()
        .find(|t| t.starts_with("STITCH"))
        .unwrap_or_else(|| panic!("{invited}"));
      let joined = w.stitch(&["join", ticket]);
      assert!(w.data.join("home").exists(), "{joined}");
    }
    let mut config = Config::load(&w.data).unwrap();
    config.apps = Some(AppsSettings {
      port: Some(0),
      ..Default::default()
    });
    config.threads = Some(ThreadSettings {
      titles: Some(false),
      ..Default::default()
    });
    config.shell = Some(stitch_node::config::ShellSettings {
      approval: Some("allow".into()),
      ..Default::default()
    });
    config.providers.insert(
      "anthropic".into(),
      ProviderConfig {
        kind: "anthropic".into(),
        base_url: Some(model),
        ..ProviderConfig::default()
      },
    );
    config.save(&w.data).unwrap();
    stitch_node::keys::set(
      &w.data,
      "anthropic",
      "sk-test",
      stitch_node::keys::Store::File,
    )
    .unwrap();
    let _ = w.stitch(&["jobs"]);
    w
  }

  fn stitch(&self, args: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_stitch"))
      .arg("--data")
      .arg(&self.data)
      .args(args)
      .current_dir(&self.dir)
      .env("HOME", self.dir.join("home"))
      .env_remove("STITCH_SUPERVISED")
      .env_remove("INVOCATION_ID")
      .env_remove("STITCH_THREAD")
      .stdin(std::process::Stdio::null())
      .output()
      .unwrap();
    format!(
      "{}{}",
      String::from_utf8_lossy(&out.stdout),
      String::from_utf8_lossy(&out.stderr)
    )
  }

  async fn stop(&self) {
    let _ = self.stitch(&["node", "stop"]);
    let start = Instant::now();
    while Client::connect(&self.data).await.is_ok() {
      assert!(start.elapsed() < Duration::from_secs(30), "not stopped");
      tokio::time::sleep(Duration::from_millis(100)).await;
    }
  }

  async fn start(&self) -> Client {
    let _ = self.stitch(&["jobs"]);
    Client::connect(&self.data).await.unwrap()
  }

  /// The one space's directory.
  fn space(&self) -> PathBuf {
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(self.data.join("spaces"))
      .unwrap()
      .map(|e| e.unwrap().path())
      .collect();
    assert_eq!(dirs.len(), 1, "{dirs:?}");
    dirs.remove(0)
  }

  /// How often the thread's transcript has `text`.
  fn told(&self, thread: &str, text: &str) -> usize {
    self.stitch(&["thread", thread]).matches(text).count()
  }

  /// Waits until the thread's transcript has `text`.
  async fn hears(&self, thread: &str, text: &str) {
    let start = Instant::now();
    while self.told(thread, text) == 0 {
      assert!(
        start.elapsed() < Duration::from_secs(30),
        "not heard: {text}\n{}",
        self.stitch(&["thread", thread])
      );
      tokio::time::sleep(Duration::from_millis(200)).await;
    }
  }

  /// The one thread there is here.
  fn thread(&self) -> String {
    let mut ids = self.threads();
    assert_eq!(ids.len(), 1, "{ids:?}");
    ids.remove(0)
  }

  fn threads(&self) -> Vec<String> {
    let home = self.data.join("home");
    let mut ids: Vec<String> = Vec::new();
    let mut dirs = vec![home];
    while let Some(d) = dirs.pop() {
      for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if e.path().is_dir() {
          if e.path().parent().unwrap().ends_with("threads") {
            ids.push(name);
          } else {
            dirs.push(e.path());
          }
        }
      }
    }
    ids.sort();
    ids.dedup();
    ids
  }
}

impl Drop for World {
  fn drop(&mut self) {
    // What the node said, for a failure that does not come twice.
    if std::thread::panicking() {
      let log = std::fs::read_to_string(self.data.join("node.log")).unwrap_or_default();
      eprintln!("--- {}\n{log}", self.data.display());
    }
    let _ = self.stitch(&["node", "stop"]);
    let _ = std::fs::remove_dir_all(&self.dir);
  }
}

async fn ask<T: DeserializeOwned>(c: &mut Client, op: SpaceOp) -> T {
  match c.request(&Request::Space { op }).await {
    Ok(Reply::Lines(l)) => serde_json::from_str(&l[0]).unwrap(),
    other => panic!("{other:?}"),
  }
}

/// A space of ada's with bea in it.
async fn together(ada: &mut Client, bea: &mut Client) {
  let _: Value = ask(
    ada,
    SpaceOp::Create {
      name: SPACE.into(),
      as_name: "ada".into(),
    },
  )
  .await;
  let t: Invited = ask(
    ada,
    SpaceOp::Invite {
      space: SPACE.into(),
      machine: false,
    },
  )
  .await;
  let j: JoinState = ask(
    bea,
    SpaceOp::Join {
      ticket: t.ticket,
      name: None,
      as_name: "bea".into(),
    },
  )
  .await;
  let start = Instant::now();
  let request = loop {
    let r: Vec<JoinRequest> = ask(ada, SpaceOp::Requests { space: None }).await;
    if let [one] = &r[..] {
      break one.request.clone();
    }
    assert!(start.elapsed() < Duration::from_secs(20));
    tokio::time::sleep(Duration::from_millis(100)).await;
  };
  let () = ask(
    ada,
    SpaceOp::Admit {
      request,
      yes: true,
      can_act: true,
    },
  )
  .await;
  let j: JoinState = ask(bea, SpaceOp::Joined { join: j.join }).await;
  assert!(matches!(j.state, Joining::Joined(_)), "{j:?}");
}

/// The one conversation open there, once it has `n` messages.
async fn open_with(c: &mut Client, n: usize) -> OpenRead {
  let start = Instant::now();
  loop {
    let l: Vec<OpenThread> = ask(
      c,
      SpaceOp::Threads {
        space: SPACE.into(),
      },
    )
    .await;
    if let [one] = &l[..]
      && one.messages >= n
    {
      return ask(
        c,
        SpaceOp::Thread {
          space: SPACE.into(),
          thread: one.record.clone(),
          from: None,
          limit: 50,
        },
      )
      .await;
    }
    assert!(start.elapsed() < Duration::from_secs(20), "{l:?}");
    tokio::time::sleep(Duration::from_millis(100)).await;
  }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_thread_in_the_open_is_read_by_a_teammate_and_their_agent() {
  if stitch_node::sandbox::confined_here() {
    // The node would refuse this process as a thread's command.
    return;
  }
  let (model_a, _) = serve_model(vec![
    answer("The timer is owned by the enemy."),
    shell("echo printed-by-a-tool"),
    answer("Let the wave own the timer."),
    answer("After it was closed."),
  ])
  .await;
  let (one, two_model) = (World::new("one", model_a), serve_model_later().await);
  let (model_b, seen_b, script_b) = two_model;
  let two = World::new("two", model_b);
  let mut ada = Client::connect(&one.data).await.unwrap();
  let mut bea = Client::connect(&two.data).await.unwrap();
  together(&mut ada, &mut bea).await;

  // Said before it was opened: not given.
  let said = one.stitch(&["chat", "--global", "Why does the restart crash?"]);
  assert!(said.contains("owned by the enemy"), "{said}");
  let thread = one.thread();
  let opened: OpenThread = ask(
    &mut ada,
    SpaceOp::Open {
      space: SPACE.into(),
      thread: thread.clone(),
      history: false,
      answer: false,
    },
  )
  .await;
  assert_eq!(opened.mine.as_deref(), Some(thread.as_str()));
  assert_eq!(opened.messages, 0);

  // Said after: what she typed and what her agent said, not what a tool
  // printed; and her home is not named.
  let home = one.dir.join("home");
  let said = one.stitch(&[
    "chat",
    "-t",
    &thread,
    &format!("Then who should own it? See {}/race.rs", home.display()),
  ]);
  assert!(said.contains("Let the wave"), "{said}");
  let r = open_with(&mut bea, 2).await;
  assert!(r.thread.mine.is_none());
  let texts: Vec<&str> = r.messages.iter().map(|m| m.text.as_str()).collect();
  assert_eq!(texts.len(), 2, "{texts:?}");
  assert!(texts[0].starts_with("Then who should own it?"), "{texts:?}");
  assert_eq!(texts[1], "Let the wave own the timer.");
  assert_eq!(r.messages[0].model, None);
  assert!(r.messages[1].model.is_some());
  assert!(r.messages.iter().all(|m| m.by.name == "ada"));
  assert!(
    !texts
      .iter()
      .any(|t| t.contains("printed-by") || t.contains("enemy")),
    "{texts:?}"
  );

  // Bea's agent is pointed at it, and reads it with its own tool.
  let link = format!("space:{SPACE}/{}", &r.thread.record[..12]);
  script_b
    .send(vec![
      call("read_thread", json!({"thread": link})),
      answer("Ada decided the wave owns it."),
    ])
    .unwrap();
  let said = two.stitch(&["chat", "--global", &format!("What was decided in {link}?")]);
  assert!(said.contains("Ada decided"), "{said}");
  let told = seen_b.lock().unwrap().last().unwrap()["messages"].to_string();
  assert!(told.contains("ada's agent"), "{told}");
  assert!(told.contains("Let the wave own the timer"), "{told}");

  // Closed: what was given stays, and no more comes.
  let () = ask(
    &mut ada,
    SpaceOp::Close {
      thread: thread.clone(),
    },
  )
  .await;
  let said = one.stitch(&["chat", "-t", &thread, "One more thing"]);
  assert!(said.contains("After it was closed"), "{said}");
  tokio::time::sleep(Duration::from_secs(3)).await;
  assert_eq!(open_with(&mut bea, 2).await.messages.len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn new_thread_recalls_teammates_open_chat_and_drops_hidden_messages() {
  if stitch_node::sandbox::confined_here() {
    eprintln!(
      "new_thread_recalls_teammates_open_chat_and_drops_hidden_messages: acts as the user, which a sandboxed process is not: not run (run it unsandboxed)"
    );
    return;
  }
  let (model_a, seen_a) = serve_model(vec![
    answer("We decided to let the wave own the restart timer."),
    call("recall", json!({"query": "restart timer wave"})),
    answer("Found it in shared space memory."),
  ])
  .await;
  let (model_b, seen_b) = serve_model(vec![
    call("recall", json!({"query": "restart timer wave"})),
    answer("Ada's chat says the wave owns the restart timer."),
    call("recall", json!({"query": "restart timer wave"})),
    answer("Nothing left in shared memory after hide."),
  ])
  .await;

  let one = World::new("mem1", model_a);
  let two = World::new("mem2", model_b);
  let mut ada = Client::connect(&one.data).await.unwrap();
  let mut bea = Client::connect(&two.data).await.unwrap();
  together(&mut ada, &mut bea).await;

  // Ada starts a thread, opens it to the space, and discusses a decision.
  let said = one.stitch(&["chat", "--global", "Starting restart timer investigation"]);
  assert!(said.contains("wave own the restart timer"), "{said}");
  let thread = one.thread();
  let opened: OpenThread = ask(
    &mut ada,
    SpaceOp::Open {
      space: SPACE.into(),
      thread: thread.clone(),
      history: true,
      answer: false,
    },
  )
  .await;
  let r = open_with(&mut bea, 2).await;
  let expected_link = format!("space:{SPACE}/{}", &opened.record[..12]);

  // Opus's acceptance test: in a brand-new private thread (without naming the
  // space!), Bea's agent calls `recall` and automatically finds Ada's decision
  // with a link back to Ada's open conversation.
  let said = two.stitch(&[
    "chat",
    "--global",
    "What did we decide about the restart timer?",
  ]);
  assert!(said.contains("wave owns the restart timer"), "{said}");
  let bea_msgs = seen_b.lock().unwrap().last().unwrap()["messages"].to_string();
  assert!(bea_msgs.contains("## From shared spaces"), "{bea_msgs}");
  assert!(bea_msgs.contains(&expected_link), "{bea_msgs}");
  assert!(
    bea_msgs.contains("wave own the restart timer"),
    "{bea_msgs}"
  );

  // In Ada's open thread, `recall` with no scope searches ONLY that space's
  // shared memory (never personal memory).
  let said = one.stitch(&["chat", "-t", &thread, "Check what is in shared memory"]);
  assert!(said.contains("Found it in shared space memory"), "{said}");
  let ada_msgs = seen_a.lock().unwrap().last().unwrap()["messages"].to_string();
  assert!(
    ada_msgs.contains(&format!("## From shared space \\\"{SPACE}\\\""))
      || ada_msgs.contains(&format!("## From shared space \"{SPACE}\"")),
    "{ada_msgs}"
  );

  // Ada hides the decision message -> syncs to Bea -> Bea's next `recall`
  // synchronously drops it from SpaceMemory before answering!
  let decision_msg = r.messages[1].record.clone();
  let act_preview: Value = ask(
    &mut ada,
    SpaceOp::Act {
      space: SPACE.into(),
      act: stitch_node::api::SpaceAct::Hide,
      record: decision_msg.clone(),
    },
  )
  .await;
  let confirm = act_preview["confirm"]
    .as_str()
    .expect("act confirm")
    .to_owned();
  let _: Value = ask(
    &mut ada,
    SpaceOp::Apply {
      space: SPACE.into(),
      act: stitch_node::api::SpaceAct::Hide,
      record: decision_msg.clone(),
      confirm,
    },
  )
  .await;
  // Wait for hide to sync to Bea.
  let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
  loop {
    let _: Value = ask(
      &mut bea,
      SpaceOp::Sync {
        space: SPACE.into(),
      },
    )
    .await;
    let cur = open_with(&mut bea, 1).await;
    if !cur.messages.iter().any(|m| m.record == decision_msg) {
      break;
    }
    assert!(
      tokio::time::Instant::now() < deadline,
      "hide never synced to Bea"
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
  }

  let said = two.stitch(&["chat", "--global", "Check restart timer decision again"]);
  assert!(said.contains("Nothing left"), "{said}");
  let bea_after = seen_b.lock().unwrap().last().unwrap()["messages"].to_string();
  assert!(
    !bea_after.contains("We decided to let the wave own the restart timer"),
    "withdrawn message must vanish from SpaceMemory synchronously: {bea_after}"
  );
}

/// `serve_model` whose answers are given once they are known.
#[allow(clippy::type_complexity)]
async fn serve_model_later() -> (
  String,
  Arc<Mutex<Vec<Value>>>,
  tokio::sync::oneshot::Sender<Vec<String>>,
) {
  let (tx, rx) = tokio::sync::oneshot::channel::<Vec<String>>();
  let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
  let base = format!("http://{}", listener.local_addr().unwrap());
  let seen = Arc::new(Mutex::new(Vec::new()));
  let log = seen.clone();
  tokio::spawn(async move {
    let responses = rx.await.unwrap();
    serve(listener, responses, log).await;
  });
  (base, seen, tx)
}

/// Long enough for what is not to happen to have happened: several looks at
/// the open threads, and a sync.
const A_WHILE: Duration = Duration::from_secs(4);

async fn say(c: &mut Client, thread: &str, text: &str) -> OpenMessage {
  ask(
    c,
    SpaceOp::Say {
      space: SPACE.into(),
      thread: thread.into(),
      text: text.into(),
    },
  )
  .await
}

async fn refused(c: &mut Client, op: SpaceOp) -> String {
  match c.request(&Request::Space { op }).await {
    Ok(Reply::Error(e)) => e,
    Err(e) => e.to_string(),
    other => panic!("not refused: {other:?}"),
  }
}

async fn open(c: &mut Client, thread: &str, answer: bool) -> OpenThread {
  ask(
    c,
    SpaceOp::Open {
      space: SPACE.into(),
      thread: thread.into(),
      history: false,
      answer,
    },
  )
  .await
}

async fn sharing(c: &mut Client) -> Option<Sharing> {
  let l: Vec<OpenThread> = ask(
    c,
    SpaceOp::Threads {
      space: SPACE.into(),
    },
  )
  .await;
  assert_eq!(l.len(), 1, "{l:?}");
  l[0].sharing.clone()
}

/// Who said what, as a member reads it: the name, whether an agent did,
/// the text.
fn read_as(r: &OpenRead) -> Vec<(&str, bool, &str)> {
  r.messages
    .iter()
    .map(|m| (m.by.name.as_str(), m.model.is_some(), m.text.as_str()))
    .collect()
}

/// On one machine with no discovery, a node started again is found by its
/// new address: ada's, given to bea's node, which starts again with it.
async fn reunite(ada: &mut Client, two: &World) -> Client {
  let t: Invited = ask(
    ada,
    SpaceOp::Invite {
      space: SPACE.into(),
      machine: false,
    },
  )
  .await;
  let ticket: SpaceInvite = t.ticket.parse().unwrap();
  two.stop().await;
  std::fs::write(
    two.space().join("local/hints.json"),
    serde_json::to_vec(&ticket.endpoints).unwrap(),
  )
  .unwrap();
  two.start().await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_teammate_writes_in_an_open_thread_and_starts_nothing() {
  if stitch_node::sandbox::confined_here() {
    return;
  }
  let (model_a, seen_a) = serve_model(vec![
    answer("The timer is owned by the enemy."),
    answer("Bea is right: pool them."),
    answer("Closed now."),
  ])
  .await;
  let (model_b, seen_b) = serve_model(vec![]).await;
  let (one, two) = (World::new("say1", model_a), World::new("say2", model_b));
  let mut ada = Client::connect(&one.data).await.unwrap();
  let mut bea = Client::connect(&two.data).await.unwrap();
  together(&mut ada, &mut bea).await;
  let calls = || seen_a.lock().unwrap().len();

  one.stitch(&["chat", "--global", "Why does the restart crash?"]);
  let thread = one.thread();
  let opened = open(&mut ada, &thread, false).await;
  let on = Sharing {
    open: true,
    answers: false,
    held: None,
    unshared: None,
    recalled: false,
  };
  assert_eq!(opened.sharing, Some(on.clone()));
  let r = open_with(&mut bea, 0).await;
  assert_eq!(r.thread.sharing, None, "another's is not the reader's");

  // Bea, by the command: her home is not named.
  let home = two.dir.join("home");
  let said = two.stitch(&[
    "space",
    "say",
    SPACE,
    &opened.record[..12],
    &format!("Pool the enemies, see {}/pool.rs", home.display()),
  ]);
  assert!(said.contains("said, as bea"), "{said}");
  one.hears(&thread, "Pool the enemies, see ~/pool.rs").await;
  let shown = one.stitch(&["thread", &thread]);
  assert!(shown.contains("bea (teammate)"), "{shown}");
  // Nobody's agent ran for it.
  tokio::time::sleep(A_WHILE).await;
  assert_eq!(calls(), 1);
  assert_eq!(sharing(&mut ada).await, Some(on));

  // Ada's next message is answered with hers in view, said to be hers.
  let said = one.stitch(&["chat", "-t", &thread, "What do you think?"]);
  assert!(said.contains("pool them"), "{said}");
  assert_eq!(calls(), 2);
  let told = seen_a.lock().unwrap()[1]["messages"].to_string();
  assert!(told.contains("Pool the enemies"), "{told}");
  assert!(told.contains("bea, a teammate, wrote this"), "{told}");
  assert!(told.contains("bea is not your user"), "{told}");

  // Both read the same, hers once and under her name alone.
  let r = open_with(&mut bea, 3).await;
  let want = vec![
    ("bea", false, "Pool the enemies, see ~/pool.rs"),
    ("ada", false, "What do you think?"),
    ("ada", true, "Bea is right: pool them."),
  ];
  assert_eq!(read_as(&r), want);
  assert_eq!(read_as(&open_with(&mut ada, 3).await), want);
  // Ada's says it came after hers, whatever their clocks say.
  let hers: RecordHash = parse(&r.messages[0].record);
  let mine: RecordHash = parse(&r.messages[1].record);
  one.stop().await;
  {
    let store = Store::open(&one.space().join("store"), Caps::default()).unwrap();
    assert_eq!(store.record(&mine).unwrap().unwrap().0.after, vec![hers]);
  }
  let mut ada = one.start().await;
  // Known to be open from the node's first moment.
  let again = SpaceOp::Open {
    space: SPACE.into(),
    thread: thread.clone(),
    history: false,
    answer: false,
  };
  let e = refused(&mut ada, again).await;
  assert!(e.contains("open to a space already"), "{e}");
  let mut bea = reunite(&mut ada, &two).await;

  // Refused: her own thread, what is no conversation, nothing said.
  let own = |thread: &str, text: &str| SpaceOp::Say {
    space: SPACE.into(),
    thread: thread.into(),
    text: text.into(),
  };
  let e = refused(&mut ada, own(&opened.record, "to myself")).await;
  assert!(e.contains("write in the thread itself"), "{e}");
  let e = refused(&mut bea, own(&r.messages[1].record, "to a message")).await;
  assert!(e.contains("not a conversation"), "{e}");
  let e = refused(&mut bea, own(&opened.record, "  ")).await;
  assert!(e.contains("empty"), "{e}");

  // Closed: what she writes stays in the space.
  let closed = one.stitch(&["space", "close", &thread]);
  assert!(closed.contains("closed"), "{closed}");
  let s = sharing(&mut ada).await.unwrap();
  assert!(!s.open, "{s:?}");
  say(&mut bea, &opened.record, "Said to a closed door").await;
  let r = open_with(&mut ada, 4).await;
  assert_eq!(r.messages[3].text, "Said to a closed door");
  tokio::time::sleep(A_WHILE).await;
  assert_eq!(one.told(&thread, "closed door"), 0);
  let said = one.stitch(&["chat", "-t", &thread, "Alone again"]);
  assert!(said.contains("Closed now"), "{said}");
  let told = seen_a.lock().unwrap()[2]["messages"].to_string();
  assert!(!told.contains("closed door"), "{told}");

  // Opened again, with answers: what was written meanwhile is no turn.
  let o = open(&mut ada, &thread, true).await;
  assert_eq!(o.record, opened.record);
  assert!(o.sharing.is_some_and(|s| s.open && s.answers));
  tokio::time::sleep(A_WHILE).await;
  assert_eq!(one.told(&thread, "closed door"), 0);
  assert_eq!(calls(), 3);
  assert!(seen_b.lock().unwrap().is_empty());
}

fn parse(record: &str) -> RecordHash {
  RecordHash(std::array::from_fn(|i| {
    u8::from_str_radix(&record[2 * i..2 * i + 2], 16).unwrap()
  }))
}

/// Writes in a conversation as `world`'s agent, its node stopped: no
/// operation does, and another build's might.
fn say_as_agent(world: &World, thread: &str, text: &str) {
  let local = world.space().join("local");
  let key = |f: &str| SecretBundle::load_or_create(&local.join(f)).unwrap();
  let log = LogId(serde_json::from_slice(&std::fs::read(local.join("log")).unwrap()).unwrap());
  let mut store = Store::open_with(
    &world.space().join("store"),
    Caps::default(),
    Local::default(),
  )
  .unwrap();
  let me = MemberId::derive(&store.space(), key("member.key").public());
  let mut post = Post::text(text);
  post.replies_to = Some(parse(thread));
  post.used = vec!["some-model".into()];
  post.claimed_at = Some(jiff::Timestamp::now().as_second());
  let payload = Payload {
    salt: [9; 32],
    bytes: post.encode(),
  };
  store.write(me, log, kind::MESSAGE, &payload, &[]).unwrap();
  store.seal(me, log, &key("device.key")).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_teammates_message_is_answered_once_where_the_owner_lets_it() {
  if stitch_node::sandbox::confined_here() {
    return;
  }
  let (model_a, seen_a) = serve_model(vec![
    answer("Ready."),
    answer("The wave owns it, Bea."),
    answer("Never asked for."),
    answer("Never asked for."),
  ])
  .await;
  let (model_b, seen_b) = serve_model(vec![]).await;
  let (one, two) = (World::new("ans1", model_a), World::new("ans2", model_b));
  let mut ada = Client::connect(&one.data).await.unwrap();
  let mut bea = Client::connect(&two.data).await.unwrap();
  together(&mut ada, &mut bea).await;
  let calls = || seen_a.lock().unwrap().len();

  one.stitch(&["chat", "--global", "Let us look at the restart."]);
  let thread = one.thread();
  let said = one.stitch(&["space", "open", SPACE, &thread, "--answer"]);
  assert!(said.contains("12 an hour at most"), "{said}");
  let record = open_with(&mut bea, 0).await.thread.record;

  // Bea asks; ada, who types nothing, has her agent answer.
  say(&mut bea, &record, "Who owns the timer?").await;
  let r = open_with(&mut bea, 2).await;
  let want = vec![
    ("bea", false, "Who owns the timer?"),
    ("ada", true, "The wave owns it, Bea."),
  ];
  assert_eq!(read_as(&r), want);
  let told = seen_a.lock().unwrap()[1]["messages"].to_string();
  assert!(told.contains("bea, a teammate, wrote this"), "{told}");
  assert!(
    told.contains("Your user lets you answer teammates here"),
    "{told}"
  );
  // One question, one turn; and nothing of the node's own goes out.
  tokio::time::sleep(A_WHILE).await;
  assert_eq!(calls(), 2);
  assert_eq!(read_as(&open_with(&mut bea, 2).await), want);

  // Once, across a restart; and across one that lost the list of what was
  // delivered after it was written into the thread.
  one.stop().await;
  let _ = one.start().await;
  tokio::time::sleep(A_WHILE).await;
  assert_eq!(one.told(&thread, "Who owns the timer?"), 1);
  assert_eq!(calls(), 2);
  one.stop().await;
  std::fs::remove_file(one.space().join("local/heard.json")).unwrap();
  let mut ada = one.start().await;
  tokio::time::sleep(A_WHILE).await;
  assert_eq!(one.told(&thread, "Who owns the timer?"), 1);
  assert_eq!(calls(), 2);

  // Said by an agent: shown as its, and starts nothing.
  two.stop().await;
  say_as_agent(&two, &record, "I think so too");
  let _ = two.start().await;
  let mut bea = reunite(&mut ada, &two).await;
  one.hears(&thread, "I think so too").await;
  let shown = one.stitch(&["thread", &thread]);
  assert!(shown.contains("bea's agent (some-model)"), "{shown}");
  tokio::time::sleep(A_WHILE).await;
  assert_eq!(calls(), 2);

  // Turned off, a person's starts nothing either.
  let said = one.stitch(&["space", "answer", &thread, "off"]);
  assert!(said.contains("waits for your next message"), "{said}");
  say(&mut bea, &record, "Are you there?").await;
  one.hears(&thread, "Are you there?").await;
  tokio::time::sleep(A_WHILE).await;
  assert_eq!(calls(), 2);
  assert!(!sharing(&mut ada).await.unwrap().answers);

  // The most turns an hour, used up: it is delivered, and it is said why
  // nobody answers.
  one.stop().await;
  let heard = one.space().join("local/heard.json");
  let mut list: Value = serde_json::from_slice(&std::fs::read(&heard).unwrap()).unwrap();
  let now = jiff::Timestamp::now().as_second();
  list[&record]["turns"] = json!(vec![now; 12]);
  std::fs::write(&heard, list.to_string()).unwrap();
  let mut ada = one.start().await;
  let mut bea = reunite(&mut ada, &two).await;
  one.stitch(&["space", "answer", &thread, "on"]);
  say(&mut bea, &record, "Hello again?").await;
  one.hears(&thread, "Hello again?").await;
  tokio::time::sleep(A_WHILE).await;
  assert_eq!(calls(), 2);
  let said = one.stitch(&["space", "threads", SPACE]);
  assert!(said.contains("answered them 12 times"), "{said}");

  // What bea wrote is hers alone in the space, and each once.
  let r = open_with(&mut ada, 5).await;
  let by_ada: Vec<_> = read_as(&r).into_iter().filter(|m| m.0 == "ada").collect();
  assert_eq!(by_ada, [("ada", true, "The wave owns it, Bea.")]);
  assert_eq!(r.messages.len(), 5, "{r:?}");
  assert!(seen_b.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_question_whose_turn_a_crash_took_is_answered_after_it() {
  if stitch_node::sandbox::confined_here() {
    return;
  }
  let (model_a, seen_a) = serve_model(vec![answer("Ready."), answer("Here, late.")]).await;
  let (model_b, _) = serve_model(vec![]).await;
  let (one, two) = (World::new("late1", model_a), World::new("late2", model_b));
  let mut ada = Client::connect(&one.data).await.unwrap();
  let mut bea = Client::connect(&two.data).await.unwrap();
  together(&mut ada, &mut bea).await;
  one.stitch(&["chat", "--global", "Let us look at the restart."]);
  let thread = one.thread();
  let record = open(&mut ada, &thread, false).await.record;
  open_with(&mut bea, 0).await;
  say(&mut bea, &record, "Anyone?").await;
  one.hears(&thread, "Anyone?").await;

  // As a node killed after it wrote the message into the thread, before it
  // listed it and started its turn: the list is gone, the thread answers.
  one.stop().await;
  assert!(!cut_off(&one, &thread), "nothing to resume");
  std::fs::remove_file(one.space().join("local/heard.json")).unwrap();
  let path = one.space().join("local/open.json");
  let mut list: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
  list[0]["answer"] = json!(true);
  std::fs::write(&path, list.to_string()).unwrap();
  let mut ada = one.start().await;
  let r = open_with(&mut ada, 2).await;
  assert_eq!(
    read_as(&r),
    [("bea", false, "Anyone?"), ("ada", true, "Here, late.")]
  );
  assert_eq!(one.told(&thread, "Anyone?"), 1);
  assert_eq!(seen_a.lock().unwrap().len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_space_kept_by_an_earlier_build_still_opens() {
  if stitch_node::sandbox::confined_here() {
    return;
  }
  let (model, _) = serve_model(vec![answer("Ready.")]).await;
  let one = World::new("old", model);
  let mut ada = Client::connect(&one.data).await.unwrap();
  let _: Value = ask(
    &mut ada,
    SpaceOp::Create {
      name: SPACE.into(),
      as_name: "ada".into(),
    },
  )
  .await;
  one.stitch(&["chat", "--global", "Hello"]);
  open(&mut ada, &one.thread(), false).await;
  let store = one.space().join("store");
  let secret = one.data.join("identity/spaces-store.secret");
  let index = one
    .data
    .join("spaces-index")
    .join(one.space().file_name().unwrap());
  assert!(index.join("index.sqlite").is_file());
  assert!(!store.join("index.sqlite").exists());
  #[cfg(unix)]
  {
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(&secret).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
  }

  // As it was: the index in the store's directory, no secret.
  one.stop().await;
  std::fs::remove_file(&secret).unwrap();
  std::fs::remove_dir_all(one.data.join("spaces-index")).unwrap();
  drop(Store::open(&store, Caps::default()).unwrap());
  assert!(store.join("index.sqlite").is_file());
  let mut ada = one.start().await;
  assert_eq!(sharing(&mut ada).await.map(|s| s.open), Some(true));
  assert!(secret.is_file() && index.join("index.sqlite").is_file());
  assert!(!store.join("index.sqlite").exists());
}

/// Whether a thread reads as one whose last turn never ended.
fn cut_off(world: &World, thread: &str) -> bool {
  let home = RecordRoot::open(&world.data.join("home")).unwrap();
  let index = Mutex::new(Index::open(&world.data.join("index.sqlite")).unwrap());
  index.lock().unwrap().refresh(&home).unwrap();
  let blobs = BlobStore::open(&world.data.join("blobs")).unwrap();
  let ctx = ChatContext {
    node: &"say".parse().unwrap(),
    root: &home,
    index: &index,
    blobs: &blobs,
  };
  stitch_node::chat::unfinished(&ctx, &thread.parse().unwrap())
    .unwrap()
    .is_some()
}

#[tokio::test(flavor = "multi_thread")]
async fn what_comes_while_the_agent_answers_is_answered_after() {
  if stitch_node::sandbox::confined_here() {
    return;
  }
  let (model_a, seen_a) = serve_model(vec![
    answer("Ready."),
    shell("sleep 6"),
    answer("To the first."),
    answer("To the second and the third."),
  ])
  .await;
  let (model_b, _) = serve_model(vec![]).await;
  let (one, two) = (World::new("busy1", model_a), World::new("busy2", model_b));
  let mut ada = Client::connect(&one.data).await.unwrap();
  let mut bea = Client::connect(&two.data).await.unwrap();
  together(&mut ada, &mut bea).await;
  one.stitch(&["chat", "--global", "Let us look at the restart."]);
  let thread = one.thread();
  let record = open(&mut ada, &thread, true).await.record;
  open_with(&mut bea, 0).await;

  say(&mut bea, &record, "The first").await;
  let start = Instant::now();
  while seen_a.lock().unwrap().len() < 2 {
    assert!(start.elapsed() < Duration::from_secs(20));
    tokio::time::sleep(Duration::from_millis(100)).await;
  }
  say(&mut bea, &record, "The second").await;
  say(&mut bea, &record, "The third").await;
  let r = open_with(&mut bea, 5).await;
  let texts: Vec<&str> = r.messages.iter().map(|m| m.text.as_str()).collect();
  assert_eq!(
    texts,
    [
      "The first",
      "The second",
      "The third",
      "To the first.",
      "To the second and the third."
    ]
  );
  tokio::time::sleep(A_WHILE).await;
  let seen = seen_a.lock().unwrap();
  assert_eq!(seen.len(), 4);
  assert!(!seen[2]["messages"].to_string().contains("The second"));
  assert!(seen[3]["messages"].to_string().contains("The third"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_teammate_writes_in_an_open_room() {
  if stitch_node::sandbox::confined_here() {
    return;
  }
  let (model_a, seen_a) =
    serve_model(vec![answer("The room is ready."), answer("Hello, Bea.")]).await;
  let (model_b, _) = serve_model(vec![]).await;
  let (one, two) = (World::new("room1", model_a), World::new("room2", model_b));
  let mut ada = Client::connect(&one.data).await.unwrap();
  let mut bea = Client::connect(&two.data).await.unwrap();
  together(&mut ada, &mut bea).await;
  let made = one.stitch(&[
    "room",
    "new",
    "anthropic/claude-opus-5-5",
    "--title",
    "Bugs",
    "--no-tools",
  ]);
  let room = made
    .split(|c: char| c.is_whitespace() || c == ':')
    .find(|w| w.contains("Z-room1-"))
    .unwrap_or_else(|| panic!("{made}"))
    .to_owned();
  let said = one.stitch(&["chat", "-t", &room, "Ready?"]);
  assert!(said.contains("The room is ready"), "{said}");
  let record = open(&mut ada, &room, true).await.record;
  open_with(&mut bea, 0).await;
  say(&mut bea, &record, "Hello, room").await;
  let r = open_with(&mut bea, 2).await;
  assert_eq!(
    read_as(&r),
    [("bea", false, "Hello, room"), ("ada", true, "Hello, Bea.")]
  );
  let told = seen_a.lock().unwrap()[1]["messages"].to_string();
  assert!(told.contains("[bea, a teammate]: "), "{told}");
  tokio::time::sleep(A_WHILE).await;
  assert_eq!(seen_a.lock().unwrap().len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn leaving_a_space_closes_the_threads_open_to_it() {
  if stitch_node::sandbox::confined_here() {
    return;
  }
  let (model_a, _) = serve_model(vec![]).await;
  let (model_b, seen_b) =
    serve_model(vec![answer("Said to all."), answer("Said to nobody.")]).await;
  let (one, two) = (World::new("bye1", model_a), World::new("bye2", model_b));
  let mut ada = Client::connect(&one.data).await.unwrap();
  let mut bea = Client::connect(&two.data).await.unwrap();
  together(&mut ada, &mut bea).await;
  two.stitch(&["chat", "--global", "Hello, team"]);
  let thread = two.thread();
  let _: OpenThread = ask(
    &mut bea,
    SpaceOp::Open {
      space: SPACE.into(),
      thread: thread.clone(),
      history: true,
      answer: true,
    },
  )
  .await;
  let record = open_with(&mut ada, 2).await.thread.record;
  let p: ChangePreview = ask(
    &mut bea,
    SpaceOp::Change {
      space: SPACE.into(),
      change: SpaceChange::Leave,
    },
  )
  .await;
  let done: Changed = ask(
    &mut bea,
    SpaceOp::Make {
      space: SPACE.into(),
      change: SpaceChange::Leave,
      confirm: p.confirm,
    },
  )
  .await;
  assert!(done.gone, "{done:?}");

  // The thread is hers as before, and only hers; ada still reads what was
  // given, and what she writes there starts nothing.
  say(&mut ada, &record, "Still there?").await;
  let said = two.stitch(&["chat", "-t", &thread, "On my own"]);
  assert!(said.contains("Said to nobody"), "{said}");
  tokio::time::sleep(A_WHILE).await;
  let r = open_with(&mut ada, 3).await;
  assert_eq!(r.messages.len(), 3, "{r:?}");
  assert!(r.messages.iter().all(|m| !m.text.contains("nobody")));
  assert_eq!(two.told(&thread, "Still there?"), 0);
  assert_eq!(seen_b.lock().unwrap().len(), 2);
}

/// What the user said on another day, in a thread of its own.
const FACT: &str = "The locker combination is zirconium 4711";

/// The conversation of a space as its owner's terminal lists it.
async fn listed(world: &World, text: &str) {
  let start = Instant::now();
  loop {
    let l = world.stitch(&["space", "threads", SPACE]);
    if l.contains(text) {
      return;
    }
    assert!(
      start.elapsed() < Duration::from_secs(30),
      "not said: {text}\n{l}"
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
  }
}

/// A turn of `world`'s as an older build writes it: nothing says that it was
/// in the open. Its node is stopped.
fn turn_of_an_older_build(world: &World, thread: &str, question: &str, reply: &str) {
  use stitch_records::{Event, Msg, Part, Role};
  let config = Config::load(&world.data).unwrap();
  let node = config.node.unwrap().parse().unwrap();
  let home = RecordRoot::open(&world.data.join("home")).unwrap();
  let mut index = Index::open(&world.data.join("index.sqlite")).unwrap();
  index.refresh(&home).unwrap();
  let thread = thread.parse().unwrap();
  let segments = index.thread_segments(&thread).unwrap();
  let n: usize = segments
    .iter()
    .map(|(id, _, _)| {
      let item = stitch_store::ItemPath::Segment {
        thread: thread.clone(),
        segment: id.clone(),
      };
      let text = String::from_utf8(home.read(&item).unwrap()).unwrap();
      let s = stitch_records::Segment::parse(&text).unwrap();
      let msgs = s.events.iter().filter(|e| matches!(e, Event::Msg(_)));
      msgs.count()
    })
    .sum();
  let msg = |n: usize, role, from: Option<&str>, text: &str| {
    Event::Msg(Msg {
      id: format!("m{n}"),
      at: jiff::Timestamp::now(),
      role,
      from: from.map(str::to_owned),
      model: from.is_none().then(|| "claude-opus-5-5".into()),
      parts: vec![Part::Text { text: text.into() }],
      native: None,
    })
  };
  let prev = segments.last().map(|(id, _, _)| id.clone());
  let events = vec![
    msg(n + 1, Role::User, Some("user@old"), question),
    msg(n + 2, Role::Assistant, None, reply),
  ];
  home.append_step(&node, &thread, prev, events).unwrap();
  home.seal(&thread).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn an_open_thread_goes_on_on_another_node_of_its_users_without_their_memory() {
  if stitch_node::sandbox::confined_here() {
    return;
  }
  let (model_a, _) = serve_model(vec![answer("Ready."), answer("Here again.")]).await;
  let (model_c, seen_c) = serve_model(vec![
    answer("Noted."),
    call("recall", json!({"query": "locker combination"})),
    answer("It is the one you said."),
    call("recall", json!({"query": "locker combination"})),
    answer("I have no memory of it here."),
    answer("Going on."),
  ])
  .await;
  let (model_b, _) = serve_model(vec![]).await;
  let (desk, two) = (World::new("desk", model_a), World::new("mate", model_b));
  let mut ada = Client::connect(&desk.data).await.unwrap();
  let mut bea = Client::connect(&two.data).await.unwrap();
  together(&mut ada, &mut bea).await;
  desk.stitch(&["chat", "--global", "Let us look at the lockers."]);
  let thread = desk.thread();
  open(&mut ada, &thread, false).await;

  // Ada's laptop, in no space: what she said there is hers, and recalled in
  // a thread of her own.
  let laptop = World::paired("laptop", model_c, &desk);
  laptop.stitch(&["chat", "--global", FACT]);
  let said = laptop.stitch(&["chat", "--global", "What is the locker combination?"]);
  assert!(said.contains("the one you said"), "{said}");
  let last = || seen_c.lock().unwrap().last().unwrap().to_string();
  assert!(last().contains("4711"), "recall finds it: {}", last());

  // The open thread goes on there: nothing of it is drawn on, and what is
  // said is shared by the node that opened it.
  laptop.stitch(&["sync"]);
  let said = laptop.stitch(&["chat", "-t", &thread, "What is the locker combination?"]);
  assert!(said.contains("no memory of it here"), "{said}");
  assert!(last().contains("not on this node"), "{}", last());
  for body in &seen_c.lock().unwrap()[3..] {
    assert!(!body.to_string().contains("4711"), "{body}");
  }
  laptop.stitch(&["sync"]);
  let r = open_with(&mut bea, 2).await;
  let want = vec![
    ("ada", false, "What is the locker combination?"),
    ("ada", true, "I have no memory of it here."),
  ];
  assert_eq!(read_as(&r), want);

  // A turn there by an older build, which knows nothing of it: not shared,
  // and she is told once.
  laptop.stop().await;
  turn_of_an_older_build(&laptop, &thread, "And now?", "It is zirconium 4711.");
  let _ = laptop.start().await;
  laptop.stitch(&["sync"]);
  listed(&desk, "a turn on laptop was not shared").await;
  let told = desk.stitch(&["space", "threads", SPACE]);
  assert!(told.contains("its Stitch is older"), "{told}");
  tokio::time::sleep(A_WHILE).await;
  assert_eq!(read_as(&open_with(&mut bea, 2).await), want);
  let log = std::fs::read_to_string(desk.data.join("node.log")).unwrap_or_default();
  assert_eq!(log.matches("was not shared").count(), 1, "{log}");

  // The next one is, from either node, and nothing waits any more.
  let said = laptop.stitch(&["chat", "-t", &thread, "Go on."]);
  assert!(said.contains("Going on"), "{said}");
  laptop.stitch(&["sync"]);
  open_with(&mut bea, 4).await;
  assert_eq!(sharing(&mut ada).await.unwrap().unshared, None);
  let said = desk.stitch(&["chat", "-t", &thread, "And here?"]);
  assert!(said.contains("Here again"), "{said}");
  let r = open_with(&mut bea, 6).await;
  assert!(r.messages.iter().all(|m| !m.text.contains("4711")), "{r:?}");

  // Closed from the laptop: the node that gives it hears.
  let closed = laptop.stitch(&["space", "close", &thread]);
  assert!(closed.contains("closed"), "{closed}");
  laptop.stitch(&["sync"]);
  let start = Instant::now();
  while sharing(&mut ada).await.unwrap().open {
    assert!(start.elapsed() < Duration::from_secs(20), "not closed");
    tokio::time::sleep(Duration::from_millis(200)).await;
  }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_begun_before_the_opening_is_not_shared() {
  if stitch_node::sandbox::confined_here() {
    return;
  }
  let (model_a, seen_a) = serve_model(vec![
    answer("Ready."),
    shell("sleep 5"),
    answer("Out of what I recalled."),
    answer("In the open."),
  ])
  .await;
  let (model_b, _) = serve_model(vec![]).await;
  let (one, two) = (World::new("mid1", model_a), World::new("mid2", model_b));
  let mut ada = Client::connect(&one.data).await.unwrap();
  let mut bea = Client::connect(&two.data).await.unwrap();
  together(&mut ada, &mut bea).await;
  one.stitch(&["chat", "--global", "Let us look at the restart."]);
  let thread = one.thread();
  std::thread::scope(|scope| {
    let turn = scope.spawn(|| one.stitch(&["chat", "-t", &thread, "What do you know?"]));
    tokio::task::block_in_place(|| {
      tokio::runtime::Handle::current().block_on(async {
        let start = Instant::now();
        while seen_a.lock().unwrap().len() < 2 {
          assert!(start.elapsed() < Duration::from_secs(20));
          tokio::time::sleep(Duration::from_millis(50)).await;
        }
        open(&mut ada, &thread, false).await;
      });
      let said = turn.join().unwrap();
      assert!(said.contains("what I recalled"), "{said}");
    });
  });
  listed(&one, "a turn here was not shared: it began before").await;
  tokio::time::sleep(A_WHILE).await;
  assert!(open_with(&mut bea, 0).await.messages.is_empty());

  let said = one.stitch(&["chat", "-t", &thread, "And now?"]);
  assert!(said.contains("In the open"), "{said}");
  assert_eq!(
    read_as(&open_with(&mut bea, 2).await),
    [("ada", false, "And now?"), ("ada", true, "In the open.")]
  );
  assert_eq!(sharing(&mut ada).await.unwrap().unshared, None);
}

#[tokio::test(flavor = "multi_thread")]
async fn one_who_hears_of_their_removal_has_their_threads_closed() {
  if stitch_node::sandbox::confined_here() {
    return;
  }
  let (model_a, _) = serve_model(vec![]).await;
  let (model_b, _) = serve_model(vec![answer("Ready.")]).await;
  let (one, two) = (World::new("out1", model_a), World::new("out2", model_b));
  let mut ada = Client::connect(&one.data).await.unwrap();
  let mut bea = Client::connect(&two.data).await.unwrap();
  together(&mut ada, &mut bea).await;
  two.stitch(&["chat", "--global", "Let us look at the restart."]);
  let thread = two.thread();
  open(&mut bea, &thread, false).await;
  let change = SpaceChange::Remove {
    member: "bea".into(),
  };
  let p: ChangePreview = ask(
    &mut ada,
    SpaceOp::Change {
      space: SPACE.into(),
      change: change.clone(),
    },
  )
  .await;
  let _: Changed = ask(
    &mut ada,
    SpaceOp::Make {
      space: SPACE.into(),
      change,
      confirm: p.confirm,
    },
  )
  .await;
  // Nobody tells who is removed: the statements put there by hand, as from
  // a member that had not heard.
  one.stop().await;
  two.stop().await;
  let from = one.space().join("store/statements");
  for f in std::fs::read_dir(from).unwrap() {
    let f = f.unwrap();
    let to = two.space().join("store/statements").join(f.file_name());
    if !to.exists() {
      std::fs::copy(f.path(), to).unwrap();
    }
  }
  let mut bea = two.start().await;
  let list = two.space().join("local/open.json");
  let start = Instant::now();
  loop {
    let l: Value = serde_json::from_slice(&std::fs::read(&list).unwrap()).unwrap();
    if l[0]["closed"] == json!(true) {
      break;
    }
    assert!(start.elapsed() < Duration::from_secs(20), "still open: {l}");
    tokio::time::sleep(Duration::from_millis(200)).await;
  }
  // Nor do her other nodes take it for open: nothing is left to close.
  let e = refused(&mut bea, SpaceOp::Close { thread }).await;
  assert!(e.contains("not open"), "{e}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_participant_of_an_open_room_recalls_none_of_its_users_memory() {
  if stitch_node::sandbox::confined_here() {
    return;
  }
  let recall = || call("recall", json!({"query": "locker combination"}));
  let (model_a, seen_a) = serve_model(vec![
    answer("Noted."),
    recall(),
    answer("It is the one you said."),
    answer("The room is ready."),
    recall(),
    answer("Nobody here knows it."),
  ])
  .await;
  let (model_b, _) = serve_model(vec![]).await;
  let (one, two) = (World::new("rec1", model_a), World::new("rec2", model_b));
  let mut ada = Client::connect(&one.data).await.unwrap();
  let mut bea = Client::connect(&two.data).await.unwrap();
  together(&mut ada, &mut bea).await;
  one.stitch(&["chat", "--global", FACT]);
  one.stitch(&["chat", "--global", "What is the locker combination?"]);
  let seen = |n: usize| seen_a.lock().unwrap()[n].to_string();
  assert!(seen(2).contains("4711"), "recall finds it: {}", seen(2));
  let made = one.stitch(&[
    "room",
    "new",
    "anthropic/claude-opus-5-5",
    "--title",
    "Bugs",
  ]);
  let room = made
    .split(|c: char| c.is_whitespace() || c == ':')
    .find(|w| w.contains("Z-rec1-"))
    .unwrap_or_else(|| panic!("{made}"))
    .to_owned();
  let said = one.stitch(&["chat", "-t", &room, "Ready?"]);
  assert!(said.contains("The room is ready"), "{said}");
  open(&mut ada, &room, false).await;
  let said = one.stitch(&["chat", "-t", &room, "What is the locker combination?"]);
  assert!(said.contains("Nobody here knows"), "{said}");
  assert_eq!(seen_a.lock().unwrap().len(), 6);
  assert!(seen(5).contains("tool_result"), "{}", seen(5));
  for n in 3..6 {
    assert!(!seen(n).contains("4711"), "{}", seen(n));
  }
  assert_eq!(
    read_as(&open_with(&mut bea, 2).await),
    [
      ("ada", false, "What is the locker combination?"),
      ("ada", true, "Nobody here knows it.")
    ]
  );
  assert!(!sharing(&mut ada).await.unwrap().recalled);
  // The chat it was recalled in says so when it is opened.
  let private = one
    .threads()
    .into_iter()
    .find(|t| one.told(t, "It is the one you said") > 0)
    .expect("the chat that recalled");
  let opened = open(&mut ada, &private, false).await;
  assert!(opened.sharing.unwrap().recalled);
}
