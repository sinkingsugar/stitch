//! Spaces on a real node process (docs/spaces.md): a space of one made,
//! a post frozen, previewed, confirmed and published once, searched and
//! read; a stale approval refused; every operation refused to a thread's
//! own commands.

#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use stitch_node::api::{Reply, Request, SecretOp, SpaceOp};
use stitch_node::client::Client;
use stitch_node::config::{Config, ProviderConfig, ThreadSettings};
use stitch_node::spaces::{Hit, Preview, Published, Record, SpaceInfo};
use stitch_space::{Caps, SecretBundle, Signer, Store};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// A mock model answering each request with the next response; the bodies
/// it was sent, recorded.
async fn serve_model(responses: Vec<String>) -> (String, Arc<Mutex<Vec<Value>>>) {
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

struct World {
  dir: PathBuf,
  data: PathBuf,
  path: String,
}

impl World {
  fn stitch(&self, args: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_stitch"))
      .arg("--data")
      .arg(&self.data)
      .args(args)
      .env("PATH", &self.path)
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

  /// Stops the node, and starts one again.
  async fn restart(&self, between: impl FnOnce()) -> Client {
    let _ = self.stitch(&["node", "stop"]);
    let start = Instant::now();
    while Client::connect(&self.data).await.is_ok() {
      assert!(
        start.elapsed() < Duration::from_secs(30),
        "node not stopped"
      );
      tokio::time::sleep(Duration::from_millis(100)).await;
    }
    between();
    let _ = self.stitch(&["jobs"]);
    Client::connect(&self.data).await.unwrap()
  }
}

impl Drop for World {
  fn drop(&mut self) {
    let _ = self.stitch(&["node", "stop"]);
    let _ = std::fs::remove_dir_all(&self.dir);
  }
}

async fn ask<T: DeserializeOwned>(c: &mut Client, op: SpaceOp) -> Result<T, String> {
  match c.request(&Request::Space { op }).await {
    Ok(Reply::Lines(l)) => Ok(serde_json::from_str(&l[0]).unwrap()),
    Ok(other) => panic!("{other:?}"),
    Err(e) => Err(e.to_string()),
  }
}

async fn draft(c: &mut Client, text: &str, reply_to: Option<&str>) -> Preview {
  ask(
    c,
    SpaceOp::Draft {
      space: "Night race".into(),
      text: text.into(),
      title: None,
      reply_to: reply_to.map(str::to_owned),
      attempt: false,
      commit: None,
    },
  )
  .await
  .unwrap()
}

async fn publish(c: &mut Client, draft: &str, confirm: &str) -> Result<Published, String> {
  ask(
    c,
    SpaceOp::Publish {
      draft: draft.into(),
      confirm: confirm.into(),
    },
  )
  .await
}

async fn search(c: &mut Client, query: &str) -> Vec<Hit> {
  ask(
    c,
    SpaceOp::Search {
      space: "Night race".into(),
      query: query.into(),
      limit: 10,
    },
  )
  .await
  .unwrap()
}

/// Admits a second member, as the founder's key: what a join will do.
fn admit_someone(space: &Path) {
  let key = SecretBundle::load_or_create(&space.join("local/member.key")).unwrap();
  let mut store = Store::open(&space.join("store"), Caps::default()).unwrap();
  let signer = Signer::new(store.space(), &key, 0);
  let head = *store.view().roster.heads.iter().next().unwrap();
  let friend = SecretBundle::generate();
  let mut admission = signer.admission(head, friend.public(), "bea", 1, false);
  admission.solo_pins = store.view().pins(&signer.member);
  let signed = signer.sign(&admission);
  assert_eq!(store.ingest_statements(&[signed]).unwrap().kept, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_post_is_reviewed_published_once_and_found_and_agents_are_refused() {
  let (model, seen) = serve_model(vec![
    shell(
      "stitch space ls; stitch space create Sneak --as bot; \
       stitch space search 'Night race' timer; echo rc=$?",
    ),
    answer("Refused."),
  ])
  .await;
  let dir =
    Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("stitch-spaces-{}", std::process::id()));
  let _ = std::fs::remove_dir_all(&dir);
  std::fs::create_dir_all(dir.join("home")).unwrap();
  let bin = Path::new(env!("CARGO_BIN_EXE_stitch"))
    .parent()
    .unwrap()
    .to_owned();
  let w = World {
    data: dir.join("data"),
    path: format!(
      "{}:{}",
      bin.display(),
      std::env::var("PATH").unwrap_or_default()
    ),
    dir,
  };
  let setup = w.stitch(&["setup", "--name", "mbp", "--local"]);
  assert!(setup.contains("node mbp"), "{setup}");
  let mut config = Config::load(&w.data).unwrap();
  config.apps = Some(stitch_node::config::AppsSettings {
    port: Some(0),
    ..Default::default()
  });
  config.threads = Some(ThreadSettings {
    titles: Some(false),
    ..Default::default()
  });
  // Yolo too: the refusal is the node's, not an approval's.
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
  if stitch_node::sandbox::confined_here() {
    // This test's process is the "user", and the node would refuse it as
    // a thread's command: CI, not sandboxed, runs this.
    return;
  }
  let mut c = Client::connect(&w.data).await.unwrap();

  let space: SpaceInfo = ask(
    &mut c,
    SpaceOp::Create {
      name: "Night race".into(),
      as_name: "ada".into(),
    },
  )
  .await
  .unwrap();
  assert_eq!(space.members.len(), 1);
  assert_eq!(space.you.name, "ada");
  let space_dir = w.data.join("spaces").join(&space.id);

  // A draft publishes nothing, and says what the scan finds.
  let first = draft(
    &mut c,
    "Don't pool enemies: the restart timer is stale. See /home/alice/race.",
    None,
  )
  .await;
  assert!(
    first.findings.iter().any(|f| f.kind == "home path"),
    "{:?}",
    first.findings
  );
  assert_eq!(first.destination, "Night race");
  assert!(search(&mut c, "restart").await.is_empty());

  // Another draft's approval publishes nothing.
  let second = draft(&mut c, "Something else entirely", None).await;
  let e = publish(&mut c, &first.draft, &second.confirm)
    .await
    .unwrap_err();
  assert!(e.contains("preview it again"), "{e}");
  assert!(search(&mut c, "restart").await.is_empty());

  // The CLI asks a person at a terminal: a pipe publishes nothing.
  let said = w.stitch(&["space", "publish", &first.draft]);
  assert!(said.contains("asks a person"), "{said}");
  assert!(search(&mut c, "restart").await.is_empty());

  // Someone is admitted: the approval of before is stale.
  let mut c = w.restart(|| admit_someone(&space_dir)).await;
  let e = publish(&mut c, &first.draft, &first.confirm)
    .await
    .unwrap_err();
  assert!(e.contains("preview it again"), "{e}");
  let again: Preview = ask(
    &mut c,
    SpaceOp::Preview {
      draft: first.draft.clone(),
    },
  )
  .await
  .unwrap();
  assert_eq!(again.roster.len(), 2);
  assert_eq!(again.text, first.text);
  assert_ne!(again.confirm, first.confirm);

  // Published once, however often asked.
  let done = publish(&mut c, &first.draft, &again.confirm).await.unwrap();
  assert!(!done.already);
  let retry = publish(&mut c, &first.draft, &again.confirm).await.unwrap();
  assert!(retry.already);
  assert_eq!(retry.record, done.record);
  // Even with the draft never marked (a crash after the append), after a
  // restart.
  let draft_file = space_dir.join("local/drafts").join(&first.draft);
  let mut c = w
    .restart(|| {
      let mut d: Value = serde_json::from_slice(&std::fs::read(&draft_file).unwrap()).unwrap();
      d["published"] = Value::Null;
      std::fs::write(&draft_file, d.to_string()).unwrap();
    })
    .await;
  let retry = publish(&mut c, &first.draft, &again.confirm).await.unwrap();
  assert!(retry.already);
  assert_eq!(retry.record, done.record);
  let hits = search(&mut c, "restart timer").await;
  assert_eq!(hits.len(), 1, "{hits:?}");
  assert_eq!(hits[0].record, done.record);

  // A reply, and reading by the start of an ID.
  let reply = draft(
    &mut c,
    "Cancel the timer before pooling.",
    Some(&done.record[..10]),
  )
  .await;
  let reply = publish(&mut c, &reply.draft, &reply.confirm).await.unwrap();
  let read: Record = ask(
    &mut c,
    SpaceOp::Read {
      space: "Night race".into(),
      record: done.record[..12].into(),
    },
  )
  .await
  .unwrap();
  assert_eq!(read.text.as_deref(), Some(first.text.as_str()));
  assert_eq!(read.author.name, "ada");
  assert_eq!(read.replies.len(), 1);
  assert_eq!(read.replies[0].record, reply.record);

  // One publication makes another draft's approval stale: the entry it
  // was given for is not the next one any more.
  let x = draft(&mut c, "one of two", None).await;
  let y = draft(&mut c, "two of two", None).await;
  publish(&mut c, &x.draft, &x.confirm).await.unwrap();
  let e = publish(&mut c, &y.draft, &y.confirm).await.unwrap_err();
  assert!(e.contains("preview it again"), "{e}");
  let y: Preview = ask(&mut c, SpaceOp::Preview { draft: y.draft })
    .await
    .unwrap();
  publish(&mut c, &y.draft, &y.confirm).await.unwrap();

  // A secret is replaced before anything is frozen, and one that becomes
  // a secret after the review stops the publication.
  let late = draft(&mut c, "the token is hunter2-hunter2-hunter2", None).await;
  let set = c
    .request(&Request::Secret {
      op: SecretOp::Set {
        scope: "global".into(),
        name: "token".into(),
        value: Some("hunter2-hunter2-hunter2".into()),
        device_only: Some(true),
        file: true,
      },
      cwd: None,
    })
    .await
    .unwrap();
  assert!(!matches!(set, Reply::Error(_)), "{set:?}");
  let e = publish(&mut c, &late.draft, &late.confirm)
    .await
    .unwrap_err();
  assert!(e.contains("secret"), "{e}");
  let redacted = draft(&mut c, "the token is hunter2-hunter2-hunter2", None).await;
  assert!(!redacted.text.contains("hunter2"), "{}", redacted.text);
  assert_eq!(redacted.redactions, 1);

  // A thread's own commands: nothing of spaces, reading included.
  match c
    .request(&Request::Detach {
      goal: "Look at the spaces".into(),
      model: None,
      repo: None,
      cwd: Some(w.dir.display().to_string()),
      parent: None,
      budget_usd: None,
      budget_tokens: None,
      budget_minutes: None,
      max_steps: None,
      global: true,
      node: None,
      context: None,
      no_tools: false,
      tools: Vec::new(),
      skills: Vec::new(),
      keep: false,
      memory: false,
      read_only: false,
      scopes: Vec::new(),
      ttl_secs: None,
    })
    .await
    .unwrap()
  {
    Reply::Detached(_) => {}
    other => panic!("{other:?}"),
  }
  let start = Instant::now();
  let told = loop {
    if let Some(m) = seen
      .lock()
      .unwrap()
      .iter()
      .map(|b| b["messages"].to_string())
      .find(|m| m.contains("rc="))
    {
      break m;
    }
    assert!(start.elapsed() < Duration::from_secs(90), "no command ran");
    tokio::time::sleep(Duration::from_millis(200)).await;
  };
  assert_eq!(
    told.matches("spaces are the user's alone").count(),
    3,
    "{told}"
  );
  assert!(!told.contains("timer is stale"), "{told}");
  assert!(!told.contains("rc=0"), "{told}");
  let said = w.stitch(&["space", "ls"]);
  assert!(!said.contains("Sneak"), "{said}");

  // The CLI reads it.
  let said = w.stitch(&["space", "search", "Night race", "timer", "stale"]);
  assert!(said.contains(&done.record[..12]), "{said}");
  let said = w.stitch(&["space", "read", "Night race", &done.record[..12]]);
  assert!(said.contains("│ Don't pool enemies"), "{said}");
}
