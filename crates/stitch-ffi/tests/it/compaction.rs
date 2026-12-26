//! A compaction as the app sees it (design §2.15, "One conversation"): the
//! chat's listener told, one row in the list, the old ID resolving to the
//! newest, and the transcript read over the chain with its divider.

use std::io::{Read, Write};
use std::sync::{Arc, Mutex};

use stitch_ffi::{ChatListener, CompactionInfo, Stitch};
use stitch_node::config::{AppsSettings, Config, ProviderConfig, ThreadSettings};
use stitch_node::keys::{self, Store};

fn wait<T>(f: impl std::future::Future<Output = T>) -> T {
  tokio::runtime::Builder::new_current_thread()
    .build()
    .unwrap()
    .block_on(f)
}

/// A provider answering each request with the next response, on a
/// thread of its own.
fn serve(responses: Vec<String>) -> String {
  let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
  let base = format!("http://{}", listener.local_addr().unwrap());
  std::thread::spawn(move || {
    for response in responses {
      let (mut sock, _) = listener.accept().unwrap();
      let mut buf = Vec::new();
      let mut chunk = [0u8; 65536];
      loop {
        let n = sock.read(&mut chunk).unwrap();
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
            let n = sock.read(&mut chunk).unwrap();
            buf.extend_from_slice(&chunk[..n]);
          }
          break;
        }
      }
      sock.write_all(response.as_bytes()).unwrap();
      let _ = sock.shutdown(std::net::Shutdown::Both);
    }
  });
  base
}

/// An Anthropic stream answering `text`, its prompt 80 tokens.
fn answer(text: &str) -> String {
  let events = [
    (
      "message_start",
      r#"{"type":"message_start","message":{"model":"claude-opus-5-5","usage":{"input_tokens":80}}}"#
        .to_owned(),
    ),
    (
      "content_block_start",
      r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#
        .to_owned(),
    ),
    (
      "content_block_delta",
      format!(
        r#"{{"type":"content_block_delta","index":0,"delta":{{"type":"text_delta","text":"{text}"}}}}"#
      ),
    ),
    (
      "content_block_stop",
      r#"{"type":"content_block_stop","index":0}"#.to_owned(),
    ),
    (
      "message_delta",
      r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":5}}"#
        .to_owned(),
    ),
    ("message_stop", r#"{"type":"message_stop"}"#.to_owned()),
  ];
  let body: String = events
    .iter()
    .map(|(n, d)| format!("event: {n}\ndata: {d}\n\n"))
    .collect();
  format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n{body}")
}

/// What a chat streamed, in order.
#[derive(Default)]
struct Heard(Mutex<Vec<String>>, Mutex<Option<CompactionInfo>>);

impl ChatListener for Heard {
  fn thread(&self, id: String) {
    self.0.lock().unwrap().push(format!("thread {id}"));
  }
  fn text(&self, _: String) {}
  fn thinking(&self, _: String) {}
  fn tool_call(&self, _: String) {}
  fn tool_result(&self, _: bool, _: String) {}
  fn note(&self, text: String) {
    self.0.lock().unwrap().push(format!("note {text}"));
  }
  fn compacted(&self, c: CompactionInfo) {
    self.0.lock().unwrap().push(format!("compacted {}", c.to));
    *self.1.lock().unwrap() = Some(c);
  }
  fn retry(&self, _: String) {}
  fn woven(&self, _: Vec<u64>) {}
}

#[test]
fn a_compacted_chat_reads_as_one_conversation_in_the_app() {
  let dir = tempfile::tempdir().unwrap();
  let data = dir.path().join("data");
  let base = serve(vec![
    answer("Hi."),
    answer("SUMMARY-WORDS"),
    answer("Second."),
  ]);
  // Its first step sends 80 tokens of a 90-token window: the next turn
  // compacts first.
  let mut config = Config {
    discovery: Some("local".into()),
    sync_interval_secs: Some(0),
    apps: Some(AppsSettings {
      port: Some(0),
      ..Default::default()
    }),
    default_model: Some("anthropic/claude-opus-5-5".into()),
    threads: Some(ThreadSettings {
      compact_at: Some(80),
      compact_keep: Some(2),
      titles: Some(false),
      ..Default::default()
    }),
    ..Config::default()
  };
  config.providers.insert(
    "anthropic".into(),
    ProviderConfig {
      kind: "anthropic".into(),
      base_url: Some(base),
      context_window: Some(90),
      ..ProviderConfig::default()
    },
  );
  config.save(&data).unwrap();
  keys::set(&data, "anthropic", "sk-test", Store::File).unwrap();
  let stitch = Stitch::open(data.display().to_string(), "phone".into()).unwrap();

  let chat = |thread: Option<String>, text: &str| {
    let heard = Arc::new(Heard::default());
    let out = wait(stitch.chat(
      thread,
      None,
      None,
      text.into(),
      Vec::new(),
      None,
      false,
      Vec::new(),
      heard.clone(),
    ))
    .unwrap();
    (out, heard)
  };
  let (first, _) = chat(None, "hello");
  let old = first.thread;
  wait(stitch.pin(old.clone(), true)).unwrap();
  wait(stitch.rename(old.clone(), "My talk".into())).unwrap();

  let (second, heard) = chat(Some(old.clone()), "again");
  let new = second.thread;
  assert_ne!(new, old);
  let c = heard
    .1
    .lock()
    .unwrap()
    .clone()
    .expect("told of the compaction");
  assert_eq!(
    (c.from.as_str(), c.to.as_str()),
    (old.as_str(), new.as_str())
  );
  assert_eq!(c.window, 90);
  assert!(c.said.starts_with("compacted here ("), "{}", c.said);
  assert!(c.summary.contains("SUMMARY-WORDS"), "{}", c.summary);
  // The divider before the thread it goes on in, and no note for it.
  let events = heard.0.lock().unwrap().clone();
  let at = events
    .iter()
    .position(|e| e.starts_with("compacted"))
    .unwrap();
  assert!(
    events[at + 1..].contains(&format!("thread {new}")),
    "{events:?}"
  );
  assert!(!events.iter().any(|e| e.contains("── ")), "{events:?}");

  // One row: the newest, the chain's pin and title, the old one earlier.
  let threads = wait(stitch.clone().threads()).unwrap();
  assert_eq!(
    threads.len(),
    1,
    "{:?}",
    threads.iter().map(|t| &t.id).collect::<Vec<_>>()
  );
  assert_eq!(threads[0].id, new);
  assert!(threads[0].pinned);
  assert_eq!(threads[0].title, "My talk");
  assert_eq!(threads[0].earlier, vec![old.clone()]);

  // Whatever the app kept, it opens the newest.
  assert_eq!(wait(stitch.clone().newest(old.clone())), new);
  assert_eq!(wait(stitch.clone().newest(new.clone())), new);
  assert_eq!(wait(stitch.clone().newest("not-an-id".into())), "not-an-id");

  // The transcript over the chain: the old thread's, the divider with its
  // compaction, the new one's; the old messages with no IDs.
  let entries = wait(stitch.clone().transcript(new.clone())).unwrap();
  let d = entries
    .iter()
    .position(|e| e.who == "compacted")
    .expect("a divider");
  assert_eq!(entries[d].compaction.as_ref(), Some(&c));
  assert_eq!(entries[d].text, c.said);
  assert!(
    entries[..d]
      .iter()
      .any(|e| e.text == "hello" && e.id.is_none() && e.at.is_some_and(|t| t > 0))
  );
  assert!(
    entries[d + 1..]
      .iter()
      .any(|e| e.text.contains("Second.") && e.at.is_some_and(|t| t > 0))
  );
  assert!(entries.iter().filter(|e| e.compaction.is_some()).count() == 1);
  // What a chat shows first: the transcript's last entries, read from the
  // newest thread of the chain back (`lineage_tail`), entry for entry the
  // whole one's end, at every length; and whether more come before.
  let key = |e: &stitch_ffi::Entry| (e.who.clone(), e.text.clone(), e.id.clone(), e.at);
  for n in 1..=entries.len() + 1 {
    let tail = wait(stitch.clone().transcript_tail(new.clone(), n as u32)).unwrap();
    let from = entries.len().saturating_sub(n);
    assert_eq!(
      tail.entries.iter().map(key).collect::<Vec<_>>(),
      entries[from..].iter().map(key).collect::<Vec<_>>(),
      "the last {n}"
    );
    assert_eq!(tail.earlier, n < entries.len(), "the last {n}: earlier");
  }
  // The old thread as it was: no divider, nothing after it.
  let before = wait(stitch.clone().transcript(old)).unwrap();
  assert!(before.iter().all(|e| e.who != "compacted"));
  assert!(!before.iter().any(|e| e.text.contains("Second.")));
  wait(stitch.stop()).unwrap();
}

/// A chat opens on its transcript's last entries (`transcript_tail`),
/// and whether more come before them, read again as the thread moves.
#[test]
fn a_chat_reads_its_transcripts_tail_as_it_moves() {
  let dir = tempfile::tempdir().unwrap();
  let data = dir.path().join("data");
  let base = serve(vec![answer("Hi."), answer("Second.")]);
  let mut config = Config {
    discovery: Some("local".into()),
    sync_interval_secs: Some(0),
    apps: Some(AppsSettings {
      port: Some(0),
      ..Default::default()
    }),
    default_model: Some("anthropic/claude-opus-5-5".into()),
    threads: Some(ThreadSettings {
      titles: Some(false),
      ..Default::default()
    }),
    ..Config::default()
  };
  config.providers.insert(
    "anthropic".into(),
    ProviderConfig {
      kind: "anthropic".into(),
      base_url: Some(base),
      ..ProviderConfig::default()
    },
  );
  config.save(&data).unwrap();
  keys::set(&data, "anthropic", "sk-test", Store::File).unwrap();
  let stitch = Stitch::open(data.display().to_string(), "phone".into()).unwrap();
  let chat = |thread: Option<String>, text: &str| {
    wait(stitch.chat(
      thread,
      None,
      None,
      text.into(),
      Vec::new(),
      None,
      false,
      Vec::new(),
      Arc::new(Heard::default()),
    ))
    .unwrap()
  };
  let thread = chat(None, "hello").thread;
  let whole = wait(stitch.clone().transcript(thread.clone())).unwrap();
  let tail = wait(stitch.clone().transcript_tail(thread.clone(), 1)).unwrap();
  assert_eq!(tail.entries.len(), 1);
  assert!(tail.earlier);
  assert_eq!(tail.entries[0].text, whole.last().unwrap().text);
  assert!(
    tail.entries[0].text.contains("Hi."),
    "{}",
    tail.entries[0].text
  );
  // More of it than it has: all of it.
  let all = wait(stitch.clone().transcript_tail(thread.clone(), 1000)).unwrap();
  assert_eq!(all.entries.len(), whole.len());
  assert!(!all.earlier);

  chat(Some(thread.clone()), "again");
  let after = wait(stitch.clone().transcript_tail(thread.clone(), 1)).unwrap();
  assert!(
    after.entries[0].text.contains("Second."),
    "{}",
    after.entries[0].text
  );
  let whole = wait(stitch.clone().transcript(thread.clone())).unwrap();
  let again = wait(stitch.clone().transcript_tail(thread, 1000)).unwrap();
  assert_eq!(again.entries.len(), whole.len());
  wait(stitch.stop()).unwrap();
}

/// The list gives each thread's context size, as its latest step measured
/// it, beside its model's window: the one that step was measured against,
/// before any guess of this device's.
#[test]
fn the_list_says_each_threads_context_beside_its_window() {
  let dir = tempfile::tempdir().unwrap();
  let data = dir.path().join("data");
  let base = serve(vec![answer("Hi."), answer("Again.")]);
  let mut config = Config {
    discovery: Some("local".into()),
    sync_interval_secs: Some(0),
    apps: Some(AppsSettings {
      port: Some(0),
      ..Default::default()
    }),
    default_model: Some("anthropic/claude-opus-5-5".into()),
    threads: Some(ThreadSettings {
      titles: Some(false),
      ..Default::default()
    }),
    ..Config::default()
  };
  config.providers.insert(
    "anthropic".into(),
    ProviderConfig {
      kind: "anthropic".into(),
      base_url: Some(base),
      ..ProviderConfig::default()
    },
  );
  config.save(&data).unwrap();
  keys::set(&data, "anthropic", "sk-test", Store::File).unwrap();
  let stitch = Stitch::open(data.display().to_string(), "phone".into()).unwrap();

  let heard = Arc::new(Heard::default());
  let out = wait(stitch.chat(
    None,
    None,
    None,
    "hello there, ".repeat(200),
    Vec::new(),
    None,
    false,
    Vec::new(),
    heard,
  ))
  .unwrap();
  let threads = wait(stitch.clone().threads()).unwrap();
  let row = threads.iter().find(|t| t.id == out.thread).expect("listed");
  // Stitch's own measure of the conversation (its long message in), not
  // the 80 tokens the provider reported; Claude's window, of a family known.
  let tokens = row.context_tokens.expect("a step measured it");
  assert!(tokens > 200, "{tokens}");
  assert_eq!(row.context_window, Some(1_000_000));

  // The window the node running it measured it against goes with its
  // step (`Usage::context_window`): said before this device's own guess,
  // whatever its configuration says (a phone listing a thread another
  // node runs).
  config
    .providers
    .get_mut("anthropic")
    .unwrap()
    .context_window = Some(200);
  config.save(&data).unwrap();
  let threads = wait(stitch.clone().threads()).unwrap();
  let row = threads.iter().find(|t| t.id == out.thread).unwrap();
  assert_eq!(row.context_tokens, Some(tokens));
  assert_eq!(row.context_window, Some(1_000_000));

  // The thread open reads the same from its transcript.
  let open = wait(stitch.clone().thread_context(out.thread.clone()))
    .unwrap()
    .expect("measured");
  assert_eq!((open.tokens, open.window), (tokens, Some(1_000_000)));
}
