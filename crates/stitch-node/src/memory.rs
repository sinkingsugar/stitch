//! Memory on the node (design §2.9): engram over EmbeddingGemma 2, folded
//! from `memory` records, with edge talk's field-tested policy.
//!
//! - **Facts are records.** An exchange's credit and dismissals and its
//!   messages' observations go into one `memory` record in the thread's
//!   repository; a thread leaving or rejoining memory too. A sleep (once
//!   every twenty hours, fleet-wide) and a gist go into the home workspace.
//! - **The graph is a fold** (stitch-memory): every node folds every memory
//!   record in ID order and gets the same graph and log.
//! - **A node observes what happens in front of it:** the turns it runs,
//!   and the threads it is told to bring into memory. A thread's messages
//!   not observed yet (a crash, a thread from before memory) are observed
//!   on its next exchange here.
//! - **Unasked recall** (edge talk's ambient channel): what observations
//!   surfaced parks per thread; before a turn, the user's message is the
//!   cue (embedded as it will be stored), its novelty sets how close a
//!   memory must be, the cortex proposes too, and every candidate is
//!   resolved, floored, deduplicated against what the thread was already
//!   given and verified against the cue: near it (nearer when it is of
//!   another project), and sharing words with it. Only a cue with a topic gets a
//!   note; a thread with an unanswered note gets none; whatever was not
//!   used waits for the next turn. The note is part of the message (not
//!   the system prompt) and invites an invisible dismissal.
//! - **Asked recall:** the `recall` tool (episodic memory, then a keyword
//!   search over every thread).
//! - **Feedback:** what helped is credited, what was dismissed (by marker,
//!   or by citing it without using it) is knocked; sleep knocks what is
//!   shown again and again without helping; quiet clusters become gists.
//! - **Follow-ups:** when an exchange surfaces something new, the model may
//!   add one afterthought, unprompted, at most once per message of the
//!   user's and a minute apart; it may decline with an invisible marker.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use jiff::Timestamp;
use serde_json::{Value, json};
use stitch_memory::{
  AMBIENT_BUDGET, AMBIENT_BUFFER, AMBIENT_READS, ANSWER_WORDS, Applied, At, CueWords, Encoder,
  Fact, Fold, Folding, ModelFiles, QUOTE_WORDS, SAME_THREAD_DUP_OVERLAP, Stats, WORD_SAMPLE, Words,
};
use stitch_net::NodeState;
use stitch_providers::{Content, Message, Request, ToolDef};
use stitch_records::{Author, Draft, Event, Msg, Part, RecordId, RepoId, Role, kinds};
use stitch_store::RecordRoot;

use crate::chat::{ChatContext, thread_events};
use crate::config::{Config, MemorySettings};
use crate::tools::ToolOutcome;

/// Hours between sleeps, fleet-wide.
const SLEEP_HOURS: i64 = 20;
/// Only what happened this recently feeds unasked recall: catching up on
/// a thread's history is ingestion, not experience.
const RECENT_MINUTES: i64 = 30;
/// Messages observed per record when catching up.
const HEAL_BATCH: usize = 256;
/// What catching up leaves free to embed an image: the vision projector's
/// compute buffers (an image is at most 256 tokens) and room to spare.
/// Where the OS caps an app's memory (iOS) and less is left, the image
/// waits for a later catch-up: a background backfill must not be what an
/// out-of-memory crash comes from. Live observations are not held back.
const HEAL_IMAGE_HEADROOM: u64 = 1 << 30;

/// Whether catching up may embed an image, given how much more memory the
/// process may take (`None`: no OS limit to mind).
fn heal_may_embed_image(available: Option<u64>) -> bool {
  available.is_none_or(|a| a >= HEAL_IMAGE_HEADROOM)
}
/// The least time between two follow-ups in a thread.
const FOLLOW_UP_FLOOR: Duration = Duration::from_secs(60);
/// The longest text encoded, in tokens, unless `[memory] context` says:
/// the encoder's compute buffers grow with it (about 1.5 GB at 8192), too
/// much for a phone, where a longer message is encoded by its beginning.
#[cfg(not(any(target_os = "ios", target_os = "visionos")))]
const CONTEXT: u32 = 8192;
#[cfg(any(target_os = "ios", target_os = "visionos"))]
const CONTEXT: u32 = 2048;
/// Keyword-search hits a recall adds, and their words.
const ARCHIVE_TOP: usize = 5;
const ARCHIVE_WORDS: usize = 80;
/// Words of a gist's fragment; the gist writer's answer at most.
const GIST_FRAGMENT_WORDS: usize = 80;
const GIST_MAX_TOKENS: u32 = 256;

const NOTE_HEADER: &str = "Associative memory surfaced these past messages as possibly relevant. \
  Use them only if they actually help; otherwise ignore them silently. ";
const NOTE_WANDER: &str = "The current topic looks like new territory (no established memories \
  nearby), so associative memory wandered: what follows is a DISTANT association — a stray \
  thought, not a match. Use it only if it sparks something; otherwise ignore it silently. ";

const GIST_SYSTEM: &str = "You distill episodic memory fragments from past conversations into \
  one durable long-term memory. You are precise and never invent details.";
const GIST_INSTRUCTION: &str = "\n\n---\n\nWrite the durable memory these numbered fragments \
  amount to: ONE short paragraph, at most 60 words. Keep concrete specifics (names, numbers, \
  files, decisions, outcomes); leave out conversational filler and anything transient. Output \
  ONLY the paragraph — no preamble, no quotes, no markdown.\n\nAdditionally: if any fragments \
  are PURE conversational chaff (status noise, fillers, standby lines) containing nothing \
  durable at all, add one final line exactly of the form `DROP: 2, 5` listing their numbers. \
  Never list a fragment that mentions a fact, name, number, file, or decision. If none \
  qualify, add no such line.";

#[derive(Default)]
struct State {
  /// Everything folded, the fold, and its checkpoints (on disk, under the
  /// data directory's `memory-fold`: a local cache, never synced).
  folding: Folding,
  folded: BTreeSet<String>,
  last_sleep: Option<RecordId>,
  /// Threads the user deleted: what was observed of them is not folded.
  deleted: BTreeSet<String>,
}

impl State {
  fn fold(&self) -> &Fold {
    self.folding.fold()
  }
}

/// Where the fold's checkpoints are kept.
fn checkpoints_dir(data: &Path) -> PathBuf {
  data.join("memory-fold")
}

/// An observation of a message of one of `threads`.
fn observes(f: &Fact, threads: &BTreeSet<String>) -> bool {
  matches!(f, Fact::Observe { place, .. }
    if stitch_memory::thread_of(place).is_some_and(|t| threads.contains(t)))
}

/// Whether a memory record holds only what came from `threads`: their
/// messages' observations, the feedback of their notes, their leaving or
/// rejoining memory (an exchange's record, written in the thread's
/// repository).
fn only_of(fields: &Value, threads: &BTreeSet<String>) -> bool {
  let of = |place: Option<&str>| {
    place
      .and_then(stitch_memory::thread_of)
      .is_some_and(|t| threads.contains(t))
  };
  let Some(facts) = fields.get("facts").and_then(Value::as_array) else {
    return false;
  };
  !facts.is_empty()
    && facts.iter().all(|f| {
      if let Some(t) = f.get("thread").and_then(Value::as_str) {
        threads.contains(t)
      } else if f.get("at").is_some() {
        of(f.get("at").and_then(Value::as_str))
      } else if f.get("credit").is_some() || f.get("penalize").is_some() {
        of(f.get("note").and_then(Value::as_str))
      } else {
        false
      }
    })
}

/// Whether a message is conversational content worth observing, indexing, and
/// recalling — excluding system messages, tool output, memory notes, and
/// internal harness plumbing (spawned reports, wake-ups, job notices, schedule
/// prompts, loose-ends nudges, and inter-thread relay headers).
fn observable_message(m: &Msg) -> bool {
  if m.role == Role::System {
    return false;
  }
  if let Some(from) = m.from.as_deref()
    && (matches!(from, "tool" | "memory" | "stitch" | "loose-ends")
      || from.starts_with("schedule "))
  {
    return false;
  }
  // A teammate's words, not the user's: the space has its own memory.
  if crate::spaces::say::teammate(m).is_some() {
    return false;
  }
  if m.role == Role::User {
    let text = message_text(&m.parts);
    let trimmed = text.trim_start();
    if trimmed.starts_with("[Report ")
      || trimmed.starts_with("[Stitch:")
      || trimmed.starts_with("[Job ")
      || trimmed.starts_with("[Message from thread ")
      || trimmed.starts_with("[Schedule ")
    {
      return false;
    }
  }
  true
}

/// Whether a memory's text is substantial enough to surface (images always
/// pass, since their short `[an image ...]` placeholder stands for visual
/// content matched by the vision projector).
fn substantial_recollection(r: &Recollection) -> bool {
  r.place
    .split_once('#')
    .is_some_and(|(_, m)| m.contains(':'))
    || stitch_memory::substantial(&r.text)
}

/// Canonical destination key for deduplicating resolved recollections: gists
/// keep `gist:<hex>`, while messages (and their `:aN` image attachments)
/// normalize to `<thread>#<base_msg>` so multiple handles resolving to the
/// same message never duplicate in output.
fn canonical_dest(place: &str) -> String {
  if place.starts_with("gist:") {
    return place.to_owned();
  }
  match (
    stitch_memory::thread_of(place),
    stitch_memory::msg_of(place),
  ) {
    (Some(t), Some(m)) => format!("{t}#{}", m.split(':').next().unwrap_or(m)),
    _ => place.to_owned(),
  }
}

/// The repository a memory's thread is in now (a project split moves it),
/// else the one its place was written with.
fn repo_of(state: &NodeState, place: &str) -> Option<RepoId> {
  let thread: RecordId = stitch_memory::thread_of(place)?.parse().ok()?;
  let record = state
    .index
    .lock()
    .expect("index lock")
    .record(&thread)
    .ok()
    .flatten();
  record.map(|r| r.repo).or_else(|| {
    let (head, _) = place.split_once('#')?;
    head.rsplit_once(':')?.0.parse().ok()
  })
}

/// A thread's cue: the user's last message, as stored, and its novelty.
#[derive(Clone)]
struct Cue {
  raw: Vec<f32>,
  novelty: f32,
  text: String,
}

/// What this node keeps about a thread between turns (edge talk kept it
/// in its globals: it is attention, not memory).
#[derive(Default)]
struct Session {
  /// Surfaced memories waiting for a turn, newest first.
  buffer: Vec<u64>,
  cue: Option<Cue>,
  /// The user spoke since the last follow-up.
  armed: bool,
  last_follow_up: Option<Instant>,
  /// What the `recall` tool showed this exchange.
  tool_shown: Vec<u64>,
  /// Embeddings made for a cue, kept to observe its message with.
  embedded: HashMap<String, Vec<f32>>,
  /// Where the last note went (its message's place), for the feedback on
  /// it to name.
  note_place: Option<String>,
}

/// A memory as shown to the model.
#[derive(Clone, Debug)]
pub(crate) struct Shown {
  pub handle: u64,
  /// What the model read (a question with its answer).
  pub text: String,
  /// The memory's own text, which the substance floor judges.
  pub own: String,
}

/// An unasked note: the block the model reads, the handles it holds and
/// what it showed.
#[derive(Clone, Debug)]
pub(crate) struct Note {
  pub block: String,
  pub handles: Vec<String>,
  pub shown: Vec<Shown>,
  /// How it was chosen, written with it (see `Part::Recalled`).
  pub measures: Value,
}

pub(crate) struct Memory {
  encoder: Option<Arc<Encoder>>,
  state: Mutex<State>,
  sessions: Mutex<HashMap<String, Session>>,
  archive: Mutex<Archive>,
  /// The words of the memories sampled to weigh a cue's (`cue_words`), by
  /// place; `None`: not readable here.
  sample: Mutex<HashMap<String, Option<Words>>>,
  // Cache cues, never answers: sync, rewind and deletion change eligibility.
  search_cues: tokio::sync::Mutex<Vec<(String, Vec<f32>)>>,
  /// The order of the app's last foreground change applied (`foreground`).
  foreground_seq: Mutex<u64>,
}

/// How long the encoder of an app in the background keeps its model
/// before it is freed: an app back in front sooner (a glance at another
/// app) does not load it again. The app keeps itself running that long.
pub const RELEASE_AFTER: Duration = Duration::from_secs(15);

fn tag() -> String {
  format!("{:016x}", stitch_memory::center().tag_u64)
}

fn hex(h: u64) -> String {
  format!("{h:016x}")
}

fn unhex(s: &str) -> Option<u64> {
  (s.len() == 16)
    .then(|| u64::from_str_radix(s, 16).ok())
    .flatten()
}

/// Downloads EmbeddingGemma 2 (and, with `images`, its vision projector)
/// into the data directory's `models/`; the files there.
pub async fn install(
  data: &Path,
  images: bool,
  mut progress: impl FnMut(&str, u64, u64),
) -> crate::Result<Vec<PathBuf>> {
  let dir = models_dir(data);
  std::fs::create_dir_all(&dir).map_err(crate::Error::io(dir.display()))?;
  let http = crate::web::http_client();
  let mut names = vec![ModelFiles::MODEL];
  if images {
    names.push(ModelFiles::PROJECTOR);
  }
  let mut out = Vec::new();
  for name in names {
    let path = dir.join(name);
    if !path.is_file() {
      let url = format!("{}/{name}", ModelFiles::SOURCE);
      let mut response = http
        .get(&url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|e| crate::Error::Config(format!("{url}: {e}")))?;
      let total = response.content_length().unwrap_or(0);
      let partial = path.with_extension("partial");
      let mut file =
        std::fs::File::create(&partial).map_err(crate::Error::io(partial.display()))?;
      let mut got = 0u64;
      while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| crate::Error::Config(e.to_string()))?
      {
        std::io::Write::write_all(&mut file, &chunk)
          .map_err(crate::Error::io(partial.display()))?;
        got += chunk.len() as u64;
        progress(name, got, total);
      }
      std::fs::rename(&partial, &path).map_err(crate::Error::io(path.display()))?;
    }
    out.push(path);
  }
  Ok(out)
}

/// Removes the model files `install` downloads (memory is off from the
/// node's next start; its facts stay, synced); `images`: only the vision
/// projector.
pub fn uninstall(data: &Path, images: bool) -> crate::Result<()> {
  let dir = models_dir(data);
  let mut names = vec![ModelFiles::PROJECTOR];
  if !images {
    names.push(ModelFiles::MODEL);
  }
  for name in names {
    let path = dir.join(name);
    match std::fs::remove_file(&path) {
      Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
        return Err(crate::Error::io(path.display())(e));
      }
      _ => {}
    }
  }
  Ok(())
}

/// The models installed: the text model, and the vision projector.
pub fn installed(data: &Path) -> (bool, bool) {
  let dir = models_dir(data);
  (
    dir.join(ModelFiles::MODEL).is_file(),
    dir.join(ModelFiles::PROJECTOR).is_file(),
  )
}

/// The models directory in the data directory.
pub(crate) fn models_dir(data: &Path) -> PathBuf {
  data.join("models")
}

/// What the model is told when memory follows up unprompted.
pub(crate) fn follow_up_instruction() -> String {
  format!(
    "(These memories surfaced associatively after your previous reply — the user has NOT sent \
     a new message. Continue naturally: if a memory adds a worthwhile connection, mention it \
     briefly as an afterthought; keep it short either way. If nothing is worth adding, reply \
     with only the invisible character \"{}\" and nothing else — the user will see no message \
     at all.)",
    stitch_memory::DISMISS
  )
}

/// A message's own text: its text parts, without notes Stitch added.
fn message_text(parts: &[Part]) -> String {
  parts
    .iter()
    .filter_map(|p| match p {
      Part::Text { text } => Some(text.as_str()),
      _ => None,
    })
    .collect::<Vec<_>>()
    .join("\n")
}

/// At most `max` words (split at spaces, as edge talk did), and `more`
/// after them when cut.
fn cap_words(text: &str, max: usize, more: &str) -> String {
  let words: Vec<&str> = text.split(' ').collect();
  if words.len() <= max {
    text.to_owned()
  } else {
    format!("{}{more}", words[..max].join(" "))
  }
}

/// A thread's messages with, for each, whether it is a final answer (an
/// assistant message with text that asked for no tools).
fn messages_and_answers(events: &[Event]) -> Vec<(&Msg, bool)> {
  let mut out: Vec<(&Msg, bool)> = Vec::new();
  for (i, e) in events.iter().enumerate() {
    if let Event::Msg(m) = e {
      let calls_tools = events[i + 1..]
        .iter()
        .take_while(|n| !matches!(n, Event::Msg(_)))
        .any(|n| matches!(n, Event::ToolCall(_)));
      let text = message_text(&m.parts);
      let answer = m.role == Role::Assistant
        && !calls_tools
        && !text.trim().is_empty()
        && !stitch_memory::marker_only(&text);
      out.push((m, answer));
    }
  }
  out
}

/// Whether the thread's latest note is still waiting for an answer (its
/// exchange was cancelled): one unanswered note at most.
fn note_unanswered(events: &[Event]) -> bool {
  let msgs = messages_and_answers(events);
  let Some(last) = msgs
    .iter()
    .rposition(|(m, _)| m.parts.iter().any(|p| matches!(p, Part::Recalled { .. })))
  else {
    return false;
  };
  !msgs[last + 1..].iter().any(|(_, answer)| *answer)
}

/// Handles a thread was already given: its notes', and those its `recall`
/// results cite.
fn noted(events: &[Event]) -> BTreeSet<u64> {
  let mut out = BTreeSet::new();
  for e in events {
    match e {
      Event::Msg(m) => {
        for p in &m.parts {
          if let Part::Recalled { handles, .. } = p {
            out.extend(handles.iter().filter_map(|h| unhex(h)));
          }
        }
      }
      Event::ToolResult(r) => {
        out.extend(cited(
          r.output.get("text").and_then(Value::as_str).unwrap_or(""),
        ));
      }
      _ => {}
    }
  }
  out
}

/// Handles cited as `[id <16 hex>` in a text.
fn cited(text: &str) -> Vec<u64> {
  text
    .match_indices("[id ")
    .filter_map(|(i, _)| text.get(i + 4..i + 20).and_then(unhex))
    .collect()
}

/// A resolved memory.
struct Recollection {
  handle: u64,
  /// Resolved place (`repo:thread#msg[:aN]` or `gist:<hex>`).
  place: String,
  sender: String,
  at: Timestamp,
  title: String,
  /// Its own text.
  text: String,
  /// For a user's message, the answer that followed: `(msg_id, handle, text)`.
  answer: Option<(String, u64, String)>,
  stats: Option<Stats>,
}

impl Recollection {
  /// The text the model reads: a question with its answer.
  fn paired(&self) -> String {
    match &self.answer {
      Some((_, _, a)) => format!(
        "{} ↳ answered: {}",
        self.text,
        cap_words(
          a,
          ANSWER_WORDS,
          " (…answer truncated; recall retrieves it in full)"
        )
      ),
      None => self.text.clone(),
    }
  }

  /// One note line: the bracket is provenance for the model and the mark
  /// the thread's dedup reads.
  fn line(&self, text: &str) -> String {
    let days = Timestamp::now().duration_since(self.at).as_secs().max(0) / 86_400;
    let title = if self.title.is_empty() {
      String::new()
    } else {
      format!(", in \"{}\"", self.title)
    };
    let s = self.stats.unwrap_or(Stats {
      strength: 1.0,
      count: 1,
      used: false,
    });
    format!(
      "- [id {}, {days}d ago, {}{title}, seen {}x, strength {:.1}{}]: {text}\n",
      hex(self.handle),
      self.sender,
      s.count,
      s.strength,
      if s.used { ", helped before" } else { "" }
    )
  }
}

impl Memory {
  pub fn new(data: &Path, settings: &MemorySettings) -> Memory {
    let encoder = (settings.enabled != Some(false))
      .then(|| ModelFiles::in_dir(&models_dir(data)))
      .flatten()
      .map(|files| {
        Arc::new(Encoder::new(
          files,
          settings.images != Some(false),
          settings.gpu != Some(false),
          settings.context.unwrap_or(CONTEXT),
        ))
      });
    // A checkpoint holds what one build's fold made: a build that does not
    // say what it was built from (a test, a checkout with changes) keeps
    // its checkpoints in memory only.
    let build = crate::build();
    let folding = if build == "unknown" || build.contains("dirty") {
      Folding::new()
    } else {
      Folding::open(&checkpoints_dir(data), build)
    };
    Memory {
      encoder,
      state: Mutex::new(State {
        folding,
        ..State::default()
      }),
      sessions: Mutex::new(HashMap::new()),
      archive: Mutex::new(Archive::default()),
      sample: Mutex::default(),
      search_cues: Default::default(),
      foreground_seq: Mutex::new(0),
    }
  }

  /// Whether this node has memory (the model is installed, not turned off).
  pub fn available(&self) -> bool {
    self.encoder.is_some()
  }

  /// Suspends the encoder while an app is in the background (unloaded,
  /// nothing encoded: what goes unobserved is caught up on the thread's
  /// next exchange), or resumes it.
  /// The encoder's epoch, to `release` with.
  pub fn suspend(&self, on: bool) -> Option<u64> {
    self.encoder.as_ref().map(|e| e.suspend(on))
  }

  /// The app came to the front (`on`) or went to the background, its
  /// `seq`-th change (one that comes after a later one is stale: `None`,
  /// nothing done; no `seq`: applied whatever came before): the encoder
  /// suspended or resumed (never waiting for it), and its epoch.
  pub fn foreground(&self, on: bool, seq: Option<u64>) -> Option<Option<u64>> {
    let mut last = self.foreground_seq.lock().expect("foreground lock");
    if let Some(n) = seq {
      if n <= *last {
        return None;
      }
      *last = n;
    }
    Some(self.suspend(!on))
  }

  /// Frees the encoder's model (unconditionally when `epoch` is `None`, or
  /// while still suspended at `epoch`); whether it was freed. Waits for an
  /// encoding under way: run it on a blocking thread.
  pub fn release(&self, epoch: Option<u64>) -> bool {
    let freed = self.encoder.as_ref().is_some_and(|e| e.release(epoch));
    if epoch.is_none() || freed {
      self.release_caches();
    }
    freed
  }

  /// Drops rebuildable in-memory search caches (`archive`, `sample`,
  /// `search_cues`) so backgrounded or memory-pressured processes return their
  /// pages to the OS. They rebuild lazily on the next search or recall.
  pub fn release_caches(&self) {
    {
      let mut archive = self.archive.lock().expect("archive lock");
      archive.threads.clear();
      archive.threads.shrink_to_fit();
    }
    {
      let mut sample = self.sample.lock().expect("sample lock");
      sample.clear();
      sample.shrink_to_fit();
    }
    if let Ok(mut cues) = self.search_cues.try_lock() {
      cues.clear();
      cues.shrink_to_fit();
    }
  }

  /// The encoder is suspended: a sleep waits, since its gist could not be
  /// encoded.
  pub fn suspended(&self) -> bool {
    self.encoder.as_ref().is_some_and(|e| e.suspended())
  }

  /// Facts folded and episodes in the graph.
  pub fn size(&self) -> (usize, usize) {
    let s = self.state.lock().expect("memory lock");
    (s.fold().len(), s.fold().episodes())
  }

  /// Whether a thread is out of memory.
  pub fn is_off(&self, thread: &RecordId) -> bool {
    self
      .state
      .lock()
      .expect("memory lock")
      .fold()
      .is_off(thread.as_str())
  }

  /// Whether a thread may search memory itself (the `recall` tool): in
  /// memory, or out of it with recall kept.
  pub fn may_recall(&self, thread: &RecordId) -> bool {
    self
      .state
      .lock()
      .expect("memory lock")
      .fold()
      .may_recall(thread.as_str())
  }

  /// Whether a thread's memory was ever switched, on or off (so a place's
  /// default no longer applies to it).
  pub fn is_switched(&self, thread: &RecordId) -> bool {
    self
      .state
      .lock()
      .expect("memory lock")
      .fold()
      .is_switched(thread.as_str())
  }

  fn with_session<T>(&self, thread: &RecordId, f: impl FnOnce(&mut Session) -> T) -> T {
    let mut s = self.sessions.lock().expect("sessions lock");
    f(s.entry(thread.to_string()).or_default())
  }

  /// Folds the memory records not folded yet (after a write, a sync, a
  /// start); what each new record's observations did.
  ///
  /// Reads only record IDs from the covering `records_kind` index first and
  /// streams `fields` JSON one unseen record at a time so repeated syncs and
  /// cold starts never materialize the entire `memory` table as `Value`s.
  pub fn refresh(&self, state: &NodeState) -> HashMap<String, Vec<Applied>> {
    let all_ids = state
      .index
      .lock()
      .expect("index lock")
      .record_ids(kinds::MEMORY)
      .unwrap_or_default();
    let (unseen, deleted) = {
      let s = self.state.lock().expect("memory lock");
      let unseen: Vec<RecordId> = all_ids
        .into_iter()
        .filter(|id| !s.folded.contains(id.as_str()))
        .collect();
      if unseen.is_empty() {
        return HashMap::new();
      }
      (unseen, s.deleted.clone())
    };
    let expected_model = tag();
    let mut seen_ids: Vec<String> = Vec::with_capacity(unseen.len());
    let mut parsed: Vec<(RecordId, At, Fact)> = Vec::new();
    {
      let index = state.index.lock().expect("index lock");
      let _ = index.visit_record_fields_by_ids(&unseen, |r_id, raw_fields| {
        let id = r_id.to_string();
        seen_ids.push(id.clone());
        let Ok(fields) = serde_json::from_str::<Value>(raw_fields) else {
          return;
        };
        if fields.get("model").and_then(Value::as_str) != Some(expected_model.as_str()) {
          return;
        }
        let secs = r_id.timestamp().as_second();
        for (i, f) in fields
          .get("facts")
          .and_then(Value::as_array)
          .into_iter()
          .flatten()
          .enumerate()
        {
          if let Some(fact) = parse(f) {
            if observes(&fact, &deleted) {
              continue;
            }
            parsed.push((r_id.clone(), At::new(id.clone(), i as u32, secs), fact));
          }
        }
      });
    }
    let mut s = self.state.lock().expect("memory lock");
    let mut newly_seen: BTreeSet<String> = BTreeSet::new();
    for id in seen_ids {
      if s.folded.insert(id.clone()) {
        newly_seen.insert(id);
      }
    }
    let mut new: Vec<(At, Fact)> = Vec::new();
    for (r_id, at, fact) in parsed {
      if !newly_seen.contains(&at.record) || observes(&fact, &s.deleted) {
        continue;
      }
      if fact == Fact::Sleep && s.last_sleep.as_ref().is_none_or(|l| &r_id > l) {
        s.last_sleep = Some(r_id);
      }
      new.push((at, fact));
    }
    s.folding.add(new)
  }

  /// The memory records holding only what came from `threads` (see
  /// `only_of`), to go with them.
  pub fn records_only_of(&self, state: &NodeState, threads: &BTreeSet<RecordId>) -> Vec<RecordId> {
    if threads.is_empty() {
      return Vec::new();
    }
    let threads: BTreeSet<String> = threads.iter().map(ToString::to_string).collect();
    let mut matched = Vec::new();
    let index = state.index.lock().expect("index lock");
    let _ = index.visit_record_fields(kinds::MEMORY, |id, raw_fields| {
      // Fast raw-JSON prefilter: RecordIds are ASCII and never JSON-escaped, so
      // a record whose raw JSON mentions none of `threads` cannot satisfy `only_of`.
      if !threads.iter().any(|t| raw_fields.contains(t.as_str())) {
        return;
      }
      if let Ok(fields) = serde_json::from_str::<Value>(raw_fields)
        && only_of(&fields, &threads)
      {
        matched.push(id);
      }
    });
    matched
  }

  /// Forgets deleted threads (design §2.5, "Deleting a thread"): the
  /// graph is folded again without `records` (gone with them) and without
  /// any observation of their messages, here and in what comes later; what
  /// this node kept of them between turns and in the keyword search goes.
  pub fn forget(&self, threads: &BTreeSet<RecordId>, records: &[RecordId]) {
    let ids: BTreeSet<String> = threads.iter().map(ToString::to_string).collect();
    let records: BTreeSet<&str> = records.iter().map(RecordId::as_str).collect();
    {
      let mut s = self.state.lock().expect("memory lock");
      s.deleted.extend(ids.iter().cloned());
      let deleted = s.deleted.clone();
      s.folding
        .retain(|at, f| !records.contains(at.record.as_str()) && !observes(f, &deleted));
    }
    let mut sessions = self.sessions.lock().expect("sessions lock");
    for t in &ids {
      sessions.remove(t);
    }
    drop(sessions);
    self.sample.lock().expect("sample lock").clear();
    let mut archive = self.archive.lock().expect("archive lock");
    for t in threads {
      archive.threads.remove(t);
    }
  }

  /// Writes facts as a `memory` record into `root` and folds it; what its
  /// observations did.
  pub fn write(
    &self,
    state: &NodeState,
    root: &RecordRoot,
    facts: Vec<Fact>,
  ) -> crate::Result<Vec<Applied>> {
    self.write_noted(state, root, facts, None)
  }

  /// `write`, the feedback facts naming the note they judge (its
  /// message's place), so a note's measures meet its outcome.
  fn write_noted(
    &self,
    state: &NodeState,
    root: &RecordRoot,
    facts: Vec<Fact>,
    note: Option<&str>,
  ) -> crate::Result<Vec<Applied>> {
    if facts.is_empty() {
      return Ok(Vec::new());
    }
    let rows: Vec<toml::Value> = facts
      .iter()
      .map(|f| {
        let mut row = to_toml(f);
        if let (Some(place), Fact::Credit { .. } | Fact::Penalize { .. }, toml::Value::Table(t)) =
          (note, f, &mut row)
        {
          t.insert("note".into(), place.into());
        }
        row
      })
      .collect();
    let draft = Draft::new(kinds::MEMORY, Author::node(state.node.clone()))?
      .field("model", tag())?
      .field("facts", toml::Value::Array(rows))?;
    let record = publish_as(root, draft, || self.next_id(state))?;
    state.index.lock().expect("index lock").refresh(root)?;
    Ok(
      self
        .refresh(state)
        .remove(record.id.as_str())
        .unwrap_or_default(),
    )
  }

  /// An ID for this node's next memory record that sorts after everything
  /// folded, so its own writes fold on top: IDs are to the second, and one
  /// written in the same second could sort before the last and refold it
  /// all.
  fn next_id(&self, state: &NodeState) -> RecordId {
    let last: Option<RecordId> = self
      .state
      .lock()
      .expect("memory lock")
      .fold()
      .last_record()
      .and_then(|r| r.parse().ok());
    let mut at = Timestamp::now();
    loop {
      if let Some(l) = &last
        && at < l.timestamp()
      {
        at = l.timestamp();
      }
      for _ in 0..16 {
        let id = RecordId::random(at, &state.node);
        if last.as_ref().is_none_or(|l| &id > l) {
          return id;
        }
      }
      at += jiff::SignedDuration::from_secs(1);
    }
  }

  /// A sleep, when the fleet has not slept for twenty hours and there is
  /// memory to consolidate; whether one was written.
  pub fn maybe_sleep(&self, state: &NodeState) -> crate::Result<bool> {
    let due = {
      let s = self.state.lock().expect("memory lock");
      let since = s.last_sleep.as_ref().map(RecordId::timestamp).or_else(|| {
        s.folding
          .facts()
          .first()
          .and_then(|(at, _)| at.record.parse::<RecordId>().ok())
          .map(|r| r.timestamp())
      });
      !s.fold().is_empty()
        && since.is_some_and(|t| {
          Timestamp::now().duration_since(t) >= jiff::SignedDuration::from_hours(SLEEP_HOURS)
        })
    };
    if due && let Some(home) = state.home() {
      self.write(state, &home, vec![Fact::Sleep])?;
      return Ok(true);
    }
    Ok(false)
  }

  pub(crate) async fn embed(&self, text: &str, query: bool) -> Option<Vec<f32>> {
    let enc = self.encoder.clone()?;
    let text = text.to_owned();
    tokio::task::spawn_blocking(move || {
      if query {
        enc.query(&text).ok()
      } else {
        enc.document(&text).ok()
      }
    })
    .await
    .ok()
    .flatten()
  }

  /// A handle's memory: its text, who said it, when, in which thread.
  fn resolve(&self, state: &NodeState, h: u64) -> Option<Recollection> {
    let (place, stats, gist, secs) = {
      let s = self.state.lock().expect("memory lock");
      let place = s.fold().resolve(h)?.to_owned();
      let gist = place
        .strip_prefix("gist:")
        .and_then(unhex)
        .and_then(|g| s.fold().gist(g).map(str::to_owned));
      let secs = place
        .strip_prefix("gist:")
        .and_then(unhex)
        .and_then(|g| s.fold().entry(g))
        .map_or(0, |e| e.secs);
      (place, s.fold().stats(h), gist, secs)
    };
    if let Some(text) = gist {
      return Some(Recollection {
        handle: h,
        place,
        sender: "gist".into(),
        at: Timestamp::from_second(secs).ok()?,
        title: String::new(),
        text,
        answer: None,
        stats,
      });
    }
    self.resolve_place(state, h, place, stats)
  }

  /// Resolves an archived image handle by its originally observed place even
  /// after sleep decay (returns `None` if explicitly forgotten or thread off).
  fn resolve_archived_image(&self, state: &NodeState, h: u64) -> Option<Recollection> {
    let (place, stats) = {
      let s = self.state.lock().expect("memory lock");
      let fold = s.fold();
      if !fold.image_eligible(h, None) {
        return None;
      }
      (fold.place_of(h)?.to_owned(), fold.stats(h))
    };
    self.resolve_place(state, h, place, stats)
  }

  fn resolve_place(
    &self,
    state: &NodeState,
    h: u64,
    place: String,
    stats: Option<stitch_memory::Stats>,
  ) -> Option<Recollection> {
    let (_, msg) = place.split_once('#')?;
    let thread: RecordId = stitch_memory::thread_of(&place)?.parse().ok()?;
    let (msg, image) = match msg.split_once(':') {
      Some((m, a)) => (m, Some(a)),
      None => (msg, None),
    };
    let repo = repo_of(state, &place)?;
    let root = state.root(&repo)?;
    let events = Self::events(state, &root, &thread);
    let msgs = messages_and_answers(&events);
    let at = msgs.iter().position(|(m, _)| m.id == msg)?;
    let m = msgs[at].0;
    let raw_text = message_text(&m.parts);
    if !observable_message(m) || stitch_memory::skip_marked(&raw_text) {
      return None;
    }
    if image.is_some() {
      let s = self.state.lock().expect("memory lock");
      if s.fold().is_erased(h) || s.fold().is_parent_erased(&place) {
        return None;
      }
    }
    let text = match image {
      Some(a) => {
        let i: usize = a.strip_prefix('a')?.parse().ok()?;
        match m.parts.get(i)? {
          Part::Attachment { att } => {
            let label = format!(
              "[an image{}]",
              att
                .name
                .as_deref()
                .map(|n| format!(" `{n}`"))
                .unwrap_or_default()
            );
            if raw_text.trim().is_empty() {
              label
            } else {
              format!("{label} {raw_text}")
            }
          }
          _ => return None,
        }
      }
      None => raw_text,
    };
    // A question's information lives in its answer (including a user's photo
    // message and the model's analysis of it): pair them, unless the answer
    // itself was explicitly forgotten.
    let answer = (m.role == Role::User)
      .then(|| {
        let (n, _) = msgs[at + 1..].iter().find(|(_, answer)| *answer)?;
        let (ans_handle, erased) = {
          let s = self.state.lock().expect("memory lock");
          let fold = s.fold();
          let h = fold
            .find_by_thread_msg(thread.as_str(), &n.id)
            .into_iter()
            .next()
            .unwrap_or_else(|| stitch_memory::handle(&format!("{repo}:{thread}#{}", n.id)));
          let erased = fold.is_erased(h) || fold.is_erased_message(thread.as_str(), &n.id);
          (h, erased)
        };
        if erased {
          return None;
        }
        Some((n.id.clone(), ans_handle, message_text(&n.parts)))
      })
      .flatten();
    let title = state
      .index
      .lock()
      .expect("index lock")
      .title(&thread)
      .ok()
      .flatten()
      .unwrap_or_default();
    Some(Recollection {
      handle: h,
      place,
      sender: match m.role {
        Role::User => "user".into(),
        _ => m.model.clone().unwrap_or_else(|| "assistant".into()),
      },
      at: m.at,
      title,
      text,
      answer,
      stats,
    })
  }

  fn events(state: &NodeState, root: &RecordRoot, thread: &RecordId) -> Vec<Event> {
    let ctx = ChatContext {
      node: &state.node,
      root,
      index: &state.index,
      blobs: &state.blobs,
    };
    thread_events(&ctx, thread).unwrap_or_default()
  }

  /// Before a turn: the user's message `text` (to be written at `place`)
  /// is the cue. Observes it on a copy of the graph (its novelty, what it
  /// surfaces), proposes by similarity, verifies every candidate; the note
  /// to send with it, if any.
  pub async fn before_turn(
    &self,
    state: &NodeState,
    root: &RecordRoot,
    thread: &RecordId,
    place: &str,
    text: &str,
  ) -> Option<Note> {
    if !self.available() || self.is_off(thread) {
      return None;
    }
    let mut candidates = self.with_session(thread, |s| {
      s.armed = true;
      std::mem::take(&mut s.buffer)
    });
    let mut fresh = false;
    if !text.trim().is_empty()
      && let Some(raw) = self.embed(text, false).await
    {
      let novelty = if stitch_memory::skip_marked(text) {
        // Not memory-worthy, still a cue: nothing is observed.
        0.8
      } else {
        let a = self.state.lock().expect("memory lock").fold().peek(
          place,
          &raw,
          stitch_memory::heuristic_demand(text),
        );
        for h in a.surfaced {
          if !candidates.contains(&h) {
            candidates.push(h);
          }
        }
        a.novelty
      };
      self.with_session(thread, |s| {
        s.embedded.insert(place.to_owned(), raw.clone());
        s.cue = Some(Cue {
          raw,
          novelty,
          text: text.to_owned(),
        });
      });
      fresh = true;
    }
    self.drain(state, root, thread, candidates, fresh)
  }

  /// The candidates through the note pipeline against the thread's cue;
  /// parked again when no note may be written.
  fn drain(
    &self,
    state: &NodeState,
    root: &RecordRoot,
    thread: &RecordId,
    mut candidates: Vec<u64>,
    fresh: bool,
  ) -> Option<Note> {
    let cue = self.with_session(thread, |s| s.cue.clone());
    let events = Self::events(state, root, thread);
    // Notes ride only cues with a topic, one unanswered note at most.
    let allowed = cue
      .as_ref()
      .is_some_and(|c| stitch_memory::substantive(&c.text))
      && !note_unanswered(&events);
    let Some(cue) = cue.filter(|_| allowed) else {
      self.with_session(thread, |s| {
        for h in std::mem::take(&mut s.buffer) {
          if !candidates.contains(&h) {
            candidates.push(h);
          }
        }
        candidates.truncate(AMBIENT_BUFFER);
        s.buffer = candidates;
      });
      return None;
    };
    let (ceiling, wandering) = stitch_memory::ambient_ceiling(cue.novelty);
    let t = thread.as_str();
    if fresh {
      // The cortex proposes too (a mixed-topic cue never seeds the graph),
      // eligible memories only, gated and ranked by centered doc → doc
      // distance so cone-mean chaff cannot crowd out real matches; first in
      // line. All of them: which share the cue's words is known only once
      // they are read.
      let proposed: Vec<u64> = {
        let s = self.state.lock().expect("memory lock");
        s.fold()
          .cortex_centered(
            &cue.raw,
            false,
            ceiling,
            stitch_memory::AMBIENT_CENTERED_DISTANCE,
            usize::MAX,
            &|h| s.fold().eligible(h, Some(t)),
          )
          .into_iter()
          .map(|(h, _)| h)
          .collect()
      };
      candidates.retain(|h| !proposed.contains(h));
      candidates.splice(0..0, proposed);
    }
    let already = noted(&events);
    let mut shown: Vec<Shown> = Vec::new();
    let mut measured: Vec<Value> = Vec::new();
    let mut lines = String::new();
    let mut quoted: Vec<String> = Vec::new();
    let mut seen_dests: BTreeSet<String> = BTreeSet::new();
    let mut words: Option<CueWords> = None;
    let mut reads = 0;
    for h in candidates {
      if shown.len() >= AMBIENT_BUDGET || (wandering && !shown.is_empty()) || reads == AMBIENT_READS
      {
        break;
      }
      // Verified against the cue: the graph proposes on activation alone.
      let (ok, raw, centered) = {
        let s = self.state.lock().expect("memory lock");
        let raw = s.fold().distance(&cue.raw, h);
        let centered = s.fold().centered_distance(&cue.raw, h);
        (
          s.fold().eligible(h, Some(t))
            && raw.is_some_and(|d| d <= ceiling)
            && centered.is_some_and(|d| d <= stitch_memory::AMBIENT_CENTERED_DISTANCE),
          raw.unwrap_or(f32::NAN),
          centered.unwrap_or(f32::NAN),
        )
      };
      if !ok || already.contains(&h) {
        continue;
      }
      if centered > stitch_memory::AMBIENT_ELSEWHERE_DISTANCE && self.elsewhere(state, root, h) {
        continue;
      }
      reads += 1;
      let Some(r) = self.resolve(state, h) else {
        continue;
      };
      // The floor judges the memory's own words, not its paired answer.
      if !substantial_recollection(&r) {
        continue;
      }
      // Near is not enough: it must share the message's words.
      let score = words
        .get_or_insert_with(|| self.cue_words(state, &cue.text))
        .score(&r.text);
      if score < stitch_memory::AMBIENT_SHARED_WORDS {
        continue;
      }
      if !seen_dests.insert(canonical_dest(&r.place)) {
        continue;
      }
      let text = r.paired();
      if quoted.contains(&text) {
        continue;
      }
      quoted.push(text.clone());
      let shown_text = cap_words(
        &text,
        QUOTE_WORDS,
        " (…long memory truncated; recall retrieves it in full)",
      );
      lines.push_str(&r.line(&shown_text));
      shown.push(Shown {
        handle: h,
        text: shown_text,
        own: r.text,
      });
      measured.push(json!({"handle": hex(h), "raw": round3(raw), "centered": round3(centered)}));
    }
    let place = format!(
      "{}:{t}#m{}",
      root.repo(),
      crate::chat::numbered(&events) + 1
    );
    self.with_session(thread, |s| {
      s.note_place = (!shown.is_empty()).then(|| place.clone());
    });
    if shown.is_empty() {
      return None;
    }
    let measures = json!({
      "cue": {
        "distinctive": stitch_memory::distinctive_count(&cue.text),
        "chars": cue.text.chars().count(),
        "novelty": round3(cue.novelty),
        "ceiling": ceiling,
        "wandering": wandering,
        "centered_max": stitch_memory::AMBIENT_CENTERED_DISTANCE,
        "fresh": fresh,
      },
      "memories": measured,
    });
    let block = format!(
      "<recalled-memories>\n{}Bracket diagnostics: memory id, age, speaker, source conversation, \
       times seen, memory strength, whether it helped before. If none of these memories \
       actually help, append the invisible character \"{}\" (U+2060) to your reply: it silently \
       dismisses them, invisible to the user. Do not mention irrelevant memories aloud.\n\
       {lines}</recalled-memories>",
      if wandering { NOTE_WANDER } else { NOTE_HEADER },
      stitch_memory::DISMISS,
    );
    Some(Note {
      block,
      handles: shown.iter().map(|s| hex(s.handle)).collect(),
      shown,
      measures,
    })
  }

  /// Whether a memory is of another project than `root`'s. What belongs to
  /// no project (global threads, on the phone too, and folders) is one
  /// place, the home workspace; a gist is of every project its memories
  /// came from.
  fn elsewhere(&self, state: &NodeState, root: &RecordRoot, h: u64) -> bool {
    let places: Vec<String> = {
      let s = self.state.lock().expect("memory lock");
      let fold = s.fold();
      match fold.resolve(h) {
        Some(p) => match p.strip_prefix("gist:").and_then(unhex) {
          Some(g) => fold
            .merged(g)
            .iter()
            .filter_map(|m| fold.place_of(*m).map(str::to_owned))
            .collect(),
          None => vec![p.to_owned()],
        },
        None => return true,
      }
    };
    !places
      .iter()
      .any(|p| repo_of(state, p).as_ref() == Some(root.repo()))
  }

  /// A cue's words, weighed by how rare they are among the memories: in a
  /// sample of them (`Fold::sampled`), read once and kept.
  fn cue_words(&self, state: &NodeState, cue: &str) -> CueWords {
    let sampled: Vec<String> = {
      let s = self.state.lock().expect("memory lock");
      let fold = s.fold();
      let mut seen = BTreeSet::new();
      fold
        .sampled()
        .into_iter()
        .filter_map(|h| fold.resolve(h).map(str::to_owned))
        .filter(|p| seen.insert(p.clone()))
        .collect()
    };
    let mut sample = self.sample.lock().expect("sample lock");
    // Those not read yet, a thread at a time; more while some are not
    // readable here.
    let places = loop {
      let (mut places, mut missing) = (BTreeSet::new(), Vec::new());
      for p in &sampled {
        if places.len() == WORD_SAMPLE {
          break;
        }
        match sample.get(p) {
          Some(None) => continue,
          Some(Some(_)) => {}
          None => missing.push(p.as_str()),
        }
        places.insert(p.as_str());
      }
      if missing.is_empty() {
        break places;
      }
      self.read_words(state, &missing, &mut sample);
    };
    sample.retain(|p, w| w.is_none() || places.contains(p.as_str()));
    CueWords::new(cue, &sample.values().flatten().collect::<Vec<_>>())
  }

  /// Reads the words of the memories at `places` into `sample`.
  fn read_words(
    &self,
    state: &NodeState,
    places: &[&str],
    sample: &mut HashMap<String, Option<Words>>,
  ) {
    let mut threads: HashMap<&str, Vec<&str>> = HashMap::new();
    for p in places {
      let gist = p.strip_prefix("gist:").and_then(unhex).and_then(|g| {
        let s = self.state.lock().expect("memory lock");
        s.fold().gist(g).map(Words::of)
      });
      sample.insert((*p).to_owned(), gist);
      if let Some(t) = stitch_memory::thread_of(p) {
        threads.entry(t).or_default().push(p);
      }
    }
    for (thread, places) in threads {
      let Some(events) = thread.parse::<RecordId>().ok().and_then(|t| {
        let root = state.root(&repo_of(state, places[0])?)?;
        Some(Self::events(state, &root, &t))
      }) else {
        continue;
      };
      for e in &events {
        if let Event::Msg(m) = e
          && let Some(p) = places
            .iter()
            .find(|p| stitch_memory::msg_of(p) == Some(m.id.as_str()))
        {
          let text = message_text(&m.parts);
          let kept = observable_message(m)
            && !stitch_memory::skip_marked(&text)
            && stitch_memory::substantial(&text);
          sample.insert((*p).to_string(), kept.then(|| Words::of(&text)));
        }
      }
    }
  }

  /// Whether the thread may get a follow-up now: in memory, the user spoke
  /// since the last one, a minute apart.
  pub fn may_follow_up(&self, thread: &RecordId) -> bool {
    self.available()
      && !self.is_off(thread)
      && self.with_session(thread, |s| {
        s.armed
          && s
            .last_follow_up
            .is_none_or(|t| t.elapsed() >= FOLLOW_UP_FLOOR)
      })
  }

  /// A follow-up's note: what the exchange surfaced, verified against the
  /// thread's cue; it consumes the user's message until the next one.
  pub fn follow_up(&self, state: &NodeState, root: &RecordRoot, thread: &RecordId) -> Option<Note> {
    if !self.may_follow_up(thread) {
      return None;
    }
    let candidates = self.with_session(thread, |s| std::mem::take(&mut s.buffer));
    let note = self.drain(state, root, thread, candidates, false)?;
    self.with_session(thread, |s| {
      s.armed = false;
      s.last_follow_up = Some(Instant::now());
    });
    Some(note)
  }

  /// After an exchange in `thread` (its messages written from `since`):
  /// credits what helped the `answer`, knocks what it dismissed, observes
  /// the messages, parks what they surfaced; how many memories surfaced.
  /// Older messages never observed are caught up in the background.
  pub async fn after_turn(
    self: &Arc<Self>,
    state: &Arc<NodeState>,
    root: &RecordRoot,
    thread: &RecordId,
    since: Timestamp,
    shown: Vec<Shown>,
    answer: &str,
  ) -> crate::Result<usize> {
    if !self.available() || self.is_off(thread) {
      return Ok(0);
    }
    let note = self.with_session(thread, |s| s.note_place.take());
    let mut facts = self.feedback(state, thread, shown, answer);
    let events = Self::events(state, root, thread);
    let (observed, recent) = self
      .observations(state, root, thread, &events, false, |m| m.at >= since)
      .await?;
    facts.extend(observed);
    let applied = self.write_noted(state, root, facts, note.as_deref())?;
    let fresh = self.park(thread, &applied, &recent);
    if events
      .iter()
      .any(|e| matches!(e, Event::Msg(m) if m.at < since))
    {
      let (m, st, root, t) = (self.clone(), state.clone(), root.clone(), thread.clone());
      tokio::spawn(async move {
        let _ = m.heal(&st, &root, &t, since).await;
      });
    }
    Ok(fresh)
  }

  /// Observes a thread's messages from before `before` never observed, in
  /// batches; nothing it surfaces is parked (history is ingestion, not
  /// experience). Later messages are their own exchange's to observe.
  pub async fn heal(
    &self,
    state: &NodeState,
    root: &RecordRoot,
    thread: &RecordId,
    before: Timestamp,
  ) -> crate::Result<()> {
    if !self.available() || self.is_off(thread) {
      return Ok(());
    }
    loop {
      let events = Self::events(state, root, thread);
      let (facts, _) = self
        .observations(state, root, thread, &events, true, |m| m.at < before)
        .await?;
      let n = facts.len();
      self.write(state, root, facts)?;
      if n < HEAL_BATCH {
        return Ok(());
      }
    }
  }

  /// Merges what recent observations surfaced into the thread's buffer
  /// (living memories, newest first); how many they brought.
  fn park(&self, thread: &RecordId, applied: &[Applied], recent: &BTreeSet<u64>) -> usize {
    let mut merged: Vec<u64> = Vec::new();
    {
      let s = self.state.lock().expect("memory lock");
      for a in applied.iter().filter(|a| recent.contains(&a.handle)) {
        for h in &a.surfaced {
          if !merged.contains(h) && s.fold().resolve(*h).is_some() {
            merged.push(*h);
          }
        }
      }
    }
    let fresh = merged.len();
    self.with_session(thread, |s| {
      for h in std::mem::take(&mut s.buffer) {
        if !merged.contains(&h) {
          merged.push(h);
        }
      }
      merged.truncate(AMBIENT_BUFFER);
      s.buffer = merged;
    });
    fresh
  }

  /// Credit and dismissal for an exchange: what was shown (the note's and
  /// the `recall` tool's), what the answer used, what it dismissed.
  fn feedback(
    &self,
    state: &NodeState,
    thread: &RecordId,
    mut shown: Vec<Shown>,
    answer: &str,
  ) -> Vec<Fact> {
    let (tool, cue) = self.with_session(thread, |s| {
      (
        std::mem::take(&mut s.tool_shown),
        s.cue.as_ref().map(|c| c.text.clone()).unwrap_or_default(),
      )
    });
    for h in tool {
      if shown.iter().all(|s| s.handle != h)
        && let Some(r) = self.resolve(state, h)
      {
        shown.push(Shown {
          handle: h,
          text: cap_words(&r.paired(), QUOTE_WORDS, ""),
          own: r.text,
        });
      }
    }
    if shown.is_empty() {
      return Vec::new();
    }
    // Quoting a memory is not using it: lines citing one earn nothing.
    let lower = answer.to_lowercase();
    let for_credit = lower
      .lines()
      .filter(|l| !l.contains("[id "))
      .collect::<Vec<_>>()
      .join("\n");
    let used: Vec<u64> = shown
      .iter()
      .filter(|s| {
        stitch_memory::substantial(&s.own)
          && stitch_memory::credit_earned_with_cue(&s.text, &for_credit, &cue)
      })
      .map(|s| s.handle)
      .collect();
    let mut dismissed: Vec<u64> = Vec::new();
    let mut dismiss = |h: u64| {
      if !used.contains(&h) && !dismissed.contains(&h) && shown.iter().any(|s| s.handle == h) {
        dismissed.push(h);
      }
    };
    if stitch_memory::dismiss_marked(answer) {
      for s in &shown {
        dismiss(s.handle);
      }
    }
    // Citing a shown memory without using it is a spoken dismissal.
    for line in lower.lines().filter(|l| l.contains("[id ")) {
      for h in cited(line) {
        dismiss(h);
      }
    }
    let mut facts = vec![Fact::Credit {
      shown: shown.iter().map(|s| s.handle).collect(),
      used,
    }];
    if !dismissed.is_empty() {
      facts.push(Fact::Penalize { handles: dismissed });
    }
    facts
  }

  /// Observations of a thread's messages that `pick` selects and memory
  /// has not seen (at most `HEAL_BATCH`), each Strengthen into a sibling of
  /// the same thread checked by words; and the handles of the recent ones.
  /// `heal`: catching up, whose images wait while memory is short
  /// (`HEAL_IMAGE_HEADROOM`).
  async fn observations(
    &self,
    state: &NodeState,
    root: &RecordRoot,
    thread: &RecordId,
    events: &[Event],
    heal: bool,
    pick: impl Fn(&Msg) -> bool,
  ) -> crate::Result<(Vec<Fact>, BTreeSet<u64>)> {
    let Some(enc) = self.encoder.clone() else {
      return Ok((Vec::new(), BTreeSet::new()));
    };
    enum Item {
      Text(String),
      Image(Vec<u8>),
      Embedded(Vec<f32>),
    }
    let recent_from = Timestamp::now() - jiff::SignedDuration::from_mins(RECENT_MINUTES);
    let mut todo: Vec<(String, Item, String)> = Vec::new();
    let mut recent = BTreeSet::new();
    let mut texts: HashMap<String, String> = HashMap::new();
    let cached = self.with_session(thread, |x| x.embedded.clone());
    // A room's messages relayed to this thread, and its replies to them:
    // the room observes them, once (design §2.27).
    let relayed = crate::rooms::relayed(events);
    {
      let s = self.state.lock().expect("memory lock");
      for e in events {
        let Event::Msg(m) = e else { continue };
        let base = format!("{}:{thread}#{}", root.repo(), m.id);
        let text = message_text(&m.parts);
        texts.insert(base.clone(), text.clone());
        if !pick(m) || todo.len() >= HEAL_BATCH || relayed.contains(&m.id) {
          continue;
        }
        // Not anyone's words: tools' output, memory's own notes, harness
        // plumbing, or skip-marked messages: skip both text and images.
        if !observable_message(m) || stitch_memory::skip_marked(&text) {
          continue;
        }
        if !text.trim().is_empty() && !s.fold().knows(stitch_memory::handle(&base)) {
          let item = match cached.get(&base) {
            Some(v) => Item::Embedded(v.clone()),
            None => Item::Text(text.clone()),
          };
          if m.at >= recent_from {
            recent.insert(stitch_memory::handle(&base));
          }
          todo.push((base.clone(), item, text.clone()));
        }
        for (i, p) in m.parts.iter().enumerate() {
          if let Part::Attachment { att } = p
            && enc.sees()
            && matches!(
              att.media_type.as_str(),
              "image/png" | "image/jpeg" | "image/gif"
            )
          {
            let place = format!("{base}:a{i}");
            if !s.fold().knows(stitch_memory::handle(&place))
              && let Ok(bytes) = std::fs::read(state.blobs.path(&att.hash))
            {
              if m.at >= recent_from {
                recent.insert(stitch_memory::handle(&place));
              }
              todo.push((place, Item::Image(bytes), String::new()));
            }
          }
        }
      }
    }
    if todo.is_empty() {
      return Ok((Vec::new(), recent));
    }
    let embedded = tokio::task::spawn_blocking(move || {
      todo
        .into_iter()
        .filter_map(|(place, item, text)| {
          let v = match item {
            Item::Text(t) => enc.document(&t).ok()?,
            Item::Image(_) if heal && !heal_may_embed_image(stitch_memory::available_memory()) => {
              return None;
            }
            Item::Image(b) => enc.image(&b).ok()?,
            Item::Embedded(v) => v,
          };
          Some((place, v, text))
        })
        .collect::<Vec<_>>()
    })
    .await
    .map_err(|e| crate::Error::Config(e.to_string()))?;
    self.with_session(thread, |s| {
      for (p, _, _) in &embedded {
        s.embedded.remove(p);
      }
    });
    let items: Vec<(String, Vec<f32>, f32)> = embedded
      .iter()
      .map(|(p, v, t)| (p.clone(), v.clone(), stitch_memory::heuristic_demand(t)))
      .collect();
    let batch: HashMap<u64, String> = items
      .iter()
      .map(|(p, _, _)| (stitch_memory::handle(p), p.clone()))
      .collect();
    // Same-thread messages share words, so distinct replies land in the
    // dup band: a Strengthen into a sibling is only a real duplicate (a
    // mutable fact) when they share their distinctive words.
    let probed = {
      let s = self.state.lock().expect("memory lock");
      let mut i = 0;
      s.fold().probe(&items, |a| {
        let mine = &embedded[i].2;
        i += 1;
        let Some(target) = a.target.filter(|_| a.novelty > 0.05) else {
          return false;
        };
        let place = s
          .fold()
          .resolve(target)
          .map(str::to_owned)
          .or_else(|| batch.get(&target).cloned());
        place.is_some_and(|p| {
          stitch_memory::thread_of(&p) == Some(thread.as_str())
            && texts.get(&p).is_some_and(|t| {
              stitch_memory::overlap(t, &mine.to_lowercase()) < SAME_THREAD_DUP_OVERLAP
            })
        })
      })
    };
    let facts = embedded
      .into_iter()
      .zip(probed)
      .map(|((place, v, text), (_, own))| Fact::Observe {
        place,
        embedding: stitch_memory::pack(&v),
        demand: stitch_memory::heuristic_demand(&text),
        own,
        supersedes: stitch_memory::mutable(&text),
      })
      .collect();
    Ok((facts, recent))
  }

  /// Takes a thread out of memory (recalling nothing either, as
  /// `/memory off`), or brings it back; whether that changed anything.
  pub fn remember(
    &self,
    state: &NodeState,
    root: &RecordRoot,
    thread: &RecordId,
    on: bool,
  ) -> crate::Result<bool> {
    self.switch(state, root, thread, on, false)
  }

  /// Takes a thread out of memory but lets it recall (`recall`: a spawned
  /// thread's default), or brings it back (`on`); whether that changed
  /// anything.
  pub fn switch(
    &self,
    state: &NodeState,
    root: &RecordRoot,
    thread: &RecordId,
    on: bool,
    recall: bool,
  ) -> crate::Result<bool> {
    // Already so, and switched: a thread never switched is written even
    // when on, since its place's `memory = false` would take it out at
    // its next turn (design §2.9).
    let recall = recall && !on;
    if self.is_off(thread) != on
      && (on || self.may_recall(thread) == recall)
      && self.is_switched(thread)
    {
      return Ok(false);
    }
    self.write(
      state,
      root,
      vec![Fact::Remember {
        thread: thread.to_string(),
        on,
        recall,
      }],
    )?;
    if !on {
      self.with_session(thread, |s| *s = Session::default());
    }
    Ok(true)
  }

  /// Search for the user (design §2.9): every thread's messages by their
  /// words (BM25), and, where memory runs, those it holds by meaning and
  /// images by visual similarity (EmbeddingGemma 2); the rankings fused by
  /// reciprocal rank. Threads out of memory are found by their words only.
  /// `keep` limits the threads (a place's).
  pub async fn search(
    &self,
    state: &NodeState,
    query: &str,
    keep: &(dyn Fn(&RecordId) -> bool + Sync),
    top: usize,
    semantic: bool,
  ) -> Vec<SearchHit> {
    let start = Instant::now();
    let cue = if semantic && self.encoder.is_some() {
      // Single flight, bounded FIFO. The encoder serializes queries anyway.
      let mut cache = self.search_cues.lock().await;
      if let Some((_, cue)) = cache.iter().find(|(q, _)| q == query) {
        Some(cue.clone())
      } else {
        let cue = self.embed(query, true).await;
        if query.len() <= 4096
          && let Some(v) = &cue
        {
          if cache.len() == 32 {
            cache.remove(0);
          }
          cache.push((query.to_owned(), v.clone()));
        }
        cue
      }
    } else {
      None
    };
    let embedded = Instant::now();
    let mut meaning: Vec<(RecordId, String)> = Vec::new();
    let mut images: Vec<(RecordId, String, Option<usize>)> = Vec::new();
    let near = cue.map(|cue| {
      let s = self.state.lock().expect("memory lock");
      let fold = s.fold();
      let near_text = fold
        .cortex_centered(
          &cue,
          true,
          SEARCH_MAX_DISTANCE,
          stitch_memory::SEARCH_CENTERED_DISTANCE,
          SEARCH_DEPTH * 2,
          &|h| !fold.is_image(h) && fold.eligible(h, None),
        )
        .into_iter()
        .filter_map(|(h, _)| fold.resolve(h).map(str::to_owned))
        .collect::<Vec<_>>();
      let near_images = fold
        .search_images(
          &cue,
          stitch_memory::IMAGE_SEARCH_RAW_DISTANCE,
          stitch_memory::IMAGE_CENTERED_DISTANCE,
          SEARCH_DEPTH * 2,
          &|h| fold.image_eligible(h, None),
        )
        .into_iter()
        .filter_map(|(h, _)| fold.place_of(h).map(str::to_owned))
        .collect::<Vec<_>>();
      (near_text, near_images)
    });
    let scanned = Instant::now();
    // One fresh snapshot for all arms, after any wait on the encoder.
    let mut archive = self.archive.lock().expect("archive lock");
    archive.refresh(state);
    let refreshed = Instant::now();
    let words = archive.ranked(query, keep, None, SEARCH_DEPTH);
    let ranked = Instant::now();
    if let Some((near_text, near_images)) = near {
      for place in near_text {
        let (Some(thread), Some(msg)) = (
          stitch_memory::thread_of(&place).and_then(|t| t.parse::<RecordId>().ok()),
          place
            .split_once('#')
            .map(|(_, m)| m.split(':').next().unwrap_or(m).to_owned()),
        ) else {
          continue;
        };
        let ok = archive
          .doc(&thread, &msg)
          .is_some_and(|d| !d.skip_marked && stitch_memory::substantial(&d.text));
        if ok && keep(&thread) && !meaning.iter().any(|(t, m)| *t == thread && *m == msg) {
          meaning.push((thread, msg));
          if meaning.len() >= SEARCH_DEPTH {
            break;
          }
        }
      }
      for place in near_images {
        let Some(thread) =
          stitch_memory::thread_of(&place).and_then(|t| t.parse::<RecordId>().ok())
        else {
          continue;
        };
        let Some((_, raw_msg)) = place.split_once('#') else {
          continue;
        };
        let (msg, part_idx) = match raw_msg.split_once(':') {
          Some((m, a)) => (
            m.to_owned(),
            a.strip_prefix('a').and_then(|n| n.parse().ok()),
          ),
          None => (raw_msg.to_owned(), None),
        };
        if keep(&thread)
          && archive.doc(&thread, &msg).is_some_and(|d| !d.skip_marked)
          && !images.iter().any(|(t, m, _)| *t == thread && *m == msg)
        {
          images.push((thread, msg, part_idx));
          if images.len() >= SEARCH_DEPTH {
            break;
          }
        }
      }
    }
    // Reciprocal rank fusion (k = 60): (thread, message) to its score and
    // which arms (words, text meaning, image visual similarity) found it.
    type Fused = HashMap<(RecordId, String), (f32, bool, bool, Option<Option<usize>>)>;
    let mut fused: Fused = HashMap::new();
    for (rank, (_, d)) in words.iter().enumerate() {
      let e = fused
        .entry((d.thread.clone(), d.msg.clone()))
        .or_insert((0.0, false, false, None));
      e.0 += 1.0 / (60.0 + rank as f32 + 1.0);
      e.1 = true;
    }
    for (rank, key) in meaning.iter().enumerate() {
      let e = fused
        .entry(key.clone())
        .or_insert((0.0, false, false, None));
      e.0 += 1.0 / (60.0 + rank as f32 + 1.0);
      e.2 = true;
    }
    for (rank, (thread, msg, part_idx)) in images.iter().enumerate() {
      let e = fused
        .entry((thread.clone(), msg.clone()))
        .or_insert((0.0, false, false, None));
      e.0 += 1.0 / (60.0 + rank as f32 + 1.0);
      if e.3.is_none() {
        e.3 = Some(*part_idx);
      }
    }
    let mut hits: Vec<_> = fused
      .into_iter()
      .filter_map(|((thread, msg), (score, by_words, by_meaning, by_image))| {
        let d = archive.doc(&thread, &msg)?;
        let snippet = if !d.text.trim().is_empty() {
          snippet(&d.text, query)
        } else {
          let name = by_image
            .flatten()
            .and_then(|idx| {
              d.images
                .iter()
                .find(|(i, _)| *i == idx)
                .and_then(|(_, n)| n.as_deref())
            })
            .or_else(|| d.images.first().and_then(|(_, n)| n.as_deref()));
          match name {
            Some(n) => format!("[image: {n}]"),
            None => "[image]".into(),
          }
        };
        let thread_s = thread.to_string();
        let hit = SearchHit {
          thread: thread_s.clone(),
          title: d.title.clone(),
          msg: msg.clone(),
          at: d.at.to_string(),
          sender: d.sender.clone(),
          snippet,
          found_by: match (by_words, by_meaning, by_image.is_some()) {
            (true, true, true) => "words, meaning, image",
            (true, true, false) => "both",
            (true, false, true) => "words, image",
            (false, true, true) => "meaning, image",
            (true, false, false) => "words",
            (false, true, false) => "meaning",
            (false, false, true) => "image",
            (false, false, false) => "meaning",
          }
          .into(),
        };
        Some((score, d.at, thread_s, msg, hit, d.agent))
      })
      .collect();
    // Deterministic RRF ordering: score descending, then newest first, then
    // canonical thread and message identity.
    hits.sort_by(|a, b| {
      b.0
        .total_cmp(&a.0)
        .then_with(|| b.1.cmp(&a.1))
        .then_with(|| b.2.cmp(&a.2))
        .then_with(|| a.3.cmp(&b.3))
    });
    if std::env::var_os("STITCH_SEARCH_TIMING").is_some() {
      eprintln!(
        "search: embed {:?}, vectors {:?}, refresh {:?}, words {:?}, fusion {:?}",
        embedded - start,
        scanned - embedded,
        refreshed - scanned,
        ranked - refreshed,
        ranked.elapsed()
      );
    }
    // The user searches: their own conversations first, then what
    // threads among themselves said.
    user_first(hits, |(_, _, _, _, _, agent)| *agent)
      .into_iter()
      .map(|(_, _, _, _, h, _)| h)
      .take(top)
      .collect()
  }

  /// The `recall` tool.
  pub fn definition() -> ToolDef {
    ToolDef {
      name: "recall".into(),
      description: "Search memory: what was said and seen in the user's earlier conversations, \
        on every machine (messages, and images by what they show), then a keyword search over \
        every conversation's history. Ask with a phrase about what you are looking for. \
        Returns the closest memories with when, where and who; nothing when nothing is close. \
        The current conversation is not searched."
        .into(),
      input_schema: json!({
        "type": "object", "additionalProperties": false,
        "properties": {
          "query": {"type": "string", "description": "What to remember, as a phrase or question."},
          "scope": {"type": "array", "items": {"type": "string"}, "description": "Search only these threads, efforts, or shared spaces: `effort:<id>`, `thread:<id>`, `space:<space>`, or `space:<space>/<conversation>`. Adds an exact keyword search covering threads memory does not ([memory: off])."}
        },
        "required": ["query"]
      }),
    }
  }

  pub async fn recall_tool(
    &self,
    state: &NodeState,
    thread: &RecordId,
    input: &Value,
    scope: Option<&crate::scopes::ScopeSearch>,
  ) -> ToolOutcome {
    let Some(query) = input
      .get("query")
      .and_then(Value::as_str)
      .filter(|q| !q.trim().is_empty())
    else {
      return ToolOutcome::err("query must be text");
    };
    let mut out = String::new();
    // Kept to a scope's threads (`scope`), said first.
    let in_scope = |t: &str| scope.is_none_or(|sc| sc.threads.contains(t));
    if let Some(sc) = scope {
      out.push_str(&sc.header);
    }
    // What agent-to-agent threads hold comes after the user's own when
    // the user is the one asking (their chat); other threads see one
    // ranking.
    let (agents, for_user) = {
      let mut a = self.archive.lock().expect("archive lock");
      a.refresh(state);
      let for_user = a.agents_only(thread) == Some(false)
        || !crate::chat::unwritten_user_texts(thread).is_empty();
      (a.agent_threads(), for_user)
    };
    if !self.may_recall(thread) {
      out.push_str(
        "(Episodic memory is disabled for this conversation — memory toggle off. The archive \
         is still searchable.)\n",
      );
    } else if let Some(cue) = self.embed(query, true).await {
      let (hits, img_hits) = {
        let s = self.state.lock().expect("memory lock");
        let t = thread.as_str();
        let hits = s.fold().recall(&cue, &|h| {
          s.fold().eligible(h, Some(t))
            && (scope.is_none()
              || s
                .fold()
                .resolve(h)
                .and_then(stitch_memory::thread_of)
                .is_some_and(in_scope))
        });
        let img_hits = s.fold().search_images(
          &cue,
          stitch_memory::IMAGE_SEARCH_RAW_DISTANCE,
          stitch_memory::IMAGE_CENTERED_DISTANCE,
          ARCHIVE_TOP * 2,
          &|h| {
            s.fold().image_eligible(h, Some(t))
              && (scope.is_none()
                || s
                  .fold()
                  .place_of(h)
                  .and_then(stitch_memory::thread_of)
                  .is_some_and(in_scope))
          },
        );
        if for_user {
          let hits = user_first(hits, |h| {
            s.fold()
              .resolve(h.handle)
              .and_then(stitch_memory::thread_of)
              .is_some_and(|t| agents.contains(t))
          });
          let img_hits = user_first(img_hits, |(h, _)| {
            s.fold()
              .place_of(*h)
              .and_then(stitch_memory::thread_of)
              .is_some_and(|t| agents.contains(t))
          });
          (hits, img_hits)
        } else {
          (hits, img_hits)
        }
      };
      let mut lines = String::new();
      let mut shown = Vec::new();
      let mut shown_dests: BTreeSet<String> = BTreeSet::new();
      for h in hits {
        if let Some(r) = self.resolve(state, h.handle)
          && substantial_recollection(&r)
        {
          if !shown_dests.insert(canonical_dest(&r.place)) {
            continue;
          }
          lines.push_str(&r.line(&r.paired()));
          shown.push(h.handle);
        }
      }
      if !lines.is_empty() {
        out.push_str(
          "Episodic memory (past messages; bracket diagnostics: age, speaker, source \
           conversation, times seen, memory strength, whether it helped before):\n",
        );
        out.push_str(&lines);
      }
      let mut img_lines = String::new();
      let mut img_count = 0usize;
      for (h, _) in img_hits {
        if img_count >= ARCHIVE_TOP || shown.contains(&h) {
          continue;
        }
        if let Some(r) = self.resolve_archived_image(state, h) {
          if !shown_dests.insert(canonical_dest(&r.place)) {
            continue;
          }
          img_lines.push_str(&r.line(&r.paired()));
          img_count += 1;
        }
      }
      if !img_lines.is_empty() {
        out.push_str("\nArchive (images matched by visual similarity):\n");
        out.push_str(&img_lines);
      }
      self.with_session(thread, |s| {
        for h in shown {
          if !s.tool_shown.contains(&h) {
            s.tool_shown.push(h);
          }
        }
      });
    }
    // Threads out of memory and explicitly forgotten messages stay out of
    // the keyword search too.
    let (off, erased_handles, erased_msgs) = self.archive_exclusions(state);
    let archive = self
      .archive
      .lock()
      .expect("archive lock")
      .search(state, query, &|d| {
        d.thread != *thread
          && !off.contains(d.thread.as_str())
          && in_scope(d.thread.as_str())
          && !erased_handles.contains(&d.handle)
          && !erased_msgs.contains(&(d.thread.to_string(), d.msg.clone()))
      });
    let archive = if for_user {
      user_first(archive, |d| d.agent)
    } else {
      archive
    };
    if !archive.is_empty() {
      out.push_str("\nArchive (full history keyword search):\n");
      for a in archive {
        out.push_str(&format!(
          "- [archive, \"{}\", {}, {}]: {}\n",
          a.title,
          a.at.strftime("%Y-%m-%d"),
          a.sender,
          cap_words(&a.text, ARCHIVE_WORDS, " (…)")
        ));
      }
    }
    if let Some(sc) = scope {
      out.push_str(&sc.exact);
      if sc.exact.is_empty() && !out.contains("Episodic memory (") && !out.contains("\nArchive") {
        out.push_str("Nothing in the scope matches: try other words, or read_thread.\n");
      }
    }
    ToolOutcome {
      ok: true,
      output: if out.is_empty() {
        "Nothing related in episodic memory or the archive (episodic memory only spans \
         messages since it was installed; the gate also suppresses weak matches by design)."
          .into()
      } else {
        out
      },
      images: Vec::new(),
      spent: None,
      attachments: Vec::new(),
      blobs: Vec::new(),
      generated: Vec::new(),
    }
  }

  /// After a sleep: condenses the quiet cluster that is due, if any, into
  /// a gist written by `[memory] gist_model` (else the utility model),
  /// resolved by the host; dropping chaff; whether one was written.
  pub async fn gist(
    &self,
    state: &NodeState,
    config: &Config,
    data: &Path,
    model: &str,
  ) -> crate::Result<bool> {
    let members = self
      .state
      .lock()
      .expect("memory lock")
      .fold()
      .gist_due(Timestamp::now().as_second());
    let mut order = Vec::new();
    let mut fragments = String::new();
    for h in members {
      if let Some(r) = self.resolve(state, h) {
        order.push(h);
        fragments.push_str(&format!(
          "{}. [{}, {}] {}\n",
          order.len(),
          r.at.strftime("%Y-%m-%d"),
          r.sender,
          r.text
            .split(' ')
            .take(GIST_FRAGMENT_WORDS)
            .collect::<Vec<_>>()
            .join(" ")
        ));
      }
    }
    if order.len() < stitch_memory::GIST_MIN_MEMBERS {
      return Ok(false);
    }
    let (provider, _, model) = config.resolve_authenticated(data, Some(model)).await?;
    let prompt = format!(
      "These related memory fragments were captured across past conversations:\n\n\
       {fragments}{GIST_INSTRUCTION}"
    );
    let mut request = Request::new(model, vec![Message::user(vec![Content::Text(prompt)])]);
    request.system = Some(GIST_SYSTEM.into());
    request.max_tokens = GIST_MAX_TOKENS;
    let response = provider.stream(&request, &mut |_| {}).await?;
    self.commit_gist(state, &order, &response.text()).await
  }

  /// Writes a gist from the writer's answer over the numbered `members`.
  async fn commit_gist(
    &self,
    state: &NodeState,
    members: &[u64],
    answer: &str,
  ) -> crate::Result<bool> {
    let (text, drop) = parse_gist(answer);
    if text.is_empty() {
      return Ok(false);
    }
    let Some(raw) = self.embed(&text, false).await else {
      return Ok(false);
    };
    // Bounds-checked: a hallucinated number drops nothing.
    let dropped: Vec<u64> = drop
      .into_iter()
      .filter_map(|i| i.checked_sub(1).and_then(|i| members.get(i)).copied())
      .collect();
    let kept: Vec<u64> = members
      .iter()
      .copied()
      .filter(|h| !dropped.contains(h))
      .collect();
    let Some(home) = state.home() else {
      return Ok(false);
    };
    self.write(
      state,
      &home,
      vec![Fact::Gist {
        text,
        embedding: stitch_memory::pack(&raw),
        kept,
        dropped,
      }],
    )?;
    Ok(true)
  }

  /// The drift check and the state of the graph, as lines.
  pub fn audit(&self) -> Vec<String> {
    let s = self.state.lock().expect("memory lock");
    let now = Timestamp::now().as_second();
    let (strengths, forgotten) = s.fold().strengths();
    let mut out = vec![format!(
      "{} facts, {} episodes, {} forgotten",
      s.fold().len(),
      s.fold().episodes(),
      forgotten
    )];
    for (name, since) in [("last 2 days", now - 2 * 86_400), ("all time", 0)] {
      out.push(format!(
        "decisions by novelty, {name}:   ≤{:.3}  ≤{:.3}  <{:.3}  ≥{:.3}",
        stitch_memory::DUP_JACCARD,
        stitch_memory::ESTABLISHED_NOVELTY,
        stitch_memory::NOVEL_NOVELTY,
        stitch_memory::NOVEL_NOVELTY
      ));
      for (kind, b) in s.fold().bands(since) {
        out.push(format!(
          "  {:10} {:>6} {:>6} {:>6} {:>6}",
          kind.as_str(),
          b[0],
          b[1],
          b[2],
          b[3]
        ));
      }
    }
    let mut buckets = [0usize; 5];
    for x in &strengths {
      buckets[match *x {
        x if x < 0.5 => 0,
        x if x < 1.0 => 1,
        x if x < 2.0 => 2,
        x if x < 4.0 => 3,
        _ => 4,
      }] += 1;
    }
    out.push(format!(
      "strengths: <0.5 {}, <1 {}, <2 {}, <4 {}, ≥4 {}",
      buckets[0], buckets[1], buckets[2], buckets[3], buckets[4]
    ));
    out
  }

  /// Threads out of memory, plus explicitly forgotten handles and `(thread,
  /// msg)` pairs: what `recall`'s keyword archive skips.
  fn archive_exclusions(
    &self,
    state: &NodeState,
  ) -> (BTreeSet<String>, BTreeSet<u64>, BTreeSet<(String, String)>) {
    let s = self.state.lock().expect("memory lock");
    let fold = s.fold();
    let off: BTreeSet<String> = state
      .index
      .lock()
      .expect("index lock")
      .threads()
      .unwrap_or_default()
      .into_iter()
      .map(|(r, _)| r.id.to_string())
      .filter(|t| fold.is_off(t))
      .collect();
    let erased_handles = fold.erased_handles().clone();
    let erased_msgs: BTreeSet<(String, String)> = erased_handles
      .iter()
      .filter_map(|h| {
        let e = fold.entry(*h)?;
        let t = stitch_memory::thread_of(&e.place)?;
        let m = stitch_memory::msg_of(&e.place)?;
        if m.contains(':') {
          return None;
        }
        Some((t.to_owned(), m.to_owned()))
      })
      .collect();
    (off, erased_handles, erased_msgs)
  }

  /// Resolves a user-supplied memory target (`<16-hex>`, `gist:<16-hex>`,
  /// `<thread>#<msg>[:aN]`, or `<repo>:<thread>#<msg>[:aN]`) to its handle
  /// and canonical place. Rejects unknown handles or missing messages so
  /// typos fail cleanly before writing.
  fn resolve_target(&self, state: &NodeState, raw: &str) -> crate::Result<ResolvedTarget> {
    let target = raw.trim();
    if target.is_empty() {
      return Err(crate::Error::Config("memory target cannot be empty".into()));
    }
    if let Some((head, msg)) = target.split_once('#') {
      let thread_str = head.rsplit_once(':').map_or(head, |(_, t)| t);
      if thread_str.is_empty() || msg.is_empty() {
        return Err(crate::Error::Config(format!(
          "invalid memory target `{target}`: expected `<thread>#<msg>`"
        )));
      }
      {
        let s = self.state.lock().expect("memory lock");
        let fold = s.fold();
        if let Some(h) = fold.find_by_thread_msg(thread_str, msg).into_iter().next() {
          let place = fold
            .entry(h)
            .map(|e| e.place.clone())
            .unwrap_or_else(|| target.to_owned());
          return Ok(ResolvedTarget { handle: h, place });
        }
      }
      let thread: RecordId = thread_str.parse()?;
      let repo = state
        .index
        .lock()
        .expect("index lock")
        .record(&thread)?
        .map(|r| r.repo)
        .ok_or_else(|| crate::Error::Config(format!("unknown thread `{thread}`")))?;
      let root = state
        .root(&repo)
        .ok_or_else(|| crate::Error::Config(format!("repository `{repo}` is not open")))?;
      let events = Self::events(state, &root, &thread);
      let msgs = messages_and_answers(&events);
      let (msg_id, image) = match msg.split_once(':') {
        Some((m, a)) => (m, Some(a)),
        None => (msg, None),
      };
      let m = msgs
        .iter()
        .find(|(m, _)| m.id == msg_id)
        .map(|(m, _)| *m)
        .ok_or_else(|| {
          crate::Error::Config(format!("no message `{msg_id}` in thread `{thread}`"))
        })?;
      if let Some(a) = image {
        let ok = a
          .strip_prefix('a')
          .and_then(|n| n.parse::<usize>().ok())
          .and_then(|i| m.parts.get(i))
          .is_some_and(|p| matches!(p, Part::Attachment { .. }));
        if !ok {
          return Err(crate::Error::Config(format!(
            "no attachment `{a}` on message `{msg_id}` in thread `{thread}`"
          )));
        }
      }
      let place = format!("{repo}:{thread}#{msg}");
      let handle = stitch_memory::handle(&place);
      return Ok(ResolvedTarget { handle, place });
    }
    let bare = target.strip_prefix("gist:").unwrap_or(target);
    let Some(h) = unhex(bare) else {
      return Err(crate::Error::Config(format!(
        "unknown memory target `{target}`: expected a 16-hex handle, `gist:<handle>`, or `<thread>#<msg>`"
      )));
    };
    let s = self.state.lock().expect("memory lock");
    let fold = s.fold();
    if let Some(e) = fold.entry(h) {
      return Ok(ResolvedTarget {
        handle: h,
        place: e.place.clone(),
      });
    }
    if fold.is_erased(h) {
      return Ok(ResolvedTarget {
        handle: h,
        place: hex(h),
      });
    }
    Err(crate::Error::Config(format!(
      "unknown memory handle `{target}`"
    )))
  }

  /// Runs episodic and archive recall as the model sees it, formatted for
  /// inspection with handles, source places, scores and episode stats.
  /// When `limit` is set, also shows the top `limit` closest cortex entries.
  pub async fn inspect_recall(
    &self,
    state: &NodeState,
    query: &str,
    limit: Option<usize>,
  ) -> Vec<String> {
    self.refresh(state);
    let query = query.trim();
    if query.is_empty() {
      return vec!["query cannot be empty".into()];
    }
    let mut out = Vec::new();
    if !self.available() {
      out.push("(episodic memory is not installed on this node — showing archive only)".into());
    } else if let Some(cue) = self.embed(query, true).await {
      let agents = {
        let mut a = self.archive.lock().expect("archive lock");
        a.refresh(state);
        a.agent_threads()
      };
      let (hits, cortex, img_hits) = {
        let s = self.state.lock().expect("memory lock");
        let fold = s.fold();
        let raw_hits = fold.recall(&cue, &|h| fold.eligible(h, None));
        let hits: Vec<(stitch_memory::Hit, Option<f32>)> = user_first(raw_hits, |h| {
          fold
            .resolve(h.handle)
            .and_then(stitch_memory::thread_of)
            .is_some_and(|t| agents.contains(t))
        })
        .into_iter()
        .map(|h| {
          let ccos = fold
            .query_centered_distance(&cue, h.handle)
            .map(|d| 1.0 - d);
          (h, ccos)
        })
        .collect();
        let cortex = limit.map(|n| {
          fold
            .cortex_centered(&cue, true, 2.0, 2.0, n * 3, &|h| fold.eligible(h, None))
            .into_iter()
            .map(|(h, cos)| {
              let ccos = fold.query_centered_distance(&cue, h).map(|d| 1.0 - d);
              (h, cos, ccos)
            })
            .collect::<Vec<_>>()
        });
        let img_limit = limit.unwrap_or(ARCHIVE_TOP);
        let raw_imgs = fold.search_images(
          &cue,
          stitch_memory::IMAGE_SEARCH_RAW_DISTANCE,
          stitch_memory::IMAGE_CENTERED_DISTANCE,
          img_limit * 2,
          &|h| fold.image_eligible(h, None),
        );
        let img_hits: Vec<(u64, f32, Option<f32>)> = user_first(raw_imgs, |(h, _)| {
          fold
            .place_of(*h)
            .and_then(stitch_memory::thread_of)
            .is_some_and(|t| agents.contains(t))
        })
        .into_iter()
        .map(|(h, cos)| {
          let ccos = fold.query_centered_distance(&cue, h).map(|d| 1.0 - d);
          (h, cos, ccos)
        })
        .collect();
        (hits, cortex, img_hits)
      };
      let mut ep_lines = Vec::new();
      let mut ep_count = 0usize;
      let mut ep_seen = BTreeSet::new();
      for (h, ccos) in hits {
        if self.format_inspect_hit(
          state,
          h.handle,
          h.cosine,
          ccos,
          Some(h.associative),
          true,
          false,
          &mut ep_seen,
          &mut ep_lines,
        ) {
          ep_count += 1;
        }
      }
      if ep_count == 0 {
        out.push("Episodic memory: none".into());
      } else {
        out.push(format!("Episodic memory ({ep_count}):"));
        out.extend(ep_lines);
      }
      if let Some(cortex) = cortex {
        if !out.is_empty() {
          out.push(String::new());
        }
        let max_n = limit.unwrap_or(0);
        let mut cx_lines = Vec::new();
        let mut cx_count = 0usize;
        let mut cx_seen = BTreeSet::new();
        for (h, cos, ccos) in cortex {
          if cx_count >= max_n {
            break;
          }
          if self.format_inspect_hit(
            state,
            h,
            cos,
            ccos,
            None,
            true,
            false,
            &mut cx_seen,
            &mut cx_lines,
          ) {
            cx_count += 1;
          }
        }
        if cx_count == 0 {
          out.push("Cortex: none".into());
        } else {
          out.push(format!("Cortex (top {cx_count}):"));
          out.extend(cx_lines);
        }
      }
      let max_imgs = limit.unwrap_or(ARCHIVE_TOP);
      let mut img_lines = Vec::new();
      let mut img_count = 0usize;
      let mut img_seen = BTreeSet::new();
      for (h, cos, ccos) in img_hits {
        if img_count >= max_imgs {
          break;
        }
        if self.format_inspect_hit(
          state,
          h,
          cos,
          ccos,
          None,
          false,
          true,
          &mut img_seen,
          &mut img_lines,
        ) {
          img_count += 1;
        }
      }
      if img_count > 0 {
        if !out.is_empty() {
          out.push(String::new());
        }
        out.push(format!("Images ({img_count}):"));
        out.extend(img_lines);
      }
    } else {
      out.push("(failed to encode query — showing archive only)".into());
    }
    let (off, erased_handles, erased_msgs) = self.archive_exclusions(state);
    let archive = user_first(
      self
        .archive
        .lock()
        .expect("archive lock")
        .search(state, query, &|d| {
          !off.contains(d.thread.as_str())
            && !erased_handles.contains(&d.handle)
            && !erased_msgs.contains(&(d.thread.to_string(), d.msg.clone()))
        }),
      |d| d.agent,
    );
    if !out.is_empty() {
      out.push(String::new());
    }
    if archive.is_empty() {
      out.push("Archive (keyword): none".into());
    } else {
      out.push(format!("Archive (keyword, {}):", archive.len()));
      for d in archive {
        let title = if d.title.is_empty() {
          String::new()
        } else {
          format!("  \"{}\"", d.title)
        };
        out.push(format!(
          "{}  {}#{}  {}  {}{title}",
          hex(d.handle),
          d.thread,
          d.msg,
          d.at.strftime("%Y-%m-%d"),
          d.sender
        ));
        out.push(format!(
          "    {}",
          one_line(&cap_words(&d.text, ARCHIVE_WORDS, " (…)"))
        ));
      }
    }
    out
  }

  #[allow(clippy::too_many_arguments)]
  fn format_inspect_hit(
    &self,
    state: &NodeState,
    h: u64,
    cos: f32,
    ccos: Option<f32>,
    associative: Option<bool>,
    require_substantial: bool,
    archived_image: bool,
    seen_dests: &mut BTreeSet<String>,
    out: &mut Vec<String>,
  ) -> bool {
    let (orig_place, resolved_to, shown, forgotten) = {
      let s = self.state.lock().expect("memory lock");
      let fold = s.fold();
      let e = fold.entry(h);
      (
        e.map(|e| e.place.clone()).unwrap_or_else(|| hex(h)),
        e.and_then(|e| e.resolved),
        fold.shown(h),
        e.is_some_and(|e| e.forgotten),
      )
    };
    let Some(r) = (if archived_image {
      self.resolve_archived_image(state, h)
    } else {
      self.resolve(state, h)
    }) else {
      return false;
    };
    if require_substantial && !substantial_recollection(&r) {
      return false;
    }
    if !seen_dests.insert(canonical_dest(&r.place)) {
      return false;
    }
    let place = if !archived_image && resolved_to.is_some() {
      format!("{} -> {}", short_place(&orig_place), short_place(&r.place))
    } else {
      short_place(&r.place)
    };
    let via = match associative {
      Some(true) => "  assoc",
      Some(false) => "  cortex",
      None => "",
    };
    let centered = ccos.map(|c| format!("  ccos={c:.2}")).unwrap_or_default();
    let stats = match r.stats {
      Some(s) => format!(
        "  seen={}x  strength={:.2}  shown={}x{}",
        s.count,
        s.strength,
        shown,
        if s.used { "  helped" } else { "" }
      ),
      None if forgotten => "  archived".into(),
      None => format!("  merged  shown={}x", shown),
    };
    let title = if r.title.is_empty() {
      String::new()
    } else {
      format!("  \"{}\"", r.title)
    };
    out.push(format!(
      "{}  {}  cos={:.2}{centered}{via}{stats}  {}  {}{title}",
      hex(h),
      place,
      cos,
      r.at.strftime("%Y-%m-%d"),
      r.sender
    ));
    out.push(format!(
      "    {}",
      one_line(&cap_words(&r.text, QUOTE_WORDS, " (…)"))
    ));
    if let Some((ans_msg, ans_h, ans_text)) = &r.answer {
      let ans_ref = stitch_memory::thread_of(&r.place)
        .map(|t| format!("{t}#{ans_msg}, {}", hex(*ans_h)))
        .unwrap_or_else(|| format!("{ans_msg}, {}", hex(*ans_h)));
      out.push(format!(
        "    ↳ answered ({ans_ref}): {}",
        one_line(&cap_words(ans_text, ANSWER_WORDS, " (…)"))
      ));
    }
    true
  }

  /// Lists consolidated gists (living only unless `include_forgotten`),
  /// newest first, with handles, stats and full text.
  pub fn list_gists(&self, state: &NodeState, include_forgotten: bool) -> Vec<String> {
    self.refresh(state);
    let s = self.state.lock().expect("memory lock");
    let fold = s.fold();
    let gists = fold.gists(include_forgotten);
    if gists.is_empty() {
      return vec!["no gists".into()];
    }
    let mut out = Vec::new();
    for g in gists {
      let date = Timestamp::from_second(g.secs)
        .map(|t| t.strftime("%Y-%m-%d").to_string())
        .unwrap_or_else(|_| "unknown".into());
      let shown = fold.shown(g.handle);
      let st = match g.stats {
        Some(s) => format!(
          "strength={:.2}  seen={}x  shown={}x{}",
          s.strength,
          s.count,
          shown,
          if s.used { "  helped" } else { "" }
        ),
        None => format!("shown={}x", shown),
      };
      let flag = if g.forgotten { "  [forgotten]" } else { "" };
      out.push(format!(
        "{}  {date}  {st}  members={}{flag}",
        hex(g.handle),
        g.members
      ));
      for line in g.text.lines() {
        out.push(format!("    {line}"));
      }
    }
    out
  }

  /// Inspects one memory by handle (`<16-hex>`, `gist:<16-hex>`) or
  /// `<thread>#<msg>`.
  pub fn show_memory(&self, state: &NodeState, target: &str) -> crate::Result<Vec<String>> {
    self.refresh(state);
    let resolved = self.resolve_target(state, target)?;
    let h = resolved.handle;
    let mut out = Vec::new();
    out.push(format!("handle:   {}", hex(h)));
    out.push(format!("place:    {}", resolved.place));
    let (entry, erased, thread_off, stats, shown, target_place, resolved_place, merged, gist_text) = {
      let s = self.state.lock().expect("memory lock");
      let fold = s.fold();
      let e = fold.entry(h).cloned();
      let thread_off = stitch_memory::thread_of(&resolved.place).is_some_and(|t| fold.is_off(t));
      let target_place = e
        .as_ref()
        .and_then(|e| e.target)
        .map(|t| (t, fold.entry(t).map(|x| short_place(&x.place))));
      let resolved_place = e
        .as_ref()
        .and_then(|e| e.resolved)
        .map(|r| (r, fold.entry(r).map(|x| short_place(&x.place))));
      let merged = fold.merged(h).to_vec();
      let gist_text = fold.gist(h).map(str::to_owned);
      (
        e,
        fold.is_erased(h),
        thread_off,
        fold.stats(h),
        fold.shown(h),
        target_place,
        resolved_place,
        merged,
        gist_text,
      )
    };
    if let Some(e) = &entry {
      out.push(format!("kind:     {}", e.kind.as_str()));
      let status = if erased {
        "erased"
      } else if e.forgotten {
        "forgotten"
      } else if thread_off {
        "live (thread off)"
      } else {
        "live"
      };
      out.push(format!("status:   {status}"));
      if let Ok(ts) = Timestamp::from_second(e.secs) {
        out.push(format!("at:       {}", ts.strftime("%Y-%m-%d %H:%M:%SZ")));
      }
      out.push(format!("novelty:  {:.3}", e.novelty));
      match stats {
        Some(s) => out.push(format!(
          "episode:  strength={:.2}, seen={}x, used={}, shown={}x",
          s.strength, s.count, s.used, shown
        )),
        None => out.push(format!("episode:  none (shown={}x)", shown)),
      }
      if let Some((t, tp)) = target_place {
        out.push(format!(
          "target:   {}{}",
          hex(t),
          tp.map(|p| format!(" ({p})")).unwrap_or_default()
        ));
      }
      if let Some((r, rp)) = resolved_place {
        out.push(format!(
          "resolved: {}{}",
          hex(r),
          rp.map(|p| format!(" ({p})")).unwrap_or_default()
        ));
      }
      if !merged.is_empty() {
        let preview: Vec<String> = merged.iter().take(8).map(|m| hex(*m)).collect();
        let more = if merged.len() > 8 {
          format!(", +{} more", merged.len() - 8)
        } else {
          String::new()
        };
        out.push(format!(
          "merged:   {} ({}{more})",
          merged.len(),
          preview.join(", ")
        ));
      }
    } else {
      let status = if erased {
        "erased (unobserved)"
      } else if thread_off {
        "unobserved (thread off)"
      } else {
        "unobserved"
      };
      out.push(format!("status:   {status}"));
    }

    if let Some(r) = self.resolve(state, h) {
      let title = if r.title.is_empty() {
        String::new()
      } else {
        format!("  \"{}\"", r.title)
      };
      out.push(format!(
        "source:   {}  {}{title}",
        r.at.strftime("%Y-%m-%d"),
        r.sender
      ));
      out.push("text:".into());
      for line in r.text.lines() {
        out.push(format!("  {line}"));
      }
      if let Some((ans_msg, ans_h, ans_text)) = &r.answer {
        let ans_ref = stitch_memory::thread_of(&r.place)
          .map(|t| format!("{t}#{ans_msg}, {}", hex(*ans_h)))
          .unwrap_or_else(|| format!("{ans_msg}, {}", hex(*ans_h)));
        out.push(format!("answer ({ans_ref}):"));
        for line in ans_text.lines() {
          out.push(format!("  {line}"));
        }
      }
    } else if let Some(text) = gist_text {
      out.push("text:".into());
      for line in text.lines() {
        out.push(format!("  {line}"));
      }
    } else if let Some((date, sender, title, text)) = self.message_preview(state, &resolved.place) {
      let title = if title.is_empty() {
        String::new()
      } else {
        format!("  \"{title}\"")
      };
      out.push(format!("source:   {date}  {sender}{title}"));
      out.push("text:".into());
      for line in text.lines() {
        out.push(format!("  {line}"));
      }
    }
    Ok(out)
  }

  /// Reads the text of a message place even if it is forgotten or unobserved.
  fn message_preview(
    &self,
    state: &NodeState,
    place: &str,
  ) -> Option<(String, String, String, String)> {
    let (head, msg) = place.split_once('#')?;
    let thread: RecordId = stitch_memory::thread_of(place)?.parse().ok()?;
    let (msg, image) = match msg.split_once(':') {
      Some((m, a)) => (m, Some(a)),
      None => (msg, None),
    };
    let repo = state
      .index
      .lock()
      .expect("index lock")
      .record(&thread)
      .ok()
      .flatten()
      .map(|r| r.repo)
      .or_else(|| head.rsplit_once(':').and_then(|(r, _)| r.parse().ok()))?;
    let root = state.root(&repo)?;
    let events = Self::events(state, &root, &thread);
    let msgs = messages_and_answers(&events);
    let m = msgs.iter().find(|(m, _)| m.id == msg)?.0;
    let text = match image {
      Some(a) => {
        let i: usize = a.strip_prefix('a')?.parse().ok()?;
        match m.parts.get(i)? {
          Part::Attachment { att } => format!(
            "[an image{}]",
            att
              .name
              .as_deref()
              .map(|n| format!(" `{n}`"))
              .unwrap_or_default()
          ),
          _ => return None,
        }
      }
      None => message_text(&m.parts),
    };
    let title = state
      .index
      .lock()
      .expect("index lock")
      .title(&thread)
      .ok()
      .flatten()
      .unwrap_or_default();
    let sender = match m.role {
      Role::User => "user".into(),
      _ => m.model.clone().unwrap_or_else(|| "assistant".into()),
    };
    Some((m.at.strftime("%Y-%m-%d").to_string(), sender, title, text))
  }

  /// Permanently forgets one or more memories by writing a synced
  /// `Fact::Forget` record in the home workspace.
  pub fn forget_memories(
    &self,
    state: &NodeState,
    targets: &[String],
  ) -> crate::Result<Vec<String>> {
    self.refresh(state);
    if targets.is_empty() {
      return Err(crate::Error::Config(
        "name one or more memory handles or `<thread>#<msg>` targets to forget".into(),
      ));
    }
    let resolved: Vec<ResolvedTarget> = targets
      .iter()
      .map(|t| self.resolve_target(state, t))
      .collect::<crate::Result<_>>()?;
    let home = state
      .home()
      .ok_or_else(|| crate::Error::Config("no home workspace on this node".into()))?;
    let mut to_write = Vec::new();
    let mut purge: BTreeSet<u64> = BTreeSet::new();
    let mut summary = Vec::new();
    {
      let s = self.state.lock().expect("memory lock");
      let fold = s.fold();
      for r in &resolved {
        // Forgetting a whole message (`<thread>#<msg>`, no `:aN`) also forgets
        // all of its observed image attachment handles so its text and photos
        // cannot resurface via visual search.
        let mut child_handles: Vec<u64> = Vec::new();
        if !stitch_memory::is_image_place(&r.place)
          && let (Some(t), Some(m)) = (
            stitch_memory::thread_of(&r.place),
            stitch_memory::msg_of(&r.place),
          )
        {
          for ch in fold.find_message_and_attachments(t, m) {
            if ch != r.handle && !fold.is_erased(ch) {
              child_handles.push(ch);
            }
          }
        }
        let already = fold.is_erased(r.handle)
          && fold.entry(r.handle).is_none_or(|e| e.forgotten)
          && child_handles.is_empty();
        let merged = fold.merged(r.handle).len();
        if already {
          summary.push(format!(
            "already forgotten: {} ({})",
            hex(r.handle),
            short_place(&r.place)
          ));
          continue;
        }
        if !to_write.contains(&r.handle) {
          to_write.push(r.handle);
        }
        for ch in &child_handles {
          if !to_write.contains(ch) {
            to_write.push(*ch);
          }
          purge.insert(*ch);
          purge.extend(fold.merged(*ch).iter().copied());
        }
        purge.insert(r.handle);
        purge.extend(fold.merged(r.handle).iter().copied());
        if let Some(res) = fold.entry(r.handle).and_then(|e| e.resolved) {
          purge.insert(res);
        }
        let extra = match (merged, child_handles.len()) {
          (0, 0) => String::new(),
          (m, 0) => format!(" (+{m} merged)"),
          (0, c) => format!(" (+{c} images)"),
          (m, c) => format!(" (+{m} merged, +{c} images)"),
        };
        summary.push(format!(
          "forgot {} ({}){extra}",
          hex(r.handle),
          short_place(&r.place)
        ));
      }
    }
    if !to_write.is_empty() {
      self.write(state, &home, vec![Fact::Forget { handles: to_write }])?;
      let mut sessions = self.sessions.lock().expect("sessions lock");
      for s in sessions.values_mut() {
        s.buffer.retain(|h| !purge.contains(h));
      }
    }
    Ok(summary)
  }

  /// Knocks down the strength of one or more living memory episodes by half
  /// via a synced `Fact::Penalize` record in the home workspace.
  pub fn penalize_memories(
    &self,
    state: &NodeState,
    targets: &[String],
  ) -> crate::Result<Vec<String>> {
    self.refresh(state);
    if targets.is_empty() {
      return Err(crate::Error::Config(
        "name one or more memory handles or `<thread>#<msg>` targets to penalize".into(),
      ));
    }
    let resolved: Vec<ResolvedTarget> = targets
      .iter()
      .map(|t| self.resolve_target(state, t))
      .collect::<crate::Result<_>>()?;
    let home = state
      .home()
      .ok_or_else(|| crate::Error::Config("no home workspace on this node".into()))?;
    let mut before: Vec<(ResolvedTarget, f32)> = Vec::new();
    {
      let s = self.state.lock().expect("memory lock");
      let fold = s.fold();
      for r in resolved {
        match fold.stats(r.handle) {
          Some(st) => before.push((r, st.strength)),
          None => {
            if let Some(e) = fold.entry(r.handle) {
              if e.forgotten {
                return Err(crate::Error::Config(format!(
                  "{} ({}) is already forgotten",
                  hex(r.handle),
                  short_place(&r.place)
                )));
              }
              if let Some(t) = e.target
                && fold.stats(t).is_some()
              {
                return Err(crate::Error::Config(format!(
                  "{} ({}) merged into episode {}; penalize {} or forget {}",
                  hex(r.handle),
                  short_place(&r.place),
                  hex(t),
                  hex(t),
                  hex(r.handle)
                )));
              }
            }
            return Err(crate::Error::Config(format!(
              "{} ({}) is not a living episode",
              hex(r.handle),
              short_place(&r.place)
            )));
          }
        }
      }
    }
    let handles: Vec<u64> = before.iter().map(|(r, _)| r.handle).collect();
    self.write(state, &home, vec![Fact::Penalize { handles }])?;
    let s = self.state.lock().expect("memory lock");
    let fold = s.fold();
    Ok(
      before
        .into_iter()
        .map(|(r, old)| {
          let new = fold.stats(r.handle).map_or(0.0, |st| st.strength);
          format!(
            "penalized {} ({}): strength {:.2} -> {:.2}",
            hex(r.handle),
            short_place(&r.place),
            old,
            new
          )
        })
        .collect(),
    )
  }
}

struct ResolvedTarget {
  handle: u64,
  place: String,
}

fn short_place(place: &str) -> String {
  if place.starts_with("gist:") {
    return "gist".into();
  }
  if let (Some(t), Some(m)) = (
    stitch_memory::thread_of(place),
    stitch_memory::msg_of(place),
  ) {
    return format!("{t}#{m}");
  }
  place.to_owned()
}

fn one_line(text: &str) -> String {
  text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A gist writer's answer: the paragraph, and the fragments it dropped
/// (1-based; a malformed line drops nothing).
fn parse_gist(answer: &str) -> (String, Vec<usize>) {
  let mut text = String::new();
  let mut drop = Vec::new();
  for line in answer.lines() {
    if let Some(rest) = line.trim().strip_prefix("DROP:") {
      drop.extend(rest.split(',').filter_map(|n| {
        n.trim()
          .trim_matches(|c: char| !c.is_ascii_digit())
          .parse::<usize>()
          .ok()
      }));
    } else {
      text.push_str(line);
      text.push('\n');
    }
  }
  (text.trim().to_owned(), drop)
}

fn hexes(v: &[u64]) -> toml::Value {
  toml::Value::Array(v.iter().map(|h| hex(*h).into()).collect())
}

/// A fact as a record writes it.
fn to_toml(f: &Fact) -> toml::Value {
  let mut t = toml::Table::new();
  match f {
    Fact::Observe {
      place,
      embedding,
      demand,
      own,
      supersedes,
    } => {
      t.insert("at".into(), place.as_str().into());
      t.insert(
        "embedding".into(),
        stitch_memory::to_base64(embedding).into(),
      );
      t.insert(
        "demand".into(),
        f64::from((demand * 1000.0).round() / 1000.0).into(),
      );
      if *own {
        t.insert("own".into(), true.into());
      }
      if *supersedes {
        t.insert("supersedes".into(), true.into());
      }
    }
    Fact::Credit { shown, used } => {
      t.insert("shown".into(), hexes(shown));
      t.insert("credit".into(), hexes(used));
    }
    Fact::Penalize { handles } => {
      t.insert("penalize".into(), hexes(handles));
    }
    Fact::Sleep => {
      t.insert("sleep".into(), true.into());
    }
    Fact::Gist {
      text,
      embedding,
      kept,
      dropped,
    } => {
      t.insert("gist".into(), text.as_str().into());
      t.insert(
        "embedding".into(),
        stitch_memory::to_base64(embedding).into(),
      );
      t.insert("kept".into(), hexes(kept));
      t.insert("dropped".into(), hexes(dropped));
    }
    Fact::Remember { thread, on, recall } => {
      t.insert("thread".into(), thread.as_str().into());
      t.insert("remember".into(), (*on).into());
      // Only out of memory, and only when kept: a build from before reads
      // the fact without it, as out of memory altogether.
      if *recall && !*on {
        t.insert("recall".into(), true.into());
      }
    }
    Fact::Forget { handles } => {
      t.insert("forget".into(), hexes(handles));
    }
  }
  toml::Value::Table(t)
}

fn handles_of(v: Option<&Value>) -> Vec<u64> {
  v.and_then(Value::as_array)
    .into_iter()
    .flatten()
    .filter_map(|h| unhex(h.as_str()?))
    .collect()
}

/// A measure as kept: three decimals.
fn round3(x: f32) -> f64 {
  (f64::from(x) * 1000.0).round() / 1000.0
}

/// A fact from a record's JSON fields.
fn parse(f: &Value) -> Option<Fact> {
  let flag = |k: &str| f.get(k).and_then(Value::as_bool) == Some(true);
  if flag("sleep") {
    return Some(Fact::Sleep);
  }
  if let Some(text) = f.get("gist").and_then(Value::as_str) {
    return Some(Fact::Gist {
      text: text.to_owned(),
      embedding: stitch_memory::from_base64(f.get("embedding").and_then(Value::as_str)?)?,
      kept: handles_of(f.get("kept")),
      dropped: handles_of(f.get("dropped")),
    });
  }
  if let Some(thread) = f.get("thread").and_then(Value::as_str) {
    let on = f.get("remember").and_then(Value::as_bool).unwrap_or(true);
    return Some(Fact::Remember {
      thread: thread.to_owned(),
      on,
      recall: !on && flag("recall"),
    });
  }
  if f.get("forget").is_some() {
    return Some(Fact::Forget {
      handles: handles_of(f.get("forget")),
    });
  }
  if f.get("penalize").is_some() {
    return Some(Fact::Penalize {
      handles: handles_of(f.get("penalize")),
    });
  }
  if f.get("credit").is_some() {
    let used = handles_of(f.get("credit"));
    let shown = match f.get("shown") {
      Some(s) => handles_of(Some(s)),
      None => used.clone(),
    };
    return Some(Fact::Credit { shown, used });
  }
  let place = f.get("at").and_then(Value::as_str)?;
  Some(Fact::Observe {
    place: place.to_owned(),
    embedding: stitch_memory::from_base64(f.get("embedding").and_then(Value::as_str)?)?,
    demand: f.get("demand").and_then(Value::as_f64).unwrap_or(0.0) as f32,
    own: flag("own"),
    supersedes: flag("supersedes"),
  })
}

/// A keyword search (BM25) over every thread's messages, kept per thread
/// and refreshed when a thread moves on: what episodic memory does not
/// span (threads from before it, what it let go).
#[derive(Default)]
struct Archive {
  threads: HashMap<RecordId, WordIndex>,
}

#[derive(Default)]
struct WordIndex {
  version: usize,
  open: Option<Timestamp>,
  agent: bool,
  docs: Vec<Doc>,
  postings: HashMap<String, Vec<(usize, u32)>>,
  count: usize,
  length: usize,
}

impl WordIndex {
  fn push(&mut self, doc: Doc, words: Vec<String>) {
    let id = self.docs.len();
    self.count += usize::from(!words.is_empty());
    self.length += words.len();
    for term in words {
      let list = self.postings.entry(term).or_default();
      if let Some((last, freq)) = list.last_mut()
        && *last == id
      {
        *freq += 1;
      } else {
        list.push((id, 1));
      }
    }
    self.docs.push(doc);
  }
}

/// Whether a thread is agent-to-agent: no message in it is the user's own
/// (a thread spawned or scheduled that the user never wrote into). Its
/// remembered messages rank after the user's own conversations when the
/// user searches (design §2.9); a message of the user's in it later makes
/// it theirs at its next indexing.
fn agents_only(events: &[Event]) -> bool {
  !events
    .iter()
    .any(|e| matches!(e, Event::Msg(m) if crate::chat::by_user(m)))
}

/// `ranked` with what `agent` says is agent-to-agent after the rest, each
/// part in its own order.
fn user_first<T>(ranked: Vec<T>, agent: impl Fn(&T) -> bool) -> Vec<T> {
  let (mut user, agents): (Vec<T>, Vec<T>) = ranked.into_iter().partition(|t| !agent(t));
  user.extend(agents);
  user
}

#[derive(Clone)]
struct Doc {
  thread: RecordId,
  /// The message (`m12`).
  msg: String,
  /// The message's handle (`handle("{repo}:{thread}#{msg}")`).
  handle: u64,
  title: String,
  at: Timestamp,
  sender: String,
  text: String,
  /// Image attachments on this message (`(part_index, optional_filename)`), so
  /// photo-only messages stay searchable by visual similarity and format cleanly.
  images: Vec<(usize, Option<String>)>,
  /// Whether the raw message carried an engram skip/dismiss marker (excluded
  /// from semantic/visual memory retrieval while keeping keyword search).
  skip_marked: bool,
  len: usize,
  /// Its thread is agent-to-agent (`agents_only`).
  agent: bool,
}

impl Archive {
  fn refresh(&mut self, state: &NodeState) {
    let (threads, counts) = {
      let idx = state.index.lock().expect("index lock");
      let (Ok(threads), Ok(counts)) = (
        idx.records_shared(stitch_records::kinds::THREAD),
        idx.search_versions(),
      ) else {
        self.threads.clear();
        return;
      };
      (threads, counts)
    };
    let live: std::collections::HashSet<_> = threads.iter().map(|r| &r.id).collect();
    self.threads.retain(|t, _| live.contains(t));
    for r in threads.iter() {
      let segments = counts.get(r.id.as_str()).copied().unwrap_or_default();
      let Some(root) = state.root(&r.repo) else {
        self.threads.remove(&r.id);
        continue;
      };
      let open = root.open_segment_at(&r.id);
      if self
        .threads
        .get(&r.id)
        .is_some_and(|idx| idx.version == segments && idx.open == open)
      {
        continue;
      }
      let title = r.title.clone().unwrap_or_default();
      let events = Memory::events(state, &root, &r.id);
      let agent = agents_only(&events);
      let mut index = WordIndex {
        version: segments,
        open,
        agent,
        ..Default::default()
      };
      for m in events.iter().filter_map(|e| match e {
        Event::Msg(m) if observable_message(m) => Some(m),
        _ => None,
      }) {
        let raw_text = message_text(&m.parts);
        let skip_marked = stitch_memory::skip_marked(&raw_text);
        let text = stitch_memory::without_markers(&raw_text);
        let images: Vec<(usize, Option<String>)> = m
          .parts
          .iter()
          .enumerate()
          .filter_map(|(i, p)| match p {
            Part::Attachment { att } if att.media_type.starts_with("image/") => {
              Some((i, att.name.clone()))
            }
            _ => None,
          })
          .collect();
        if text.trim().is_empty() && images.is_empty() {
          continue;
        }
        let words = stitch_memory::terms(&text);
        index.push(
          Doc {
            thread: r.id.clone(),
            msg: m.id.clone(),
            handle: stitch_memory::handle(&format!("{}:{}#{}", r.repo, r.id, m.id)),
            title: title.clone(),
            at: m.at,
            sender: match m.role {
              Role::User => "user".into(),
              _ => m.model.clone().unwrap_or_else(|| "assistant".into()),
            },
            text,
            images,
            skip_marked,
            len: words.len(),
            agent,
          },
          words,
        );
      }
      self.threads.insert(r.id.clone(), index);
    }
  }

  /// Whether a thread as indexed is agent-to-agent; `None` before its
  /// first message is written.
  fn agents_only(&self, thread: &RecordId) -> Option<bool> {
    self.threads.get(thread).map(|idx| idx.agent)
  }

  /// The agent-to-agent threads, as indexed.
  fn agent_threads(&self) -> BTreeSet<String> {
    self
      .threads
      .iter()
      .filter(|(_, idx)| idx.agent)
      .map(|(t, _)| t.to_string())
      .collect()
  }

  /// The best matches for `query` in the messages `keep` allows.
  fn search(&mut self, state: &NodeState, query: &str, keep: &dyn Fn(&Doc) -> bool) -> Vec<Doc> {
    self
      .scored(state, query, keep, ARCHIVE_TOP)
      .into_iter()
      .map(|(_, d)| d)
      .collect()
  }

  /// A message of a thread, as indexed.
  fn doc(&self, thread: &RecordId, msg: &str) -> Option<&Doc> {
    self
      .threads
      .get(thread)
      .and_then(|idx| idx.docs.iter().find(|d| d.msg == msg))
  }

  /// The `top` best matches for `query` in the messages `keep` allows,
  /// with their BM25 scores.
  fn scored(
    &mut self,
    state: &NodeState,
    query: &str,
    keep: &dyn Fn(&Doc) -> bool,
    top: usize,
  ) -> Vec<(f32, Doc)> {
    self.refresh(state);
    self
      .ranked(query, &|_| true, Some(keep), top)
      .into_iter()
      .map(|(s, d)| (s, d.clone()))
      .collect()
  }

  /// Compute statistics on the permitted corpus only. User search filters
  /// whole threads; recall also excludes individual forgotten messages.
  fn ranked(
    &self,
    query: &str,
    thread: &dyn Fn(&RecordId) -> bool,
    keep: Option<&dyn Fn(&Doc) -> bool>,
    top: usize,
  ) -> Vec<(f32, &Doc)> {
    let q: BTreeSet<String> = stitch_memory::terms(query).into_iter().collect();
    if q.is_empty() {
      return Vec::new();
    }
    let mut n = 0;
    let mut length = 0;
    let mut indexes = Vec::new();
    for (id, index) in &self.threads {
      if index.count == 0 || !thread(id) {
        continue;
      }
      if let Some(keep) = keep {
        for d in &index.docs {
          if d.len > 0 && keep(d) {
            n += 1;
            length += d.len;
          }
        }
      } else {
        n += index.count;
        length += index.length;
      }
      indexes.push(index);
    }
    if n == 0 {
      return Vec::new();
    }
    let n = n as f32;
    let avg = length as f32 / n;
    let (k1, b) = (1.2f32, 0.75f32);
    let mut scores = HashMap::new();
    let mut matches = Vec::new();
    for term in q {
      matches.clear();
      for (i, idx) in indexes.iter().enumerate() {
        if let Some(list) = idx.postings.get(&term) {
          for &(j, freq) in list {
            if keep.is_none_or(|k| k(&idx.docs[j])) {
              matches.push((i, j, freq));
            }
          }
        }
      }
      let df = matches.len() as f32;
      let idf = ((n - df + 0.5) / (df + 0.5) + 1.0).ln();
      for &(i, j, freq) in &matches {
        let f = freq as f32;
        let len = indexes[i].docs[j].len as f32;
        *scores.entry((i, j)).or_insert(0.0f32) +=
          idf * f * (k1 + 1.0) / (f + k1 * (1.0 - b + b * len / avg));
      }
    }
    let mut scored: Vec<_> = scores
      .into_iter()
      .map(|((i, j), s)| (s, &indexes[i].docs[j]))
      .collect();
    let order = |a: &(f32, &Doc), b: &(f32, &Doc)| {
      b.0
        .total_cmp(&a.0)
        .then_with(|| b.1.at.cmp(&a.1.at))
        .then_with(|| a.1.thread.cmp(&b.1.thread))
        .then_with(|| a.1.msg.cmp(&b.1.msg))
    };
    if scored.len() > top {
      scored.select_nth_unstable_by(top, order);
      scored.truncate(top);
    }
    scored.sort_unstable_by(order);
    scored
  }
}

/// A parsed memory entry from a stored `<recalled-memories>` note, for
/// surfacing automatic injections in clients (web, TUI, FFI).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub(crate) struct RecalledItem {
  pub handle: String,
  pub meta: String,
  pub text: String,
}

/// Parses `- [id <hex>, <meta>]: <text>` items out of a `Part::Recalled` block.
/// Falls back to bare handles when the block has an older/unrecognized format.
pub(crate) fn parse_recalled_items(recalled: &str, handles: &[String]) -> Vec<RecalledItem> {
  let mut items = Vec::new();
  for line in recalled.lines() {
    let Some(rest) = line.strip_prefix("- [") else {
      continue;
    };
    let Some((bracket, text)) = rest.split_once("]: ") else {
      continue;
    };
    let (handle, meta) = if let Some(after_id) = bracket.strip_prefix("id ") {
      match after_id.split_once(", ") {
        Some((h, m)) => (h.trim().to_owned(), m.trim().to_owned()),
        None => (after_id.trim().to_owned(), String::new()),
      }
    } else {
      (String::new(), bracket.trim().to_owned())
    };
    items.push(RecalledItem {
      handle,
      meta,
      text: text.trim().to_owned(),
    });
  }
  if items.is_empty() && !handles.is_empty() {
    for h in handles {
      items.push(RecalledItem {
        handle: h.clone(),
        meta: String::new(),
        text: String::new(),
      });
    }
  }
  items
}

/// One-line summary of a `Part::Recalled` block for plain-text transcripts
/// (TUI / FFI), keeping the `[memories recalled` prefix.
pub(crate) fn recalled_summary(recalled: &str, handles: &[String]) -> String {
  let items = parse_recalled_items(recalled, handles);
  if items.is_empty() {
    return "[memories recalled]\n".into();
  }
  let parts: Vec<String> = items
    .iter()
    .map(|item| {
      let short_id = if item.handle.len() > 8 {
        &item.handle[..8]
      } else {
        &item.handle
      };
      // Pull `"Source title"` from `in "..."` in meta if present, else snippet.
      let label = item
        .meta
        .split_once("in \"")
        .and_then(|(_, rest)| rest.split_once('"'))
        .map(|(title, _)| title.to_owned())
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| cap_words(&item.text, 8, "…"));
      match (short_id.is_empty(), label.is_empty()) {
        (false, false) => format!("{short_id} \"{label}\""),
        (false, true) => short_id.to_owned(),
        (true, false) => format!("\"{label}\""),
        (true, true) => "memory".into(),
      }
    })
    .collect();
  format!(
    "[memories recalled ({}): {}]\n",
    items.len(),
    parts.join(", ")
  )
}

/// A message found by `Memory::search`.
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SearchHit {
  pub thread: String,
  pub title: String,
  /// The message (`m12`): `stitch fork <thread> --upto` takes it.
  pub msg: String,
  pub at: String,
  /// `user`, or the model that wrote it.
  pub sender: String,
  /// Around what matched.
  pub snippet: String,
  /// What found it: `words`, `meaning`, `both`, `image`, or a combination
  /// (`words, image`, `meaning, image`, `words, meaning, image`).
  pub found_by: String,
}

/// How far (cosine distance, raw) a message may be from the query to be
/// found by meaning: a little looser than asked recall's relevance floor
/// (0.340), since a list is skimmed, not put into a prompt.
const SEARCH_MAX_DISTANCE: f32 = 0.36;
/// How deep each ranking goes before they are fused.
const SEARCH_DEPTH: usize = 50;

/// Words around the first term of `query` found in `text`.
fn snippet(text: &str, query: &str) -> String {
  let terms: BTreeSet<String> = stitch_memory::terms(query).into_iter().collect();
  let words: Vec<&str> = text.split_whitespace().collect();
  let hit = words.iter().position(|w| {
    let w: String = w
      .chars()
      .filter(|c| c.is_alphanumeric())
      .collect::<String>()
      .to_lowercase();
    terms.iter().any(|t| w.starts_with(t.as_str()))
  });
  let start = hit.map_or(0, |i| i.saturating_sub(10));
  let end = (start + 30).min(words.len());
  let mut out = words[start..end].join(" ");
  if start > 0 {
    out = format!("…{out}");
  }
  if end < words.len() {
    out.push('…');
  }
  out
}

/// Publishes `draft` under an ID of `next`, asked for another when a record
/// has that name already (as `RecordRoot::publish` draws one).
fn publish_as(
  root: &RecordRoot,
  draft: Draft,
  mut next: impl FnMut() -> RecordId,
) -> crate::Result<stitch_records::Record> {
  let mut tries = 0;
  loop {
    let record = draft.clone().into_record(next(), Timestamp::now());
    match root.publish_record(&record) {
      Ok(()) => return Ok(record),
      Err(stitch_store::Error::Collisions(_)) if tries < 16 => tries += 1,
      Err(e) => return Err(e.into()),
    }
  }
}

#[cfg(test)]
mod tests {
  /// A memory record whose ID another record has gets another ID: it is
  /// not given up, and what wrote it (a spawn) with it.
  #[test]
  fn a_memory_record_takes_a_free_id() {
    let dir = tempfile::tempdir().unwrap();
    let role = stitch_store::Role::Home;
    let root = RecordRoot::init(dir.path(), "home".parse().unwrap(), role).unwrap();
    let draft = || Draft::new(kinds::MEMORY, Author::node("mac".parse().unwrap())).unwrap();
    let id = |s: &str| -> RecordId { format!("2026-12-26T000000Z-mac-{s}").parse().unwrap() };
    publish_as(&root, draft(), || id("aaaa")).unwrap();
    let mut ids = ["aaaa", "aaaa", "bbbb"].into_iter();
    let wrote = publish_as(&root, draft(), || id(ids.next().unwrap())).unwrap();
    assert_eq!(wrote.id, id("bbbb"));
    let taken = publish_as(&root, draft(), || id("aaaa"));
    assert!(taken.is_err(), "not for ever");
  }

  use super::*;

  /// STITCH_SEARCH_TIMING=1 cargo test -p stitch-node --lib search_benchmark -- --ignored --nocapture
  #[tokio::test]
  #[ignore = "synthetic 100k-message archive"]
  async fn search_benchmark() {
    use stitch_net::{BlobPolicy, Peers, Policy};
    use stitch_records::{Author, Draft, kinds};
    use stitch_store::{BlobStore, Index, RecordRoot, Role as RepoRole};
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    let home = RecordRoot::init(&d.join("home"), "home".parse().unwrap(), RepoRole::Home).unwrap();
    let node = "test".parse::<stitch_records::NodeName>().unwrap();
    let now = Timestamp::now();
    for i in 0..1000 {
      let thread: RecordId = format!("2026-10-22T00{:02}{:02}Z-test-aaaa", i / 60, i % 60)
        .parse()
        .unwrap();
      let rec = Draft::new(kinds::THREAD, Author::node(node.clone()))
        .unwrap()
        .field("title", "Garden")
        .unwrap()
        .into_record(thread.clone(), now);
      home.publish_record(&rec).unwrap();
      let events = (1..=100)
        .map(|j| {
          Event::Msg(Msg {
            id: format!("m{j}"),
            at: now,
            role: Role::User,
            from: None,
            model: None,
            parts: vec![Part::Text {
              text: format!(
                "Planting a garden in spring, care for the lemon tree specimen{j} plot{i}."
              ),
            }],
            native: None,
          })
        })
        .collect();
      home
        .append_step_from(&node, &thread, None, None, events)
        .unwrap();
      home.seal(&thread).unwrap();
    }
    let mut index = Index::open(&d.join("index.sqlite")).unwrap();
    index.refresh(&home).unwrap();
    let state = NodeState::new(
      node,
      [(home.repo().clone(), home)].into(),
      index,
      BlobStore::open(&d.join("blobs")).unwrap(),
      Peers::default(),
      None,
      Policy {
        blobs: BlobPolicy::Lazy,
      },
    );
    let memory = Memory::new(d, &MemorySettings::default());
    for q in [
      "specimen42",
      "specimen42",
      "garden",
      "spring lemon",
      "plot7",
      "unknown",
    ] {
      let start = Instant::now();
      let hits = memory.search(&state, q, &|_| true, 40, false).await;
      eprintln!("{q}: {:?}", start.elapsed());
      assert_eq!(hits.len(), if q == "unknown" { 0 } else { 40 });
    }
    // Opt in with an installed model directory. Only synthetic facts and
    // a temporary fold; never open the live node's index or checkpoints.
    if let Some(dir) = std::env::var_os("STITCH_SEARCH_MODELS") {
      let mut memory = memory;
      let files = ModelFiles::in_dir(Path::new(&dir)).expect("model files");
      memory.encoder = Some(Arc::new(Encoder::new(files, false, true, CONTEXT)));
      let facts = (0..1000)
        .map(|i| {
          let place = format!("home:2026-10-22T00{:02}{:02}Z-test-aaaa#m1", i / 60, i % 60);
          let embedding = (0..stitch_memory::center().dim)
            .map(|j| ((j * 73 + i * 19 + i * j) % 211) as i16 - 105)
            .map(|v| v as i8)
            .collect();
          (
            At::new("r", i as _, 1),
            Fact::Observe {
              place,
              embedding,
              demand: 0.0,
              own: true,
              supersedes: false,
            },
          )
        })
        .collect();
      memory.state.lock().unwrap().folding.add(facts);
      for q in ["garden", "spring lemon", "spring lemon"] {
        let start = Instant::now();
        let hits = memory.search(&state, q, &|_| true, 40, true).await;
        eprintln!("full {q}: {:?}", start.elapsed());
        assert_eq!(hits.len(), 40);
      }
      assert_eq!(memory.search_cues.lock().await.len(), 2);
    }
  }

  /// Catching up embeds an image only with room for it where the OS caps
  /// the app's memory (an iPhone crashed embedding one), always elsewhere.
  #[test]
  fn catching_up_embeds_images_only_with_room() {
    assert!(heal_may_embed_image(None));
    assert!(heal_may_embed_image(Some(3 << 30)));
    assert!(heal_may_embed_image(Some(HEAL_IMAGE_HEADROOM)));
    assert!(!heal_may_embed_image(Some(HEAL_IMAGE_HEADROOM - 1)));
    assert!(!heal_may_embed_image(Some(200 << 20)));
    if !cfg!(target_os = "ios") {
      assert_eq!(stitch_memory::available_memory(), None);
    }
  }

  /// A deleted thread is forgotten: the records only of it go with it,
  /// and what was observed of its messages elsewhere leaves the graph.
  #[test]
  fn a_deleted_thread_is_forgotten() {
    let (t1, t2) = ("2026-10-22T100000Z-mac-aaaa", "2026-10-22T100000Z-mac-bbbb");
    let place = |t: &str, m: &str| format!("home:{t}#{m}");
    let observe = |p: String, e: usize| Fact::Observe {
      place: p,
      embedding: (0..stitch_memory::center().dim)
        .map(|i| if i == e { 100 } else { 0 })
        .collect(),
      demand: 0.0,
      own: true,
      supersedes: false,
    };
    let row = |f: &Fact| serde_json::to_value(to_toml(f)).unwrap();
    let doomed: BTreeSet<String> = [t1.to_owned()].into();
    // An exchange's record: its observations and its note's feedback.
    let mut credit = row(&Fact::Credit {
      shown: vec![1],
      used: vec![],
    });
    credit["note"] = place(t1, "m2").into();
    let only = json!({"facts": [row(&observe(place(t1, "m1"), 0)), credit]});
    assert!(only_of(&only, &doomed));
    let mixed =
      json!({"facts": [row(&observe(place(t1, "m1"), 0)), row(&observe(place(t2, "m1"), 1))]});
    assert!(!only_of(&mixed, &doomed));
    assert!(!only_of(&json!({"facts": [row(&Fact::Sleep)]}), &doomed));

    let dir = tempfile::tempdir().unwrap();
    let memory = Memory::new(dir.path(), &MemorySettings::default());
    {
      let mut s = memory.state.lock().unwrap();
      let facts = vec![
        (At::new("r1", 0, 1), observe(place(t1, "m1"), 0)),
        (At::new("r2", 0, 2), observe(place(t2, "m1"), 1)),
        (At::new("r2", 1, 2), observe(place(t1, "m3"), 2)),
      ];
      s.folding.add(facts);
    }
    let knows = |p: String| {
      memory
        .state
        .lock()
        .unwrap()
        .fold()
        .knows(stitch_memory::handle(&p))
    };
    assert!(knows(place(t1, "m1")) && knows(place(t1, "m3")) && knows(place(t2, "m1")));
    memory.forget(&[t1.parse().unwrap()].into(), &[]);
    assert!(!knows(place(t1, "m1")) && !knows(place(t1, "m3")));
    assert!(knows(place(t2, "m1")), "another thread's memory stays");
  }

  /// A thread is agent-to-agent while no message in it is the user's own:
  /// its spawner's goal, its own replies and reports do not count.
  #[test]
  fn threads_without_the_users_messages_are_agent_to_agent() {
    let msg = |role: Role, from: Option<&str>| {
      Event::Msg(Msg {
        id: "m1".into(),
        at: Timestamp::now(),
        role,
        from: from.map(str::to_owned),
        model: None,
        parts: vec![Part::Text { text: "hi".into() }],
        native: None,
      })
    };
    let spawned = vec![
      msg(Role::User, Some("thread 2026-10-29T121225Z-gamer-5u74")),
      msg(Role::Assistant, None),
      msg(Role::User, Some("schedule s")),
    ];
    assert!(agents_only(&spawned));
    let mut stepped_in = spawned.clone();
    stepped_in.push(msg(Role::User, None));
    assert!(!agents_only(&stepped_in), "the user wrote into it");
    assert!(!agents_only(&[msg(Role::User, Some("user@mbp"))]));
  }

  /// The user's own come first, then agent-to-agent ones, each in the
  /// order it was ranked in.
  #[test]
  fn agent_to_agent_results_rank_after_the_users() {
    let ranked = vec![("a1", true), ("u1", false), ("a2", true), ("u2", false)];
    let names = |v: Vec<(&'static str, bool)>| v.into_iter().map(|(n, _)| n).collect::<Vec<_>>();
    assert_eq!(
      names(user_first(ranked.clone(), |(_, agent)| *agent)),
      ["u1", "u2", "a1", "a2"]
    );
    assert_eq!(
      names(user_first(ranked, |_| false)),
      ["a1", "u1", "a2", "u2"],
      "nothing agent-to-agent: as ranked"
    );
  }

  #[test]
  fn gist_answers_parse() {
    let (t, d) = parse_gist("The rig mists every 15 minutes.\nDROP: 2, 5\n");
    assert_eq!(t, "The rig mists every 15 minutes.");
    assert_eq!(d, vec![2, 5]);
    let (t, d) = parse_gist("  Just a paragraph.  ");
    assert_eq!(t, "Just a paragraph.");
    assert!(d.is_empty());
    let (_, d) = parse_gist("x\nDROP: none");
    assert!(d.is_empty());
  }

  #[test]
  fn citations_and_words() {
    let h = 0x1234_5678_9abc_def0u64;
    let line = format!("I recall [id {}, 3d ago] but it is not relevant", hex(h));
    assert_eq!(cited(&line), vec![h]);
    assert!(cited("[id nothex]").is_empty());
    assert_eq!(cap_words("a b c d", 2, "…"), "a b…");
    assert_eq!(cap_words("a b", 2, "…"), "a b");
  }

  #[test]
  fn facts_round_trip_through_records() {
    let facts = vec![
      Fact::Observe {
        place: "home:t#m1".into(),
        embedding: vec![1, -2, 3],
        demand: 0.25,
        own: true,
        supersedes: true,
      },
      Fact::Credit {
        shown: vec![1, 2],
        used: vec![2],
      },
      Fact::Penalize { handles: vec![1] },
      Fact::Sleep,
      Fact::Gist {
        text: "g".into(),
        embedding: vec![4, 5, 6],
        kept: vec![7],
        dropped: vec![8],
      },
      Fact::Remember {
        thread: "t".into(),
        on: false,
        recall: false,
      },
      Fact::Remember {
        thread: "t".into(),
        on: false,
        recall: true,
      },
      Fact::Forget {
        handles: vec![0x1234, 0xabcd_ef01_2345_6789],
      },
    ];
    for f in facts {
      let json = serde_json::to_value(to_toml(&f)).unwrap();
      assert_eq!(parse(&json), Some(f));
    }
  }

  /// A node with a home workspace and a project, and one message of the
  /// user's in a thread of its own for each `(repository, centered
  /// distance from the cue, days ago, text)`; and the cue's embedding.
  fn remembering(
    d: &Path,
    said: &[(&str, f32, i64, &str)],
  ) -> (NodeState, Memory, Vec<u64>, Vec<f32>) {
    use stitch_net::{BlobPolicy, Peers, Policy};
    use stitch_store::{BlobStore, Index, Role as RepoRole};
    let center = &stitch_memory::center().doc_center;
    // Around the center, `distance` off the first axis toward the `k`-th.
    let vector = |distance: f32, k: usize| -> Vec<f32> {
      let cos = 1.0 - distance;
      let mut v = center.clone();
      v[0] += 0.5 * cos;
      v[k] += 0.5 * (1.0 - cos * cos).sqrt();
      v
    };
    let project = "p-0000000000000001";
    let mut index = Index::open(&d.join("index.sqlite")).unwrap();
    let mut roots = std::collections::BTreeMap::new();
    for (repo, role) in [("home", RepoRole::Home), (project, RepoRole::Project)] {
      let root = RecordRoot::init(&d.join(repo), repo.parse().unwrap(), role).unwrap();
      roots.insert(root.repo().clone(), root);
    }
    let node: stitch_records::NodeName = "test".parse().unwrap();
    let mut facts = Vec::new();
    let mut handles = Vec::new();
    for (i, (repo, distance, days, text)) in said.iter().enumerate() {
      let repo = if *repo == "home" { "home" } else { project };
      let root = &roots[&repo.parse().unwrap()];
      let at = Timestamp::now() - jiff::SignedDuration::from_hours(24 * days);
      let thread: RecordId = format!("2026-10-22T0000{i:02}Z-test-aaaa").parse().unwrap();
      let record = Draft::new(kinds::THREAD, Author::node(node.clone()))
        .unwrap()
        .into_record(thread.clone(), at);
      root.publish_record(&record).unwrap();
      let said = Event::Msg(Msg {
        id: "m1".into(),
        at,
        role: Role::User,
        from: None,
        model: None,
        parts: vec![Part::Text {
          text: (*text).into(),
        }],
        native: None,
      });
      root
        .append_step_from(&node, &thread, None, None, vec![said])
        .unwrap();
      let place = format!("{repo}:{thread}#m1");
      handles.push(stitch_memory::handle(&place));
      facts.push((
        At::new("r", i as u32, at.as_second()),
        Fact::Observe {
          place,
          embedding: stitch_memory::pack(&vector(*distance, i + 1)),
          demand: 0.0,
          own: true,
          supersedes: false,
        },
      ));
    }
    for root in roots.values() {
      index.refresh(root).unwrap();
    }
    let state = NodeState::new(
      node,
      roots,
      index,
      BlobStore::open(&d.join("blobs")).unwrap(),
      Peers::default(),
      None,
      Policy {
        blobs: BlobPolicy::Lazy,
      },
    );
    let memory = Memory::new(d, &MemorySettings::default());
    memory.state.lock().unwrap().folding.add(facts);
    (state, memory, handles, vector(0.0, 1))
  }

  /// What a new thread in `repo` is given unasked with the message `text`.
  fn volunteered(
    state: &NodeState,
    memory: &Memory,
    repo: &str,
    cue: &[f32],
    text: &str,
  ) -> BTreeSet<u64> {
    let root = state.root(&repo.parse().unwrap()).unwrap();
    let thread = RecordId::random(Timestamp::now(), &state.node);
    memory.with_session(&thread, |s| {
      s.cue = Some(Cue {
        raw: cue.to_vec(),
        novelty: 0.8,
        text: text.into(),
      });
    });
    memory
      .drain(state, &root, &thread, vec![], true)
      .map(|n| n.shown.iter().map(|s| s.handle).collect())
      .unwrap_or_default()
  }

  /// Unasked, a memory is given when it is near the message and shares its
  /// words, however old; one of another project only when it is nearer.
  #[test]
  fn unasked_memories_share_words_and_stay_near() {
    const PROJECT: &str = "p-0000000000000001";
    let ask = "How often should the wasabi on the terrace get water?";
    let about = |s: &str| format!("The wasabi on the terrace wants water {s}");
    let dir = tempfile::tempdir().unwrap();
    let said = [
      ("home", 0.55, 0, about("twice weekly")),
      ("home", 0.55, 200, about("daily during August")),
      ("home", 0.65, 0, about("never")),
      (
        "home",
        0.20,
        0,
        "Sushi restaurants grate fresh roots beside customers".to_owned(),
      ),
      ("project", 0.55, 0, about("through this pump controller")),
      ("project", 0.38, 0, about("from that reservoir sensor")),
    ];
    let said: Vec<_> = said
      .iter()
      .map(|(r, d, a, t)| (*r, *d, *a, t.as_str()))
      .collect();
    let (state, memory, h, cue) = remembering(dir.path(), &said);
    // Too far, no shared words, and another project's: not given.
    assert_eq!(
      volunteered(&state, &memory, "home", &cue, ask),
      [h[0], h[1], h[5]].into()
    );
    assert_eq!(
      volunteered(&state, &memory, PROJECT, &cue, ask),
      [h[4], h[5]].into()
    );
    // A message without a topic gets nothing, whatever is near.
    assert!(volunteered(&state, &memory, "home", &cue, "wasabi water?").is_empty());
  }

  /// A gist is of the projects its memories came from.
  #[test]
  fn a_gist_belongs_where_its_memories_do() {
    let dir = tempfile::tempdir().unwrap();
    let (state, memory, h, _) = remembering(
      dir.path(),
      &[("home", 0.1, 0, "one"), ("project", 0.1, 0, "two")],
    );
    let gist = |i: usize, text: &str| {
      let fact = Fact::Gist {
        text: text.into(),
        embedding: vec![i as i8 + 1; stitch_memory::center().dim],
        kept: vec![h[i]],
        dropped: vec![],
      };
      let mut s = memory.state.lock().unwrap();
      s.folding.add(vec![(At::new("s", i as u32, 0), fact)]);
      stitch_memory::handle(&format!("gist:{text}"))
    };
    let home = state.home().unwrap();
    assert!(!memory.elsewhere(&state, &home, gist(0, "of home")));
    assert!(memory.elsewhere(&state, &home, gist(1, "of the project")));
  }

  /// Inspect (`gists`, `show`, `recall`), `penalize`, and `forget` over a real
  /// store: forgetting a bad assistant reply drops it from episodic memory,
  /// `recall`'s keyword archive, paired answers on its question, and parked
  /// ambient buffers; forgetting a gist removes the gist and its kept members.
  #[tokio::test]
  async fn inspect_penalize_and_forget_work_end_to_end() {
    use std::collections::BTreeMap;

    use stitch_net::{BlobPolicy, Peers, Policy};
    use stitch_records::{Author, Draft, Event, Msg, Part, RecordId, Role, kinds};
    use stitch_store::{BlobStore, Index, RecordRoot, Role as RepoRole};

    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let home = RecordRoot::init(&d.join("home"), "home".parse().unwrap(), RepoRole::Home).unwrap();
    let mut index = Index::open(&d.join("index.sqlite")).unwrap();
    index.refresh(&home).unwrap();
    let mut roots = BTreeMap::new();
    roots.insert(home.repo().clone(), home.clone());
    let state = NodeState::new(
      "test".parse().unwrap(),
      roots,
      index,
      BlobStore::open(&d.join("blobs")).unwrap(),
      Peers::default(),
      None,
      Policy {
        blobs: BlobPolicy::Lazy,
      },
    );

    let thread: RecordId = "2026-12-01T100000Z-test-aaaa".parse().unwrap();
    let other: RecordId = "2026-12-01T110000Z-test-bbbb".parse().unwrap();
    let now = Timestamp::now();
    let events = vec![
      Event::Msg(Msg {
        id: "m1".into(),
        at: now,
        role: Role::User,
        from: None,
        model: None,
        parts: vec![Part::Text {
          text: "What port does the zirconium reactor listen on?".into(),
        }],
        native: None,
      }),
      Event::Msg(Msg {
        id: "m2".into(),
        at: now,
        role: Role::Assistant,
        from: None,
        model: Some("test/model".into()),
        parts: vec![Part::Text {
          text: "The zirconium reactor listens on port 99999 hallucinated.".into(),
        }],
        native: None,
      }),
      Event::Msg(Msg {
        id: "m3".into(),
        at: now,
        role: Role::User,
        from: None,
        model: None,
        parts: vec![Part::Text {
          text: "Actually the tungsten smelter runs on port 4242.".into(),
        }],
        native: None,
      }),
    ];
    let rec = Draft::new(kinds::THREAD, Author::node(state.node.clone()))
      .unwrap()
      .field("title", "Reactor ports")
      .unwrap()
      .into_record(thread.clone(), now);
    home.publish_record(&rec).unwrap();
    home
      .append_step_from(&state.node, &thread, None, None, events)
      .unwrap();
    state.index.lock().unwrap().refresh(&home).unwrap();

    let memory = Memory::new(d, &MemorySettings::default());
    let p1 = format!("home:{thread}#m1");
    let p2 = format!("home:{thread}#m2");
    let (h1, h2) = (stitch_memory::handle(&p1), stitch_memory::handle(&p2));
    let emb = |seed: usize| -> Vec<i8> {
      (0..stitch_memory::center().dim)
        .map(|i| if i == seed { 100 } else { 0 })
        .collect()
    };
    let gist_text = "Bad gist claiming zirconium reactor uses port 99999.";
    let gh = stitch_memory::handle(&format!("gist:{gist_text}"));
    memory
      .write(
        &state,
        &home,
        vec![
          Fact::Observe {
            place: p1.clone(),
            embedding: emb(1),
            demand: 0.0,
            own: true,
            supersedes: false,
          },
          Fact::Observe {
            place: p2.clone(),
            embedding: emb(2),
            demand: 0.0,
            own: true,
            supersedes: false,
          },
          Fact::Gist {
            text: gist_text.into(),
            embedding: emb(3),
            kept: vec![],
            dropped: vec![],
          },
        ],
      )
      .unwrap();

    // Park h2 in a session's ambient buffer to verify forget purges it.
    memory.with_session(&other, |s| s.buffer.push(h2));

    // gists lists the active gist.
    let gists = memory.list_gists(&state, false).join("\n");
    assert!(
      gists.contains(&hex(gh)) && gists.contains(gist_text),
      "{gists}"
    );

    // show works by hex handle, gist:<hex>, <thread>#<msg>, and unobserved msg.
    let shown_h1 = memory.show_memory(&state, &hex(h1)).unwrap().join("\n");
    assert!(
      shown_h1.contains("status:   live")
        && shown_h1.contains("zirconium reactor")
        && shown_h1.contains(&hex(h2)),
      "m1 pairs its answer m2 before forget:\n{shown_h1}"
    );
    let shown_gist = memory
      .show_memory(&state, &format!("gist:{}", hex(gh)))
      .unwrap()
      .join("\n");
    assert!(shown_gist.contains("kind:     gist") && shown_gist.contains(gist_text));
    let shown_unobserved = memory
      .show_memory(&state, &format!("{thread}#m3"))
      .unwrap()
      .join("\n");
    assert!(
      shown_unobserved.contains("status:   unobserved")
        && shown_unobserved.contains("tungsten smelter"),
      "{shown_unobserved}"
    );

    // inspect_recall finds m2 in the archive before forget.
    let before_recall = memory
      .inspect_recall(&state, "hallucinated zirconium 99999", None)
      .await
      .join("\n");
    assert!(
      before_recall.contains(&format!("{thread}#m2")),
      "{before_recall}"
    );

    // penalize halves m1's strength.
    let before_strength = memory
      .state
      .lock()
      .unwrap()
      .fold()
      .stats(h1)
      .unwrap()
      .strength;
    let pen = memory
      .penalize_memories(&state, &[format!("{thread}#m1")])
      .unwrap();
    let after_strength = memory
      .state
      .lock()
      .unwrap()
      .fold()
      .stats(h1)
      .unwrap()
      .strength;
    assert!(after_strength < before_strength, "{pen:?}");
    assert!(pen[0].contains("penalized"), "{pen:?}");

    // Unknown handle fails cleanly without writing.
    assert!(
      memory
        .forget_memories(&state, &["0000000000000000".into()])
        .is_err()
    );
    assert!(
      memory
        .forget_memories(&state, &[format!("{thread}#m999")])
        .is_err()
    );

    // Forget bad assistant reply m2 by <thread>#<msg> and the bad gist by hex.
    let res = memory
      .forget_memories(&state, &[format!("{thread}#m2"), hex(gh)])
      .unwrap();
    assert_eq!(res.len(), 2, "{res:?}");
    assert!(res[0].starts_with("forgot ") && res[1].starts_with("forgot "));

    // Second forget reports already forgotten.
    let again = memory.forget_memories(&state, &[hex(h2)]).unwrap();
    assert!(again[0].starts_with("already forgotten:"), "{again:?}");

    // Session buffer was purged of h2.
    assert!(memory.with_session(&other, |s| s.buffer.is_empty()));

    // Gist is gone from active gists, still visible with --all.
    assert_eq!(memory.list_gists(&state, false), vec!["no gists"]);
    let all_gists = memory.list_gists(&state, true).join("\n");
    assert!(all_gists.contains("[forgotten]") && all_gists.contains(&hex(gh)));

    // m1 no longer pairs the erased bad answer m2!
    let r1 = memory.resolve(&state, h1).expect("m1 stays live");
    assert!(r1.answer.is_none(), "erased answer must not pair onto m1");

    // recall_tool and inspect_recall no longer return m2 from the archive!
    let tool_out = memory
      .recall_tool(
        &state,
        &other,
        &json!({"query": "hallucinated 99999"}),
        None,
      )
      .await;
    assert!(
      !tool_out.output.contains("hallucinated"),
      "erased m2 must stay out of recall archive:\n{}",
      tool_out.output
    );
    let after_recall = memory
      .inspect_recall(&state, "hallucinated 99999", None)
      .await
      .join("\n");
    assert!(
      !after_recall.contains(&format!("{thread}#m2")),
      "erased m2 must stay out of inspect_recall:\n{after_recall}"
    );

    // Unobserved m3 can also be forgotten to keep it out of recall's archive.
    let m3_before = memory
      .recall_tool(&state, &other, &json!({"query": "tungsten smelter"}), None)
      .await;
    assert!(m3_before.output.contains("tungsten smelter"));
    memory
      .forget_memories(&state, &[format!("{thread}#m3")])
      .unwrap();
    let m3_after = memory
      .recall_tool(&state, &other, &json!({"query": "tungsten smelter"}), None)
      .await;
    assert!(
      !m3_after.output.contains("tungsten smelter"),
      "erased unobserved message must stay out of recall archive:\n{}",
      m3_after.output
    );
  }

  #[test]
  fn a_teammates_words_are_not_observed_as_the_users() {
    let m = Msg {
      id: "m1".into(),
      at: "2026-11-11T06:59:30Z".parse().unwrap(),
      role: Role::User,
      from: Some(format!("teammate:{}:bea", "07".repeat(32))),
      model: None,
      parts: vec![Part::Text {
        text: "the wave owns the restart timer from now on".into(),
      }],
      native: None,
    };
    assert!(!observable_message(&m));
    let user = Msg {
      from: Some("user@home".into()),
      ..m
    };
    assert!(observable_message(&user));
  }

  #[test]
  fn observable_message_filters_harness_plumbing() {
    let mk = |role: Role, from: Option<&str>, text: &str| Msg {
      id: "m1".into(),
      at: Timestamp::now(),
      role,
      from: from.map(str::to_owned),
      model: None,
      parts: vec![Part::Text { text: text.into() }],
      native: None,
    };
    assert!(observable_message(&mk(
      Role::User,
      Some("user@laptop"),
      "What is the BTicino 506 frame?"
    )));
    assert!(observable_message(&mk(
      Role::Assistant,
      None,
      "BTicino Living Now uses a 6-module frame."
    )));
    assert!(observable_message(&mk(
      Role::Assistant,
      Some("participant:claude:2026-12-10T100000Z-node-abcd"),
      "Room reply"
    )));
    assert!(!observable_message(&mk(
      Role::User,
      Some("stitch"),
      "[Report 2026-12-10T100000Z-node-abcd from node: done]"
    )));
    assert!(!observable_message(&mk(
      Role::User,
      Some("stitch"),
      "[Stitch: the wake-up this thread set fired]"
    )));
    assert!(!observable_message(&mk(
      Role::User,
      Some("schedule 2026-12-10T100000Z-node-abcd"),
      "Morning brief"
    )));
    assert!(!observable_message(&mk(
      Role::User,
      Some("loose-ends"),
      "Reminder"
    )));
    assert!(!observable_message(&mk(
      Role::User,
      None,
      "[Message from thread 2026-12-10T100000Z-node-abcd: hello]"
    )));
  }

  #[test]
  fn recalled_items_parse_and_summarize() {
    let block = "<recalled-memories>\nAssociative memory surfaced these past messages.\n\
      - [id 95ca6154484a64a7, 6d ago, claude-opus-5-5, in \"Vimar Linea shopping list\", seen 2x]: Here is the list.\n\
      - [id 7d8a6ce13ab6606a, 1d ago, user, in \"Sicily trip\"]: Flights are booked.\n\
      </recalled-memories>";
    let handles = vec!["95ca6154484a64a7".to_owned(), "7d8a6ce13ab6606a".to_owned()];
    let items = parse_recalled_items(block, &handles);
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].handle, "95ca6154484a64a7");
    assert!(items[0].meta.contains("Vimar Linea shopping list"));
    assert_eq!(items[0].text, "Here is the list.");
    let summary = recalled_summary(block, &handles);
    assert_eq!(
      summary,
      "[memories recalled (2): 95ca6154 \"Vimar Linea shopping list\", 7d8a6ce1 \"Sicily trip\"]\n"
    );
    assert_eq!(recalled_summary("", &[]), "[memories recalled]\n");
  }

  #[test]
  fn archive_indexes_photo_only_messages_and_resolves_archived_images_with_caption_and_answer() {
    use std::collections::BTreeMap;

    use stitch_net::{BlobPolicy, Peers, Policy};
    use stitch_records::{Attachment, Author, Draft, kinds};
    use stitch_store::{BlobStore, Index, RecordRoot, Role as RepoRole};

    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    let home = RecordRoot::init(&d.join("home"), "home".parse().unwrap(), RepoRole::Home).unwrap();
    let mut index = Index::open(&d.join("index.sqlite")).unwrap();
    index.refresh(&home).unwrap();
    let mut roots = BTreeMap::new();
    roots.insert(home.repo().clone(), home.clone());
    let state = NodeState::new(
      "test".parse().unwrap(),
      roots,
      index,
      BlobStore::open(&d.join("blobs")).unwrap(),
      Peers::default(),
      None,
      Policy {
        blobs: BlobPolicy::Lazy,
      },
    );

    let thread: RecordId = "2026-11-08T150219Z-test-abcd".parse().unwrap();
    let now = Timestamp::now();
    let fake_hash: stitch_records::BlobHash = format!("blake3:{}", "0".repeat(64)).parse().unwrap();
    let events = vec![
      Event::Msg(Msg {
        id: "m1".into(),
        at: now,
        role: Role::User,
        from: None,
        model: None,
        parts: vec![
          Part::Text {
            text: "How can I help this yellowing tree?".into(),
          },
          Part::Attachment {
            att: Attachment {
              hash: fake_hash,
              media_type: "image/jpeg".into(),
              name: Some("lemon.jpg".into()),
              bytes: 1234,
            },
          },
        ],
        native: None,
      }),
      Event::Msg(Msg {
        id: "m2".into(),
        at: now,
        role: Role::Assistant,
        from: None,
        model: Some("test/model".into()),
        parts: vec![Part::Text {
          text: "The leaves show iron chlorosis; protect it from frost and repot in spring.".into(),
        }],
        native: None,
      }),
      Event::Msg(Msg {
        id: "m3".into(),
        at: now,
        role: Role::User,
        from: None,
        model: None,
        parts: vec![Part::Attachment {
          att: Attachment {
            hash: fake_hash,
            media_type: "image/jpeg".into(),
            name: Some("terrace_pot.jpg".into()),
            bytes: 4321,
          },
        }],
        native: None,
      }),
    ];
    let rec = Draft::new(kinds::THREAD, Author::node(state.node.clone()))
      .unwrap()
      .field("title", "Yellowing citrus tree")
      .unwrap()
      .into_record(thread.clone(), now);
    home.publish_record(&rec).unwrap();
    home
      .append_step_from(&state.node, &thread, None, None, events)
      .unwrap();
    state.index.lock().unwrap().refresh(&home).unwrap();

    // Archive indexes the photo-only m3 message without skewing BM25 word search.
    let memory = Memory::new(d, &MemorySettings::default());
    {
      let mut archive = memory.archive.lock().unwrap();
      archive.refresh(&state);
      let d3 = archive
        .doc(&thread, "m3")
        .expect("photo-only message m3 must be indexed in Archive");
      assert!(d3.text.is_empty());
      assert_eq!(d3.len, 0);
      assert_eq!(d3.images, vec![(0, Some("terrace_pot.jpg".into()))]);
      // BM25 word search skips empty-text photo-only messages cleanly.
      let hits = archive.scored(&state, "chlorosis", &|_| true, 10);
      assert_eq!(hits.len(), 1);
      assert_eq!(hits[0].1.msg, "m2");
    }

    // Observe both images and decay them out of working memory via sleep.
    let p1 = format!("home:{thread}#m1:a1");
    let p3 = format!("home:{thread}#m3:a0");
    let (h1, h3) = (stitch_memory::handle(&p1), stitch_memory::handle(&p3));
    let emb = |seed: usize| -> Vec<i8> {
      (0..stitch_memory::center().dim)
        .map(|i| if i == seed { 100 } else { 0 })
        .collect()
    };
    memory
      .write(
        &state,
        &home,
        vec![
          Fact::Observe {
            place: p1.clone(),
            embedding: emb(11),
            demand: 0.0,
            own: true,
            supersedes: false,
          },
          Fact::Observe {
            place: p3.clone(),
            embedding: emb(12),
            demand: 0.0,
            own: true,
            supersedes: false,
          },
        ],
      )
      .unwrap();

    // Captioned image resolves with both caption and paired assistant answer.
    let r1 = memory
      .resolve_archived_image(&state, h1)
      .expect("captioned image resolves");
    assert!(
      r1.text.contains("[an image `lemon.jpg`]") && r1.text.contains("yellowing tree"),
      "unexpected image text: {}",
      r1.text
    );
    let (_, _, ans_text) = r1
      .answer
      .as_ref()
      .expect("user photo message should pair its assistant reply");
    assert!(ans_text.contains("iron chlorosis"));

    // Photo-only image resolves cleanly to `[an image ...]`.
    let r3 = memory
      .resolve_archived_image(&state, h3)
      .expect("photo-only image resolves");
    assert_eq!(r3.text, "[an image `terrace_pot.jpg`]");

    // Explicitly forgetting h3 hides it from resolve_archived_image.
    memory.forget_memories(&state, &[hex(h3)]).unwrap();
    assert!(memory.resolve_archived_image(&state, h3).is_none());

    // Forgetting parent message m1 (without :a1) also forgets its image m1:a1
    // so neither its caption nor its photo can resurface.
    let m1_res = memory
      .forget_memories(&state, &[format!("{thread}#m1")])
      .unwrap();
    assert!(
      m1_res[0].contains("+1 images"),
      "forgetting parent message should report cascaded image: {m1_res:?}"
    );
    assert!(memory.resolve_archived_image(&state, h1).is_none());

    // Skip-marked messages never resolve (even if an older image fact existed)
    // and are flagged skip_marked in Archive while remaining keyword-searchable.
    let skip_thread: RecordId = "2026-11-09T100000Z-test-abcd".parse().unwrap();
    let skip_events = vec![Event::Msg(Msg {
      id: "m1".into(),
      at: now,
      role: Role::Assistant,
      from: None,
      model: Some("test/model".into()),
      parts: vec![
        Part::Text {
          text: format!("Dismissed reply with photo.{}", stitch_memory::DISMISS),
        },
        Part::Attachment {
          att: Attachment {
            hash: fake_hash,
            media_type: "image/jpeg".into(),
            name: Some("dismissed.jpg".into()),
            bytes: 111,
          },
        },
      ],
      native: None,
    })];
    let skip_rec = Draft::new(kinds::THREAD, Author::node(state.node.clone()))
      .unwrap()
      .field("title", "Skip marked thread")
      .unwrap()
      .into_record(skip_thread.clone(), now);
    home.publish_record(&skip_rec).unwrap();
    home
      .append_step_from(&state.node, &skip_thread, None, None, skip_events)
      .unwrap();
    state.index.lock().unwrap().refresh(&home).unwrap();
    let p_skip = format!("home:{skip_thread}#m1:a1");
    let h_skip = stitch_memory::handle(&p_skip);
    memory
      .write(
        &state,
        &home,
        vec![Fact::Observe {
          place: p_skip,
          embedding: emb(13),
          demand: 0.0,
          own: true,
          supersedes: false,
        }],
      )
      .unwrap();
    assert!(
      memory.resolve_archived_image(&state, h_skip).is_none(),
      "skip-marked message image must not resolve"
    );
    {
      let mut archive = memory.archive.lock().unwrap();
      archive.refresh(&state);
      let d = archive.doc(&skip_thread, "m1").expect("indexed for words");
      assert!(d.skip_marked);
      assert!(!d.text.contains(stitch_memory::DISMISS));
    }

    // canonical_dest collapses text and attachment variants onto the same destination.
    assert_eq!(
      canonical_dest(&format!("home:{thread}#m1")),
      canonical_dest(&format!("home:{thread}#m1:a1"))
    );
    assert_eq!(
      canonical_dest("gist:0123456789abcdef"),
      "gist:0123456789abcdef"
    );
  }

  #[test]
  fn release_caches_clears_archive_and_incremental_refresh_handles_only_of() {
    use stitch_net::{BlobPolicy, Peers, Policy};
    use stitch_store::{BlobStore, Index};

    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let home = RecordRoot::init(
      &d.join("home"),
      "home".parse().unwrap(),
      stitch_store::Role::Home,
    )
    .unwrap();
    let index = Index::open(&d.join("index.sqlite")).unwrap();
    let mut roots = std::collections::BTreeMap::new();
    roots.insert(home.repo().clone(), home.clone());
    let state = NodeState::new(
      "test".parse().unwrap(),
      roots,
      index,
      BlobStore::open(&d.join("blobs")).unwrap(),
      Peers::default(),
      None,
      Policy {
        blobs: BlobPolicy::Lazy,
      },
    );
    let emb = |seed: usize| -> Vec<i8> {
      (0..stitch_memory::center().dim)
        .map(|i| if i == seed { 100 } else { 0 })
        .collect()
    };
    let memory = Memory::new(d, &MemorySettings::default());
    let now = Timestamp::now();
    let t1 = RecordId::random(now, &state.node);
    let t2 = RecordId::random(now, &state.node);
    for (t, title, body) in [(&t1, "First", "hello world"), (&t2, "Second", "other text")] {
      let rec = Draft::new(kinds::THREAD, Author::node(state.node.clone()))
        .unwrap()
        .field("title", title)
        .unwrap()
        .into_record(t.clone(), now);
      home.publish_record(&rec).unwrap();
      home
        .append_step_from(
          &state.node,
          t,
          None,
          None,
          vec![Event::Msg(Msg {
            id: "m1".into(),
            at: now,
            role: Role::User,
            from: None,
            model: None,
            parts: vec![Part::Text { text: body.into() }],
            native: None,
          })],
        )
        .unwrap();
    }
    state.index.lock().unwrap().refresh(&home).unwrap();

    // Populate archive & sample caches, then verify release_caches clears them.
    {
      let mut archive = memory.archive.lock().unwrap();
      archive.refresh(&state);
      assert_eq!(archive.threads.len(), 2);
    }
    memory.sample.lock().unwrap().insert("k".into(), None);
    memory.release_caches();
    assert!(memory.archive.lock().unwrap().threads.is_empty());
    assert!(memory.sample.lock().unwrap().is_empty());

    // Write observations for t1 and t2, verify incremental refresh + records_only_of.
    memory
      .write(
        &state,
        &home,
        vec![Fact::Observe {
          place: format!("home:{t1}#m1"),
          embedding: emb(1),
          demand: 0.0,
          own: true,
          supersedes: false,
        }],
      )
      .unwrap();
    memory
      .write(
        &state,
        &home,
        vec![Fact::Observe {
          place: format!("home:{t2}#m1"),
          embedding: emb(2),
          demand: 0.0,
          own: true,
          supersedes: false,
        }],
      )
      .unwrap();
    // Second refresh with nothing new is a fast no-op.
    assert!(memory.refresh(&state).is_empty());
    let only_t1 = memory.records_only_of(&state, &BTreeSet::from([t1.clone()]));
    assert_eq!(only_t1.len(), 1);
    let only_none = memory.records_only_of(&state, &BTreeSet::new());
    assert!(only_none.is_empty());
  }
}
