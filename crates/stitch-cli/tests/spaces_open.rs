//! Working in the open (docs/spaces.md): one member's thread is read by
//! another as it goes, and by the other's agent, with what tools printed
//! left out.

#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use stitch_node::api::{Reply, Request, SpaceOp};
use stitch_node::client::Client;
use stitch_node::config::{AppsSettings, Config, ProviderConfig, ThreadSettings};
use stitch_node::spaces::{Invited, JoinRequest, JoinState, Joining, OpenRead, OpenThread};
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
  fn new(name: &str, model: String) -> World {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
      .join(format!("stitch-spaces-open-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("home")).unwrap();
    let w = World {
      data: dir.join("data"),
      dir,
    };
    let setup = w.stitch(&["setup", "--name", name, "--local"]);
    assert!(setup.contains(&format!("node {name}")), "{setup}");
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

  /// The one thread there is here.
  fn thread(&self) -> String {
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
    assert_eq!(ids.len(), 1, "{ids:?}");
    ids.remove(0)
  }
}

impl Drop for World {
  fn drop(&mut self) {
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
