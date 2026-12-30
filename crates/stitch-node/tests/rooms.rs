//! Rooms (design §2.27, docs/rooms.md §4): participants are threads, each
//! relayed only what it has not seen of the room (`Part::RoomTurn`), so its
//! earlier prompt stays byte for byte; sequential rounds with `[pass]`,
//! `@slug` targeting and a bounded `@handoff`; parallel (council) rounds
//! blind to each other; "Pull in model…" from a 1:1 thread; stopping a
//! round. Against a mock Anthropic endpoint that answers each participant
//! by the handle its room note gives it.

#[path = "support/ports.rs"]
mod ports;
use ports::{bind_on, free_port};
#[path = "support/restart.rs"]
mod restart_support;
use restart_support::restart;

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use stitch_node::api::{Reply, Request, RoomParticipantSpec};
use stitch_node::client::Client;
use stitch_node::config::{AppsSettings, Config, DetachedSettings, DigestSettings, ProviderConfig};
use stitch_node::keys::{self, Store};
use stitch_store::{Index, RecordRoot, Role};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// What the mock answers: by participant handle (from the room note in
/// the last message), else `plain` (a 1:1 turn); `SLOW` holds the answer
/// for a minute, `WAIT:<secs>:<text>` for that long, `HOLD:<path>:<text>`
/// until the file `<path>` exists.
type Scripts = Arc<Mutex<HashMap<String, VecDeque<String>>>>;
/// Each request: the handle it was for (`plain` without a room note) and
/// its body.
type Seen = Arc<Mutex<Vec<(String, Value)>>>;

fn sse(events: Vec<(&str, Value)>) -> String {
  let body: String = events
    .iter()
    .map(|(n, d)| format!("event: {n}\ndata: {d}\n\n"))
    .collect();
  format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n{body}")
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

/// The texts of a message's content.
fn texts(message: &Value) -> Vec<String> {
  match &message["content"] {
    Value::String(s) => vec![s.clone()],
    Value::Array(a) => a
      .iter()
      .filter_map(|b| b["text"].as_str().map(str::to_owned))
      .collect(),
    _ => Vec::new(),
  }
}

fn last_user(body: &Value) -> String {
  body["messages"]
    .as_array()
    .unwrap()
    .iter()
    .rev()
    .find(|m| m["role"] == "user")
    .map(|m| texts(m).join("\n"))
    .unwrap_or_default()
}

/// A tool call the mock makes (`TOOL:<name>:<input JSON>`), after some
/// text when given (`SAY:<text>|TOOL:<name>:<input JSON>`).
fn tool_use(name: &str, input: &str, text: Option<&str>) -> String {
  let id = format!("tu_{}", rand_id());
  let mut events = vec![(
    "message_start",
    json!({"type": "message_start", "message": {"model": "claude-opus-5-5", "usage": {"input_tokens": 80}}}),
  )];
  let at = usize::from(text.is_some());
  if let Some(t) = text {
    events.extend([
      (
        "content_block_start",
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
      ),
      (
        "content_block_delta",
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": t}}),
      ),
      (
        "content_block_stop",
        json!({"type": "content_block_stop", "index": 0}),
      ),
    ]);
  }
  events.extend([
    (
      "content_block_start",
      json!({"type": "content_block_start", "index": at, "content_block": {"type": "tool_use", "id": id, "name": name, "input": {}}}),
    ),
    (
      "content_block_delta",
      json!({"type": "content_block_delta", "index": at, "delta": {"type": "input_json_delta", "partial_json": input}}),
    ),
    (
      "content_block_stop",
      json!({"type": "content_block_stop", "index": at}),
    ),
    (
      "message_delta",
      json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 5}}),
    ),
    ("message_stop", json!({"type": "message_stop"})),
  ]);
  sse(events)
}

fn rand_id() -> u64 {
  use std::sync::atomic::{AtomicU64, Ordering};
  static N: AtomicU64 = AtomicU64::new(0);
  N.fetch_add(1, Ordering::SeqCst)
}

/// Whether a user message holds only tool results (a step within a turn).
fn only_results(m: &Value) -> bool {
  m["content"]
    .as_array()
    .is_some_and(|a| !a.is_empty() && a.iter().all(|b| b["type"] == "tool_result"))
}

/// The handle a request's room note names: in the last user message, or,
/// within a turn (tool results since), the one that began it.
fn handle_of(body: &Value) -> Option<String> {
  let users: Vec<&Value> = body["messages"]
    .as_array()?
    .iter()
    .filter(|m| m["role"] == "user")
    .collect();
  let begun = users.iter().rev().find(|m| !only_results(m))?;
  let text = texts(begun).join("\n");
  let at = text.find("you are \"")? + 9;
  let end = text[at..].find('"')? + at;
  Some(text[at..end].to_owned())
}

async fn serve(scripts: Scripts) -> (String, Seen) {
  let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
  let base = format!("http://{}", listener.local_addr().unwrap());
  let seen: Seen = Arc::new(Mutex::new(Vec::new()));
  let log = seen.clone();
  tokio::spawn(async move {
    loop {
      let Ok((mut sock, _)) = listener.accept().await else {
        return;
      };
      let (log, scripts) = (log.clone(), scripts.clone());
      tokio::spawn(async move {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 65536];
        let body = loop {
          let Ok(n) = sock.read(&mut chunk).await else {
            return;
          };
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
            break serde_json::from_slice::<Value>(&buf[end + 4..end + 4 + len]).ok();
          }
        };
        let Some(body) = body else {
          let _ = sock
            .write_all(b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
            .await;
          return;
        };
        let who = handle_of(&body).unwrap_or_else(|| "plain".into());
        let said = scripts
          .lock()
          .unwrap()
          .get_mut(&who)
          .and_then(VecDeque::pop_front)
          .unwrap_or_else(|| "ok".into());
        log.lock().unwrap().push((who, body));
        if said == "SLOW" {
          tokio::time::sleep(Duration::from_secs(60)).await;
        }
        // `LATE:<text>`: the text, after a moment to send something meanwhile.
        let said = match said.strip_prefix("LATE:") {
          Some(t) => {
            tokio::time::sleep(Duration::from_millis(1500)).await;
            t.to_owned()
          }
          None => said,
        };
        // `WAIT:<secs>:<text>`: the text, after that long.
        let said = match said.strip_prefix("WAIT:").and_then(|t| t.split_once(':')) {
          Some((secs, t)) => {
            tokio::time::sleep(Duration::from_secs(secs.parse().unwrap())).await;
            t.to_owned()
          }
          None => said,
        };
        // `HOLD:<path>:<text>`: waits deterministically until `<path>` exists (up to 30s).
        let said = match said.strip_prefix("HOLD:").and_then(|t| t.split_once(':')) {
          Some((gate, t)) => {
            let path = std::path::Path::new(gate);
            for _ in 0..600 {
              if path.exists() {
                break;
              }
              tokio::time::sleep(Duration::from_millis(50)).await;
            }
            t.to_owned()
          }
          None => said,
        };
        let (text, call) = match said.strip_prefix("SAY:").and_then(|t| t.split_once('|')) {
          Some((t, call)) => (Some(t), call),
          None => (None, said.as_str()),
        };
        let reply = match call.strip_prefix("TOOL:").and_then(|t| t.split_once(':')) {
          Some((name, input)) => tool_use(name, input, text),
          None => answer(&said),
        };
        let _ = sock.write_all(reply.as_bytes()).await;
        let _ = sock.shutdown().await;
      });
    }
  });
  (base, seen)
}

fn scripts(of: &[(&str, &[&str])]) -> Scripts {
  Arc::new(Mutex::new(
    of.iter()
      .map(|(k, v)| (k.to_string(), v.iter().map(|s| s.to_string()).collect()))
      .collect(),
  ))
}

fn setup(data: &Path, home: &Path, anthropic: &str) {
  let mut c = Config {
    node: Some("mbp".into()),
    discovery: Some("local".into()),
    sync_interval_secs: Some(0),
    threads: Some(stitch_node::config::ThreadSettings {
      titles: Some(false),
      ..Default::default()
    }),
    digests: Some(DigestSettings {
      enabled: Some(false),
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
  let root = RecordRoot::open(home)
    .or_else(|_| RecordRoot::init(home, "home".parse().unwrap(), Role::Home))
    .unwrap();
  Index::open(&data.join("index.sqlite"))
    .unwrap()
    .refresh(&root)
    .unwrap();
}

struct Node {
  _dir: tempfile::TempDir,
  data: std::path::PathBuf,
  home: std::path::PathBuf,
  handle: Option<stitch_node::NodeHandle>,
}

impl Node {
  async fn start(base: &str) -> Node {
    Node::start_with(base, |_| ()).await
  }

  /// With its configuration changed.
  async fn start_with(base: &str, change: impl FnOnce(&mut Config)) -> Node {
    let dir = tempfile::tempdir().unwrap();
    let d = std::fs::canonicalize(dir.path()).unwrap();
    let (data, home) = (d.join("data"), d.join("home"));
    std::fs::create_dir_all(&home).unwrap();
    setup(&data, &home, base);
    let mut config = Config::load(&data).unwrap();
    change(&mut config);
    config.save(&data).unwrap();
    let handle = restart(&data).await;
    Node {
      _dir: dir,
      data,
      home,
      handle: Some(handle),
    }
  }

  async fn client(&self) -> Client {
    Client::connect(&self.data).await.unwrap()
  }

  async fn stop(mut self) {
    let stop = self.handle.take().unwrap().stop();
    limited("the node's stop", stop).await.unwrap();
  }
}

fn model(m: &str) -> RoomParticipantSpec {
  RoomParticipantSpec {
    model: Some(format!("anthropic/{m}")),
    thread: None,
    name: None,
    slug: None,
    node: None,
    tools: false,
    read_only: true,
    reserved_ok: false,
  }
}

fn chat(thread: Option<&str>, text: &str, model: Option<&str>) -> Request {
  Request::Chat {
    thread: thread.map(str::to_owned),
    text: text.into(),
    attachments: vec![],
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

/// What the node does at once, whatever its rooms wait for: not done in a
/// minute, it hangs, and the panic says on what.
async fn limited<T>(what: &str, done: impl Future<Output = T>) -> T {
  tokio::time::timeout(Duration::from_secs(60), done)
    .await
    .unwrap_or_else(|_| panic!("not done in 60 s: {what}"))
}

async fn json_of(c: &mut Client, r: &Request) -> Value {
  match limited(&format!("{r:?}"), c.request(r)).await.unwrap() {
    Reply::Lines(l) => serde_json::from_str(&l[0]).unwrap(),
    other => panic!("{other:?}"),
  }
}

async fn room(c: &mut Client, models: &[&str], mode: Option<&str>, hop_cap: Option<u32>) -> Value {
  json_of(
    c,
    &Request::RoomCreate {
      title: Some("Review".into()),
      place: None,
      from_thread: None,
      participants: models.iter().map(|m| model(m)).collect(),
      scopes: Vec::new(),
      mode: mode.map(str::to_owned),
      hop_cap,
      budget_usd: None,
    },
  )
  .await
}

/// A participant on a model the user reserved is refused, nothing made or
/// changed, until they say yes to it; one that is not reserved, or a
/// `default` that is, joins as before.
#[tokio::test(flavor = "multi_thread")]
async fn a_reserved_model_joins_a_room_only_once_confirmed() {
  let (base, _) = serve(scripts(&[])).await;
  let node = Node::start(&base).await;
  let mut c = node.client().await;
  let input = json!({"action": "set", "pattern": "anthropic/claude-fable-*", "reserved": true,
    "note": "ask me"});
  c.request(&Request::ModelSettings {
    input: input.to_string(),
  })
  .await
  .unwrap();
  let create = |spec: RoomParticipantSpec| Request::RoomCreate {
    title: Some("Review".into()),
    place: None,
    from_thread: None,
    participants: vec![model("claude-opus-5-5"), spec],
    scopes: Vec::new(),
    mode: None,
    hop_cap: None,
    budget_usd: None,
  };
  let refused = |r: Result<Reply, stitch_node::Error>| match r {
    Err(e) => e.to_string(),
    Ok(Reply::Error(e)) => e,
    Ok(other) => panic!("not refused: {other:?}"),
  };
  let fable = model("claude-fable-5-1");
  let said = refused(c.request(&create(fable.clone())).await);
  assert!(
    said.contains(stitch_node::modelset::RESERVED_REFUSAL)
      && said.contains("anthropic/claude-fable-5-1")
      && said.contains("ask me"),
    "{said}"
  );
  // Said yes to, it joins.
  let yes = RoomParticipantSpec {
    reserved_ok: true,
    ..fable.clone()
  };
  let info = json_of(&mut c, &create(yes.clone())).await;
  assert_eq!(
    info["participants"][1]["model"],
    "anthropic/claude-fable-5-1"
  );
  // The same for one added to a room, whose roster a refusal leaves.
  let info = room(&mut c, &["claude-opus-5-5"], None, None).await;
  let r = info["room"].as_str().unwrap().to_owned();
  let add = |spec: RoomParticipantSpec| Request::RoomUpdate {
    thread: r.clone(),
    add: vec![spec],
    remove: vec![],
    mute: vec![],
    unmute: vec![],
    mode: None,
    hop_cap: None,
  };
  let said = refused(c.request(&add(fable)).await);
  assert!(
    said.contains(stitch_node::modelset::RESERVED_REFUSAL),
    "{said}"
  );
  let info = json_of(&mut c, &Request::RoomInfo { thread: r.clone() }).await;
  assert_eq!(info["participants"].as_array().unwrap().len(), 1);
  let info = json_of(&mut c, &add(yes)).await;
  assert_eq!(info["participants"].as_array().unwrap().len(), 2);
  node.stop().await;
}

/// A chat in a room, to its end: the notes it streamed, and its stop.
async fn say(c: &mut Client, room: &str, text: &str) -> (Vec<String>, String) {
  let mut notes = Vec::new();
  let done = c
    .chat(&chat(Some(room), text, None), |r| {
      if let Reply::Note(n) = r {
        notes.push(n.clone());
      }
      None
    })
    .await
    .unwrap();
  let Reply::ChatDone { stop, .. } = done else {
    panic!("{done:?}")
  };
  (notes, stop)
}

/// `say`, over within a minute: else the panic says what the room waits
/// for (its open questions) and how far it came.
async fn say_in_time(node: &Node, c: &mut Client, room: &str, text: &str) {
  let round = tokio::time::timeout(Duration::from_secs(60), say(c, room, text)).await;
  if round.is_err() {
    let open = open_questions(&node.home);
    let (es, _) = entries(&mut node.client().await, room).await;
    let texts: Vec<_> = es.iter().filter_map(|e| e["text"].as_str()).collect();
    panic!("the round on {text:?} is not over in 60 s; open questions: {open:?}; room: {texts:?}");
  }
}

async fn entries(c: &mut Client, thread: &str) -> (Vec<Value>, Value) {
  let v = json_of(
    c,
    &Request::Transcript {
      thread: thread.into(),
      after: None,
      before: None,
      tail: None,
    },
  )
  .await;
  (v["entries"].as_array().unwrap().clone(), v)
}

fn of(seen: &Seen, who: &str) -> Vec<Value> {
  seen
    .lock()
    .unwrap()
    .iter()
    .filter(|(w, _)| w == who)
    .map(|(_, b)| b.clone())
    .collect()
}

fn order(seen: &Seen) -> Vec<String> {
  seen
    .lock()
    .unwrap()
    .iter()
    .map(|(w, _)| w.clone())
    .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sequential_room_relays_only_what_is_new_and_passes_quietly() {
  let s = scripts(&[
    ("opus", &["Opus says ship it.", "Opus round two."]),
    ("sonnet", &["Sonnet adds tests.", "[pass]"]),
    ("haiku", &["[PASS]", "Haiku has a new point."]),
  ]);
  let (base, seen) = serve(s).await;
  let node = Node::start(&base).await;
  let mut c = node.client().await;
  let info = room(
    &mut c,
    &["claude-opus-5-5", "claude-sonnet-5-5", "claude-haiku-5-5"],
    None,
    None,
  )
  .await;
  let r = info["room"].as_str().unwrap().to_owned();
  let slugs: Vec<&str> = info["participants"]
    .as_array()
    .unwrap()
    .iter()
    .map(|p| p["slug"].as_str().unwrap())
    .collect();
  assert_eq!(slugs, ["opus", "sonnet", "haiku"]);
  assert_eq!(info["mode"], "sequential");
  assert_eq!(info["hop_cap"], 2);

  let (notes, stop) = say(&mut c, &r, "What now?").await;
  assert_eq!(stop, "end_turn");
  assert!(notes.iter().any(|n| n == "[Haiku passed]"), "{notes:?}");
  assert_eq!(order(&seen), ["opus", "sonnet", "haiku"]);
  // The first speaker always answers; the next may pass.
  let opus1 = of(&seen, "opus")[0].clone();
  assert!(!last_user(&opus1).contains("[pass]"));
  assert!(last_user(&opus1).contains("[User]: What now?"));
  // The second sees the first's reply of this round.
  let sonnet1 = last_user(&of(&seen, "sonnet")[0]);
  assert!(sonnet1.contains("[User]: What now?"), "{sonnet1}");
  assert!(
    sonnet1.contains("[Opus · anthropic/claude-opus-5-5]: Opus says ship it."),
    "{sonnet1}"
  );
  assert!(sonnet1.contains("reply with exactly [pass]"));
  assert!(
    last_user(&of(&seen, "haiku")[0])
      .contains("[Sonnet · anthropic/claude-sonnet-5-5]: Sonnet adds tests.")
  );

  // The room shows the user and two replies, with their speakers; the
  // pass wrote nothing.
  let (es, v) = entries(&mut c, &r).await;
  let shown: Vec<(String, String)> = es
    .iter()
    .map(|e| {
      (
        e["kind"].as_str().unwrap().to_owned(),
        e["text"].as_str().unwrap().to_owned(),
      )
    })
    .collect();
  assert_eq!(
    shown,
    [
      ("user".into(), "What now?".into()),
      ("assistant".into(), "Opus says ship it.".into()),
      ("assistant".into(), "Sonnet adds tests.".into()),
    ]
  );
  assert_eq!(es[1]["speaker"]["slug"], "opus");
  assert_eq!(es[1]["speaker"]["name"], "Opus");
  assert_eq!(es[1]["speaker"]["model"], "anthropic/claude-opus-5-5");
  assert_eq!(
    es[1]["speaker"]["thread"],
    info["participants"][0]["thread"]
  );
  assert_eq!(v["room"]["participants"].as_array().unwrap().len(), 3);

  // A participant's own thread shows where the relay stood, not the note.
  let opus_t = info["participants"][0]["thread"]
    .as_str()
    .unwrap()
    .to_owned();
  let (pe, _) = entries(&mut c, &opus_t).await;
  assert_eq!(pe[0]["room_turn"]["room"], json!(r));
  assert_eq!(pe[0]["room_turn"]["slug"], "opus");
  assert!(!pe[0]["text"].as_str().unwrap().contains("Stitch: you are"));

  // Round two: each gets only what came after its last turn; its earlier
  // prompt is sent again byte for byte.
  let (_, _) = say(&mut c, &r, "And then?").await;
  let opus2 = of(&seen, "opus")[1].clone();
  assert_eq!(
    opus2["messages"][0], opus1["messages"][0],
    "the prefix holds"
  );
  let delta = last_user(&opus2);
  assert!(delta.contains("[Sonnet · anthropic/claude-sonnet-5-5]: Sonnet adds tests."));
  assert!(delta.contains("[User]: And then?"));
  assert!(!delta.contains("What now?"), "{delta}");
  assert!(
    !delta.contains("Opus says ship it."),
    "its own reply is not relayed"
  );
  // Sonnet passes this time; Haiku, after it, sees Opus's new reply.
  let haiku2 = last_user(&of(&seen, "haiku")[1]);
  assert!(haiku2.contains("[Opus · anthropic/claude-opus-5-5]: Opus round two."));
  assert!(
    !haiku2.contains("Sonnet adds tests."),
    "seen in its last turn"
  );
  let (es, _) = entries(&mut c, &r).await;
  let last: Vec<&str> = es.iter().map(|e| e["text"].as_str().unwrap()).collect();
  assert_eq!(
    last[3..],
    ["And then?", "Opus round two.", "Haiku has a new point."]
  );

  // The thread list says it is a room, with its participants.
  let list = json_of(
    &mut c,
    &Request::Threads {
      status: None,
      since: None,
      limit: None,
      thread: Some(r.clone()),
      place: None,
      forest: None,
    },
  )
  .await;
  let row = &list["threads"][0];
  assert_eq!(row["room"], true);
  assert_eq!(row["room_mode"], "sequential");
  assert_eq!(row["participants"].as_array().unwrap().len(), 3);
  let plain = json_of(
    &mut c,
    &Request::Threads {
      status: None,
      since: None,
      limit: None,
      thread: Some(opus_t.clone()),
      place: None,
      forest: None,
    },
  )
  .await;
  assert!(plain["threads"][0].get("room").is_none());
  assert_eq!(plain["threads"][0]["parent"], json!(r));
  node.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn mentions_pick_the_speakers_and_handoffs_stop_at_the_cap() {
  let s = scripts(&[
    ("sonnet", &["Ask @haiku, then @opus."]),
    ("haiku", &["Over to @opus."]),
    ("opus", &["never asked"]),
  ]);
  let (base, seen) = serve(s).await;
  let node = Node::start(&base).await;
  let mut c = node.client().await;
  let info = room(
    &mut c,
    &["claude-opus-5-5", "claude-sonnet-5-5", "claude-haiku-5-5"],
    None,
    Some(1),
  )
  .await;
  let r = info["room"].as_str().unwrap().to_owned();
  say(&mut c, &r, "@Sonnet what do you think?").await;
  // Only Sonnet was asked; it handed to Haiku (the first it named), and
  // the cap of one stopped Haiku's handoff to Opus.
  assert_eq!(order(&seen), ["sonnet", "haiku"]);
  let haiku = last_user(&of(&seen, "haiku")[0]);
  assert!(!haiku.contains("[pass]"), "addressed: it answers");
  assert!(haiku.contains("[Sonnet · anthropic/claude-sonnet-5-5]: Ask @haiku, then @opus."));
  // Muted participants are skipped unless named.
  let v = json_of(
    &mut c,
    &Request::RoomUpdate {
      thread: r.clone(),
      add: Vec::new(),
      remove: Vec::new(),
      mute: vec!["opus".into(), "haiku".into()],
      unmute: Vec::new(),
      mode: None,
      hop_cap: Some(0),
    },
  )
  .await;
  assert_eq!(v["participants"][0]["muted"], true);
  assert_eq!(v["hop_cap"], 0);
  let (_, _) = say(&mut c, &r, "Anyone?").await;
  assert_eq!(order(&seen), ["sonnet", "haiku", "sonnet"]);
  node.stop().await;
}

/// The room of 2026-11-14 (gemini, fable, gpt): agreeing with an earlier
/// speaker by `@handle` handed the floor back before the third had spoken.
/// Now everyone speaks once first, and a handoff goes to the back.
#[tokio::test(flavor = "multi_thread")]
async fn everyone_speaks_once_before_a_handoff_comes_back() {
  let s = scripts(&[
    ("opus", &["Opus: plan.", "Opus: answering Haiku."]),
    ("sonnet", &["Broadly agree with @opus."]),
    ("haiku", &["@opus, why that order?"]),
  ]);
  let (base, seen) = serve(s).await;
  let node = Node::start(&base).await;
  let mut c = node.client().await;
  let info = room(
    &mut c,
    &["claude-opus-5-5", "claude-sonnet-5-5", "claude-haiku-5-5"],
    None,
    None,
  )
  .await;
  let r = info["room"].as_str().unwrap().to_owned();
  say(&mut c, &r, "Opinions?").await;
  assert_eq!(order(&seen), ["opus", "sonnet", "haiku", "opus"]);
  // Opus, back for its second turn, has both replies since its first.
  let opus2 = last_user(&of(&seen, "opus")[1]);
  assert!(opus2.contains("Broadly agree with @opus."));
  assert!(opus2.contains("@opus, why that order?"));
  assert!(!opus2.contains("[pass]"), "asked: it answers");
  assert!(opus2.contains("Refer to other participants by name"));
  node.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_council_answers_blind_then_everyone_sees_the_round() {
  let s = scripts(&[
    ("opus", &["Opus: plan A.", "Opus: B is fine too."]),
    ("sonnet", &["Sonnet: plan B.", "Sonnet: A works."]),
  ]);
  let (base, seen) = serve(s).await;
  let node = Node::start(&base).await;
  let mut c = node.client().await;
  let info = room(
    &mut c,
    &["claude-opus-5-5", "claude-sonnet-5-5"],
    Some("council"),
    None,
  )
  .await;
  assert_eq!(info["mode"], "parallel");
  let r = info["room"].as_str().unwrap().to_owned();
  say(&mut c, &r, "Which plan?").await;
  let o1 = last_user(&of(&seen, "opus")[0]);
  let s1 = last_user(&of(&seen, "sonnet")[0]);
  assert!(!o1.contains("plan B") && !s1.contains("plan A"), "blind");
  assert!(!o1.contains("[pass]") && !s1.contains("[pass]"));
  let (es, _) = entries(&mut c, &r).await;
  assert_eq!(es.len(), 3);
  say(&mut c, &r, "Now compare.").await;
  let o2 = last_user(&of(&seen, "opus")[1]);
  let s2 = last_user(&of(&seen, "sonnet")[1]);
  assert!(
    o2.contains("Sonnet: plan B.") && !o2.contains("Opus: plan A."),
    "{o2}"
  );
  assert!(
    s2.contains("Opus: plan A.") && !s2.contains("Sonnet: plan B."),
    "{s2}"
  );
  assert!(o2.contains("[User]: Now compare."));
  node.stop().await;
}

/// A room with a participant that has tools, and another without.
async fn room_with_tools(c: &mut Client) -> (String, String) {
  let mut opus = model("claude-opus-5-5");
  opus.tools = true;
  let info = json_of(
    c,
    &Request::RoomCreate {
      title: Some("Plans".into()),
      place: None,
      from_thread: None,
      participants: vec![opus, model("claude-sonnet-5-5")],
      scopes: Vec::new(),
      mode: None,
      hop_cap: None,
      budget_usd: None,
    },
  )
  .await;
  (
    info["room"].as_str().unwrap().to_owned(),
    info["participants"][0]["thread"]
      .as_str()
      .unwrap()
      .to_owned(),
  )
}

/// A participant's whole turn reaches the room: what it wrote before a
/// tool call as well as after (issue 2026-11-21T070219Z-iphone-yxp6: only
/// the turn's last message did; the rest never reached the room, nor the
/// others through it).
#[tokio::test(flavor = "multi_thread")]
async fn a_participants_whole_turn_reaches_the_room() {
  let call = format!(
    "SAY:Here is the plan: A, then B.|TOOL:suggest_replies:{}",
    json!({"replies": [{"label": "Do it"}]})
  );
  let s = scripts(&[
    ("opus", &[&call, "Or I can leave things as they are."]),
    ("sonnet", &["Sonnet agrees."]),
  ]);
  let (base, seen) = serve(s).await;
  let node = Node::start(&base).await;
  let mut c = node.client().await;
  let (r, _) = room_with_tools(&mut c).await;
  say(&mut c, &r, "What now?").await;
  assert_eq!(of(&seen, "opus").len(), 2, "a step, then its last");
  let whole = "Here is the plan: A, then B.\n\nOr I can leave things as they are.";
  let (es, _) = entries(&mut c, &r).await;
  let opus: Vec<&str> = es
    .iter()
    .filter(|e| e["speaker"]["slug"] == "opus")
    .map(|e| e["text"].as_str().unwrap())
    .collect();
  assert_eq!(opus, [whole]);
  let sonnet1 = last_user(&of(&seen, "sonnet")[0]);
  assert!(
    sonnet1.contains(&format!("[Opus · anthropic/claude-opus-5-5]: {whole}")),
    "{sonnet1}"
  );
  node.stop().await;
}

/// `suggest_replies` and `offer_actions` render from a thread's own
/// transcript, which nobody reads for a room participant: refused there,
/// so nothing claims buttons were shown (issue 2026-11-21T070413Z-gamer-58iv).
#[tokio::test(flavor = "multi_thread")]
async fn a_participants_suggest_replies_is_refused_in_a_room() {
  let call = format!(
    "TOOL:suggest_replies:{}",
    json!({"replies": [{"label": "Do it"}]})
  );
  let s = scripts(&[
    ("opus", &[&call, "Shall I go ahead?"]),
    ("sonnet", &["Sonnet agrees."]),
  ]);
  let (base, seen) = serve(s).await;
  let node = Node::start(&base).await;
  let mut c = node.client().await;
  let (r, _) = room_with_tools(&mut c).await;
  say(&mut c, &r, "What now?").await;
  let after = of(&seen, "opus")[1].to_string();
  assert!(
    after.contains("does not show in a room"),
    "refused, not shown"
  );
  assert!(!after.contains("Shown:"), "shown in a room");
  node.stop().await;
}

/// A participant woken by a report (a thread it spawned in the room, done
/// later) answers in the room: its reply is written there as its room
/// replies are, relayed to the others in their next turn and never back
/// to it (issue 2026-11-21T070219Z-iphone-yxp6).
#[tokio::test(flavor = "multi_thread")]
async fn a_participants_reply_to_a_report_reaches_the_room() {
  let spawn = format!(
    "TOOL:spawn:{}",
    json!({"goal": "Check the build.", "model": "anthropic/claude-haiku-5-5", "tools": false})
  );
  let s = scripts(&[
    (
      "opus",
      &[&spawn, "I asked a thread to check.", "Opus round two."],
    ),
    ("sonnet", &["Sonnet waits.", "Sonnet saw it."]),
    // The spawned thread's turn, then the participant's woken by its report.
    (
      "plain",
      &["The build is green.", "The check says the build is green."],
    ),
  ]);
  let (base, seen) = serve(s).await;
  let node = Node::start(&base).await;
  let mut c = node.client().await;
  let (r, opus_t) = room_with_tools(&mut c).await;
  say(&mut c, &r, "Is the build fine?").await;
  let woken = "The check says the build is green.";
  let mut posted = None;
  for _ in 0..120 {
    let (es, _) = entries(&mut c, &r).await;
    if let Some(e) = es.iter().find(|e| e["text"] == woken) {
      posted = Some(e.clone());
      break;
    }
    tokio::time::sleep(Duration::from_millis(250)).await;
  }
  let posted = posted.expect("the woken reply reached the room");
  assert_eq!(posted["kind"], "assistant");
  assert_eq!(posted["speaker"]["slug"], "opus");
  assert_eq!(posted["speaker"]["thread"], json!(opus_t));
  assert_eq!(posted["speaker"]["model"], "anthropic/claude-opus-5-5");
  // Its participant's thread has it as its own reply, as before.
  let (pe, _) = entries(&mut c, &opus_t).await;
  assert!(pe.iter().any(|e| e["text"] == woken));

  // Next round: the others are relayed it, its author is not.
  say(&mut c, &r, "And now?").await;
  let opus2 = last_user(&of(&seen, "opus").last().unwrap().clone());
  assert!(opus2.contains("[User]: And now?"), "{opus2}");
  assert!(!opus2.contains(woken), "not relayed back: {opus2}");
  let sonnet2 = last_user(&of(&seen, "sonnet")[1]);
  assert!(
    sonnet2.contains(&format!("[Opus · anthropic/claude-opus-5-5]: {woken}")),
    "{sonnet2}"
  );
  node.stop().await;
}

/// A participant woken by a report whose reply `@mentions` peers in a
/// sequential room starts a bounded handoff round for them (in mention order,
/// capped by `hop_cap`).
#[tokio::test(flavor = "multi_thread")]
async fn a_woken_participants_mentions_trigger_a_handoff_round() {
  woken_mentions_hand_off(false).await;
}

/// The same after the participant's thread was compacted: the roster and
/// `in_room` still name the thread it was compacted from (issue
/// 2026-12-24T153734Z-gamer-63a6).
#[tokio::test(flavor = "multi_thread")]
async fn a_compacted_participants_woken_mentions_trigger_a_handoff_round() {
  woken_mentions_hand_off(true).await;
}

async fn woken_mentions_hand_off(compacted: bool) {
  let spawn = format!(
    "TOOL:spawn:{}",
    json!({"goal": "Check the build.", "model": "anthropic/claude-haiku-5-5", "tools": false})
  );
  let woken = "All done. @sonnet @haiku please review.";
  let mut opus_says = vec![spawn.as_str(), "On it."];
  let mut plain_says = vec!["Build green.", woken];
  if compacted {
    opus_says.insert(0, "Hello.");
    plain_says.insert(0, "Summary: hellos.");
  }
  let s = scripts(&[
    ("opus", &opus_says),
    ("sonnet", &["LGTM. @opus go ahead."]),
    ("haiku", &["Looks good to me too."]),
    ("plain", &plain_says),
  ]);
  let (base, seen) = serve(s).await;
  let node = Node::start(&base).await;
  let mut c = node.client().await;
  let mut opus = model("claude-opus-5-5");
  opus.tools = true;
  let info = json_of(
    &mut c,
    &Request::RoomCreate {
      title: Some("Review".into()),
      place: None,
      from_thread: None,
      participants: vec![opus, model("claude-sonnet-5-5"), model("claude-haiku-5-5")],
      scopes: Vec::new(),
      mode: None,
      hop_cap: Some(2),
      budget_usd: None,
    },
  )
  .await;
  let r = info["room"].as_str().unwrap().to_owned();
  if compacted {
    say(&mut c, &r, "@opus hello.").await;
    let thread = info["participants"][0]["thread"]
      .as_str()
      .unwrap()
      .to_owned();
    let forked = c
      .request(&Request::Fork {
        thread,
        upto: None,
        last: Some(1),
        no_attachments: false,
        no_tools: false,
        summarize: true,
        as_chat: false,
      })
      .await
      .unwrap();
    assert!(matches!(forked, Reply::Forked(_)), "{forked:?}");
  }
  say(&mut c, &r, "@opus kick off a check and ask the room.").await;
  assert_eq!(of(&seen, "sonnet").len(), 0, "not addressed in round 1");
  assert_eq!(of(&seen, "haiku").len(), 0, "not addressed in round 1");

  // Wait for both mentioned peers to answer without any new user message.
  let mut reached = false;
  for _ in 0..120 {
    let (es, _) = entries(&mut c, &r).await;
    let has_sonnet = es.iter().any(|e| e["text"] == "LGTM. @opus go ahead.");
    let has_haiku = es.iter().any(|e| e["text"] == "Looks good to me too.");
    if has_sonnet && has_haiku {
      reached = true;
      break;
    }
    tokio::time::sleep(Duration::from_millis(250)).await;
  }
  assert!(reached, "both @mentioned peers answered the woken reply");

  // Mention order preserved, woken reply relayed, and hop_cap (2) stops @opus.
  let sonnet_u = last_user(&of(&seen, "sonnet")[0]);
  assert!(
    sonnet_u.contains(&format!("[Opus · anthropic/claude-opus-5-5]: {woken}")),
    "{sonnet_u}"
  );
  assert!(
    !sonnet_u.contains("[pass]"),
    "mentioned peer must not be told to pass: {sonnet_u}"
  );
  let haiku_u = last_user(&of(&seen, "haiku")[0]);
  assert!(
    haiku_u.contains(&format!("[Opus · anthropic/claude-opus-5-5]: {woken}")),
    "{haiku_u}"
  );
  assert!(
    haiku_u.contains("[Sonnet · anthropic/claude-sonnet-5-5]: LGTM. @opus go ahead."),
    "{haiku_u}"
  );
  let opus_calls = 2 + usize::from(compacted);
  // Give a brief moment to be sure @opus is not woken past hop_cap.
  tokio::time::sleep(Duration::from_millis(300)).await;
  assert_eq!(
    of(&seen, "opus").len(),
    opus_calls,
    "hop_cap = 2 exhausted by @sonnet + @haiku; @opus must not run again"
  );
  node.stop().await;
}

/// Within `hop_cap`, a handoff from a woken reply can bounce back to the
/// woken participant (which gets only the peer's reply, not its own) and still
/// stops at the cap; in parallel (council) mode, woken replies do not trigger
/// handoffs.
#[tokio::test(flavor = "multi_thread")]
async fn a_woken_participants_mentions_chain_within_cap_and_skip_council() {
  let spawn = format!(
    "TOOL:spawn:{}",
    json!({"goal": "Check.", "model": "anthropic/claude-haiku-5-5", "tools": false})
  );
  let woken = "Done, @sonnet take a look.";
  let s = scripts(&[
    ("opus", &[&spawn, "Checking.", "Merged, @haiku FYI."]),
    ("sonnet", &["Looks right, @opus please merge."]),
    ("haiku", &["Should not run."]),
    ("plain", &["Green.", woken]),
  ]);
  let (base, seen) = serve(s).await;
  let node = Node::start(&base).await;
  let mut c = node.client().await;
  let mut opus = model("claude-opus-5-5");
  opus.tools = true;
  let info = json_of(
    &mut c,
    &Request::RoomCreate {
      title: Some("Chain".into()),
      place: None,
      from_thread: None,
      participants: vec![opus, model("claude-sonnet-5-5"), model("claude-haiku-5-5")],
      scopes: Vec::new(),
      mode: None,
      hop_cap: Some(2),
      budget_usd: None,
    },
  )
  .await;
  let r = info["room"].as_str().unwrap().to_owned();
  say(&mut c, &r, "@opus check.").await;

  let mut merged = false;
  for _ in 0..120 {
    let (es, _) = entries(&mut c, &r).await;
    if es.iter().any(|e| e["text"] == "Merged, @haiku FYI.") {
      merged = true;
      break;
    }
    tokio::time::sleep(Duration::from_millis(250)).await;
  }
  assert!(merged, "sonnet handed back to opus within hop_cap = 2");
  let opus_back = last_user(&of(&seen, "opus")[2]);
  assert!(
    opus_back.contains("[Sonnet · anthropic/claude-sonnet-5-5]: Looks right, @opus please merge."),
    "{opus_back}"
  );
  assert!(
    !opus_back.contains(woken),
    "own woken reply not relayed back: {opus_back}"
  );
  tokio::time::sleep(Duration::from_millis(300)).await;
  assert_eq!(of(&seen, "haiku").len(), 0, "hop_cap = 2 stops @haiku");
  node.stop().await;

  // Council (parallel) mode: woken reply posts to room, no handoff round.
  let woken_council = "Council update for @sonnet.";
  let s2 = scripts(&[
    ("opus", &[&spawn, "Checking council."]),
    ("sonnet", &["Should not run in council."]),
    ("plain", &["Green.", woken_council]),
  ]);
  let (base2, seen2) = serve(s2).await;
  let node2 = Node::start(&base2).await;
  let mut c2 = node2.client().await;
  let mut opus2 = model("claude-opus-5-5");
  opus2.tools = true;
  let info2 = json_of(
    &mut c2,
    &Request::RoomCreate {
      title: Some("Council".into()),
      place: None,
      from_thread: None,
      participants: vec![opus2, model("claude-sonnet-5-5")],
      scopes: Vec::new(),
      mode: Some("parallel".into()),
      hop_cap: Some(2),
      budget_usd: None,
    },
  )
  .await;
  let r2 = info2["room"].as_str().unwrap().to_owned();
  say(&mut c2, &r2, "@opus check.").await;
  let mut posted = false;
  for _ in 0..120 {
    let (es, _) = entries(&mut c2, &r2).await;
    if es.iter().any(|e| e["text"] == woken_council) {
      posted = true;
      break;
    }
    tokio::time::sleep(Duration::from_millis(250)).await;
  }
  assert!(posted, "woken reply posted to council room");
  tokio::time::sleep(Duration::from_millis(500)).await;
  assert_eq!(
    of(&seen2, "sonnet").len(),
    0,
    "council mode does not run @mention handoffs"
  );
  node2.stop().await;
}

/// A woken participant's `@mention` arriving while a room round is already
/// running queues onto that round and runs once the current round ends (not
/// interrupting the speaker in progress, and skipping anyone who already saw
/// that reply during the round).
#[tokio::test(flavor = "multi_thread")]
async fn a_woken_handoff_while_a_round_runs_queues_and_runs_after() {
  let spawn = format!(
    "TOOL:spawn:{}",
    json!({"goal": "Quick check.", "model": "anthropic/claude-haiku-5-5", "tools": false})
  );
  let woken = "Quick check done. @haiku please review.";
  let s = scripts(&[
    ("opus", &[&spawn, "On it."]),
    ("sonnet", &["LATE:Sonnet done."]),
    ("haiku", &["Haiku reviewed."]),
    ("plain", &["Green.", woken]),
  ]);
  let (base, seen) = serve(s).await;
  let node = Node::start(&base).await;
  let mut c = node.client().await;
  let mut opus = model("claude-opus-5-5");
  opus.tools = true;
  let info = json_of(
    &mut c,
    &Request::RoomCreate {
      title: Some("Queued".into()),
      place: None,
      from_thread: None,
      participants: vec![opus, model("claude-sonnet-5-5"), model("claude-haiku-5-5")],
      scopes: Vec::new(),
      mode: None,
      hop_cap: Some(2),
      budget_usd: None,
    },
  )
  .await;
  let r = info["room"].as_str().unwrap().to_owned();
  // Opus spawns immediately and finishes; while sonnet takes 1.5s, opus's
  // spawned thread finishes and posts `woken` mentioning @haiku, which queues
  // onto the active round and runs right after sonnet finishes.
  say(&mut c, &r, "@opus @sonnet start.").await;

  let mut reviewed = false;
  for _ in 0..120 {
    let (es, _) = entries(&mut c, &r).await;
    if es.iter().any(|e| e["text"] == "Haiku reviewed.") {
      reviewed = true;
      break;
    }
    tokio::time::sleep(Duration::from_millis(250)).await;
  }
  assert!(reviewed, "queued handoff ran after the active round");
  let haiku_u = last_user(&of(&seen, "haiku")[0]);
  assert!(
    haiku_u.contains(&format!("[Opus · anthropic/claude-opus-5-5]: {woken}")),
    "{haiku_u}"
  );
  assert!(
    haiku_u.contains("[Sonnet · anthropic/claude-sonnet-5-5]: Sonnet done."),
    "{haiku_u}"
  );
  assert_eq!(of(&seen, "sonnet").len(), 1, "sonnet only ran once");
  node.stop().await;
}

/// The same for the thread a room was promoted from: it is a participant
/// by the roster only (no `in_room` on it), and its reply to a report
/// still reaches the room (issue 2026-12-03T095305Z-gamer-7k6i).
#[tokio::test(flavor = "multi_thread")]
async fn a_promoted_threads_reply_to_a_report_reaches_the_room() {
  let spawn = format!(
    "TOOL:spawn:{}",
    json!({"goal": "Check the build.", "model": "anthropic/claude-haiku-5-5", "tools": false})
  );
  let s = scripts(&[
    // The 1:1 turn, the spawned thread's, then the one woken by its report
    // (a turn without the room's note: no handle).
    (
      "plain",
      &[
        "Hello.",
        "The build is green.",
        "The check says the build is green.",
      ],
    ),
    // Its room turn spawns a thread; the report wakes it, not the room.
    ("opus", &[&spawn, "I asked a thread to check."]),
    ("sonnet", &["Sonnet waits."]),
  ]);
  let (base, _seen) = serve(s).await;
  let node = Node::start(&base).await;
  let mut c = node.client().await;
  let done = c
    .chat(
      &chat(
        None,
        "Is the build fine?",
        Some("anthropic/claude-opus-5-5"),
      ),
      |_| None,
    )
    .await
    .unwrap();
  let Reply::ChatDone { thread: t, .. } = done else {
    panic!()
  };
  let info = json_of(
    &mut c,
    &Request::RoomCreate {
      title: None,
      place: None,
      from_thread: Some(t.clone()),
      participants: vec![model("claude-sonnet-5-5")],
      scopes: Vec::new(),
      mode: None,
      hop_cap: None,
      budget_usd: None,
    },
  )
  .await;
  let r = info["room"].as_str().unwrap().to_owned();
  say(&mut c, &r, "Check it, @opus.").await;
  let woken = "The check says the build is green.";
  let mut posted = None;
  for _ in 0..40 {
    let (es, _) = entries(&mut c, &r).await;
    if let Some(e) = es.iter().find(|e| e["text"] == woken) {
      posted = Some(e.clone());
      break;
    }
    tokio::time::sleep(Duration::from_millis(250)).await;
  }
  let posted = posted.expect("the woken reply reached the room");
  assert_eq!(posted["speaker"]["slug"], "opus");
  assert_eq!(posted["speaker"]["thread"], json!(t));
  node.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn pulling_in_a_model_keeps_the_thread_and_briefs_the_newcomer() {
  let s = scripts(&[
    ("plain", &["We cut the release on Friday."]),
    ("opus", &["As I said: Friday."]),
    ("sonnet", &["Friday is risky."]),
  ]);
  let (base, seen) = serve(s).await;
  let node = Node::start(&base).await;
  let mut c = node.client().await;
  let done = c
    .chat(
      &chat(None, "Plan the release", Some("anthropic/claude-opus-5-5")),
      |_| None,
    )
    .await
    .unwrap();
  let Reply::ChatDone { thread: t, .. } = done else {
    panic!()
  };
  let (before, _) = entries(&mut c, &t).await;
  let first = of(&seen, "plain")[0].clone();

  let mut spec = model("claude-sonnet-5-5");
  spec.tools = true;
  let info = json_of(
    &mut c,
    &Request::RoomCreate {
      title: None,
      place: None,
      from_thread: Some(t.clone()),
      participants: vec![spec],
      scopes: Vec::new(),
      mode: None,
      hop_cap: None,
      budget_usd: None,
    },
  )
  .await;
  let r = info["room"].as_str().unwrap().to_owned();
  assert_eq!(info["promoted_from"], json!(t));
  assert_eq!(info["title"], "Plan the release · room");
  let ps = info["participants"].as_array().unwrap();
  assert_eq!(ps[0]["thread"], json!(t), "the thread itself joins first");
  assert_eq!(ps[0]["slug"], "opus");
  assert_eq!(ps[1]["slug"], "sonnet");
  // Its untouched history, so far.
  assert_eq!(entries(&mut c, &t).await.0, before);
  // The newcomer is read-only, under the room.
  let newcomer = ps[1]["thread"].as_str().unwrap().to_owned();
  let row = json_of(
    &mut c,
    &Request::Threads {
      status: None,
      since: None,
      limit: None,
      thread: Some(newcomer.clone()),
      place: None,
      forest: None,
    },
  )
  .await;
  assert_eq!(row["threads"][0]["read_only"], true);
  assert_eq!(row["threads"][0]["parent"], json!(r));
  // The room's seed: a chip back to the thread.
  let (es, _) = entries(&mut c, &r).await;
  assert_eq!(es[0]["from"], "room:seed");
  assert_eq!(es[0]["scopes"][0]["id"], json!(t));

  say(&mut c, &r, "Thoughts, both?").await;
  // The thread goes on from its own history, with the room's new message
  // only (not the seed: it knows itself).
  let opus = of(&seen, "opus")[0].clone();
  assert_eq!(opus["messages"][0], first["messages"][0]);
  assert_eq!(opus["messages"][1]["role"], "assistant");
  assert!(
    texts(&opus["messages"][1])
      .join("")
      .contains("We cut the release on Friday.")
  );
  let mine = last_user(&opus);
  assert!(mine.contains("[User]: Thoughts, both?"));
  assert!(!mine.contains("<scope>"), "{mine}");
  // The newcomer gets the briefing on the thread, and the thread's reply.
  let sonnet = last_user(&of(&seen, "sonnet")[0]);
  assert!(sonnet.contains("<scope>"), "{sonnet}");
  assert!(sonnet.contains(&t));
  assert!(sonnet.contains("[Stitch]: This room continues the conversation \"Plan the release\""));
  assert!(sonnet.contains("[Opus · anthropic/claude-opus-5-5]: As I said: Friday."));
  // The thread's earlier entries are as they were; the room turn follows.
  let (after, _) = entries(&mut c, &t).await;
  assert_eq!(after[..before.len()], before[..]);
  assert!(after[before.len()]["room_turn"].is_object());
  node.stop().await;
}

/// A message sent while a participant speaks waits for its reply, is
/// written after it (that participant never saw it), and starts a round of
/// its own: the rest of the old round does not run.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_mid_round_is_written_after_the_reply_being_written() {
  let s = scripts(&[
    ("opus", &["LATE:Opus first.", "Opus on the new one."]),
    ("sonnet", &["Sonnet on the new one."]),
  ]);
  let (base, seen) = serve(s).await;
  let node = Node::start(&base).await;
  let mut c = node.client().await;
  let info = room(
    &mut c,
    &["claude-opus-5-5", "claude-sonnet-5-5"],
    None,
    None,
  )
  .await;
  let r = info["room"].as_str().unwrap().to_owned();
  let data = node.data.clone();
  let r2 = r.clone();
  let running = tokio::spawn(async move {
    let mut c = Client::connect(&data).await.unwrap();
    say(&mut c, &r2, "First?").await
  });
  for _ in 0..200 {
    if !of(&seen, "opus").is_empty() {
      break;
    }
    tokio::time::sleep(Duration::from_millis(20)).await;
  }
  let sent = c
    .request(&Request::Send {
      thread: r.clone(),
      text: "Actually, second?".into(),
      from: None,
      keep: false,
      interject: true,
      scopes: Vec::new(),
    })
    .await
    .unwrap();
  // Woven into the round's steer (`weave::send` finds the room working),
  // which, before 2026-11-14, the round never read: the message waited
  // for the whole round to end.
  let sent = format!("{sent:?}");
  assert!(
    sent.contains("woven into its running turn") || sent.contains("taken by the round running"),
    "{sent}"
  );
  // Not written yet: Opus is still speaking.
  let (es, _) = entries(&mut c, &r).await;
  assert_eq!(es.len(), 1);
  tokio::time::timeout(Duration::from_secs(20), running)
    .await
    .expect("ended")
    .unwrap();
  assert_eq!(order(&seen), ["opus", "opus", "sonnet"]);
  let (es, _) = entries(&mut c, &r).await;
  let texts: Vec<&str> = es.iter().map(|e| e["text"].as_str().unwrap()).collect();
  assert_eq!(
    texts,
    [
      "First?",
      "Opus first.",
      "Actually, second?",
      "Opus on the new one.",
      "Sonnet on the new one."
    ]
  );
  let opus2 = last_user(&of(&seen, "opus")[1]);
  assert!(opus2.contains("[User]: Actually, second?"), "{opus2}");
  node.stop().await;
}

/// A round, and a compaction, on workers with three quarters of the stack
/// they have by default: a debug build's took nearly all of it, and ran out
/// on some machines (an overflow aborts the node, whatever else it runs).
#[test]
fn a_round_does_not_take_a_workers_whole_stack() {
  let runtime = tokio::runtime::Builder::new_multi_thread()
    .enable_all()
    .thread_stack_size(1536 << 10)
    .build()
    .unwrap();
  let test = runtime.spawn(async {
    let (base, seen) = serve(scripts(&[])).await;
    let node = Node::start(&base).await;
    let mut c = node.client().await;
    let models = ["claude-opus-5-5", "claude-sonnet-5-5"];
    let info = room(&mut c, &models, None, None).await;
    let r = info["room"].as_str().unwrap().to_owned();
    let (_, stop) = say(&mut c, &r, "Both of you").await;
    assert_eq!(stop, "end_turn");
    assert_eq!(order(&seen), ["opus", "sonnet"]);
    let compacted = c
      .request(&Request::Fork {
        thread: r,
        upto: None,
        last: Some(3),
        no_attachments: false,
        no_tools: false,
        summarize: true,
        as_chat: false,
      })
      .await
      .unwrap();
    assert!(matches!(compacted, Reply::Forked(_)), "{compacted:?}");
    node.stop().await;
  });
  runtime.block_on(test).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_a_room_stops_its_round() {
  let s = scripts(&[("opus", &["SLOW"]), ("sonnet", &["never"])]);
  let (base, seen) = serve(s).await;
  let node = Node::start(&base).await;
  let mut c = node.client().await;
  let info = room(
    &mut c,
    &["claude-opus-5-5", "claude-sonnet-5-5"],
    None,
    None,
  )
  .await;
  let r = info["room"].as_str().unwrap().to_owned();
  let data = node.data.clone();
  let r2 = r.clone();
  let running = tokio::spawn(async move {
    let mut c = Client::connect(&data).await.unwrap();
    say(&mut c, &r2, "Take your time.").await
  });
  for _ in 0..200 {
    if !of(&seen, "opus").is_empty() {
      break;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
  }
  assert_eq!(of(&seen, "opus").len(), 1);
  let row = json_of(
    &mut c,
    &Request::Threads {
      status: None,
      since: None,
      limit: None,
      thread: Some(r.clone()),
      place: None,
      forest: None,
    },
  )
  .await;
  assert_eq!(row["threads"][0]["state"], "working");
  assert!(matches!(
    c.request(&Request::Cancel { thread: r.clone() })
      .await
      .unwrap(),
    Reply::Ok
  ));
  let (_, stop) = tokio::time::timeout(Duration::from_secs(20), running)
    .await
    .expect("stopped")
    .unwrap();
  assert_eq!(stop, "interrupted");
  // Nobody else spoke, and nothing was written for the stopped one.
  assert_eq!(order(&seen), ["opus"]);
  let (es, _) = entries(&mut c, &r).await;
  assert_eq!(es.len(), 1);
  // Nothing runs now: a second cancel says so.
  assert!(
    c.request(&Request::Cancel { thread: r.clone() })
      .await
      .is_err()
  );
  node.stop().await;
}

/// The questions written in the home workspace, read from its files.
fn questions(home: &Path) -> Vec<stitch_store::IndexedRecord> {
  let root = RecordRoot::open(home).unwrap();
  let mut index = Index::open_in_memory().unwrap();
  index.refresh(&root).unwrap();
  index.records(Some("question")).unwrap()
}

/// What the questions nobody answered yet ask.
fn open_questions(home: &Path) -> Vec<String> {
  let root = RecordRoot::open(home).unwrap();
  let mut index = Index::open_in_memory().unwrap();
  index.refresh(&root).unwrap();
  let open = index.open_questions().unwrap();
  let asks = |(id, command): (_, Option<String>)| command.unwrap_or_else(|| format!("{id}"));
  open.into_iter().map(asks).collect()
}

/// The question whose command names `what`, once it is asked.
async fn question_on(home: &Path, what: &str) -> stitch_store::IndexedRecord {
  for _ in 0..400 {
    if let Some(q) = questions(home).into_iter().find(|q| {
      q.fields["command"]
        .as_str()
        .is_some_and(|c| c.contains(what))
    }) {
      return q;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
  }
  panic!("no question on {what}");
}

/// Answers a question, once the node's index has it.
async fn answer_q(c: &mut Client, q: &str, allow: bool, always: bool, reason: Option<&str>) {
  for _ in 0..200 {
    let answer = Request::Answer {
      question: q.into(),
      allow,
      reason: reason.map(str::to_owned),
      always,
    };
    match limited(&format!("{answer:?}"), c.request(&answer)).await {
      Ok(_) => return,
      Err(e) if e.to_string().contains("no thread") => {
        tokio::time::sleep(Duration::from_millis(50)).await
      }
      Err(e) => panic!("{e}"),
    }
  }
  panic!("the node never knew {q}");
}

/// Whether a thread is read-only, as the list says.
async fn read_only_of(c: &mut Client, t: &str) -> Value {
  let req = Request::Threads {
    status: None,
    since: None,
    limit: None,
    thread: Some(t.to_owned()),
    place: None,
    forest: None,
  };
  json_of(c, &req).await["threads"][0]["read_only"].clone()
}

/// A file named `name` anywhere under `dir`.
fn found(dir: &Path, name: &str) -> Option<std::path::PathBuf> {
  for e in std::fs::read_dir(dir).ok()?.flatten() {
    let p = e.path();
    if p.is_dir() {
      if let Some(f) = found(&p, name) {
        return Some(f);
      }
    } else if p.file_name().is_some_and(|n| n == name) {
      return Some(p);
    }
  }
  None
}

fn write(path: &str) -> String {
  format!(
    "TOOL:write_file:{}",
    json!({"path": path, "content": format!("{path}!")})
  )
}

/// A read-only room participant asks the user what the read-only mode
/// refuses (design §2.27, 2026-11-14): allowed once, the write runs and
/// the next asks again; declined, the model gets the refusal with the
/// reason; "always", the thread is writable from then on (its record's
/// `approval` switched, for the user) and asks no more. A participant
/// without tools has none.
/// Answering a question is the user's alone, from no sandbox: inside one
/// (an agent's `just quick`) the node rightly refuses the test's own
/// answer, so the tests that answer as the user are not run there. On
/// Linux the node's sense of "confined" is `no_new_privs` (`NoNewPrivs:` in
/// `/proc/<pid>/status`, as `peer::confined` reads it), which the fixers'
/// sandbox sets. With `CI` set (GitHub Actions does) it never skips: the
/// tests must run there, so a sandboxed CI fails them loudly.
fn outside_any_sandbox() -> bool {
  let ok = if std::env::var_os("CI").is_some() {
    true
  } else if cfg!(target_os = "macos") {
    stitch_shell::Sandbox::available(None).is_ok()
  } else if cfg!(target_os = "linux") {
    std::fs::read_to_string("/proc/self/status").is_ok_and(|s| {
      s.lines()
        .find_map(|l| l.strip_prefix("NoNewPrivs:"))
        .is_some_and(|v| v.trim() == "0")
    })
  } else {
    true
  };
  if !ok {
    eprintln!("inside a sandbox: only the user answers questions; not run");
  }
  ok
}

#[tokio::test(flavor = "multi_thread")]
async fn a_read_only_participant_asks_instead_of_being_refused() {
  if !outside_any_sandbox() {
    return;
  }
  let (a, b, c1, d) = (
    write("a.txt"),
    write("b.txt"),
    write("c.txt"),
    write("d.txt"),
  );
  let s = scripts(&[
    (
      "opus",
      &[
        &a,
        &b,
        "Wrote a; b was declined.",
        &c1,
        &d,
        "Wrote c and d.",
      ],
    ),
    ("sonnet", &["An opinion.", "Another."]),
  ]);
  let (base, seen) = serve(s).await;
  let node = Node::start(&base).await;
  let mut c = node.client().await;
  let mut writer = model("claude-opus-5-5");
  writer.tools = true;
  let info = json_of(
    &mut c,
    &Request::RoomCreate {
      title: Some("Pot feet".into()),
      place: None,
      from_thread: None,
      participants: vec![writer, model("claude-sonnet-5-5")],
      scopes: Vec::new(),
      mode: None,
      hop_cap: None,
      budget_usd: None,
    },
  )
  .await;
  let r = info["room"].as_str().unwrap().to_owned();
  let opus_t = info["participants"][0]["thread"]
    .as_str()
    .unwrap()
    .to_owned();
  assert_eq!(read_only_of(&mut c, &opus_t).await, true);

  // Round one: a.txt allowed once, b.txt declined.
  let mut talker = node.client().await;
  let room = r.clone();
  let round = tokio::spawn(async move { say(&mut talker, &room, "Make the files").await });
  let qa = question_on(&node.home, "a.txt").await;
  let text = qa.fields["command"].as_str().unwrap();
  assert_eq!(
    text, "Opus (read-only, in room “Pot feet”) wants to write a.txt",
    "{text}"
  );
  assert_eq!(qa.fields["choices"], json!(["allow", "always", "decline"]));
  assert_eq!(qa.fields["grant"], json!(["make Opus writable"]));
  assert_eq!(qa.fields["user_only"], true);
  answer_q(&mut c, qa.id.as_str(), true, false, None).await;
  let qb = question_on(&node.home, "b.txt").await;
  answer_q(&mut c, qb.id.as_str(), false, false, Some("not that one")).await;
  let (_, stop) = tokio::time::timeout(Duration::from_secs(60), round)
    .await
    .expect("round one ends")
    .unwrap();
  assert_eq!(stop, "end_turn");
  let a_file = found(&node.data, "a.txt").expect("a.txt written");
  assert_eq!(std::fs::read_to_string(a_file).unwrap(), "a.txt!");
  assert!(found(&node.data, "b.txt").is_none(), "b.txt declined");
  let after_b = of(&seen, "opus")[2].to_string();
  assert!(
    after_b.contains(
      "this thread is read-only: write_file is refused (the user declined: not that one)"
    ),
    "{after_b}"
  );
  assert_eq!(
    read_only_of(&mut c, &opus_t).await,
    true,
    "allowed once only"
  );
  // The one without tools has none.
  let sonnet = &of(&seen, "sonnet")[0];
  assert!(
    sonnet["tools"].as_array().is_none_or(Vec::is_empty),
    "{}",
    sonnet["tools"]
  );

  // Round two: c.txt "always", then d.txt asks nothing.
  let mut talker = node.client().await;
  let room = r.clone();
  let round = tokio::spawn(async move { say(&mut talker, &room, "Two more").await });
  let qc = question_on(&node.home, "c.txt").await;
  answer_q(&mut c, qc.id.as_str(), true, true, None).await;
  let (_, stop) = tokio::time::timeout(Duration::from_secs(60), round)
    .await
    .expect("round two ends")
    .unwrap();
  assert_eq!(stop, "end_turn");
  assert!(found(&node.data, "c.txt").is_some());
  assert!(found(&node.data, "d.txt").is_some());
  assert!(
    !questions(&node.home).iter().any(|q| q.fields["command"]
      .as_str()
      .is_some_and(|c| c.contains("d.txt"))),
    "writable: d.txt asked nothing"
  );
  assert_eq!(read_only_of(&mut c, &opus_t).await, false, "made writable");
  node.stop().await;
}

/// The room's notes, as its transcript has them (`kind: "note"`), once
/// there are `n`.
async fn notes(c: &mut Client, room: &str, n: usize) -> Vec<String> {
  let mut got = Vec::new();
  for _ in 0..600 {
    let (es, _) = entries(c, room).await;
    got = es
      .iter()
      .filter(|e| e["kind"] == "note")
      .map(|e| e["text"].as_str().unwrap().to_owned())
      .collect();
    if got.len() >= n {
      return got;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
  }
  panic!("{n} notes expected in the room, got {got:?}");
}

/// A participant's question settled is noted in the room (design §2.27,
/// 2026-11-21): allowed, declined with the reason, "always" (made
/// writable), withdrawn when the round is stopped; a note, not a message,
/// so the next speaker's relay never carries it, nor the asker's own.
#[tokio::test(flavor = "multi_thread")]
async fn a_participants_question_is_noted_in_the_room_and_not_relayed() {
  if !outside_any_sandbox() {
    return;
  }
  let (a, b, c1, s1) = (
    write("a.txt"),
    write("b.txt"),
    write("c.txt"),
    write("s.txt"),
  );
  let s = scripts(&[
    ("opus", &[&a, &b, "Wrote a.", &c1, "Wrote c."]),
    ("sonnet", &["An opinion.", &s1, "never"]),
  ]);
  let (base, seen) = serve(s).await;
  let node = Node::start(&base).await;
  let mut c = node.client().await;
  let mut opus = model("claude-opus-5-5");
  opus.tools = true;
  let mut sonnet = model("claude-sonnet-5-5");
  sonnet.tools = true;
  let info = json_of(
    &mut c,
    &Request::RoomCreate {
      title: Some("Pot feet".into()),
      place: None,
      from_thread: None,
      participants: vec![opus, sonnet],
      scopes: Vec::new(),
      mode: None,
      hop_cap: None,
      budget_usd: None,
    },
  )
  .await;
  let r = info["room"].as_str().unwrap().to_owned();

  // Round one: a.txt allowed, b.txt declined; then Sonnet speaks.
  let mut talker = node.client().await;
  let room = r.clone();
  let round = tokio::spawn(async move { say(&mut talker, &room, "Make the files").await });
  let qa = question_on(&node.home, "a.txt").await;
  answer_q(&mut c, qa.id.as_str(), true, false, None).await;
  let qb = question_on(&node.home, "b.txt").await;
  answer_q(&mut c, qb.id.as_str(), false, false, Some("not that one")).await;
  let (_, stop) = tokio::time::timeout(Duration::from_secs(60), round)
    .await
    .expect("round one ends")
    .unwrap();
  assert_eq!(stop, "end_turn");
  let said = notes(&mut c, &r, 2).await;
  assert_eq!(
    said,
    [
      "[Opus was allowed to write a.txt]",
      "[Opus was not allowed to write b.txt: not that one]"
    ]
  );
  // In the room's order: the notes, then Opus's reply, then Sonnet's.
  let (es, _) = entries(&mut c, &r).await;
  let kinds: Vec<String> = es
    .iter()
    .map(|e| match e["speaker"]["slug"].as_str() {
      Some(slug) => slug.to_owned(),
      None => e["kind"].as_str().unwrap().to_owned(),
    })
    .collect();
  assert_eq!(kinds, ["user", "note", "note", "opus", "sonnet"], "{es:?}");
  let sonnet1 = last_user(&of(&seen, "sonnet")[0]);
  assert!(sonnet1.contains("Wrote a."), "{sonnet1}");
  assert!(!sonnet1.contains("[Opus was"), "not relayed: {sonnet1}");

  // Round two: c.txt "always"; Sonnet's s.txt is withdrawn by the stop.
  let mut talker = node.client().await;
  let room = r.clone();
  let round = tokio::spawn(async move { say(&mut talker, &room, "Two more").await });
  let qc = question_on(&node.home, "c.txt").await;
  answer_q(&mut c, qc.id.as_str(), true, true, None).await;
  question_on(&node.home, "s.txt").await;
  let opus2 = last_user(&of(&seen, "opus")[3]);
  assert!(opus2.contains("An opinion."), "{opus2}");
  assert!(
    !opus2.contains("[Opus was"),
    "not relayed to its asker: {opus2}"
  );
  let sonnet2 = last_user(&of(&seen, "sonnet")[1]);
  assert!(sonnet2.contains("Wrote c."), "{sonnet2}");
  assert!(!sonnet2.contains("made writable"), "not relayed: {sonnet2}");
  assert!(matches!(
    c.request(&Request::Cancel { thread: r.clone() })
      .await
      .unwrap(),
    Reply::Ok
  ));
  let _ = tokio::time::timeout(Duration::from_secs(30), round)
    .await
    .expect("round two stops");
  let said = notes(&mut c, &r, 4).await;
  assert_eq!(
    said[2..],
    [
      "[Opus was allowed to write c.txt, and made writable]",
      "[Sonnet no longer asks to write s.txt]"
    ]
  );
  node.stop().await;
}

/// A read-only thread out of a room (an agent's survey thread) is still
/// refused at once, never asking.
#[tokio::test(flavor = "multi_thread")]
async fn a_read_only_thread_out_of_a_room_is_refused_without_asking() {
  let e = write("e.txt");
  let s = scripts(&[("plain", &[&e, "Could not write."])]);
  let (base, seen) = serve(s).await;
  let node = Node::start(&base).await;
  let mut c = node.client().await;
  let Reply::Detached(_) = c
    .request(&Request::Detach {
      goal: "Write e.txt".into(),
      model: Some("anthropic/claude-opus-5-5".into()),
      repo: None,
      cwd: None,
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
      read_only: true,
      scopes: Vec::new(),
      ttl_secs: None,
    })
    .await
    .unwrap()
  else {
    panic!()
  };
  for _ in 0..400 {
    if of(&seen, "plain").len() >= 2 {
      break;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
  }
  let after = of(&seen, "plain")
    .get(1)
    .expect("a second call, with the refusal")
    .to_string();
  assert!(
    after.contains("this thread is read-only: write_file is refused"),
    "{after}"
  );
  assert!(questions(&node.home).is_empty(), "nothing asked");
  assert!(found(&node.data, "e.txt").is_none());
  node.stop().await;
}

/// A read-only participant's command the read-only rules refuse asks too:
/// allowed once, it runs in a session started writable; the next asks
/// again.
#[tokio::test(flavor = "multi_thread")]
async fn a_read_only_participants_command_asks_and_runs_once() {
  if !outside_any_sandbox() {
    return;
  }
  let run = |cmd: &str| format!("TOOL:shell_run:{}", json!({"command": cmd}));
  let (s1, s2) = (run("touch s.txt"), run("touch t.txt"));
  let s = scripts(&[("opus", &[&s1, &s2, "Done."])]);
  let (base, seen) = serve(s).await;
  let node = Node::start(&base).await;
  let mut c = node.client().await;
  let mut writer = model("claude-opus-5-5");
  writer.tools = true;
  let info = json_of(
    &mut c,
    &Request::RoomCreate {
      title: Some("Shell".into()),
      place: None,
      from_thread: None,
      participants: vec![writer],
      scopes: Vec::new(),
      mode: None,
      hop_cap: None,
      budget_usd: None,
    },
  )
  .await;
  let r = info["room"].as_str().unwrap().to_owned();
  let mut talker = node.client().await;
  let round = tokio::spawn(async move { say(&mut talker, &r, "Touch them").await });
  let q = question_on(&node.home, "s.txt").await;
  assert_eq!(
    q.fields["command"],
    "Opus (read-only, in room “Shell”) wants to run `touch s.txt`"
  );
  answer_q(&mut c, q.id.as_str(), true, false, None).await;
  let q = question_on(&node.home, "t.txt").await;
  answer_q(&mut c, q.id.as_str(), false, false, None).await;
  let (_, stop) = tokio::time::timeout(Duration::from_secs(60), round)
    .await
    .expect("the round ends")
    .unwrap();
  assert_eq!(stop, "end_turn");
  let calls = of(&seen, "opus");
  assert!(found(&node.data, "s.txt").is_some(), "{}", calls[1]);
  assert!(found(&node.data, "t.txt").is_none());
  assert!(
    calls[2]
      .to_string()
      .contains("this thread is read-only: `touch t.txt` is refused (the user declined)"),
    "{}",
    calls[2]
  );
  node.stop().await;
}

/// The thread the latest spawn's result in a request names (`Spawned
/// thread <id> …`; the request carries the earlier ones too).
fn spawned_in(result: &str) -> String {
  let at = result.rfind("Spawned thread ").expect(result) + "Spawned thread ".len();
  result[at..]
    .split(|c: char| c.is_whitespace())
    .next()
    .unwrap()
    .to_owned()
}

/// A read-only participant's spawn asks the user, who is in the room,
/// rather than handing its read-only mode on unasked (issue
/// 2026-12-15T205753Z-gamer-cje5: a benchmark runner the user had green-lit
/// was refused its first `cargo test`, and nobody was asked): allowed, the
/// thread is writable; declined, it is read-only, and the participant is
/// told the user kept it so.
#[tokio::test(flavor = "multi_thread")]
async fn a_read_only_participants_spawn_asks_for_a_writable_thread() {
  if !outside_any_sandbox() {
    return;
  }
  let spawn = |goal: &str| {
    format!(
      "TOOL:spawn:{}",
      json!({"goal": goal, "model": "anthropic/claude-haiku-5-5", "wake": false})
    )
  };
  let (s1, s2) = (spawn("Run the benchmark."), spawn("Tidy the notes."));
  let s = scripts(&[("opus", &[&s1, &s2, "Spawned both."])]);
  let (base, seen) = serve(s).await;
  let node = Node::start(&base).await;
  let mut c = node.client().await;
  let mut writer = model("claude-opus-5-5");
  writer.tools = true;
  let info = json_of(
    &mut c,
    &Request::RoomCreate {
      title: Some("Bench".into()),
      place: None,
      from_thread: None,
      participants: vec![writer],
      scopes: Vec::new(),
      mode: None,
      hop_cap: None,
      budget_usd: None,
    },
  )
  .await;
  let r = info["room"].as_str().unwrap().to_owned();
  let opus_t = info["participants"][0]["thread"]
    .as_str()
    .unwrap()
    .to_owned();
  assert_eq!(read_only_of(&mut c, &opus_t).await, true);
  let mut talker = node.client().await;
  let round = tokio::spawn(async move { say(&mut talker, &r, "Go").await });
  let q = question_on(&node.home, "benchmark").await;
  assert_eq!(
    q.fields["command"],
    "Opus (read-only, in room “Bench”) wants to spawn a writable thread: Run the benchmark."
  );
  answer_q(&mut c, q.id.as_str(), true, false, None).await;
  let q = question_on(&node.home, "Tidy").await;
  answer_q(
    &mut c,
    q.id.as_str(),
    false,
    false,
    Some("looking is enough"),
  )
  .await;
  let (_, stop) = tokio::time::timeout(Duration::from_secs(60), round)
    .await
    .expect("the round ends")
    .unwrap();
  assert_eq!(stop, "end_turn");
  let calls = of(&seen, "opus");
  let (first, second) = (calls[1].to_string(), calls[2].to_string());
  let (bench, notes) = (spawned_in(&first), spawned_in(&second));
  assert_eq!(read_only_of(&mut c, &bench).await, false, "{first}");
  assert_eq!(read_only_of(&mut c, &notes).await, true, "{second}");
  assert!(
    second.contains("the user kept it read-only: looking is enough"),
    "{second}"
  );
  assert_eq!(
    read_only_of(&mut c, &opus_t).await,
    true,
    "allowed once: the participant stays read-only"
  );
  node.stop().await;
}

fn paired_config(data: &Path, name: &str, port: u16, anthropic: &str) {
  let mut c = Config {
    node: Some(name.into()),
    discovery: Some("local".into()),
    sync_interval_secs: Some(0),
    threads: Some(stitch_node::config::ThreadSettings {
      titles: Some(false),
      ..Default::default()
    }),
    digests: Some(DigestSettings {
      enabled: Some(false),
      ..Default::default()
    }),
    port: Some(port),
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
}

/// Joins `data` (a node `name` on `port`) to the inviter of `ticket`, as
/// `stitch join` does: trust, then the home workspace.
async fn join(data: &Path, name: &str, port: u16, ticket: &stitch_net::Ticket) {
  use stitch_net::{BlobPolicy, Net, NodeState, Peers, Policy};
  let key = stitch_net::load_or_create_key(&data.join("node.key")).unwrap();
  let index = || Index::open(&data.join("index.sqlite")).unwrap();
  let state = |roots| {
    let peers_path = data.join("peers.toml");
    NodeState::new(
      name.parse().unwrap(),
      roots,
      index(),
      stitch_store::BlobStore::open(&data.join("blobs")).unwrap(),
      Peers::load(&peers_path).unwrap(),
      Some(peers_path),
      Policy {
        blobs: BlobPolicy::Lazy,
      },
    )
  };
  let endpoint = bind_on(&key, port).await;
  let net = Net::spawn(endpoint, Arc::new(state(Default::default())));
  let joined = net.join(ticket).await.unwrap();
  net.shutdown().await.unwrap();
  let repo = joined.home.expect("the inviter holds the home workspace");
  let root = RecordRoot::init(&data.join("home"), repo.parse().unwrap(), Role::Home).unwrap();
  index().refresh(&root).unwrap();
  let roots = [(root.repo().clone(), root.clone())].into_iter().collect();
  let endpoint = bind_on(&key, port).await;
  let net = Net::spawn(endpoint, Arc::new(state(roots)));
  net
    .sync_with(joined.inviter.addr().unwrap(), root.repo())
    .await
    .unwrap();
  net.shutdown().await.unwrap();
}

/// A read-only participant whose room runs on another node (a room on the
/// phone, the participant a thread of the Mac's, its turn relayed with
/// `room_turn`) asks the user too, from the node its turn runs on (live:
/// room `2026-11-17T143401Z-gamer-dp9v`, Fable refused `write_file` twice
/// with no question): allowed once (answered on the phone), the write runs;
/// "always", the thread is made writable and asks no more.
#[tokio::test(flavor = "multi_thread")]
async fn a_read_only_participant_relayed_to_another_node_asks_too() {
  relayed_participant(false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tainted_relayed_participant_is_refused_without_asking() {
  relayed_participant(true).await;
}

async fn relayed_participant(tainted: bool) {
  if !outside_any_sandbox() {
    return;
  }
  let (a, b, c1) = (write("ra.txt"), write("rb.txt"), write("rc.txt"));
  let mac_scripts = if tainted {
    scripts(&[
      ("opus", &["Ready.", &a, "Refused."]),
      ("plain", &["Taint event handled."]),
    ])
  } else {
    scripts(&[("opus", &[&a, "Wrote ra.", &b, &c1, "Wrote rb and rc."])])
  };
  let (phone_api, _phone_seen) = serve(scripts(&[])).await;
  let (mac_api, mac_seen) = serve(mac_scripts).await;
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let (phone, mac) = (d.join("phone"), d.join("mac"));
  let (phone_port, mac_port) = (free_port(), free_port());
  paired_config(&phone, "phone", phone_port, &phone_api);
  paired_config(&mac, "mac", mac_port, &mac_api);
  let phone_home = d.join("phone-home");
  let home = RecordRoot::init(&phone_home, "home".parse().unwrap(), Role::Home).unwrap();
  Index::open(&phone.join("index.sqlite"))
    .unwrap()
    .refresh(&home)
    .unwrap();
  let phone_node = restart(&phone).await;
  let mut p = Client::connect(&phone).await.unwrap();
  let Reply::Ticket(ticket) = p.request(&Request::Invite { ttl_secs: 60 }).await.unwrap() else {
    panic!()
  };
  join(&mac, "mac", mac_port, &ticket.parse().unwrap()).await;
  let mac_node = restart(&mac).await;
  let mut m = Client::connect(&mac).await.unwrap();

  let mut writer = model("claude-opus-5-5");
  writer.tools = true;
  writer.node = Some("mac".into());
  let info = json_of(
    &mut p,
    &Request::RoomCreate {
      title: Some("Relayed".into()),
      place: None,
      from_thread: None,
      participants: vec![writer],
      scopes: Vec::new(),
      mode: None,
      hop_cap: None,
      budget_usd: None,
    },
  )
  .await;
  let r = info["room"].as_str().unwrap().to_owned();
  let opus_t = info["participants"][0]["thread"]
    .as_str()
    .unwrap()
    .to_owned();
  assert_eq!(read_only_of(&mut p, &opus_t).await, true);

  if tainted {
    say(&mut p, &r, "Ready?").await;
    taint_for_room(&mut m, &opus_t).await;
    tokio::time::timeout(Duration::from_secs(90), say(&mut p, &r, "Make ra"))
      .await
      .unwrap();
    assert_write_refused(&mac_seen);
    assert!(questions(&mac.join("home")).is_empty());
    assert!(found(&d, "ra.txt").is_none());
    p.request(&Request::Stop).await.unwrap();
    phone_node.wait().await.unwrap();
    mac_node.stop().await.unwrap();
    return;
  }
  // Round one: ra.txt asked on the Mac, allowed once from the phone.
  let mut talker = Client::connect(&phone).await.unwrap();
  let room = r.clone();
  let round = tokio::spawn(async move { say(&mut talker, &room, "Make ra").await });
  let mac_home = mac.join("home");
  let qa = question_on(&mac_home, "ra.txt").await;
  assert_eq!(
    qa.fields["command"],
    "Opus (read-only, in room “Relayed”) wants to write ra.txt"
  );
  assert_eq!(qa.fields["choices"], json!(["allow", "always", "decline"]));
  assert_eq!(qa.fields["grant"], json!(["make Opus writable"]));
  assert_eq!(qa.fields["user_only"], true);
  let told = of(&mac_seen, "opus")[0].to_string();
  assert!(
    told.contains("is not refused but asked of the user"),
    "the model is told it asks: {told}"
  );
  answer_q(&mut p, qa.id.as_str(), true, false, None).await;
  let (_, stop) = tokio::time::timeout(Duration::from_secs(90), round)
    .await
    .expect("round one ends")
    .unwrap();
  assert_eq!(stop, "end_turn");
  let ra = found(&d, "ra.txt").expect("ra.txt written");
  assert_eq!(std::fs::read_to_string(ra).unwrap(), "ra.txt!");
  assert_eq!(
    read_only_of(&mut m, &opus_t).await,
    true,
    "allowed once only"
  );
  // Noted by the Mac, which asked, into the room the phone runs.
  assert_eq!(
    notes(&mut p, &r, 1).await,
    ["[Opus was allowed to write ra.txt]"]
  );

  // Round two: rb.txt "always", then rc.txt asks nothing.
  let mut talker = Client::connect(&phone).await.unwrap();
  let room = r.clone();
  let round = tokio::spawn(async move { say(&mut talker, &room, "Two more").await });
  let qb = question_on(&mac_home, "rb.txt").await;
  answer_q(&mut p, qb.id.as_str(), true, true, None).await;
  let (_, stop) = tokio::time::timeout(Duration::from_secs(90), round)
    .await
    .expect("round two ends")
    .unwrap();
  assert_eq!(stop, "end_turn");
  assert!(found(&d, "rb.txt").is_some());
  assert!(found(&d, "rc.txt").is_some());
  assert!(
    !questions(&mac_home).iter().any(|q| q.fields["command"]
      .as_str()
      .is_some_and(|c| c.contains("rc.txt"))),
    "writable: rc.txt asked nothing"
  );
  assert_eq!(read_only_of(&mut m, &opus_t).await, false, "made writable");
  assert_eq!(
    notes(&mut p, &r, 2).await[1],
    "[Opus was allowed to write rb.txt, and made writable]"
  );
  // The room's line holds the notes and every reply: not forked.
  let (es, _) = entries(&mut p, &r).await;
  let said: Vec<&str> = es.iter().filter_map(|e| e["text"].as_str()).collect();
  for want in ["Wrote ra.", "Wrote rb and rc.", "Make ra", "Two more"] {
    assert!(said.iter().any(|t| t.contains(want)), "{want}: {said:?}");
  }
  p.request(&Request::Stop).await.unwrap();
  phone_node.wait().await.unwrap();
  mac_node.stop().await.unwrap();
}

/// The texts of a transcript's entries that are not notes, in order.
fn said_in(es: &[Value]) -> Vec<String> {
  es.iter()
    .filter(|e| e["kind"] != "note")
    .filter_map(|e| e["text"].as_str().map(str::to_owned))
    .collect()
}

/// A reply owed by a participant on another node, whose turn the room
/// stopped following before it ended (live: a room on the phone, its
/// participant a thread of another machine that worked for 22 minutes
/// while the phone's app slept, and its reply never reached the room until
/// the user asked again): kept owed in the room, written into it once it
/// is here (the phone's node back), exactly once, before the next message,
/// so the next round's relay carries it in its place.
#[tokio::test(flavor = "multi_thread")]
async fn a_reply_owed_by_another_node_reaches_the_room_once_it_comes() {
  let mac_scripts = scripts(&[("opus", &["WAIT:4:Opus late answer.", "Opus round two."])]);
  let (phone_api, phone_seen) =
    serve(scripts(&[("sonnet", &["Sonnet one.", "Sonnet two."])])).await;
  let (mac_api, mac_seen) = serve(mac_scripts).await;
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let (phone, mac) = (d.join("phone"), d.join("mac"));
  let (phone_port, mac_port) = (free_port(), free_port());
  paired_config(&phone, "phone", phone_port, &phone_api);
  paired_config(&mac, "mac", mac_port, &mac_api);
  let phone_home = d.join("phone-home");
  let home = RecordRoot::init(&phone_home, "home".parse().unwrap(), Role::Home).unwrap();
  Index::open(&phone.join("index.sqlite"))
    .unwrap()
    .refresh(&home)
    .unwrap();
  let phone_node = restart(&phone).await;
  let mut p = Client::connect(&phone).await.unwrap();
  let Reply::Ticket(ticket) = p.request(&Request::Invite { ttl_secs: 60 }).await.unwrap() else {
    panic!()
  };
  join(&mac, "mac", mac_port, &ticket.parse().unwrap()).await;
  let mac_node = restart(&mac).await;
  let mut m = Client::connect(&mac).await.unwrap();

  let mut remote = model("claude-opus-5-5");
  remote.node = Some("mac".into());
  let info = json_of(
    &mut p,
    &Request::RoomCreate {
      title: Some("Owed".into()),
      place: None,
      from_thread: None,
      participants: vec![remote, model("claude-sonnet-5-5")],
      scopes: Vec::new(),
      mode: None,
      hop_cap: None,
      budget_usd: None,
    },
  )
  .await;
  let r = info["room"].as_str().unwrap().to_owned();
  let opus_t = info["participants"][0]["thread"]
    .as_str()
    .unwrap()
    .to_owned();

  // Round one: Opus works on the Mac; the phone's node stops meanwhile
  // (its app killed while it slept), its round with it.
  let mut talker = Client::connect(&phone).await.unwrap();
  let room = r.clone();
  let round = tokio::spawn(async move {
    let _ = talker
      .chat(&chat(Some(&room), "Plan it", None), |_| None)
      .await;
  });
  for _ in 0..600 {
    if !of(&mac_seen, "opus").is_empty() {
      break;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
  }
  assert_eq!(
    of(&mac_seen, "opus").len(),
    1,
    "Opus's turn runs on the Mac"
  );
  p.request(&Request::Stop).await.unwrap();
  phone_node.wait().await.unwrap();
  let _ = round.await;

  // Its turn ends there, answered in its own thread.
  let mut answered = false;
  for _ in 0..400 {
    let (es, _) = entries(&mut m, &opus_t).await;
    if said_in(&es).iter().any(|t| t == "Opus late answer.") {
      answered = true;
      break;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
  }
  assert!(answered, "Opus answered on the Mac");

  // The phone back: the owed reply comes into the room, once.
  let phone_node = restart(&phone).await;
  let mut p = Client::connect(&phone).await.unwrap();
  let mut got = Vec::new();
  for _ in 0..1200 {
    let (es, _) = entries(&mut p, &r).await;
    got = said_in(&es);
    if got.iter().any(|t| t == "Opus late answer.") {
      break;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
  }
  // (Sonnet may have spoken before the phone's node stopped: its round
  // lost touch with the Mac first.)
  assert_eq!(got.first().map(String::as_str), Some("Plan it"), "{got:?}");
  assert_eq!(
    got.last().map(String::as_str),
    Some("Opus late answer."),
    "{got:?}"
  );
  // The round went on: the room keeps the note of why Opus's reply came
  // late, not only its live line.
  if got.iter().any(|t| t == "Sonnet one.") {
    assert_eq!(
      notes(&mut p, &r, 1).await,
      [
        "[Opus did not answer in time: it runs on mac, and its reply is written here when it comes]"
      ]
    );
  }
  let (es, _) = entries(&mut p, &r).await;
  let late = es
    .iter()
    .find(|e| e["text"] == "Opus late answer.")
    .unwrap();
  assert_eq!(late["speaker"]["slug"], "opus", "{late}");

  // The next round: the late reply before the new message in Sonnet's
  // relay, never in Opus's own; written once.
  let (_, stop) = tokio::time::timeout(Duration::from_secs(90), say(&mut p, &r, "Next?"))
    .await
    .expect("round two ends");
  assert_eq!(stop, "end_turn");
  let sonnet = of(&phone_seen, "sonnet")
    .iter()
    .map(last_user)
    .find(|t| t.contains("Next?"))
    .expect("Sonnet relayed round two");
  let (late_at, next_at) = (
    sonnet.find("Opus late answer.").expect("{sonnet}"),
    sonnet.find("Next?").unwrap(),
  );
  assert!(late_at < next_at, "{sonnet}");
  let opus2 = last_user(&of(&mac_seen, "opus")[1]);
  assert!(opus2.contains("Next?"), "{opus2}");
  assert!(!opus2.contains("Opus late answer."), "not its own: {opus2}");
  let (es, _) = entries(&mut p, &r).await;
  let said = said_in(&es);
  assert_eq!(
    said.iter().filter(|t| *t == "Opus late answer.").count(),
    1,
    "{said:?}"
  );
  let at = |want: &str| said.iter().position(|t| t == want).expect(want);
  assert!(at("Opus late answer.") < at("Next?"), "{said:?}");
  assert!(at("Next?") < at("Opus round two."), "{said:?}");
  p.request(&Request::Stop).await.unwrap();
  phone_node.wait().await.unwrap();
  mac_node.stop().await.unwrap();
}

/// A participant whose node is out of reach when its turn comes (live: a
/// phone just awake on a poor network, the node up all along) is waited
/// for: the next one speaks after its reply, with it in its relay, and the
/// room keeps no note of it.
#[tokio::test(flavor = "multi_thread")]
async fn a_round_waits_for_a_participants_node_out_of_reach() {
  let mac_scripts = scripts(&[("opus", &["Opus one."])]);
  let (phone_api, phone_seen) = serve(scripts(&[("sonnet", &["Sonnet one."])])).await;
  let (mac_api, _) = serve(mac_scripts).await;
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let (phone, mac) = (d.join("phone"), d.join("mac"));
  let (phone_port, mac_port) = (free_port(), free_port());
  paired_config(&phone, "phone", phone_port, &phone_api);
  paired_config(&mac, "mac", mac_port, &mac_api);
  let phone_home = d.join("phone-home");
  let home = RecordRoot::init(&phone_home, "home".parse().unwrap(), Role::Home).unwrap();
  Index::open(&phone.join("index.sqlite"))
    .unwrap()
    .refresh(&home)
    .unwrap();
  let phone_node = restart(&phone).await;
  let mut p = Client::connect(&phone).await.unwrap();
  let Reply::Ticket(ticket) = p.request(&Request::Invite { ttl_secs: 60 }).await.unwrap() else {
    panic!()
  };
  join(&mac, "mac", mac_port, &ticket.parse().unwrap()).await;
  let mac_node = restart(&mac).await;

  let mut remote = model("claude-opus-5-5");
  remote.node = Some("mac".into());
  let info = json_of(
    &mut p,
    &Request::RoomCreate {
      title: Some("Patient".into()),
      place: None,
      from_thread: None,
      participants: vec![remote, model("claude-sonnet-5-5")],
      scopes: Vec::new(),
      mode: None,
      hop_cap: None,
      budget_usd: None,
    },
  )
  .await;
  let r = info["room"].as_str().unwrap().to_owned();
  mac_node.stop().await.unwrap();

  let mut talker = Client::connect(&phone).await.unwrap();
  let room = r.clone();
  let round = tokio::spawn(async move { say(&mut talker, &room, "Plan it").await });
  // Longer than one try to reach it takes.
  tokio::time::sleep(Duration::from_secs(12)).await;
  assert!(of(&phone_seen, "sonnet").is_empty(), "Sonnet waits");
  let mac_node = restart(&mac).await;
  let (_, stop) = tokio::time::timeout(Duration::from_secs(120), round)
    .await
    .expect("the round ends")
    .unwrap();
  assert_eq!(stop, "end_turn");
  let (es, _) = entries(&mut p, &r).await;
  assert_eq!(said_in(&es), ["Plan it", "Opus one.", "Sonnet one."]);
  assert!(es.iter().all(|e| e["kind"] != "note"), "{es:?}");
  let sonnet = last_user(&of(&phone_seen, "sonnet")[0]);
  assert!(sonnet.contains("Opus one."), "{sonnet}");
  p.request(&Request::Stop).await.unwrap();
  phone_node.wait().await.unwrap();
  mac_node.stop().await.unwrap();
}

/// While a round waits for a node out of reach, the user's next message
/// ends the wait: a round of its own, at once.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_ends_the_wait_for_a_node_out_of_reach() {
  let mac_scripts = scripts(&[("opus", &["Opus one."])]);
  let (phone_api, phone_seen) = serve(scripts(&[("sonnet", &["Sonnet one."])])).await;
  let (mac_api, _) = serve(mac_scripts).await;
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let (phone, mac) = (d.join("phone"), d.join("mac"));
  let (phone_port, mac_port) = (free_port(), free_port());
  paired_config(&phone, "phone", phone_port, &phone_api);
  paired_config(&mac, "mac", mac_port, &mac_api);
  let phone_home = d.join("phone-home");
  let home = RecordRoot::init(&phone_home, "home".parse().unwrap(), Role::Home).unwrap();
  Index::open(&phone.join("index.sqlite"))
    .unwrap()
    .refresh(&home)
    .unwrap();
  let phone_node = restart(&phone).await;
  let mut p = Client::connect(&phone).await.unwrap();
  let Reply::Ticket(ticket) = p.request(&Request::Invite { ttl_secs: 60 }).await.unwrap() else {
    panic!()
  };
  join(&mac, "mac", mac_port, &ticket.parse().unwrap()).await;
  let mac_node = restart(&mac).await;

  let mut remote = model("claude-opus-5-5");
  remote.node = Some("mac".into());
  let info = json_of(
    &mut p,
    &Request::RoomCreate {
      title: Some("Impatient".into()),
      place: None,
      from_thread: None,
      participants: vec![remote, model("claude-sonnet-5-5")],
      scopes: Vec::new(),
      mode: None,
      hop_cap: None,
      budget_usd: None,
    },
  )
  .await;
  let r = info["room"].as_str().unwrap().to_owned();
  mac_node.stop().await.unwrap();

  let mut talker = Client::connect(&phone).await.unwrap();
  let room = r.clone();
  let round = tokio::spawn(async move { say(&mut talker, &room, "Plan it").await });
  // Longer than one try to reach it takes.
  tokio::time::sleep(Duration::from_secs(10)).await;
  assert!(of(&phone_seen, "sonnet").is_empty(), "Sonnet waits");
  let mut other = Client::connect(&phone).await.unwrap();
  let (_, stop) = tokio::time::timeout(
    Duration::from_secs(60),
    say(&mut other, &r, "@sonnet you then"),
  )
  .await
  .expect("not waited for any longer");
  assert_eq!(stop, "woven");
  round.await.unwrap();
  let (es, _) = entries(&mut p, &r).await;
  assert_eq!(said_in(&es), ["Plan it", "@sonnet you then", "Sonnet one."]);
  p.request(&Request::Stop).await.unwrap();
  phone_node.wait().await.unwrap();
}

/// A room's relay to a participant at work on something else on another
/// node is a turn of its own there, after that one: woven into it, the
/// room never had the reply (live: a participant's answer missing, only
/// the first line of the one before it written).
#[tokio::test(flavor = "multi_thread")]
async fn a_relay_to_a_participant_at_work_elsewhere_is_answered_in_the_room() {
  let (phone_api, _) = serve(scripts(&[])).await;
  let (mac_api, mac_seen) = serve(scripts(&[
    ("plain", &["WAIT:4:Done alone."]),
    ("opus", &["For the room."]),
  ]))
  .await;
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let (phone, mac) = (d.join("phone"), d.join("mac"));
  let (phone_port, mac_port) = (free_port(), free_port());
  paired_config(&phone, "phone", phone_port, &phone_api);
  paired_config(&mac, "mac", mac_port, &mac_api);
  let phone_home = d.join("phone-home");
  let home = RecordRoot::init(&phone_home, "home".parse().unwrap(), Role::Home).unwrap();
  Index::open(&phone.join("index.sqlite"))
    .unwrap()
    .refresh(&home)
    .unwrap();
  let phone_node = restart(&phone).await;
  let mut p = Client::connect(&phone).await.unwrap();
  let Reply::Ticket(ticket) = p.request(&Request::Invite { ttl_secs: 60 }).await.unwrap() else {
    panic!()
  };
  join(&mac, "mac", mac_port, &ticket.parse().unwrap()).await;
  let mac_node = restart(&mac).await;

  let mut remote = model("claude-opus-5-5");
  remote.node = Some("mac".into());
  let info = json_of(
    &mut p,
    &Request::RoomCreate {
      title: Some("Busy".into()),
      place: None,
      from_thread: None,
      participants: vec![remote],
      scopes: Vec::new(),
      mode: None,
      hop_cap: None,
      budget_usd: None,
    },
  )
  .await;
  let r = info["room"].as_str().unwrap().to_owned();
  let opus_t = info["participants"][0]["thread"]
    .as_str()
    .unwrap()
    .to_owned();
  // The Mac has the thread, then works on it alone.
  let mut m = Client::connect(&mac).await.unwrap();
  let mut here = false;
  for _ in 0..200 {
    if matches!(
      m.request(&Request::Transcript {
        thread: opus_t.clone(),
        after: None,
        before: None,
        tail: None
      })
      .await,
      Ok(Reply::Lines(_))
    ) {
      here = true;
      break;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
  }
  assert!(here, "the participant's thread is on the Mac");
  let t = opus_t.clone();
  let alone = tokio::spawn(async move {
    let _ = m.chat(&chat(Some(&t), "Look alone", None), |_| None).await;
  });
  for _ in 0..200 {
    if !mac_seen.lock().unwrap().is_empty() {
      break;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
  }
  let (_, stop) = tokio::time::timeout(Duration::from_secs(60), say(&mut p, &r, "Plan it"))
    .await
    .expect("the round ends");
  assert_eq!(stop, "end_turn");
  alone.await.unwrap();
  let (es, _) = entries(&mut p, &r).await;
  assert_eq!(said_in(&es), ["Plan it", "For the room."]);
  p.request(&Request::Stop).await.unwrap();
  phone_node.wait().await.unwrap();
  mac_node.stop().await.unwrap();
}

/// A spawned participant's title.
async fn title_of(c: &mut Client, thread: &str) -> String {
  let row = json_of(
    c,
    &Request::Threads {
      status: None,
      since: None,
      limit: None,
      thread: Some(thread.into()),
      place: None,
      forest: None,
    },
  )
  .await;
  row["threads"][0]["title"]
    .as_str()
    .unwrap_or_default()
    .to_owned()
}

async fn loose(c: &mut Client) -> String {
  match c
    .request(&Request::LooseEnds {
      check: true,
      dismiss: None,
    })
    .await
    .unwrap()
  {
    Reply::Lines(l) => l.join("\n"),
    other => panic!("{other:?}"),
  }
}

#[tokio::test(flavor = "multi_thread")]
async fn participants_are_named_after_the_room_and_left_out_of_loose_ends() {
  let s = scripts(&[
    ("opus", &["Opus says ship it.", "Opus again."]),
    ("gpt", &["GPT agrees."]),
    // The loose ends' judgements, the direct turn, and the non-user turn.
    (
      "plain",
      &[
        "{\"verdict\": \"done\", \"line\": \"Shipped\"}",
        "Because.",
        "{\"verdict\": \"done\", \"line\": \"Explained\"}",
        "Report noted.",
      ],
    ),
  ]);
  let (base, _seen) = serve(s).await;
  let node = Node::start(&base).await;
  let mut c = node.client().await;
  let mut gpt = model("claude-opus-5-5");
  gpt.slug = Some("gpt".into());
  let info = json_of(
    &mut c,
    &Request::RoomCreate {
      title: Some("Review".into()),
      place: None,
      from_thread: None,
      participants: vec![model("claude-opus-5-5"), gpt],
      scopes: Vec::new(),
      mode: None,
      hop_cap: None,
      budget_usd: None,
    },
  )
  .await;
  let r = info["room"].as_str().unwrap().to_owned();
  let ps = info["participants"].as_array().unwrap();
  assert_eq!(ps[1]["name"], "GPT", "{info}");
  let opus = ps[0]["thread"].as_str().unwrap().to_owned();
  let gpt = ps[1]["thread"].as_str().unwrap().to_owned();
  assert_eq!(title_of(&mut c, &opus).await, "Opus · Review");
  assert_eq!(title_of(&mut c, &gpt).await, "GPT · Review");

  // Renamed, the room takes its participants along; one the user named
  // keeps its name.
  c.request(&Request::Rename {
    thread: gpt.clone(),
    title: "My GPT".into(),
  })
  .await
  .unwrap();
  c.request(&Request::Rename {
    thread: r.clone(),
    title: "Ship review".into(),
  })
  .await
  .unwrap();
  assert_eq!(title_of(&mut c, &opus).await, "Opus · Ship review");
  assert_eq!(title_of(&mut c, &gpt).await, "My GPT");

  // A round: the room is a loose end, its participants are not.
  say(&mut c, &r, "Ship?").await;
  let said = loose(&mut c).await;
  assert!(said.contains("Judged 1 of 1 conversation "), "{said}");

  // Written into directly, a participant is a conversation of its own.
  c.chat(&chat(Some(&opus), "Just you: why?", None), |_| None)
    .await
    .unwrap();
  let said = loose(&mut c).await;
  assert!(said.contains("Judged 1 of 1 conversation "), "{said}");

  // A non-user message (e.g. a report or another thread) waking a participant
  // does not turn it into a loose end of its own.
  c.request(&Request::Send {
    thread: gpt.clone(),
    text: "Report: check passed.".into(),
    from: Some(opus.clone()),
    keep: true,
    interject: false,
    scopes: Vec::new(),
  })
  .await
  .unwrap();
  let mut woke = false;
  for _ in 0..120 {
    let (es, _) = entries(&mut c, &gpt).await;
    if es.iter().any(|e| e["text"] == "Report noted.") {
      woke = true;
      break;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
  }
  assert!(woke, "gpt answered the non-user message");
  let said = loose(&mut c).await;
  assert!(said.contains("Nothing to judge"), "{said}");
  node.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn compacting_a_room_keeps_it_a_room_with_fresh_participants_and_attributed_summary() {
  let s = scripts(&[
    (
      "opus",
      &[
        "Opus round one.",
        "Opus round two.",
        "Opus after compact.",
        "Opus round four.",
      ],
    ),
    (
      "sonnet",
      &[
        "Sonnet round one.",
        "Sonnet round two.",
        "Sonnet after compact.",
        "Sonnet round four.",
      ],
    ),
    (
      "plain",
      &["Summary: Opus and Sonnet discussed round one together."],
    ),
  ]);
  let (base, seen) = serve(s).await;
  let node = Node::start(&base).await;
  let mut c = node.client().await;
  let info = room(
    &mut c,
    &["claude-opus-5-5", "claude-sonnet-5-5", "claude-haiku-5-5"],
    Some("parallel"),
    Some(1),
  )
  .await;
  let r1 = info["room"].as_str().unwrap().to_owned();
  // Mute haiku so we verify muted state carries over across compaction.
  let updated = json_of(
    &mut c,
    &Request::RoomUpdate {
      thread: r1.clone(),
      add: Vec::new(),
      remove: Vec::new(),
      mute: vec!["haiku".into()],
      unmute: Vec::new(),
      mode: None,
      hop_cap: None,
    },
  )
  .await;
  let old_threads: Vec<String> = updated["participants"]
    .as_array()
    .unwrap()
    .iter()
    .map(|p| p["thread"].as_str().unwrap().to_owned())
    .collect();

  // Two rounds: 6 messages total (u1, opus1, sonnet1, u2, opus2, sonnet2).
  say(&mut c, &r1, "First question").await;
  say(&mut c, &r1, "Second question").await;

  // Compact: summarize + keep last 3 messages (u2, opus2, sonnet2).
  let Reply::Forked(r2) = c
    .request(&Request::Fork {
      thread: r1.clone(),
      upto: None,
      last: Some(3),
      no_attachments: false,
      no_tools: false,
      summarize: true,
      as_chat: false,
    })
    .await
    .unwrap()
  else {
    panic!("expected Reply::Forked");
  };
  assert_ne!(r1, r2);

  // The summarizer saw attributed, merged speaker replies from round one.
  let plain_calls = of(&seen, "plain");
  assert_eq!(plain_calls.len(), 1);
  let sum_msgs = plain_calls[0]["messages"].as_array().unwrap();
  // User ("First question") -> single merged Assistant -> User (SUMMARY_PROMPT).
  assert_eq!(sum_msgs.len(), 3, "{sum_msgs:?}");
  assert_eq!(sum_msgs[0]["role"], "user");
  assert_eq!(sum_msgs[1]["role"], "assistant");
  let sum_asst = sum_msgs[1].to_string();
  assert!(
    sum_asst.contains("[opus · anthropic/claude-opus-5-5]: Opus round one."),
    "{sum_asst}"
  );
  assert!(
    sum_asst.contains("[sonnet · anthropic/claude-sonnet-5-5]: Sonnet round one."),
    "{sum_asst}"
  );

  // r2 is still a room with the same policy, slugs, muted flags, and fresh participant threads.
  let info2 = json_of(&mut c, &Request::RoomInfo { thread: r2.clone() }).await;
  assert_eq!(info2["mode"], "parallel");
  assert_eq!(info2["hop_cap"], 1);
  // Asking RoomInfo on the old room ID follows the compaction chain to r2.
  let via_old = json_of(&mut c, &Request::RoomInfo { thread: r1.clone() }).await;
  assert_eq!(via_old["room"], r2);
  let new_parts = info2["participants"].as_array().unwrap();
  assert_eq!(new_parts.len(), 3);
  assert_eq!(new_parts[0]["slug"], "opus");
  assert_eq!(new_parts[0]["muted"], false);
  assert_eq!(new_parts[1]["slug"], "sonnet");
  assert_eq!(new_parts[1]["muted"], false);
  assert_eq!(new_parts[2]["slug"], "haiku");
  assert_eq!(new_parts[2]["muted"], true);
  for (old, p) in old_threads.iter().zip(new_parts) {
    assert_ne!(
      old,
      p["thread"].as_str().unwrap(),
      "compacted room spawns fresh participant threads"
    );
  }

  // Transcript shows the compacted divider without a bogus 0k window, and carries `room`.
  let (es, tr) = entries(&mut c, &r2).await;
  assert_eq!(tr["room"]["room"], r2);
  let divider = es
    .iter()
    .find(|e| e["kind"] == "compacted")
    .expect("compacted divider");
  assert_eq!(divider["said"], "compacted here: summary + last 3 messages");

  // Sending round 3 (even via old ID r1!) runs on r2: fresh participants get
  // the summary + kept round 2 messages + round 3 question.
  say(&mut c, &r1, "Third question").await;
  let opus_calls = of(&seen, "opus");
  assert_eq!(opus_calls.len(), 3);
  let r3_prompt = opus_calls[2]["messages"].to_string();
  assert!(
    r3_prompt.contains("[Stitch]: [This conversation continues an earlier one."),
    "{r3_prompt}"
  );
  assert!(
    r3_prompt.contains("Summary: Opus and Sonnet discussed round one together."),
    "{r3_prompt}"
  );
  assert!(r3_prompt.contains("Second question"), "{r3_prompt}");
  assert!(
    r3_prompt.contains("[Opus · anthropic/claude-opus-5-5]: Opus round two."),
    "{r3_prompt}"
  );
  assert!(r3_prompt.contains("Third question"), "{r3_prompt}");
  assert!(!r3_prompt.contains("First question"), "{r3_prompt}");

  // Round 4 relays only round 3's replies + round 4 (no past:* / m* cursor collision).
  say(&mut c, &r2, "Fourth question").await;
  let opus_calls = of(&seen, "opus");
  assert_eq!(opus_calls.len(), 4);
  let last_msg = opus_calls[3]["messages"]
    .as_array()
    .unwrap()
    .last()
    .unwrap()
    .to_string();
  assert!(last_msg.contains("Sonnet after compact."), "{last_msg}");
  assert!(last_msg.contains("Fourth question"), "{last_msg}");
  assert!(
    !last_msg.contains("Summary: Opus and Sonnet"),
    "summary must not be re-relayed on turn 2: {last_msg}"
  );
  assert!(
    !last_msg.contains("Second question"),
    "kept history must not be re-relayed on turn 2: {last_msg}"
  );
  node.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn forking_a_room_stays_a_room_and_as_chat_distills_into_one_to_one() {
  let s = scripts(&[
    (
      "opus",
      &["Opus round one.", "Opus round two.", "Opus in forked room."],
    ),
    (
      "sonnet",
      &[
        "Sonnet round one.",
        "Sonnet round two.",
        "Sonnet in forked room.",
      ],
    ),
    (
      "plain",
      &[
        "Room summary for forked room.",
        "Room summary for 1:1 chat.",
        "One-to-one continuation answer.",
      ],
    ),
  ]);
  let (base, seen) = serve(s).await;
  let node = Node::start(&base).await;
  let mut c = node.client().await;
  let info = room(
    &mut c,
    &["claude-opus-5-5", "claude-sonnet-5-5"],
    None,
    None,
  )
  .await;
  let r1 = info["room"].as_str().unwrap().to_owned();

  say(&mut c, &r1, "Round one").await;
  say(&mut c, &r1, "Round two").await;

  // 1. Summarize & continue (as_chat = false) creates a separate room.
  let Reply::Forked(r_fork) = c
    .request(&Request::Fork {
      thread: r1.clone(),
      upto: None,
      last: None,
      no_attachments: false,
      no_tools: false,
      summarize: true,
      as_chat: false,
    })
    .await
    .unwrap()
  else {
    panic!("expected Reply::Forked");
  };
  assert_ne!(r1, r_fork);
  let fork_info = json_of(
    &mut c,
    &Request::RoomInfo {
      thread: r_fork.clone(),
    },
  )
  .await;
  assert_eq!(fork_info["room"], r_fork);
  assert_eq!(fork_info["participants"].as_array().unwrap().len(), 2);
  // Original room is NOT compacted away.
  let orig_info = json_of(&mut c, &Request::RoomInfo { thread: r1.clone() }).await;
  assert_eq!(orig_info["room"], r1);

  say(&mut c, &r_fork, "Continue in forked room").await;
  let opus_calls = of(&seen, "opus");
  assert_eq!(opus_calls.len(), 3);
  let fork_prompt = opus_calls[2]["messages"].to_string();
  assert!(
    fork_prompt.contains("Room summary for forked room."),
    "{fork_prompt}"
  );
  assert!(
    fork_prompt.contains("Continue in forked room"),
    "{fork_prompt}"
  );

  // 2. Summarize + last 3 into a 1:1 chat (as_chat = true): stays a separate
  // fork (never compacts/hides r1!), creates a normal 1:1 chat with speaker attribution.
  let Reply::Forked(chat_id) = c
    .request(&Request::Fork {
      thread: r1.clone(),
      upto: None,
      last: Some(3),
      no_attachments: false,
      no_tools: false,
      summarize: true,
      as_chat: true,
    })
    .await
    .unwrap()
  else {
    panic!("expected Reply::Forked");
  };
  // r1 is still its own active room (not compacted away).
  let orig_after = json_of(&mut c, &Request::RoomInfo { thread: r1.clone() }).await;
  assert_eq!(orig_after["room"], r1);
  // chat_id is NOT a room.
  assert!(
    matches!(
      c.request(&Request::RoomInfo {
        thread: chat_id.clone()
      })
      .await,
      Ok(Reply::Error(_)) | Err(_)
    ),
    "1:1 fork must not be a room"
  );
  // Transcript has no `room`, links `forked_from` to r1, and labels ancestor speakers by name.
  let (es, tr) = entries(&mut c, &chat_id).await;
  assert!(tr.get("room").is_none_or(Value::is_null), "{tr}");
  assert_eq!(tr["forked_from"]["thread"], r1);
  assert!(
    es.iter()
      .any(|e| e["ancestor"] == true && e["speaker"]["name"] == "Opus"),
    "ancestor room messages keep participant display name: {es:?}"
  );

  // Chatting in the 1:1 fork sends the summary + attributed, merged room replies + new message.
  let done = c
    .chat(&chat(Some(&chat_id), "Now just you: decide.", None), |_| {
      None
    })
    .await
    .unwrap();
  assert!(matches!(done, Reply::ChatDone { .. }), "{done:?}");
  let plain_calls = of(&seen, "plain");
  assert_eq!(plain_calls.len(), 3);
  let chat_msgs = plain_calls[2]["messages"].as_array().unwrap();
  let chat_dump = serde_json::to_string(chat_msgs).unwrap();
  assert!(
    chat_dump.contains("Room summary for 1:1 chat."),
    "{chat_dump}"
  );
  assert!(
    chat_dump.contains("[opus · anthropic/claude-opus-5-5]: Opus round two."),
    "{chat_dump}"
  );
  assert!(
    chat_dump.contains("[sonnet · anthropic/claude-sonnet-5-5]: Sonnet round two."),
    "{chat_dump}"
  );
  assert!(chat_dump.contains("Now just you: decide."), "{chat_dump}");
  // Strict alternation: no two consecutive assistant turns.
  for pair in chat_msgs.windows(2) {
    assert!(
      !(pair[0]["role"] == "assistant" && pair[1]["role"] == "assistant"),
      "consecutive assistant turns must be merged: {chat_msgs:?}"
    );
  }
  node.stop().await;
}

// ---------------------------------------------------------------------
// Rounds run by another node (design §2.27, 2026-12-25). A test's nodes
// all run programs, so the room is set to run on the Mac (`runs-on`); which
// node a phone picks by itself is `rooms::tests`'.

/// A phone and a Mac, paired, and a room made on the phone with Opus and
/// Sonnet running on the Mac, set to run there.
struct Hosted {
  _dir: tempfile::TempDir,
  phone: std::path::PathBuf,
  mac: std::path::PathBuf,
  phone_node: Option<stitch_node::NodeHandle>,
  mac_node: Option<stitch_node::NodeHandle>,
  phone_seen: Seen,
  mac_seen: Seen,
  room: String,
}

impl Hosted {
  async fn start(mac_scripts: Scripts) -> Hosted {
    let mut h = Hosted::unset(mac_scripts).await;
    h.on_mac().await;
    h
  }

  /// The same, the room not set to run anywhere.
  async fn unset(mac_scripts: Scripts) -> Hosted {
    let (phone_api, phone_seen) = serve(scripts(&[])).await;
    let (mac_api, mac_seen) = serve(mac_scripts).await;
    let dir = tempfile::tempdir().unwrap();
    let d = std::fs::canonicalize(dir.path()).unwrap();
    let (phone, mac) = (d.join("phone"), d.join("mac"));
    let (phone_port, mac_port) = (free_port(), free_port());
    paired_config(&phone, "phone", phone_port, &phone_api);
    paired_config(&mac, "mac", mac_port, &mac_api);
    let phone_home = d.join("phone-home");
    let home = RecordRoot::init(&phone_home, "home".parse().unwrap(), Role::Home).unwrap();
    Index::open(&phone.join("index.sqlite"))
      .unwrap()
      .refresh(&home)
      .unwrap();
    let phone_node = restart(&phone).await;
    let mut p = Client::connect(&phone).await.unwrap();
    let Reply::Ticket(ticket) = p.request(&Request::Invite { ttl_secs: 60 }).await.unwrap() else {
      panic!()
    };
    join(&mac, "mac", mac_port, &ticket.parse().unwrap()).await;
    let mac_node = restart(&mac).await;
    let there = |m: &str| {
      let mut m = model(m);
      m.node = Some("mac".into());
      m
    };
    let info = json_of(
      &mut p,
      &Request::RoomCreate {
        title: Some("Hosted".into()),
        place: None,
        from_thread: None,
        participants: vec![there("claude-opus-5-5"), there("claude-sonnet-5-5")],
        scopes: Vec::new(),
        mode: None,
        hop_cap: None,
        budget_usd: None,
      },
    )
    .await;
    Hosted {
      _dir: dir,
      phone,
      mac,
      phone_node: Some(phone_node),
      mac_node: Some(mac_node),
      phone_seen,
      mac_seen,
      room: info["room"].as_str().unwrap().to_owned(),
    }
  }

  /// Sets the room to run on the Mac, once the phone reaches it.
  async fn on_mac(&mut self) {
    let mut p = self.phone().await;
    for _ in 0..100 {
      let Reply::Lines(said) = p
        .request(&Request::RunOn {
          thread: self.room.clone(),
          node: Some("mac".into()),
        })
        .await
        .unwrap()
      else {
        panic!()
      };
      assert!(said[0].starts_with("Room "), "{said:?}");
      if !said[0].contains("not reached") {
        return;
      }
      tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("the Mac is not reached");
  }

  async fn phone(&self) -> Client {
    Client::connect(&self.phone).await.unwrap()
  }

  async fn mac(&self) -> Client {
    Client::connect(&self.mac).await.unwrap()
  }

  /// A chat in the room on the phone, in the background.
  fn says(&self, text: &str) -> tokio::task::JoinHandle<Option<(Vec<String>, String)>> {
    let (phone, room, text) = (self.phone.clone(), self.room.clone(), text.to_owned());
    tokio::spawn(async move {
      let mut c = Client::connect(&phone).await.ok()?;
      let mut notes = Vec::new();
      let done = c
        .chat(&chat(Some(&room), &text, None), |r| {
          if let Reply::Note(n) = r {
            notes.push(n.clone());
          }
          None
        })
        .await
        .ok()?;
      let Reply::ChatDone { stop, .. } = done else {
        panic!("{done:?}")
      };
      Some((notes, stop))
    })
  }

  /// Waits until the Mac's model was asked `n` times for `who`.
  async fn asked(&self, who: &str, n: usize) {
    for _ in 0..600 {
      if of(&self.mac_seen, who).len() >= n {
        return;
      }
      tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("{who} asked {} times", of(&self.mac_seen, who).len());
  }

  /// Waits until a node's room says exactly `want`.
  async fn reads(&self, c: &mut Client, want: &[&str]) {
    let mut got = Vec::new();
    for _ in 0..900 {
      got = match c
        .request(&Request::Transcript {
          thread: self.room.clone(),
          after: None,
          before: None,
          tail: None,
        })
        .await
      {
        Ok(Reply::Lines(l)) => {
          let v: Value = serde_json::from_str(&l[0]).unwrap();
          said_in(v["entries"].as_array().unwrap())
        }
        _ => Vec::new(),
      };
      if got == want {
        return;
      }
      tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("{want:?} expected, got {got:?}");
  }

  async fn stop_phone(&mut self) {
    self.phone_node.take().unwrap().stop().await.unwrap();
  }

  async fn start_phone(&mut self) {
    self.phone_node = Some(restart(&self.phone).await);
  }

  async fn stop_mac(&mut self) {
    self.mac_node.take().unwrap().stop().await.unwrap();
  }

  async fn start_mac(&mut self) {
    self.mac_node = Some(restart(&self.mac).await);
  }

  /// The assignments the phone wrote.
  fn assignments(&self) -> Vec<stitch_store::IndexedRecord> {
    Index::open(&self.phone.join("index.sqlite"))
      .unwrap()
      .records(Some("assignment"))
      .unwrap()
  }

  async fn end(mut self) {
    if self.phone_node.is_some() {
      self.stop_phone().await;
    }
    if self.mac_node.is_some() {
      self.stop_mac().await;
    }
  }
}

async fn ended<T>(round: tokio::task::JoinHandle<Option<T>>) -> T {
  tokio::time::timeout(Duration::from_secs(90), round)
    .await
    .expect("the round ends")
    .unwrap()
    .expect("answered")
}

/// A round typed on the phone goes on with the phone's node stopped in the
/// middle of it, in order, and the phone has all of it once back; neither
/// node starting again runs it twice.
#[tokio::test(flavor = "multi_thread")]
async fn a_hosted_round_goes_on_without_the_node_it_was_typed_on() {
  let mut h = Hosted::start(scripts(&[
    ("opus", &["WAIT:4:Opus one."]),
    ("sonnet", &["Sonnet one."]),
  ]))
  .await;
  let round = h.says("Plan it");
  h.asked("opus", 1).await;
  h.stop_phone().await;
  let _ = round.await;
  let want = ["Plan it", "Opus one.", "Sonnet one."];
  let mut m = h.mac().await;
  h.reads(&mut m, &want).await;
  let sonnet = last_user(&of(&h.mac_seen, "sonnet")[0]);
  assert!(sonnet.contains("Opus one."), "in its turn: {sonnet}");
  h.start_phone().await;
  let mut p = h.phone().await;
  h.reads(&mut p, &want).await;
  // Its message is the user's, typed on the phone.
  let segments = std::fs::read_dir(h.mac.join("home/threads").join(&h.room)).unwrap();
  let text: String = segments
    .filter_map(|f| std::fs::read_to_string(f.unwrap().path()).ok())
    .collect();
  assert!(text.contains("user@phone"), "{text}");
  // The assignment is of a form no build from before it takes: none of
  // what it reads one by.
  let sent = h.assignments();
  assert_eq!(sent.len(), 1, "{sent:?}");
  assert_eq!(sent[0].fields["room_round"], true);
  assert_eq!(sent[0].fields["host"], "mac");
  for k in ["node", "thread", "continue", "chat"] {
    assert!(sent[0].fields.get(k).is_none(), "{k}: {sent:?}");
  }
  drop((p, m));
  h.stop_mac().await;
  h.start_mac().await;
  tokio::time::sleep(Duration::from_secs(2)).await;
  let mut m = h.mac().await;
  h.reads(&mut m, &want).await;
  assert_eq!(order(&h.mac_seen), ["opus", "sonnet"], "run once");
  assert!(of(&h.phone_seen, "opus").is_empty());
  assert!(notes_now(&mut m, &h.room).await.is_empty());
  // The next one carries on from there.
  let (notes, stop) = ended(h.says("And then?")).await;
  assert_eq!(stop, "end_turn", "{notes:?}");
  let mut p = h.phone().await;
  h.reads(
    &mut p,
    &[
      "Plan it",
      "Opus one.",
      "Sonnet one.",
      "And then?",
      "ok",
      "ok",
    ],
  )
  .await;
  drop((p, m));
  h.end().await;
}

async fn notes_now(c: &mut Client, room: &str) -> Vec<String> {
  let (es, _) = entries(c, room).await;
  es.iter()
    .filter(|e| e["kind"] == "note")
    .map(|e| e["text"].as_str().unwrap().to_owned())
    .collect()
}

/// While a hosted round is followed: its replies stream as a round's here
/// do, a file goes with the message, and what the same client types next
/// is written after the participant speaking, with a round of its own the
/// chat stays for.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_typed_while_a_hosted_round_runs_goes_into_it() {
  let h = Hosted::start(scripts(&[
    ("opus", &["WAIT:3:Opus one.", "Opus two."]),
    ("sonnet", &["Sonnet two."]),
  ]))
  .await;
  let file = h.phone.join("plan.txt");
  std::fs::write(&file, "the plan, in a file").unwrap();
  let mut first = chat(Some(&h.room), "Plan it", None);
  if let Request::Chat { attachments, .. } = &mut first {
    attachments.push(file.display().to_string());
  }
  let (to_chat, outgoing) = tokio::sync::mpsc::unbounded_channel();
  let mut talker = h.phone().await;
  let got = Arc::new(Mutex::new(Vec::<Reply>::new()));
  let kept = got.clone();
  let round = tokio::spawn(async move {
    talker
      .chat_with(&first, Some(outgoing), |r| {
        kept.lock().unwrap().push(r.clone());
        None
      })
      .await
      .ok()
  });
  h.asked("opus", 1).await;
  to_chat
    .send(Request::Interject {
      id: 7,
      text: "And tests".into(),
      attachments: Vec::new(),
      scopes: Vec::new(),
    })
    .unwrap();
  let done = ended(round).await;
  assert!(
    matches!(&done, Reply::ChatDone { stop, .. } if stop == "end_turn"),
    "{done:?}"
  );
  let got = got.lock().unwrap().clone();
  assert!(
    got
      .iter()
      .any(|r| matches!(r, Reply::Woven(ids) if ids == &[7])),
    "{got:?}"
  );
  let text: String = got
    .iter()
    .filter_map(|r| match r {
      Reply::Text(t) => Some(t.as_str()),
      _ => None,
    })
    .collect();
  let at = |t: &str| text.find(t).unwrap_or_else(|| panic!("{t} in {text}"));
  assert!(at("Opus one.") < at("Opus two.") && at("Opus two.") < at("Sonnet two."));
  assert!(
    got
      .iter()
      .any(|r| matches!(r, Reply::Note(n) if n.starts_with("[Sonnet · "))),
    "{got:?}"
  );
  // Already here as the chat ends.
  let mut p = h.phone().await;
  let (es, _) = entries(&mut p, &h.room).await;
  assert_eq!(
    said_in(&es),
    [
      "Plan it",
      "Opus one.",
      "And tests",
      "Opus two.",
      "Sonnet two."
    ]
  );
  assert!(es[0].to_string().contains("plan.txt"), "{}", es[0]);
  let opus = of(&h.mac_seen, "opus")[0].to_string();
  assert!(opus.contains("the plan, in a file"), "{opus}");
  drop(p);
  h.end().await;
}

/// The user's stop on the phone stops the hosted round: the chat's own, and
/// `Cancel` from a client that does not follow it.
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_on_the_phone_stops_a_hosted_round() {
  let h = Hosted::start(scripts(&[("opus", &["SLOW", "SLOW"])])).await;
  let (to_chat, outgoing) = tokio::sync::mpsc::unbounded_channel();
  let mut talker = h.phone().await;
  let first = chat(Some(&h.room), "Take your time", None);
  let round = tokio::spawn(async move {
    talker
      .chat_with(&first, Some(outgoing), |_| None)
      .await
      .ok()
  });
  h.asked("opus", 1).await;
  to_chat.send(Request::Interrupt).unwrap();
  let done = tokio::time::timeout(Duration::from_secs(20), ended(round))
    .await
    .expect("stopped at once");
  assert!(
    matches!(&done, Reply::ChatDone { stop, .. } if stop == "interrupted"),
    "{done:?}"
  );
  let round = h.says("Again");
  h.asked("opus", 2).await;
  let mut p = h.phone().await;
  assert!(matches!(
    p.request(&Request::Cancel {
      thread: h.room.clone()
    })
    .await
    .unwrap(),
    Reply::Ok
  ));
  tokio::time::timeout(Duration::from_secs(20), ended(round))
    .await
    .expect("stopped at once");
  h.reads(&mut p, &["Take your time", "Again"]).await;
  assert!(of(&h.mac_seen, "sonnet").is_empty(), "nobody else spoke");
  assert!(
    p.request(&Request::Cancel {
      thread: h.room.clone()
    })
    .await
    .is_err(),
    "nothing runs"
  );
  drop(p);
  h.end().await;
}

/// A stop of a message whose round has not begun, another running before
/// it: neither goes on, and both messages are in the room.
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_reaches_a_hosted_message_that_waits() {
  let h = Hosted::start(scripts(&[("opus", &["SLOW", "never"])])).await;
  let first = h.says("One");
  h.asked("opus", 1).await;
  let (to_chat, outgoing) = tokio::sync::mpsc::unbounded_channel();
  let mut talker = h.phone().await;
  let second = chat(Some(&h.room), "Two", None);
  let round = tokio::spawn(async move {
    talker
      .chat_with(&second, Some(outgoing), |_| None)
      .await
      .ok()
  });
  // Before, or just as, the Mac has it.
  tokio::time::sleep(Duration::from_millis(100)).await;
  to_chat.send(Request::Interrupt).unwrap();
  tokio::time::timeout(Duration::from_secs(30), async {
    ended(first).await;
    ended(round).await;
  })
  .await
  .expect("both stopped");
  let mut p = h.phone().await;
  h.reads(&mut p, &["One", "Two"]).await;
  assert_eq!(order(&h.mac_seen), ["opus"], "no round on the second");
  drop(p);
  h.end().await;
}

/// The same while the message's file is still on its way to the Mac, which
/// takes it before the round running can: the stop is the round's too, the
/// one the message was about to join.
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_reaches_a_hosted_message_whose_file_is_on_its_way() {
  let h = Hosted::start(scripts(&[("opus", &["SLOW", "never"])])).await;
  let first = h.says("One");
  h.asked("opus", 1).await;
  // Long enough to fetch for the stop to come meanwhile.
  let file = h.phone.join("film.bin");
  let bytes: Vec<u8> = (0..96u32 << 18)
    .flat_map(|n| n.wrapping_mul(2_654_435_761).to_le_bytes())
    .collect();
  std::fs::write(&file, &bytes).unwrap();
  drop(bytes);
  let (to_chat, outgoing) = tokio::sync::mpsc::unbounded_channel();
  let mut talker = h.phone().await;
  let mut second = chat(Some(&h.room), "Two", None);
  if let Request::Chat { attachments, .. } = &mut second {
    attachments.push(file.display().to_string());
  }
  let round = tokio::spawn(async move {
    talker
      .chat_with(&second, Some(outgoing), |_| None)
      .await
      .ok()
  });
  // The Mac has the message, not its file yet.
  let there = Index::open(&h.mac.join("index.sqlite")).unwrap();
  let has_it = || there.records(Some("assignment")).unwrap().len() == 2;
  for _ in 0..6000 {
    if has_it() {
      break;
    }
    tokio::time::sleep(Duration::from_millis(5)).await;
  }
  assert!(has_it(), "the Mac has the message");
  to_chat.send(Request::Interrupt).unwrap();
  let done = tokio::time::timeout(Duration::from_secs(30), async {
    ended(first).await;
    ended(round).await
  })
  .await
  .expect("both stopped");
  assert!(
    matches!(&done, Reply::ChatDone { stop, .. } if stop == "interrupted"),
    "{done:?}"
  );
  let mut p = h.phone().await;
  h.reads(&mut p, &["One", "Two"]).await;
  assert_eq!(order(&h.mac_seen), ["opus"], "no round on the second");
  drop(p);
  h.end().await;
}

/// A second client's chat whose message the round running took: its stop
/// is that round's, as the first one's is.
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_of_a_message_that_joined_a_round_stops_it() {
  let (base, seen) = serve(scripts(&[("opus", &["SLOW", "never"])])).await;
  let node = Node::start(&base).await;
  let mut c = node.client().await;
  let models = ["claude-opus-5-5", "claude-sonnet-5-5"];
  let info = room(&mut c, &models, None, None).await;
  let r = info["room"].as_str().unwrap().to_owned();
  let mut talker = node.client().await;
  let one = chat(Some(&r), "One", None);
  let first = tokio::spawn(async move { talker.chat(&one, |_| None).await.ok() });
  for _ in 0..600 {
    if !of(&seen, "opus").is_empty() {
      break;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
  }
  let (to_chat, outgoing) = tokio::sync::mpsc::unbounded_channel();
  let mut talker = node.client().await;
  let two = chat(Some(&r), "Two", None);
  let second = tokio::spawn(async move {
    talker
      .chat_with(&two, Some(outgoing), |reply| {
        // Taken by the round running.
        if matches!(reply, Reply::Note(n) if n.contains("takes your message after")) {
          to_chat.send(Request::Interrupt).unwrap();
        }
        None
      })
      .await
      .ok()
  });
  let (first, second) = tokio::time::timeout(Duration::from_secs(30), async {
    (ended(first).await, ended(second).await)
  })
  .await
  .expect("both stopped");
  for done in [first, second] {
    assert!(
      matches!(&done, Reply::ChatDone { stop, .. } if stop == "interrupted"),
      "{done:?}"
    );
  }
  assert_eq!(order(&seen), ["opus"], "nobody else spoke");
  let (es, _) = entries(&mut c, &r).await;
  assert_eq!(said_in(&es), ["One", "Two"], "both kept");
  node.stop().await;
}

/// The Mac goes away for good while a round typed on the phone runs there:
/// the stop cannot reach it, and the chat ends saying so.
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_that_cannot_reach_the_host_says_so() {
  let mut h = Hosted::start(scripts(&[("opus", &["SLOW"])])).await;
  let (to_chat, outgoing) = tokio::sync::mpsc::unbounded_channel();
  let mut talker = h.phone().await;
  let first = chat(Some(&h.room), "Take your time", None);
  let notes = Arc::new(Mutex::new(Vec::<String>::new()));
  let kept = notes.clone();
  let round = tokio::spawn(async move {
    talker
      .chat_with(&first, Some(outgoing), |r| {
        if let Reply::Note(n) = r {
          kept.lock().unwrap().push(n.clone());
        }
        None
      })
      .await
      .ok()
  });
  h.asked("opus", 1).await;
  h.stop_mac().await;
  to_chat.send(Request::Interrupt).unwrap();
  let done = ended(round).await;
  assert!(
    matches!(&done, Reply::ChatDone { stop, .. } if stop == "elsewhere" || stop == "queued"),
    "{done:?}"
  );
  let notes = notes.lock().unwrap().clone();
  assert!(
    notes.iter().any(|n| n.contains("stop did not reach mac")),
    "{notes:?}"
  );
  h.end().await;
}

/// Sets where the room runs as a change made elsewhere arrives: past what
/// `run_on` refuses.
fn set_runs_on(data: &Path, home: &Path, room: &str, node: &str) {
  use stitch_records::{Author, Draft, Ref, kinds};
  let root = RecordRoot::open(home).unwrap();
  let mut index = Index::open(&data.join("index.sqlite")).unwrap();
  let room: stitch_records::RecordId = room.parse().unwrap();
  let mut d = Draft::new(kinds::SET, Author::user("phone".parse().unwrap()))
    .unwrap()
    .field("field", "runs-on")
    .unwrap()
    .field("value", node)
    .unwrap()
    .reference("target", Ref::to(room.clone()))
    .unwrap();
  for old in index.sources(kinds::SET, "target", &room, None).unwrap() {
    if old.fields["field"] == "runs-on" {
      d = d.reference("supersedes", Ref::to(old.id)).unwrap();
    }
  }
  root.publish(&"phone".parse().unwrap(), d).unwrap();
  index.refresh(&root).unwrap();
}

/// What would choose another host changing in the middle of a round: the
/// next message goes to the node that runs it, and is written after the
/// reply being written, not beside it from here. Then the room runs where
/// it is chosen to.
#[tokio::test(flavor = "multi_thread")]
async fn a_host_stays_while_its_round_is_out() {
  let h = Hosted::start(scripts(&[
    ("opus", &["WAIT:4:Opus one.", "Opus two.", "Opus three."]),
    ("sonnet", &["Sonnet two.", "Sonnet three."]),
  ]))
  .await;
  let first = h.says("One");
  h.asked("opus", 1).await;
  let home = h.phone.parent().unwrap().join("phone-home");
  set_runs_on(&h.phone, &home, &h.room, "");
  let second = h.says("Two");
  ended(first).await;
  ended(second).await;
  let mut p = h.phone().await;
  let mut want = vec!["One", "Opus one.", "Two", "Opus two.", "Sonnet two."];
  h.reads(&mut p, &want).await;
  let given = |h: &Hosted| {
    h.assignments()
      .iter()
      .filter(|a| a.fields["host"] == "mac")
      .count()
  };
  assert_eq!(given(&h), 2);
  // Over: here, as chosen.
  ended(h.says("Three")).await;
  want.extend(["Three", "Opus three.", "Sonnet three."]);
  h.reads(&mut p, &want).await;
  assert!(
    h.assignments()
      .iter()
      .filter(|a| a.fields.get("room_round").is_some())
      .count()
      == 2,
    "run here"
  );
  drop(p);
  h.end().await;
}

/// The room is not moved while a message for its node is out: waiting for
/// it out of reach, or in its round; it is once that is over.
#[tokio::test(flavor = "multi_thread")]
async fn a_room_is_not_moved_while_a_round_is_out() {
  let mut h = Hosted::start(scripts(&[("opus", &["WAIT:4:Opus one."])])).await;
  let mut p = h.phone().await;
  let here = Request::RunOn {
    thread: h.room.clone(),
    node: None,
  };
  h.stop_mac().await;
  let round = h.says("One");
  for _ in 0..600 {
    if !h.assignments().is_empty() {
      break;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
  }
  let refused = |r: stitch_node::Result<Reply>| {
    let e = r.expect_err("refused").to_string();
    assert!(e.contains("is out on mac"), "{e}");
  };
  refused(p.request(&here).await);
  h.start_mac().await;
  h.asked("opus", 1).await;
  refused(p.request(&here).await);
  ended(round).await;
  p.request(&here).await.unwrap();
  drop(p);
  h.end().await;
}

/// Nor while its node runs a round typed on it, which no message was given
/// for; but once that node took one and is gone, which then counts no more.
#[tokio::test(flavor = "multi_thread")]
async fn a_room_is_moved_from_a_node_that_is_gone_not_from_one_at_work() {
  let mut h = Hosted::start(scripts(&[("opus", &["WAIT:3:Opus one.", "SLOW"])])).await;
  let here = Request::RunOn {
    thread: h.room.clone(),
    node: None,
  };
  let mut p = h.phone().await;
  let mut m = h.mac().await;
  // The Mac knows the room and that it runs there.
  for _ in 0..600 {
    let on = m
      .request(&Request::RunsOn {
        thread: h.room.clone(),
      })
      .await;
    if matches!(on, Ok(Reply::Lines(l)) if l == ["mac"]) {
      break;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
  }
  let room = h.room.clone();
  let there = tokio::spawn(async move { say(&mut m, &room, "Typed there").await });
  h.asked("opus", 1).await;
  assert!(h.assignments().is_empty());
  let e = p.request(&here).await.expect_err("refused").to_string();
  assert!(e.contains("is out on mac"), "{e}");
  there.await.unwrap();
  let round = h.says("Typed here");
  h.asked("opus", 2).await;
  // Its claim is here.
  let claims = |ended: bool| {
    Index::open(&h.phone.join("index.sqlite"))
      .unwrap()
      .records(Some("claim"))
      .unwrap()
      .iter()
      .filter(|c| (c.fields.get("ended") == Some(&json!(true))) == ended)
      .count()
  };
  for _ in 0..600 {
    if claims(false) > 0 {
      break;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
  }
  assert_eq!((claims(false), claims(true)), (1, 0));
  h.mac_node.take().unwrap().stop().await.unwrap();
  p.request(&here).await.expect("the way out");
  assert_eq!(claims(true), 1, "given up");
  round.abort();
  drop(p);
  h.end().await;
}

/// The room's node out of reach: the message waits for it, runs there once
/// it is back, and never here. A message sent (not typed) goes there too.
#[tokio::test(flavor = "multi_thread")]
async fn a_hosted_round_waits_for_its_node() {
  let mut h = Hosted::start(scripts(&[
    ("opus", &["Opus one.", "Opus two."]),
    ("sonnet", &["Sonnet one.", "Sonnet two."]),
  ]))
  .await;
  h.stop_mac().await;
  let round = h.says("Plan it");
  tokio::time::sleep(Duration::from_secs(12)).await;
  assert!(!round.is_finished(), "waited for");
  h.start_mac().await;
  let (notes, stop) = ended(round).await;
  assert_eq!(stop, "end_turn", "{notes:?}");
  assert!(
    notes.iter().any(|n| n.starts_with("[Reaching mac: ")),
    "{notes:?}"
  );
  let mut p = h.phone().await;
  h.reads(&mut p, &["Plan it", "Opus one.", "Sonnet one."])
    .await;
  let sent = p
    .request(&Request::Send {
      thread: h.room.clone(),
      text: "More".into(),
      from: None,
      keep: false,
      interject: false,
      scopes: Vec::new(),
    })
    .await
    .unwrap();
  assert!(format!("{sent:?}").contains("mac"), "{sent:?}");
  h.reads(
    &mut p,
    &[
      "Plan it",
      "Opus one.",
      "Sonnet one.",
      "More",
      "Opus two.",
      "Sonnet two.",
    ],
  )
  .await;
  assert!(h.phone_seen.lock().unwrap().is_empty(), "nothing ran here");
  drop(p);
  h.end().await;
}

/// Messages that wait for the room's node together are written in the order
/// they were typed, whichever is ready first.
#[tokio::test(flavor = "multi_thread")]
async fn messages_queued_for_a_hosted_round_keep_their_order() {
  let mut h = Hosted::start(scripts(&[])).await;
  h.stop_mac().await;
  let texts = ["@opus one", "@opus two", "@opus three"];
  let mut p = h.phone().await;
  for (i, text) in texts.iter().enumerate() {
    // The first has the most to make ready.
    let scopes = if i == 0 {
      vec![stitch_node::api::ScopeTarget {
        kind: stitch_records::ScopeKind::Effort,
        id: h.room.clone(),
      }]
    } else {
      Vec::new()
    };
    p.request(&Request::Send {
      thread: h.room.clone(),
      text: (*text).into(),
      from: None,
      keep: false,
      interject: false,
      scopes,
    })
    .await
    .unwrap();
  }
  h.start_mac().await;
  let mut m = h.mac().await;
  let mut got = Vec::new();
  for _ in 0..600 {
    if let Ok(Reply::Lines(l)) = m
      .request(&Request::Transcript {
        thread: h.room.clone(),
        after: None,
        before: None,
        tail: None,
      })
      .await
    {
      let v: Value = serde_json::from_str(&l[0]).unwrap();
      got = said_in(v["entries"].as_array().unwrap());
      got.retain(|t| t.starts_with('@'));
    }
    if got.len() == texts.len() {
      break;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
  }
  assert_eq!(got, texts);
  drop((p, m));
  h.end().await;
}

/// The room's node stopping in the middle of a round it runs: the message
/// is not written nor run again at its next start, and the room says who
/// did not answer was cut.
#[tokio::test(flavor = "multi_thread")]
async fn a_hosted_round_cut_by_its_nodes_restart_says_so() {
  let mut h = Hosted::start(scripts(&[("opus", &["SLOW", "Opus again."])])).await;
  let round = h.says("Plan it");
  h.asked("opus", 1).await;
  h.stop_mac().await;
  h.start_mac().await;
  let _ = ended(round).await;
  let mut p = h.phone().await;
  let notes = notes(&mut p, &h.room, 1).await;
  assert!(
    notes[0].starts_with("[mac restarted while a round ran here"),
    "{notes:?}"
  );
  h.reads(&mut p, &["Plan it"]).await;
  assert_eq!(order(&h.mac_seen), ["opus"]);
  let (_, stop) = ended(h.says("Go on")).await;
  assert_eq!(stop, "end_turn");
  h.reads(&mut p, &["Plan it", "Go on", "Opus again.", "ok"])
    .await;
  drop(p);
  h.end().await;
}

/// A reply owed to the phone from a round it ran itself, before the room
/// was set to run elsewhere, is written by it, before its next message.
#[tokio::test(flavor = "multi_thread")]
async fn a_reply_owed_before_comes_before_a_hosted_round() {
  let mut h = Hosted::unset(scripts(&[
    ("opus", &["WAIT:3:Opus late.", "Opus two."]),
    ("sonnet", &["Sonnet two."]),
  ]))
  .await;
  let mut p = h.phone().await;
  let info = json_of(
    &mut p,
    &Request::RoomInfo {
      thread: h.room.clone(),
    },
  )
  .await;
  let opus_t = info["participants"][0]["thread"].as_str().unwrap();
  drop(p);
  let round = h.says("@opus plan it");
  h.asked("opus", 1).await;
  h.stop_phone().await;
  let _ = round.await;
  // Answered on the Mac, in its own thread, before the phone is back.
  let mut m = h.mac().await;
  let mut answered = false;
  for _ in 0..400 {
    let (es, _) = entries(&mut m, opus_t).await;
    answered = said_in(&es).iter().any(|t| t == "Opus late.");
    if answered {
      break;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
  }
  assert!(answered);
  h.start_phone().await;
  h.on_mac().await;
  let mut p = h.phone().await;
  let (_, stop) = ended(h.says("Next?")).await;
  assert_eq!(stop, "end_turn");
  let want = [
    "@opus plan it",
    "Opus late.",
    "Next?",
    "Opus two.",
    "Sonnet two.",
  ];
  h.reads(&mut p, &want).await;
  let mut m = h.mac().await;
  h.reads(&mut m, &want).await;
  drop((p, m));
  h.end().await;
}

/// A participant's question, its round run on the Mac, is the user's to
/// answer on the phone; its note and the reply come once.
#[tokio::test(flavor = "multi_thread")]
async fn a_hosted_rounds_question_is_answered_on_the_phone() {
  if !outside_any_sandbox() {
    return;
  }
  let a = write("ha.txt");
  let h = Hosted::start(scripts(&[
    ("opus", &["ok"]),
    ("sonnet", &["ok"]),
    ("writer", &[&a, "Wrote ha."]),
  ]))
  .await;
  let mut p = h.phone().await;
  let mut writer = model("claude-opus-5-5");
  writer.tools = true;
  writer.node = Some("mac".into());
  writer.slug = Some("writer".into());
  p.request(&Request::RoomUpdate {
    thread: h.room.clone(),
    add: vec![writer],
    remove: Vec::new(),
    mute: Vec::new(),
    unmute: Vec::new(),
    mode: None,
    hop_cap: None,
  })
  .await
  .unwrap();
  let round = h.says("@writer make ha");
  let q = question_on(&h.mac.join("home"), "ha.txt").await;
  // Answered on the phone, once it is there.
  let mut there = false;
  for _ in 0..400 {
    there = Index::open(&h.phone.join("index.sqlite"))
      .unwrap()
      .record(&q.id)
      .unwrap()
      .is_some();
    if there {
      break;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
  }
  assert!(there, "the question is on the phone");
  answer_q(&mut p, q.id.as_str(), true, false, None).await;
  let (_, stop) = ended(round).await;
  assert_eq!(stop, "end_turn");
  h.reads(&mut p, &["@writer make ha", "Wrote ha."]).await;
  assert_eq!(
    notes_now(&mut p, &h.room).await,
    ["[Writer was allowed to write ha.txt]"]
  );
  drop(p);
  h.end().await;
}

/// A host whose build is from before rounds were taken for others: the
/// round runs where it was typed, as before, and nothing is left for it.
#[tokio::test(flavor = "multi_thread")]
async fn an_older_host_leaves_the_round_where_it_was_typed() {
  use stitch_net::{BlobPolicy, Net, NodeState, Peers, Policy};
  let mut h = Hosted::start(scripts(&[])).await;
  let mut p = h.phone().await;
  let info = json_of(
    &mut p,
    &Request::RoomCreate {
      title: Some("Older".into()),
      place: None,
      from_thread: None,
      participants: vec![model("claude-opus-5-5")],
      scopes: Vec::new(),
      mode: None,
      hop_cap: None,
      budget_usd: None,
    },
  )
  .await;
  h.room = info["room"].as_str().unwrap().to_owned();
  h.on_mac().await;
  h.stop_mac().await;
  // The Mac's link alone, answering every question as an older node does
  // one it does not know.
  let config = Config::load(&h.mac).unwrap();
  let key = stitch_net::load_or_create_key(&h.mac.join("node.key")).unwrap();
  let root = RecordRoot::open(&h.mac.join("home")).unwrap();
  let peers_path = h.mac.join("peers.toml");
  let state = NodeState::new(
    "mac".parse().unwrap(),
    [(root.repo().clone(), root.clone())].into_iter().collect(),
    Index::open(&h.mac.join("index.sqlite")).unwrap(),
    stitch_store::BlobStore::open(&h.mac.join("blobs")).unwrap(),
    Peers::load(&peers_path).unwrap(),
    Some(peers_path),
    Policy {
      blobs: BlobPolicy::Lazy,
    },
  );
  let asked = Arc::new(Mutex::new(0));
  let count = asked.clone();
  state.set_answerer(Box::new(move |_, _| {
    *count.lock().unwrap() += 1;
    Box::pin(async {
      postcard::to_stdvec(&Reply::Error(
        "a question this node does not know: a variant index".into(),
      ))
      .unwrap()
    })
  }));
  let endpoint = bind_on(&key, config.port.unwrap()).await;
  let net = Net::spawn(endpoint, Arc::new(state));
  let (notes, stop) = ended(h.says("Plan it")).await;
  assert_eq!(stop, "end_turn", "{notes:?}");
  assert!(*asked.lock().unwrap() > 0, "it was asked");
  h.reads(&mut p, &["Plan it", "ok"]).await;
  assert_eq!(order(&h.phone_seen), ["opus"]);
  assert!(
    !h.assignments()
      .iter()
      .any(|a| a.fields.get("room_round").is_some()),
    "nothing left for it"
  );
  net.shutdown().await.unwrap();
  drop(p);
  h.end().await;
}

/// Participant compaction and room compaction carry user-switched read-only /
/// writable mode in both directions, and `as_chat` summarized fork of a room
/// creates a writable 1:1 chat (issue 2026-12-28T195437Z-gamer-q6sm).
#[tokio::test(flavor = "multi_thread")]
async fn room_and_participant_compaction_carry_user_switched_mode_both_directions() {
  let s = scripts(&[
    ("opus", &["Opus round one.", "Opus round two.", "Third."]),
    (
      "sonnet",
      &["Sonnet round one.", "Sonnet round two.", "Third."],
    ),
    (
      "plain",
      &[
        "Summary of opus.",
        "Summary of sonnet.",
        "Summary of room.",
        "Summary as chat.",
      ],
    ),
  ]);
  let (base, _seen) = serve(s).await;
  let node = Node::start(&base).await;
  let mut c = node.client().await;

  let mut opus_spec = model("claude-opus-5-5");
  opus_spec.tools = true;
  opus_spec.read_only = true;
  let mut sonnet_spec = model("claude-sonnet-5-5");
  sonnet_spec.tools = true;
  sonnet_spec.read_only = false;

  let info = json_of(
    &mut c,
    &Request::RoomCreate {
      title: Some("Mode room".into()),
      place: None,
      from_thread: None,
      participants: vec![opus_spec, sonnet_spec],
      scopes: Vec::new(),
      mode: Some("parallel".into()),
      hop_cap: None,
      budget_usd: None,
    },
  )
  .await;
  let r1 = info["room"].as_str().unwrap().to_owned();
  let opus_t = info["participants"][0]["thread"]
    .as_str()
    .unwrap()
    .to_owned();
  let sonnet_t = info["participants"][1]["thread"]
    .as_str()
    .unwrap()
    .to_owned();
  assert_eq!(read_only_of(&mut c, &opus_t).await, true);
  assert_eq!(read_only_of(&mut c, &sonnet_t).await, false);

  say(&mut c, &r1, "First round").await;
  say(&mut c, &r1, "Second round").await;

  // Flip both participants via user switches:
  // opus: read-only -> writable; sonnet: writable -> read-only.
  c.request(&Request::ReadOnly {
    thread: opus_t.clone(),
    on: Some(false),
  })
  .await
  .unwrap();
  c.request(&Request::ReadOnly {
    thread: sonnet_t.clone(),
    on: Some(true),
  })
  .await
  .unwrap();
  assert_eq!(read_only_of(&mut c, &opus_t).await, false);
  assert_eq!(read_only_of(&mut c, &sonnet_t).await, true);

  // 1. Participant compaction (both directions).
  let Reply::Forked(opus_c) = c
    .request(&Request::Fork {
      thread: opus_t.clone(),
      upto: None,
      last: Some(2),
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
  let Reply::Forked(sonnet_c) = c
    .request(&Request::Fork {
      thread: sonnet_t.clone(),
      upto: None,
      last: Some(2),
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
  assert_eq!(
    read_only_of(&mut c, &opus_c).await,
    false,
    "read-only room participant switched writable must stay writable after compaction"
  );
  assert_eq!(
    read_only_of(&mut c, &sonnet_c).await,
    true,
    "writable room participant switched read-only must stay read-only after compaction"
  );

  // A client still showing the predecessor switches the live successor.
  for on in [true, false] {
    c.request(&Request::ReadOnly {
      thread: opus_t.clone(),
      on: Some(on),
    })
    .await
    .unwrap();
    assert_eq!(read_only_of(&mut c, &opus_c).await, on);
  }
  c.request(&Request::ReadOnly {
    thread: r1.clone(),
    on: Some(true),
  })
  .await
  .unwrap();

  // 2. Room compaction (`clone_room_state`): both directions preserved.
  let Reply::Forked(r2) = c
    .request(&Request::Fork {
      thread: r1.clone(),
      upto: None,
      last: Some(2),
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
  let r2_info = json_of(&mut c, &Request::RoomInfo { thread: r2.clone() }).await;
  let r2_opus = r2_info["participants"][0]["thread"]
    .as_str()
    .unwrap()
    .to_owned();
  let r2_sonnet = r2_info["participants"][1]["thread"]
    .as_str()
    .unwrap()
    .to_owned();
  assert_eq!(
    read_only_of(&mut c, &r2_opus).await,
    false,
    "room compaction must keep switched-writable participant writable"
  );
  assert_eq!(
    read_only_of(&mut c, &r2_sonnet).await,
    true,
    "room compaction must keep switched-read-only participant read-only"
  );

  // The room's own switch survives independently of its participants.
  assert_eq!(read_only_of(&mut c, &r2).await, true);
  say(&mut c, &r2, "Third round").await;
  let Reply::Forked(as_chat_t) = c
    .request(&Request::Fork {
      thread: r2.clone(),
      upto: None,
      last: None,
      no_attachments: false,
      no_tools: false,
      summarize: true,
      as_chat: true,
    })
    .await
    .unwrap()
  else {
    panic!("expected Forked");
  };
  assert_eq!(
    read_only_of(&mut c, &as_chat_t).await,
    true,
    "summarized chat must inherit the compacted room's own mode"
  );

  node.stop().await;
}

/// A read-only room participant woken by a spawned thread's report asks the
/// user in the room (allow / always / decline) for writes and commands instead
/// of hard-refusing, matching room turns (issue 2026-12-28T195437Z-gamer-q6sm).
/// The spawned thread is held until the round is over: its report, come while
/// the participant still speaks, is woven into that turn, the question then
/// asked in the round, which rightly waits for an answer (issue fagn).
#[tokio::test(flavor = "multi_thread")]
async fn a_read_only_participant_woken_by_a_report_asks_instead_of_being_refused() {
  let spawn1 = format!(
    "TOOL:spawn:{}",
    json!({"goal": "Check step 1.", "model": "anthropic/claude-haiku-5-5", "tools": false})
  );
  let spawn2 = format!(
    "TOOL:spawn:{}",
    json!({"goal": "Check step 2.", "model": "anthropic/claude-haiku-5-5", "tools": false})
  );
  let write_a = write("report-a.txt");
  let run_cmd = format!(
    "TOOL:shell_run:{}",
    json!({"command": "touch report-cmd.txt"})
  );
  let write_b = write("report-b.txt");
  let write_c = write("report-c.txt");
  let gates = tempfile::tempdir().unwrap();
  let (gate1, gate2) = (gates.path().join("child1"), gates.path().join("child2"));
  let held1 = format!("HOLD:{}:Child 1 done.", gate1.display());
  let held2 = format!("HOLD:{}:Child 2 done.", gate2.display());
  let s = scripts(&[
    (
      "opus",
      &[&spawn1, "Spawned check 1.", &spawn2, "Spawned check 2."],
    ),
    ("sonnet", &["Sonnet waits.", "Sonnet waits 2."]),
    (
      "plain",
      &[
        &held1,
        &write_a,
        &run_cmd,
        "Report 1 done.",
        &held2,
        &write_b,
        &write_c,
        "Report 2 done.",
      ],
    ),
  ]);
  let (base, seen) = serve(s).await;
  let node = Node::start_with(&base, |c| {
    c.detached = Some(DetachedSettings {
      gather_secs: Some(0),
      ..Default::default()
    });
  })
  .await;
  let mut c = node.client().await;
  let mut writer = model("claude-opus-5-5");
  writer.tools = true;
  let info = json_of(
    &mut c,
    &Request::RoomCreate {
      title: Some("Report asks".into()),
      place: None,
      from_thread: None,
      participants: vec![writer, model("claude-sonnet-5-5")],
      scopes: Vec::new(),
      mode: None,
      hop_cap: None,
      budget_usd: None,
    },
  )
  .await;
  let r = info["room"].as_str().unwrap().to_owned();
  let opus_t = info["participants"][0]["thread"]
    .as_str()
    .unwrap()
    .to_owned();
  assert_eq!(read_only_of(&mut c, &opus_t).await, true);

  // Round 1 spawns child 1; child 1's report, after it, wakes opus.
  say_in_time(&node, &mut c, &r, "Kick off check 1").await;
  std::fs::write(&gate1, "").unwrap();

  // Wait until either the report-woken write raises an approval question OR the
  // woken reply already finished (which happens if write_file was hard-refused).
  let mut qa = None;
  for _ in 0..300 {
    if let Some(q) = questions(&node.home).into_iter().find(|q| {
      q.fields["command"]
        .as_str()
        .is_some_and(|cmd| cmd.contains("report-a.txt"))
    }) {
      qa = Some(q);
      break;
    }
    let (es, _) = entries(&mut c, &r).await;
    if es.iter().any(|e| e["text"] == "Report 1 done.") {
      break;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
  }
  let qa = qa.expect(
    "read-only room participant woken by a report must ask instead of refusing report-a.txt",
  );
  assert_eq!(
    qa.fields["command"],
    "Opus (read-only, in room “Report asks”) wants to write report-a.txt"
  );
  assert_eq!(qa.fields["choices"], json!(["allow", "always", "decline"]));
  assert_eq!(qa.fields["grant"], json!(["make Opus writable"]));
  assert_eq!(qa.fields["user_only"], true);

  if !outside_any_sandbox() {
    let cancel = Request::Cancel {
      thread: opus_t.clone(),
    };
    let _ = limited(&format!("{cancel:?}"), c.request(&cancel)).await;
    node.stop().await;
    return;
  }

  // Allow once -> report-a.txt written, opus stays read-only.
  answer_q(&mut c, qa.id.as_str(), true, false, None).await;
  let qcmd = question_on(&node.home, "report-cmd.txt").await;
  assert_eq!(
    qcmd.fields["command"],
    "Opus (read-only, in room “Report asks”) wants to run `touch report-cmd.txt`"
  );
  // Decline command with reason.
  answer_q(&mut c, qcmd.id.as_str(), false, false, Some("not now")).await;
  let mut posted1 = false;
  for _ in 0..200 {
    let (es, _) = entries(&mut c, &r).await;
    if es.iter().any(|e| e["text"] == "Report 1 done.") {
      posted1 = true;
      break;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
  }
  assert!(posted1, "report 1 reply reached the room");
  assert!(found(&node.data, "report-a.txt").is_some());
  assert!(found(&node.data, "report-cmd.txt").is_none());
  assert_eq!(read_only_of(&mut c, &opus_t).await, true);
  let plain_calls = of(&seen, "plain");
  assert!(
    plain_calls
      .iter()
      .any(|b| b.to_string().contains("the user declined: not now")),
    "expected decline reason in tool result: {plain_calls:?}"
  );

  // Round 2: report-woken write answered with "always" makes opus writable;
  // report-c.txt then succeeds without asking.
  say_in_time(&node, &mut c, &r, "Kick off check 2").await;
  std::fs::write(&gate2, "").unwrap();
  let qb = question_on(&node.home, "report-b.txt").await;
  answer_q(&mut c, qb.id.as_str(), true, true, None).await;
  let mut posted2 = false;
  for _ in 0..200 {
    let (es, _) = entries(&mut c, &r).await;
    if es.iter().any(|e| e["text"] == "Report 2 done.") {
      posted2 = true;
      break;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
  }
  assert!(posted2, "report 2 reply reached the room");
  assert!(found(&node.data, "report-b.txt").is_some());
  assert!(found(&node.data, "report-c.txt").is_some());
  assert!(
    !questions(&node.home).iter().any(|q| q.fields["command"]
      .as_str()
      .is_some_and(|cmd| cmd.contains("report-c.txt"))),
    "always made participant writable; report-c.txt must not ask"
  );
  assert_eq!(read_only_of(&mut c, &opus_t).await, false);
  node.stop().await;
}

/// An untrusted (tainted) room participant woken by a report stays refused
/// without asking (issue 2026-12-28T195437Z-gamer-q6sm).
#[tokio::test(flavor = "multi_thread")]
async fn a_tainted_room_participant_woken_by_a_report_stays_refused_without_asking() {
  let write_tainted = write("tainted-report.txt");
  let s = scripts(&[(
    "plain",
    &[
      "Taint event handled.",
      "Child done.",
      &write_tainted,
      "Tainted report done.",
    ],
  )]);
  let (base, seen) = serve(s).await;
  let node = Node::start(&base).await;
  let mut c = node.client().await;
  let mut writer = model("claude-opus-5-5");
  writer.tools = true;
  let info = json_of(
    &mut c,
    &Request::RoomCreate {
      title: Some("Tainted room".into()),
      place: None,
      from_thread: None,
      participants: vec![writer, model("claude-sonnet-5-5")],
      scopes: Vec::new(),
      mode: None,
      hop_cap: None,
      budget_usd: None,
    },
  )
  .await;
  let r = info["room"].as_str().unwrap().to_owned();
  let opus_t = info["participants"][0]["thread"]
    .as_str()
    .unwrap()
    .to_owned();

  // Taint opus_t with an untrusted event subscription whose profile still allows
  // `write_file`, so the call passes the tool ceiling and reaches read-only
  // enforcement (proving `RoomAsk` is withheld rather than blocked earlier).
  c.request(&Request::Events {
    input: json!({
      "action": "subscribe",
      "topic": "taint/*",
      "thread": opus_t,
      "debounce_secs": 0.0,
      "profile": {"tools": ["write_file"]}
    })
    .to_string(),
    cwd: None,
  })
  .await
  .unwrap();
  c.request(&Request::Event {
    topic: "taint/one".into(),
    payload: json!({"msg": "untrusted"}).to_string(),
    ask: None,
    wait: false,
  })
  .await
  .unwrap();
  for _ in 0..200 {
    let (es, _) = entries(&mut c, &opus_t).await;
    if es.iter().any(|e| e["text"] == "Taint event handled.") {
      break;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
  }

  // Detach a child reporting to opus_t -> wakes opus_t with a report.
  c.request(&Request::Detach {
    goal: "Report back to tainted participant".into(),
    model: Some("anthropic/claude-haiku-5-5".into()),
    repo: None,
    cwd: None,
    parent: Some(opus_t.clone()),
    budget_usd: None,
    budget_tokens: None,
    budget_minutes: None,
    max_steps: None,
    global: false,
    node: None,
    context: None,
    no_tools: true,
    tools: Vec::new(),
    skills: Vec::new(),
    keep: false,
    memory: false,
    read_only: false,
    scopes: Vec::new(),
    ttl_secs: None,
  })
  .await
  .unwrap();

  let mut done = false;
  for _ in 0..200 {
    let (es, _) = entries(&mut c, &r).await;
    if es.iter().any(|e| e["text"] == "Tainted report done.") {
      done = true;
      break;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
  }
  assert!(done, "tainted report-woken turn finished");
  assert!(
    questions(&node.home).is_empty(),
    "tainted room participant must never raise approval questions: {:?}",
    questions(&node.home)
  );
  assert!(found(&node.data, "tainted-report.txt").is_none());
  assert!(
    of(&seen, "plain").iter().any(|b| b
      .to_string()
      .contains("this thread is read-only: write_file is refused")),
    "expected read-only refusal (not tool ceiling): {:?}",
    of(&seen, "plain")
  );
  node.stop().await;
}

/// A scheduled (`wake_at` / schedule) turn of a read-only room participant
/// stays refused without asking (issue 2026-12-28T195437Z-gamer-q6sm).
#[tokio::test(flavor = "multi_thread")]
async fn a_scheduled_turn_of_a_read_only_room_participant_stays_refused_without_asking() {
  let wake = format!(
    "TOOL:wake_at:{}",
    json!({"minutes": 60, "note": "Scheduled write check"})
  );
  let write_sched = write("scheduled-ro.txt");
  let s = scripts(&[
    ("opus", &[&wake, "Scheduled a wake."]),
    ("sonnet", &["Sonnet waits."]),
    ("plain", &[&write_sched, "Scheduled done."]),
  ]);
  let (base, seen) = serve(s).await;
  let node = Node::start(&base).await;
  let mut c = node.client().await;
  let mut writer = model("claude-opus-5-5");
  writer.tools = true;
  let info = json_of(
    &mut c,
    &Request::RoomCreate {
      title: Some("Scheduled room".into()),
      place: None,
      from_thread: None,
      participants: vec![writer, model("claude-sonnet-5-5")],
      scopes: Vec::new(),
      mode: None,
      hop_cap: None,
      budget_usd: None,
    },
  )
  .await;
  let r = info["room"].as_str().unwrap().to_owned();
  say(&mut c, &r, "Schedule a self-wake").await;

  // Find the wake_at schedule record and trigger it immediately via `run`.
  let root = stitch_store::RecordRoot::open(&node.home).unwrap();
  let mut index = stitch_store::Index::open_in_memory().unwrap();
  index.refresh(&root).unwrap();
  let sched = index
    .records(Some(stitch_records::kinds::SCHEDULE))
    .unwrap()
    .into_iter()
    .next()
    .expect("wake_at created a schedule");
  c.request(&Request::Schedule {
    input: json!({"action": "run", "schedule": sched.id.as_str()}).to_string(),
    cwd: None,
  })
  .await
  .unwrap();

  let mut done = false;
  for _ in 0..200 {
    let (es, _) = entries(&mut c, &r).await;
    if es.iter().any(|e| e["text"] == "Scheduled done.") {
      done = true;
      break;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
  }
  assert!(done, "scheduled turn finished");
  assert!(
    questions(&node.home).is_empty(),
    "scheduled turn of read-only participant must not ask: {:?}",
    questions(&node.home)
  );
  assert!(found(&node.data, "scheduled-ro.txt").is_none());
  assert!(
    of(&seen, "plain").iter().any(|b| b
      .to_string()
      .contains("this thread is read-only: write_file is refused")),
    "expected read-only refusal: {:?}",
    of(&seen, "plain")
  );
  node.stop().await;
}

/// An event-started turn (even from a trusted subscription allowing shell) of
/// a read-only room participant stays refused without asking
/// (issue 2026-12-28T195437Z-gamer-q6sm).
#[tokio::test(flavor = "multi_thread")]
async fn an_event_turn_of_a_read_only_room_participant_stays_refused_without_asking() {
  let write_ev = write("event-ro.txt");
  let s = scripts(&[("plain", &[&write_ev, "Event done."])]);
  let (base, seen) = serve(s).await;
  let node = Node::start(&base).await;
  let mut c = node.client().await;
  let mut writer = model("claude-opus-5-5");
  writer.tools = true;
  let info = json_of(
    &mut c,
    &Request::RoomCreate {
      title: Some("Event room".into()),
      place: None,
      from_thread: None,
      participants: vec![writer, model("claude-sonnet-5-5")],
      scopes: Vec::new(),
      mode: None,
      hop_cap: None,
      budget_usd: None,
    },
  )
  .await;
  let r = info["room"].as_str().unwrap().to_owned();
  let opus_t = info["participants"][0]["thread"]
    .as_str()
    .unwrap()
    .to_owned();

  // Trusted event subscription allowing shell: only read-only mode refuses write_file.
  c.request(&Request::Events {
    input: json!({
      "action": "subscribe",
      "topic": "ev/*",
      "thread": opus_t,
      "debounce_secs": 0.0,
      "profile": {"trusted": true, "tools": ["shell", "write_file"]}
    })
    .to_string(),
    cwd: None,
  })
  .await
  .unwrap();
  c.request(&Request::Event {
    topic: "ev/one".into(),
    payload: json!({"ok": true}).to_string(),
    ask: None,
    wait: false,
  })
  .await
  .unwrap();

  let mut done = false;
  for _ in 0..200 {
    let (es, _) = entries(&mut c, &r).await;
    if es.iter().any(|e| e["text"] == "Event done.") {
      done = true;
      break;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
  }
  assert!(done, "event turn finished");
  assert!(
    questions(&node.home).is_empty(),
    "event-started turn of read-only participant must not ask: {:?}",
    questions(&node.home)
  );
  assert!(found(&node.data, "event-ro.txt").is_none());
  assert!(
    of(&seen, "plain").iter().any(|b| b
      .to_string()
      .contains("this thread is read-only: write_file is refused")),
    "expected read-only refusal: {:?}",
    of(&seen, "plain")
  );
  node.stop().await;
}

/// A read-only thread outside a room woken by a spawned thread's report stays
/// refused without asking (issue 2026-12-28T195437Z-gamer-q6sm).
#[tokio::test(flavor = "multi_thread")]
async fn a_read_only_thread_outside_a_room_woken_by_a_report_stays_refused_without_asking() {
  let write_out = write("outside-room-report.txt");
  let s = scripts(&[(
    "plain",
    &[
      "Parent ready.",
      "Child done.",
      &write_out,
      "Parent after report.",
    ],
  )]);
  let (base, seen) = serve(s).await;
  let node = Node::start(&base).await;
  let mut c = node.client().await;
  let Reply::Detached(parent_t) = c
    .request(&Request::Detach {
      goal: "Standalone read-only parent".into(),
      model: None,
      repo: None,
      cwd: None,
      parent: None,
      budget_usd: None,
      budget_tokens: None,
      budget_minutes: None,
      max_steps: None,
      global: false,
      node: None,
      context: None,
      no_tools: false,
      tools: Vec::new(),
      skills: Vec::new(),
      keep: false,
      memory: false,
      read_only: true,
      scopes: Vec::new(),
      ttl_secs: None,
    })
    .await
    .unwrap()
  else {
    panic!("expected Detached");
  };
  for _ in 0..200 {
    let (es, _) = entries(&mut c, &parent_t).await;
    if es.iter().any(|e| e["text"] == "Parent ready.") {
      break;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
  }

  c.request(&Request::Detach {
    goal: "Child reporting to standalone parent".into(),
    model: Some("anthropic/claude-haiku-5-5".into()),
    repo: None,
    cwd: None,
    parent: Some(parent_t.clone()),
    budget_usd: None,
    budget_tokens: None,
    budget_minutes: None,
    max_steps: None,
    global: false,
    node: None,
    context: None,
    no_tools: true,
    tools: Vec::new(),
    skills: Vec::new(),
    keep: false,
    memory: false,
    read_only: false,
    scopes: Vec::new(),
    ttl_secs: None,
  })
  .await
  .unwrap();

  let mut done = false;
  for _ in 0..200 {
    let (es, _) = entries(&mut c, &parent_t).await;
    if es.iter().any(|e| e["text"] == "Parent after report.") {
      done = true;
      break;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
  }
  assert!(done, "report-woken turn outside room finished");
  assert!(
    questions(&node.home).is_empty(),
    "read-only thread outside a room must not ask on report wake: {:?}",
    questions(&node.home)
  );
  assert!(found(&node.data, "outside-room-report.txt").is_none());
  assert!(
    of(&seen, "plain").iter().any(|b| b
      .to_string()
      .contains("this thread is read-only: write_file is refused")),
    "expected read-only refusal: {:?}",
    of(&seen, "plain")
  );
  node.stop().await;
}

/// A tainted room participant in a regular room turn (`rooms::turn_here`) stays
/// refused without asking even when its untrusted profile allows `write_file`
/// (issue 2026-12-28T195437Z-gamer-q6sm).
#[tokio::test(flavor = "multi_thread")]
async fn a_tainted_room_participant_in_a_room_turn_stays_refused_without_asking() {
  let write_tainted = write("tainted-room-turn.txt");
  let s = scripts(&[
    ("plain", &["Taint event handled."]),
    ("opus", &[&write_tainted, "Tainted room turn done."]),
    ("sonnet", &["Sonnet waits."]),
  ]);
  let (base, seen) = serve(s).await;
  let node = Node::start(&base).await;
  let mut c = node.client().await;
  let mut writer = model("claude-opus-5-5");
  writer.tools = true;
  let info = json_of(
    &mut c,
    &Request::RoomCreate {
      title: Some("Tainted regular room".into()),
      place: None,
      from_thread: None,
      participants: vec![writer, model("claude-sonnet-5-5")],
      scopes: Vec::new(),
      mode: None,
      hop_cap: None,
      budget_usd: None,
    },
  )
  .await;
  let r = info["room"].as_str().unwrap().to_owned();
  let opus_t = info["participants"][0]["thread"]
    .as_str()
    .unwrap()
    .to_owned();

  taint_for_room(&mut c, &opus_t).await;
  say(&mut c, &r, "Please write a file in this room turn").await;
  assert!(questions(&node.home).is_empty());
  assert!(found(&node.data, "tainted-room-turn.txt").is_none());
  assert_write_refused(&seen);
  node.stop().await;
}

async fn taint_for_room(c: &mut Client, opus_t: &str) {
  // Taint opus_t with an untrusted profile that still permits `write_file`.
  c.request(&Request::Events {
    input: json!({
      "action": "subscribe",
      "topic": "taint-room/*",
      "thread": opus_t,
      "debounce_secs": 0.0,
      "profile": {"tools": ["write_file"]}
    })
    .to_string(),
    cwd: None,
  })
  .await
  .unwrap();
  c.request(&Request::Event {
    topic: "taint-room/one".into(),
    payload: json!({"msg": "untrusted"}).to_string(),
    ask: None,
    wait: false,
  })
  .await
  .unwrap();
  for _ in 0..200 {
    let (es, _) = entries(c, opus_t).await;
    if es.iter().any(|e| e["text"] == "Taint event handled.") {
      return;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
  }
  panic!("taint event not handled");
}

fn assert_write_refused(seen: &Seen) {
  assert!(
    of(seen, "opus").iter().any(|b| b
      .to_string()
      .contains("this thread is read-only: write_file is refused")),
    "expected read-only refusal (not tool ceiling)"
  );
}

/// A read-only room participant that starts a report-woken turn untrusted=false
/// (with `RoomAsk` constructed) and gets tainted midway by a woven untrusted
/// event ask must refuse `write_file` without raising an approval question
/// (issue 2026-12-28T195437Z-gamer-q6sm).
#[tokio::test(flavor = "multi_thread")]
async fn a_room_participant_tainted_mid_turn_stays_refused_without_asking() {
  let write_mid = format!("WAIT:3:{}", write("mid-taint.txt"));
  let s = scripts(&[("plain", &["Child done.", &write_mid, "Mid-taint done."])]);
  let (base, seen) = serve(s).await;
  let node = Node::start(&base).await;
  let mut c = node.client().await;
  let mut writer = model("claude-opus-5-5");
  writer.tools = true;
  let info = json_of(
    &mut c,
    &Request::RoomCreate {
      title: Some("Mid-turn taint room".into()),
      place: None,
      from_thread: None,
      participants: vec![writer, model("claude-sonnet-5-5")],
      scopes: Vec::new(),
      mode: None,
      hop_cap: None,
      budget_usd: None,
    },
  )
  .await;
  let r = info["room"].as_str().unwrap().to_owned();
  let opus_t = info["participants"][0]["thread"]
    .as_str()
    .unwrap()
    .to_owned();

  // Subscribe with an untrusted profile allowing `write_file` (does not taint
  // until an event arrives).
  c.request(&Request::Events {
    input: json!({
      "action": "subscribe",
      "topic": "mid/*",
      "thread": opus_t,
      "debounce_secs": 0.0,
      "profile": {"tools": ["write_file"]}
    })
    .to_string(),
    cwd: None,
  })
  .await
  .unwrap();

  // Detach a child reporting to opus_t -> starts opus_t's report-woken turn
  // while untainted (so `RoomAsk` is created).
  c.request(&Request::Detach {
    goal: "Report to trigger mid-turn taint test".into(),
    model: Some("anthropic/claude-haiku-5-5".into()),
    repo: None,
    cwd: None,
    parent: Some(opus_t.clone()),
    budget_usd: None,
    budget_tokens: None,
    budget_minutes: None,
    max_steps: None,
    global: false,
    node: None,
    context: None,
    no_tools: true,
    tools: Vec::new(),
    skills: Vec::new(),
    keep: false,
    memory: false,
    read_only: false,
    scopes: Vec::new(),
    ttl_secs: None,
  })
  .await
  .unwrap();

  // Wait until opus_t's report-woken turn is in-flight in the mock model call.
  let mut started = false;
  for _ in 0..200 {
    if of(&seen, "plain").len() >= 2 {
      started = true;
      break;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
  }
  assert!(started, "report-woken turn reached model call");

  // Weave an untrusted ask into the running turn -> taints opus_t midway.
  c.request(&Request::Event {
    topic: "mid/ask".into(),
    payload: json!({"msg": "untrusted mid-turn ask"}).to_string(),
    ask: Some(stitch_node::api::EventAsk {
      deadline_ms: 15_000,
      schema: None,
    }),
    wait: false,
  })
  .await
  .unwrap();

  let mut done = false;
  for _ in 0..240 {
    let (es, _) = entries(&mut c, &r).await;
    if es.iter().any(|e| e["text"] == "Mid-taint done.") {
      done = true;
      break;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
  }
  assert!(done, "mid-turn tainted report-woken turn finished");
  assert!(
    questions(&node.home).is_empty(),
    "mid-turn tainted participant must never raise approval questions: {:?}",
    questions(&node.home)
  );
  assert!(found(&node.data, "mid-taint.txt").is_none());
  assert!(
    of(&seen, "plain").iter().any(|b| b
      .to_string()
      .contains("this thread is read-only: write_file is refused")),
    "expected read-only refusal after mid-turn taint: {:?}",
    of(&seen, "plain")
  );
  node.stop().await;
}

/// Direct 1:1 messages to a read-only room participant (`to_room.is_none()`,
/// whether from the user or another thread) stay refused without asking
/// (issue 2026-12-28T195437Z-gamer-q6sm).
#[tokio::test(flavor = "multi_thread")]
async fn a_direct_message_to_a_read_only_room_participant_stays_refused_without_asking() {
  let write_user = write("direct-user.txt");
  let write_peer = write("direct-peer.txt");
  let s = scripts(&[(
    "plain",
    &[
      &write_user,
      "Direct user done.",
      &write_peer,
      "Direct peer done.",
    ],
  )]);
  let (base, seen) = serve(s).await;
  let node = Node::start(&base).await;
  let mut c = node.client().await;
  let mut writer = model("claude-opus-5-5");
  writer.tools = true;
  let info = json_of(
    &mut c,
    &Request::RoomCreate {
      title: Some("Direct 1:1 room".into()),
      place: None,
      from_thread: None,
      participants: vec![writer, model("claude-sonnet-5-5")],
      scopes: Vec::new(),
      mode: None,
      hop_cap: None,
      budget_usd: None,
    },
  )
  .await;
  let opus_t = info["participants"][0]["thread"]
    .as_str()
    .unwrap()
    .to_owned();
  let sonnet_t = info["participants"][1]["thread"]
    .as_str()
    .unwrap()
    .to_owned();

  // Direct 1:1 user send (`from: None` -> `from == "user"`, `to_room.is_none()`).
  c.request(&Request::Send {
    thread: opus_t.clone(),
    text: "Direct from user: write a file".into(),
    from: None,
    keep: true,
    interject: false,
    scopes: Vec::new(),
  })
  .await
  .unwrap();
  let mut user_done = false;
  for _ in 0..200 {
    let (es, _) = entries(&mut c, &opus_t).await;
    if es.iter().any(|e| e["text"] == "Direct user done.") {
      user_done = true;
      break;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
  }
  assert!(user_done, "direct user turn finished");

  // Direct 1:1 send from another thread (`from: Some(sonnet_t)`, `to_room.is_none()`).
  c.request(&Request::Send {
    thread: opus_t.clone(),
    text: "Direct from peer: write a file".into(),
    from: Some(sonnet_t),
    keep: true,
    interject: false,
    scopes: Vec::new(),
  })
  .await
  .unwrap();
  let mut peer_done = false;
  for _ in 0..200 {
    let (es, _) = entries(&mut c, &opus_t).await;
    if es.iter().any(|e| e["text"] == "Direct peer done.") {
      peer_done = true;
      break;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
  }
  assert!(peer_done, "direct peer turn finished");

  assert!(
    questions(&node.home).is_empty(),
    "direct 1:1 messages to read-only participant must not ask: {:?}",
    questions(&node.home)
  );
  assert!(found(&node.data, "direct-user.txt").is_none());
  assert!(found(&node.data, "direct-peer.txt").is_none());
  // Earlier requests repeat history; count only the final transcript.
  let refusals = of(&seen, "plain")
    .last()
    .unwrap()
    .to_string()
    .matches("this thread is read-only: write_file is refused")
    .count();
  assert_eq!(
    refusals,
    2,
    "expected read-only refusal on both direct turns (got {refusals}): {:?}",
    of(&seen, "plain")
  );
  node.stop().await;
}

/// A read-only participant removed from its room's current roster stays refused
/// without asking when woken by a report (issue 2026-12-28T195437Z-gamer-q6sm).
#[tokio::test(flavor = "multi_thread")]
async fn a_removed_room_participant_woken_by_a_report_stays_refused_without_asking() {
  removed_participant(false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_participant_removed_after_room_compaction_cannot_ask() {
  removed_participant(true).await;
}

async fn removed_participant(compact: bool) {
  let write_rem = write("removed-report.txt");
  let mut plain = vec!["Child done.", &write_rem, "Removed report done."];
  if compact {
    plain.insert(0, "Summary.");
  }
  let s = scripts(&[
    ("plain", &plain),
    ("opus", &["Ready."]),
    ("sonnet", &["Ready."]),
  ]);
  let (base, seen) = serve(s).await;
  let node = Node::start(&base).await;
  let mut c = node.client().await;
  let mut writer = model("claude-opus-5-5");
  writer.tools = true;
  let info = json_of(
    &mut c,
    &Request::RoomCreate {
      title: Some("Removed participant room".into()),
      place: None,
      from_thread: None,
      participants: vec![writer, model("claude-sonnet-5-5")],
      scopes: Vec::new(),
      mode: None,
      hop_cap: None,
      budget_usd: None,
    },
  )
  .await;
  let r = info["room"].as_str().unwrap().to_owned();
  let opus_t = info["participants"][0]["thread"]
    .as_str()
    .unwrap()
    .to_owned();

  if compact {
    say(&mut c, &r, "Ready?").await;
    let Reply::Forked(next) = c
      .request(&Request::Fork {
        thread: r.clone(),
        upto: None,
        last: Some(1),
        no_attachments: false,
        no_tools: false,
        summarize: true,
        as_chat: false,
      })
      .await
      .unwrap()
    else {
      panic!("expected compacted room")
    };
    let active = json_of(&mut c, &Request::RoomInfo { thread: next }).await;
    assert_ne!(active["participants"][0]["thread"], opus_t);
  }
  // Remove opus from the room's current roster.
  c.request(&Request::RoomUpdate {
    thread: r.clone(),
    add: Vec::new(),
    remove: vec!["opus".into()],
    mute: Vec::new(),
    unmute: Vec::new(),
    mode: None,
    hop_cap: None,
  })
  .await
  .unwrap();

  // Detach a child reporting to opus_t -> wakes opus_t with a report.
  c.request(&Request::Detach {
    goal: "Report to removed participant".into(),
    model: Some("anthropic/claude-haiku-5-5".into()),
    repo: None,
    cwd: None,
    parent: Some(opus_t.clone()),
    budget_usd: None,
    budget_tokens: None,
    budget_minutes: None,
    max_steps: None,
    global: false,
    node: None,
    context: None,
    no_tools: true,
    tools: Vec::new(),
    skills: Vec::new(),
    keep: false,
    memory: false,
    read_only: false,
    scopes: Vec::new(),
    ttl_secs: None,
  })
  .await
  .unwrap();

  let mut done = false;
  for _ in 0..200 {
    let (es, _) = entries(&mut c, &opus_t).await;
    if es.iter().any(|e| e["text"] == "Removed report done.") {
      done = true;
      break;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
  }
  assert!(done, "removed participant report-woken turn finished");
  assert!(
    questions(&node.home).is_empty(),
    "removed room participant must not raise approval questions: {:?}",
    questions(&node.home)
  );
  assert!(found(&node.data, "removed-report.txt").is_none());
  assert!(
    of(&seen, "plain").iter().any(|b| b
      .to_string()
      .contains("this thread is read-only: write_file is refused")),
    "expected read-only refusal for removed participant: {:?}",
    of(&seen, "plain")
  );
  node.stop().await;
}

/// A room hosted on `mac` whose round starts on `mac` directly (e.g. from loose
/// ends or another device, never typed from `phone`) still reads as working on
/// `phone` (`RoomInfo.running`, `Threads { status: "working" }`, and the
/// participant thread too), and returns to idle once the round ends.
#[tokio::test(flavor = "multi_thread")]
async fn a_hosted_room_running_on_mac_shows_working_on_phone() {
  let gate_dir = tempfile::tempdir().unwrap();
  let gate = gate_dir.path().join("release");
  let opus_script = format!("HOLD:{}:Opus finished.", gate.display());
  let mut h = Hosted::start(scripts(&[
    ("opus", &[opus_script.as_str()]),
    ("sonnet", &["[pass]"]),
  ]))
  .await;
  // Sync so `mac` has the room and participant records before starting locally.
  let mut p = h.phone().await;
  p.request(&Request::Sync { peer: None }).await.unwrap();
  let info = json_of(
    &mut p,
    &Request::RoomInfo {
      thread: h.room.clone(),
    },
  )
  .await;
  let opus_thread = info["participants"][0]["thread"]
    .as_str()
    .unwrap()
    .to_owned();

  // Start the round directly on `mac`, bypassing `phone` completely.
  let mac_dir = h.mac.clone();
  let room_id = h.room.clone();
  let round = tokio::spawn(async move {
    let mut m = Client::connect(&mac_dir).await.unwrap();
    say(&mut m, &room_id, "@opus check this").await;
  });
  h.asked("opus", 1).await;

  // Poll `phone` while `mac` is held mid-round: both the room and Opus must read as working.
  let mut saw_room_info = false;
  let mut saw_working_rows = false;
  for _ in 0..80 {
    let rinfo = json_of(
      &mut p,
      &Request::RoomInfo {
        thread: h.room.clone(),
      },
    )
    .await;
    if rinfo["running"] == true {
      saw_room_info = true;
    }
    let list = json_of(
      &mut p,
      &Request::Threads {
        status: Some("working".into()),
        since: None,
        limit: Some(50),
        thread: None,
        place: None,
        forest: None,
      },
    )
    .await;
    let rows = list["threads"].as_array().unwrap();
    let has_room = rows
      .iter()
      .any(|r| r["id"] == h.room && r["state"] == "working");
    let has_opus = rows
      .iter()
      .any(|r| r["id"] == opus_thread && r["state"] == "working");
    if has_room && has_opus {
      saw_working_rows = true;
    }
    if saw_room_info && saw_working_rows {
      break;
    }
    tokio::time::sleep(Duration::from_millis(150)).await;
  }
  assert!(
    saw_room_info,
    "phone should see RoomInfo.running == true while mac runs the round"
  );
  assert!(
    saw_working_rows,
    "phone should see both the room and its speaking participant as working"
  );

  // Release Opus so the round on mac finishes and syncs, then phone must flip back to idle.
  std::fs::write(&gate, "go").unwrap();
  round.await.unwrap();
  p.request(&Request::Sync { peer: None }).await.unwrap();
  let mut idle_again = false;
  for _ in 0..40 {
    let rinfo = json_of(
      &mut p,
      &Request::RoomInfo {
        thread: h.room.clone(),
      },
    )
    .await;
    let list = json_of(
      &mut p,
      &Request::Threads {
        status: Some("working".into()),
        since: None,
        limit: Some(50),
        thread: None,
        place: None,
        forest: None,
      },
    )
    .await;
    let rows = list["threads"].as_array().unwrap();
    if rinfo["running"] == false
      && !rows
        .iter()
        .any(|r| r["id"] == h.room || r["id"] == opus_thread)
    {
      idle_again = true;
      break;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
  }
  assert!(
    idle_again,
    "phone should see the room and participant return to idle once the round ends"
  );
  h.stop_phone().await;
  h.stop_mac().await;
}
