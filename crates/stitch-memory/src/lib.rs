//! Stitch's memory (design §2.9): engram over EmbeddingGemma 2, with the
//! policy edge talk settled on in the field.
//!
//! **One user, one graph, folded from facts.** Facts are what nodes sync:
//! an observation (a message's place, its int8 embedding and the flags its
//! writer decided), a credit (what was shown, what helped), a dismissal, a
//! sleep, a gist, a thread leaving or rejoining memory. Every node folds the
//! same facts in the same order (by record ID, then position) and arrives
//! at the same graph and the same log; a fact that arrives late, older than
//! what was folded, folds again from the newest checkpoint before it
//! (`Folding`), bit for bit what a fold from the start makes. Nothing
//! mutable syncs. Queries run on a copy of the
//! graph, so asking never changes what every node agrees on.
//!
//! **The log** is edge talk's `engram_log` folded in memory: each observed
//! handle's place, decision, novelty and target; supersession (a newer
//! near-duplicate carrying numbers is the current version of a mutable
//! fact); forgetting; how often each memory was shown, for the sleep audit.
//!
//! **Two arms.** The graph (engram) proposes by association; the cortex
//! (cosine over the stored embeddings) proposes by similarity and verifies.
//! A memory reaches the model only when it is close enough to the cue, so
//! an off-topic store honestly returns nothing.

mod encoder;
mod folding;
mod persist;
#[doc(hidden)]
pub mod synth;
mod words;

use std::collections::{BTreeMap, BTreeSet, HashMap};

use engram::{Decision, Engram, IdentityStore};
use serde::Deserialize;

pub use encoder::{Encoder, ModelFiles};
pub use engram::heuristic_demand;
pub use folding::Folding;
pub use stitch_llama::available_memory;
pub use words::*;

/// The embedding engine and model, as fingerprinted in the center artifact.
pub const ENGINE: &str = "llama.cpp-b11559";
pub const MODEL: &str = "embeddinggemma-2-Q8_0";
/// EmbeddingGemma's prefixes: stored content, and recall cues.
pub const DOC_PREFIX: &str = "title: none | text: ";
pub const QUERY_PREFIX: &str = "task: search result | query: ";

// Tuning. edge talk calibrated every band below on its field data with
// EmbeddingGemma-300m; `examples/transfer.rs` re-embedded 7,324 of those
// messages with EmbeddingGemma 2 and moved each band to the same quantile
// of the new distribution (design §2.9 has the numbers).

/// Active bits per 2048-bit code (fly-hash k).
pub const K: usize = 128;
/// Strengthen (the payload is not kept) above this jaccard. Field: true
/// near-duplicates sit well above, topical cousins below; a false
/// Strengthen loses a memory for good, a false Link adds one, so it is set
/// high (edge talk 0.30 → 0.267).
pub const DUP_JACCARD: f32 = 0.267;
/// Link (same topic) above this (0.05 → 0.045).
pub const LINK_JACCARD: f32 = 0.045;
/// A recall needs an episode this close to anchor it (0.07 → 0.058).
pub const RECALL_ANCHOR: f32 = 0.058;
pub const RECALL_FLOOR: f32 = 0.045;
/// Passive surfacing threshold (0.18 → 0.164).
pub const SURFACE_THRESHOLD: f32 = 0.164;
/// Associative memories a deliberate recall asks the graph for.
pub const RECALL_TOP: usize = 4;
/// Cortex memories fused into a deliberate recall.
pub const FUSION_TOP: usize = 3;
/// Cosine distances (1 − cosine), query cue → stored content: fusion's
/// ceiling (0.60 → 0.327) and the relevance floor a deliberate recall's
/// memory, or one it is linked to, must reach (0.65 → 0.340).
pub const FUSION_MAX_DISTANCE: f32 = 0.327;
pub const DELIBERATE_FLOOR_DISTANCE: f32 = 0.340;
/// Centered cosine distances (`query - query_center` vs `doc - doc_center`)
/// for deliberate recall and user search: raw cosine in EmbeddingGemma 2's
/// anisotropic cone puts short reactive chaff ("Send pls") at raw cos ≈ 0.71
/// against unrelated queries; centering separates genuine matches from cone
/// mean noise.
pub const DELIBERATE_CENTERED_DISTANCE: f32 = 0.56;
pub const SEARCH_CENTERED_DISTANCE: f32 = 0.60;
/// Cross-modal (`query` text → `image`) distance thresholds (EmbeddingGemma 2
/// with its vision projector): image embeddings sit in a slightly shifted cone
/// from text documents, so true photo matches score ~0.66–0.75 raw cosine and
/// ~0.31–0.53 centered cosine (vs ≤ 0.64 raw and ≤ 0.27 centered on unrelated
/// queries). Pairing both gates keeps visual search precise without losing real
/// photos.
pub const IMAGE_SEARCH_RAW_DISTANCE: f32 = 0.34;
pub const IMAGE_CENTERED_DISTANCE: f32 = 0.70;
/// Cosine distances, stored message → stored content, for unasked recall,
/// adapted to the cue's novelty: an established topic is strict
/// (0.55 → 0.310), the middle is fusion's (0.60 → 0.322), new territory
/// allows one labeled distant association (0.70 → 0.374).
pub const AMBIENT_STRICT_DISTANCE: f32 = 0.310;
pub const AMBIENT_MIDDLE_DISTANCE: f32 = 0.322;
pub const AMBIENT_WANDER_DISTANCE: f32 = 0.374;
/// And the same pair centered (`center().doc_center` off both), which the
/// raw ceilings above do not see: raw, any two short chatty messages sit
/// 0.20–0.30 apart, inside every ceiling. Distance alone does not tell a
/// memory that helps from one that only sounds alike, so it is loose, and
/// a memory must share words with the message too (`AMBIENT_SHARED_WORDS`;
/// design §2.9 has the replay both come from).
pub const AMBIENT_CENTERED_DISTANCE: f32 = 0.60;
/// The same for a memory of another project than the message's: its words
/// overlap by trade (threads, builds, nodes), not by topic.
pub const AMBIENT_ELSEWHERE_DISTANCE: f32 = 0.42;
/// The words an unasked memory must share with the message, at least: the
/// BM25 score `CueWords` gives it.
pub const AMBIENT_SHARED_WORDS: f32 = 8.0;
/// Memories `CueWords` reads to tell rare words from common ones: the
/// scores barely move with the number (design §2.9), what is read does.
pub const WORD_SAMPLE: usize = 256;
/// Cue novelty at or below this: a dup-band match exists (established); at
/// or above the other: nothing even link-band close (new territory).
pub const ESTABLISHED_NOVELTY: f32 = 1.0 - DUP_JACCARD;
pub const NOVEL_NOVELTY: f32 = 1.0 - LINK_JACCARD;
/// Memories read for one unasked note, at most, closest first.
pub const AMBIENT_READS: usize = 64;
/// Memories in one unasked note, at most; handles parked between turns.
pub const AMBIENT_BUDGET: usize = 4;
pub const AMBIENT_BUFFER: usize = 8;
/// Words quoted from a memory in an unasked note; of a paired answer.
pub const QUOTE_WORDS: usize = 120;
pub const ANSWER_WORDS: usize = 80;
/// A same-thread Strengthen is a real duplicate only above this token
/// overlap (a mutable fact ≈ 1.0, a sibling reply ≈ 0.0–0.3).
pub const SAME_THREAD_DUP_OVERLAP: f32 = 0.5;
/// Strength kept by a dismissed or freeloading memory.
pub const PENALIZE_FACTOR: f32 = 0.5;
/// Sleep decay per cycle: raw episodes (0.95 → ~24 sleeps / ~20 days from
/// strength 1.0 before pruning at 0.30) and used/consolidated episodes
/// (0.985 → ~105 days for a gist born at 2.0).
pub const STRENGTH_DECAY: f32 = 0.95;
pub const USED_STRENGTH_DECAY: f32 = 0.985;
/// Initial minimum strength for a REM-consolidated gist.
pub const GIST_INIT_STRENGTH: f32 = 2.0;
/// Minimum seconds between effective sleeps in the fold: concurrent sleeps
/// written by unsynced peers within this window are deduplicated so multi-node
/// fleets do not double-decay.
pub const SLEEP_MIN_INTERVAL_SECS: i64 = 20 * 3600;
/// Sleep audit: shown this often and never helped; or, having helped once,
/// shown this often in the last fourteen days.
pub const PENALIZE_INJECTIONS: usize = 3;
pub const PENALIZE_USED_INJECTIONS: usize = 8;
const PENALIZE_WINDOW_SECS: i64 = 14 * 86_400;
/// Gists: a cluster this large, quiet this long, condensed from at most
/// this many of its strongest memories.
pub const GIST_MIN_MEMBERS: usize = 5;
pub const GIST_QUIET_DAYS: i64 = 7;
pub const GIST_MAX_FRAGMENTS: usize = 12;

/// The frozen centering vectors for this model (engram-fit's artifact).
#[derive(Debug, Deserialize)]
pub struct Center {
  pub doc_center: Vec<f32>,
  pub query_center: Vec<f32>,
  pub tag_u64: u64,
  pub dim: usize,
}

/// The center artifact Stitch runs with.
pub fn center() -> &'static Center {
  static C: std::sync::OnceLock<Center> = std::sync::OnceLock::new();
  C.get_or_init(|| {
    serde_json::from_str(include_str!("../assets/embeddinggemma-2.center.json"))
      .expect("the bundled center artifact parses")
  })
}

/// An embedding as stored: int8, unit scale (768 bytes for EmbeddingGemma).
pub fn pack(v: &[f32]) -> Vec<i8> {
  v.iter()
    .map(|x| (x.clamp(-1.0, 1.0) * 127.0).round() as i8)
    .collect()
}

pub fn unpack(v: &[i8]) -> Vec<f32> {
  v.iter().map(|&x| f32::from(x) / 127.0).collect()
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// An embedding as record text: its int8 bytes in base64.
pub fn to_base64(v: &[i8]) -> String {
  let bytes: Vec<u8> = v.iter().map(|&x| x as u8).collect();
  let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
  for chunk in bytes.chunks(3) {
    let n = chunk
      .iter()
      .enumerate()
      .fold(0u32, |n, (i, &b)| n | (u32::from(b) << (16 - 8 * i)));
    for i in 0..4 {
      if i <= chunk.len() {
        out.push(B64[((n >> (18 - 6 * i)) & 63) as usize] as char);
      } else {
        out.push('=');
      }
    }
  }
  out
}

/// The embedding back from record text.
pub fn from_base64(s: &str) -> Option<Vec<i8>> {
  let mut bits = 0u32;
  let mut n = 0;
  let mut out = Vec::with_capacity(s.len() / 4 * 3);
  for c in s.bytes().filter(|&c| c != b'=') {
    let v = B64.iter().position(|&x| x == c)? as u32;
    bits = (bits << 6) | v;
    n += 6;
    if n >= 8 {
      n -= 8;
      out.push((bits >> n) as u8 as i8);
    }
  }
  Some(out)
}

/// A message's stable handle on every node: a hash of where it is
/// (`repo:thread#msg`, `:aN` for its Nth part when that is an image).
pub fn handle(place: &str) -> u64 {
  // FNV-1a, as engram's own tags: tiny, fixed, the same everywhere.
  place.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
    (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
  })
}

/// The thread a place is in (its ID, whichever repository holds it now);
/// `None` for a gist.
pub fn thread_of(place: &str) -> Option<&str> {
  let (head, _) = place.split_once('#')?;
  Some(head.rsplit_once(':').map_or(head, |(_, t)| t))
}

/// The message part of a place (`m12`, or `m12:a0` for an image);
/// `None` for a gist.
pub fn msg_of(place: &str) -> Option<&str> {
  place.split_once('#').map(|(_, m)| m)
}

/// Whether `place` names an image attachment (`...#m12:a0`).
pub fn is_image_place(place: &str) -> bool {
  msg_of(place).is_some_and(|m| m.contains(':'))
}

/// A gist's place, by its handle.
pub fn gist_place(h: u64) -> String {
  format!("gist:{h:016x}")
}

/// Something memory is told: what every node folds.
#[derive(Clone, Debug, PartialEq)]
pub enum Fact {
  /// A message (or an image in one) was seen.
  Observe {
    place: String,
    embedding: Vec<i8>,
    /// How much the moment wanted memory (arms knowledge gaps).
    demand: f32,
    /// A Strengthen into a sibling in the same thread is wrong: keep this
    /// one as its own memory (the writer checked the words).
    own: bool,
    /// A Strengthen of this is a newer version of the memory it
    /// strengthens (it carries numbers): recalling that one shows this.
    supersedes: bool,
  },
  /// Memories shown in an exchange, and those its answer used.
  Credit { shown: Vec<u64>, used: Vec<u64> },
  /// Shown memories the answer dismissed.
  Penalize { handles: Vec<u64> },
  /// Consolidation: the audit's knocks, then decay and prune.
  Sleep,
  /// A quiet cluster condensed: the gist and its embedding, the members
  /// it replaces and the ones dropped as chaff.
  Gist {
    text: String,
    embedding: Vec<i8>,
    kept: Vec<u64>,
    dropped: Vec<u64>,
  },
  /// A thread (by ID) leaves memory, or comes back. Out of memory
  /// (`on` false), `recall` keeps its own searches of memory: nothing of
  /// it is remembered, but it may recall what others left (a spawned
  /// thread's default). In memory, it recalls anyway.
  Remember {
    thread: String,
    on: bool,
    recall: bool,
  },
  /// Memories forgotten by the user (messages, images, or gists): dropped
  /// from the graph, the cortex, and recall's archive, and never observed
  /// or recalled again.
  Forget { handles: Vec<u64> },
}

/// Where a fact is in the total order (its record, then its position),
/// and when it was written (the record's time, in seconds).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct At {
  pub record: String,
  pub pos: u32,
  pub secs: i64,
}

impl At {
  pub fn new(record: impl Into<String>, pos: u32, secs: i64) -> At {
    At {
      record: record.into(),
      pos,
      secs,
    }
  }

  fn key(&self) -> (&str, u32) {
    (&self.record, self.pos)
  }
}

/// What the gate did with an observation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Kind {
  New,
  Link,
  Strengthen,
  Skip,
  Gist,
}

impl Kind {
  pub fn as_str(self) -> &'static str {
    match self {
      Kind::New => "new",
      Kind::Link => "link",
      Kind::Strengthen => "strengthen",
      Kind::Skip => "skip",
      Kind::Gist => "gist",
    }
  }
}

/// One handle in the log.
#[derive(Clone, Debug)]
pub struct Entry {
  pub place: String,
  pub kind: Kind,
  pub novelty: f32,
  /// The episode linked to or strengthened.
  pub target: Option<u64>,
  /// A newer version that recall shows instead.
  pub resolved: Option<u64>,
  pub forgotten: bool,
  /// When it was observed.
  pub secs: i64,
}

/// What folding an observation did.
#[derive(Clone, Debug, PartialEq)]
pub struct Applied {
  pub handle: u64,
  pub kind: Kind,
  pub novelty: f32,
  pub target: Option<u64>,
  /// What the passive channel surfaced: memories this one reminded of.
  pub surfaced: Vec<u64>,
  pub gap: bool,
}

/// A recalled memory.
#[derive(Clone, Debug, PartialEq)]
pub struct Hit {
  pub handle: u64,
  /// Cosine to the cue.
  pub cosine: f32,
  /// Proposed by association (the graph), not only by similarity.
  pub associative: bool,
}

/// A gist's summary row, for inspection (`Fold::gists`).
#[derive(Clone, Debug)]
pub struct GistInfo<'a> {
  pub handle: u64,
  pub secs: i64,
  pub text: &'a str,
  pub stats: Option<Stats>,
  pub forgotten: bool,
  pub members: usize,
}

/// An episode's state, for a note's diagnostics.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Stats {
  pub strength: f32,
  pub count: u32,
  pub used: bool,
}

type Mem = Engram<IdentityStore<u64>>;

fn new_mem() -> Mem {
  let mut mem = Engram::new(IdentityStore::new());
  configure(&mut mem);
  mem
}

/// Stitch's tuning on an engram (a restored snapshot carries only its
/// learned thresholds).
fn configure(mem: &mut Mem) {
  mem.params.k = K;
  mem.params.recall_anchor = RECALL_ANCHOR;
  mem.params.recall_floor = RECALL_FLOOR;
  mem.params.surface_threshold = SURFACE_THRESHOLD;
  mem.params.strength_decay = STRENGTH_DECAY;
  mem.params.used_strength_decay = USED_STRENGTH_DECAY;
  mem.gate.dup_jaccard = DUP_JACCARD;
  mem.gate.link_jaccard = LINK_JACCARD;
}

/// What a checkpoint of the fold depends on besides the facts: this
/// tuning, the encoder, and the fold's own format. A checkpoint written
/// under another is discarded.
pub fn tuning_tag() -> u64 {
  let t = format!(
    "fold-5|{K}|{DUP_JACCARD}|{LINK_JACCARD}|{RECALL_ANCHOR}|{RECALL_FLOOR}|{SURFACE_THRESHOLD}|\
     {SAME_THREAD_DUP_OVERLAP}|{PENALIZE_FACTOR}|{PENALIZE_INJECTIONS}|{PENALIZE_USED_INJECTIONS}|\
     {PENALIZE_WINDOW_SECS}|{STRENGTH_DECAY}|{USED_STRENGTH_DECAY}|{GIST_INIT_STRENGTH}|\
     {SLEEP_MIN_INTERVAL_SECS}|{:016x}|{}",
    center().tag_u64,
    center().dim,
  );
  persist::digest(t.as_bytes())
}

fn centered(raw: &[f32], c: &[f32]) -> Vec<f32> {
  let mut v = raw.to_vec();
  engram::center_in_place(&mut v, c);
  v
}

/// How an observation's decision reads, with its target payload.
fn decision_of(mem: &Mem, d: Decision) -> (Kind, Option<u64>) {
  let payload = |e| mem.graph().get(e).map(|ep| ep.payload);
  match d {
    Decision::WriteNew => (Kind::New, None),
    Decision::Link(e) => (Kind::Link, payload(e)),
    Decision::Strengthen(e) => (Kind::Strengthen, payload(e)),
    Decision::Skip => (Kind::Skip, None),
  }
}

/// One observation through the graph (`own`: keep it as its own memory
/// when the gate strengthens).
fn observe_in(mem: &mut Mem, raw: &[f32], h: u64, demand: f32, own: bool) -> Applied {
  let doc = centered(raw, &center().doc_center);
  let obs = mem.observe(&doc, h, demand);
  let (mut kind, target) = decision_of(mem, obs.decision);
  if kind == Kind::Strengthen && own {
    mem.upsert_episode(&doc, h, 1.0, 1, false);
    kind = Kind::Link;
  }
  Applied {
    handle: h,
    kind,
    novelty: obs.novelty,
    target,
    surfaced: obs
      .surfaced
      .into_iter()
      .map(|s| s.payload)
      .filter(|&p| p != h)
      .collect(),
    gap: obs.knowledge_gap,
  }
}

fn cosine_i8(a: &[f32], b: &[i8]) -> f32 {
  let (mut d, mut na, mut nb) = (0.0f32, 0.0f32, 0.0f32);
  for (x, &y) in a.iter().zip(b) {
    let y = f32::from(y) / 127.0;
    d += x * y;
    na += x * x;
    nb += y * y;
  }
  d / (na * nb).sqrt().max(1e-9)
}

/// The note ceiling for a cue's novelty: the distance a memory must be
/// within, and whether this is new territory (one labeled leap at most).
pub fn ambient_ceiling(novelty: f32) -> (f32, bool) {
  if novelty <= ESTABLISHED_NOVELTY {
    (AMBIENT_STRICT_DISTANCE, false)
  } else if novelty >= NOVEL_NOVELTY {
    (AMBIENT_WANDER_DISTANCE, true)
  } else {
    (AMBIENT_MIDDLE_DISTANCE, false)
  }
}

/// The folded memory.
///
/// **What costs follow** (design §2.9, "the live set"): the cortex holds
/// only remembered memories. A memory forgotten (by a sleep, a gist's
/// DROP) leaves it, and with it what merged into it: the Strengthens into
/// its episode, a gist's kept members, so the cortex follows the living
/// episodes, not all history. A memory of a thread out of memory waits
/// aside (`parked`), never scanned for proposals, until the thread comes
/// back. The log keeps every handle (a place observed again counts once).
#[derive(Clone)]
pub struct Fold {
  mem: Mem,
  /// Stored int8 embeddings of remembered memories eligible somewhere (not
  /// forgotten, their current place in a thread in memory): the cortex.
  vectors: HashMap<u64, Vec<i8>>,
  /// The embeddings of remembered memories whose current place is in a
  /// thread out of memory.
  parked: HashMap<u64, Vec<i8>>,
  /// Permanent visual-search index: every observed image attachment's int8
  /// embedding, retained across sleep decay (just as text stays searchable in
  /// the keyword archive) and dropped only on explicit `Fact::Forget`.
  image_vectors: HashMap<u64, Vec<i8>>,
  /// What merged into a memory, forgotten with it: the Strengthens into
  /// its episode, a gist's kept members.
  merged: HashMap<u64, Vec<u64>>,
  /// Remembered memories by the thread their current place is in.
  by_thread: HashMap<String, BTreeSet<u64>>,
  log: HashMap<u64, Entry>,
  /// When each memory was shown (seconds), for the sleep audit.
  shown: HashMap<u64, Vec<i64>>,
  /// Threads out of memory.
  off: BTreeSet<String>,
  /// Threads whose memory was ever switched (on or off), by anyone.
  switched: BTreeSet<String>,
  /// Threads out of memory that still recall (`Remember`'s `recall`).
  recalling: BTreeSet<String>,
  /// Gists' text by handle.
  gists: HashMap<u64, String>,
  /// Handles explicitly forgotten by the user (`Fact::Forget`): excluded
  /// from episodic memory, never re-observed, and excluded from recall's
  /// keyword archive and paired answers.
  erased: BTreeSet<u64>,
  /// Handles genuinely credited by `Fact::Credit { used }`: distinguishes
  /// real recall utility (`helped`) from gists that start `used = true` in
  /// engram solely to select the slower consolidated decay curve.
  credited: BTreeSet<u64>,
  /// Timestamp (seconds) of the last effective sleep, to deduplicate
  /// concurrent sleeps from unsynced nodes within `SLEEP_MIN_INTERVAL_SECS`.
  last_sleep_secs: Option<i64>,
  last: Option<(String, u32)>,
  folded: usize,
}

impl Default for Fold {
  fn default() -> Fold {
    Fold::new()
  }
}

impl Fold {
  pub fn new() -> Fold {
    Fold {
      mem: new_mem(),
      vectors: HashMap::new(),
      parked: HashMap::new(),
      image_vectors: HashMap::new(),
      merged: HashMap::new(),
      by_thread: HashMap::new(),
      log: HashMap::new(),
      shown: HashMap::new(),
      off: BTreeSet::new(),
      switched: BTreeSet::new(),
      recalling: BTreeSet::new(),
      gists: HashMap::new(),
      erased: BTreeSet::new(),
      credited: BTreeSet::new(),
      last_sleep_secs: None,
      last: None,
      folded: 0,
    }
  }

  /// Facts folded so far.
  pub fn len(&self) -> usize {
    self.folded
  }

  pub fn is_empty(&self) -> bool {
    self.folded == 0
  }

  /// Episodes in the graph.
  pub fn episodes(&self) -> usize {
    self.mem.graph().len()
  }

  /// Embeddings the cortex scans, and handles in the log.
  pub fn sizes(&self) -> (usize, usize) {
    (self.vectors.len(), self.log.len())
  }

  /// Whether a fact at `at` can be folded on top (it comes after what was
  /// folded); otherwise the caller rebuilds from the start.
  pub fn follows(&self, at: &At) -> bool {
    self
      .last
      .as_ref()
      .is_none_or(|(r, p)| at.key() > (r.as_str(), *p))
  }

  /// The record of the last fact folded.
  pub fn last_record(&self) -> Option<&str> {
    self.last.as_ref().map(|(r, _)| r.as_str())
  }

  /// Whether the handle has been observed or explicitly forgotten.
  pub fn knows(&self, handle: u64) -> bool {
    self.log.contains_key(&handle) || self.erased.contains(&handle)
  }

  /// Whether the handle was explicitly forgotten (`Fact::Forget`).
  pub fn is_erased(&self, handle: u64) -> bool {
    self.erased.contains(&handle)
  }

  /// All explicitly forgotten handles (`Fact::Forget`).
  pub fn erased_handles(&self) -> &BTreeSet<u64> {
    &self.erased
  }

  /// Whether a message (`thread`, `msg`, without image suffix) was
  /// explicitly forgotten by handle, whatever repository it was observed in.
  pub fn is_erased_message(&self, thread: &str, msg: &str) -> bool {
    self.erased.iter().any(|h| {
      self
        .log
        .get(h)
        .is_some_and(|e| thread_of(&e.place) == Some(thread) && msg_of(&e.place) == Some(msg))
    })
  }

  /// Handles observed for `(thread, msg)` (where `msg` may include `:aN`).
  pub fn find_by_thread_msg(&self, thread: &str, msg: &str) -> Vec<u64> {
    let mut out: Vec<u64> = self
      .log
      .iter()
      .filter(|(_, e)| thread_of(&e.place) == Some(thread) && msg_of(&e.place) == Some(msg))
      .map(|(&h, _)| h)
      .collect();
    out.sort_unstable();
    out
  }

  /// Handles observed for `(thread, msg)` and any image attachments on it
  /// (`msg` or `msg:aN`).
  pub fn find_message_and_attachments(&self, thread: &str, msg: &str) -> Vec<u64> {
    let prefix = format!("{msg}:");
    let mut out: Vec<u64> = self
      .log
      .iter()
      .filter(|(_, e)| {
        thread_of(&e.place) == Some(thread)
          && msg_of(&e.place).is_some_and(|m| m == msg || m.starts_with(&prefix))
      })
      .map(|(&h, _)| h)
      .collect();
    out.sort_unstable();
    out
  }

  /// Whether an image place's parent message (`...#mN`) was explicitly
  /// forgotten (`Fact::Forget`), whether or not the parent message had been
  /// observed first.
  pub fn is_parent_erased(&self, place: &str) -> bool {
    let Some((head, raw_msg)) = place.split_once('#') else {
      return false;
    };
    let Some((base_msg, _)) = raw_msg.split_once(':') else {
      return false;
    };
    let parent_place = format!("{head}#{base_msg}");
    if self.erased.contains(&handle(&parent_place)) {
      return true;
    }
    thread_of(place).is_some_and(|t| self.is_erased_message(t, base_msg))
  }

  /// Handles merged into `handle` (Strengthens into its episode, or a gist's
  /// kept members).
  pub fn merged(&self, handle: u64) -> &[u64] {
    self.merged.get(&handle).map_or(&[], Vec::as_slice)
  }

  /// Gists in the fold (living only unless `include_forgotten`), newest
  /// first.
  pub fn gists(&self, include_forgotten: bool) -> Vec<GistInfo<'_>> {
    let mut out: Vec<GistInfo<'_>> = self
      .gists
      .iter()
      .filter_map(|(&handle, text)| {
        let e = self.log.get(&handle)?;
        if e.forgotten && !include_forgotten {
          return None;
        }
        Some(GistInfo {
          handle,
          secs: e.secs,
          text: text.as_str(),
          stats: self.stats(handle),
          forgotten: e.forgotten,
          members: self.merged(handle).len(),
        })
      })
      .collect();
    out.sort_by(|a, b| b.secs.cmp(&a.secs).then(a.handle.cmp(&b.handle)));
    out
  }

  /// The log entry of a handle.
  pub fn entry(&self, handle: u64) -> Option<&Entry> {
    self.log.get(&handle)
  }

  /// A gist's text.
  pub fn gist(&self, handle: u64) -> Option<&str> {
    self.gists.get(&handle).map(String::as_str)
  }

  /// Whether a thread (by ID) is out of memory.
  pub fn is_off(&self, thread: &str) -> bool {
    self.off.contains(thread)
  }

  /// Whether a thread may search memory itself: in memory, or out of it
  /// with `recall` kept.
  pub fn may_recall(&self, thread: &str) -> bool {
    !self.off.contains(thread) || self.recalling.contains(thread)
  }

  /// Whether a thread's memory was ever switched, on or off: a place's
  /// default no longer applies to it.
  pub fn is_switched(&self, thread: &str) -> bool {
    self.switched.contains(thread)
  }

  /// Folds one fact at `at` (after everything folded); for an
  /// observation, what it did.
  pub fn apply(&mut self, at: &At, fact: &Fact) -> Option<Applied> {
    debug_assert!(self.follows(at), "facts fold in order");
    self.last = Some((at.record.clone(), at.pos));
    self.folded += 1;
    match fact {
      Fact::Observe {
        place,
        embedding,
        demand,
        own,
        supersedes,
      } => {
        let h = handle(place);
        // Observed twice (two nodes healing the same hole), or explicitly
        // forgotten before it was ever observed: once counts / stays gone.
        if self.log.contains_key(&h) || self.erased.contains(&h) || embedding.len() != center().dim
        {
          return None;
        }
        let a = observe_in(&mut self.mem, &unpack(embedding), h, *demand, *own);
        self.log.insert(
          h,
          Entry {
            place: place.clone(),
            kind: a.kind,
            novelty: a.novelty,
            target: a.target,
            resolved: None,
            forgotten: false,
            secs: at.secs,
          },
        );
        self.remember(h, embedding.clone());
        if is_image_place(place) {
          self.image_vectors.insert(h, embedding.clone());
        }
        if a.kind == Kind::Strengthen
          && let Some(t) = a.target
          && self.log.contains_key(&t)
        {
          self.merged.entry(t).or_default().push(h);
          if *supersedes {
            self.set_resolved(t, Some(h));
          }
        }
        Some(a)
      }
      Fact::Credit { shown, used } => {
        for h in shown {
          self.shown.entry(*h).or_default().push(at.secs);
        }
        if !used.is_empty() {
          for h in used {
            self.credited.insert(*h);
          }
          self.mem.credit(used, true);
        }
        None
      }
      Fact::Penalize { handles } => {
        for h in handles {
          self.mem.penalize_episode(*h, PENALIZE_FACTOR);
        }
        None
      }
      Fact::Sleep => {
        // Deduplicate concurrent sleeps written by unsynced peers within
        // `SLEEP_MIN_INTERVAL_SECS`, still settling so checkpoints at every
        // `Fact::Sleep` match a fold from scratch bit for bit.
        if self
          .last_sleep_secs
          .is_some_and(|prev| at.secs.saturating_sub(prev) < SLEEP_MIN_INTERVAL_SECS)
        {
          self.settle();
          return None;
        }
        self.last_sleep_secs = Some(at.secs);
        // The audit first, so a knock decays and prunes in this cycle.
        for h in self.freeloaders(at.secs) {
          self.mem.penalize_episode(h, PENALIZE_FACTOR);
        }
        let report = self.mem.sleep();
        for h in report.forgotten {
          self.forget(h);
        }
        self.settle();
        None
      }
      Fact::Gist {
        text,
        embedding,
        kept,
        dropped,
      } => {
        if embedding.len() != center().dim {
          return None;
        }
        // Concurrent sleeps on two nodes can condense the same cluster twice:
        // if every kept member already resolves to an existing living gist,
        // skip the duplicate.
        if !kept.is_empty()
          && kept
            .iter()
            .all(|h| self.resolve(*h).is_some_and(|p| p.starts_with("gist:")))
        {
          return None;
        }
        let gh = handle(&format!("gist:{text}"));
        // Consolidated semantic memory starts durable (`used = true`, strength
        // at least `GIST_INIT_STRENGTH`) so it uses the slower decay curve and
        // inherits any higher strength/count its kept fragments earned.
        let (mut strength, mut count) = (GIST_INIT_STRENGTH, 0u32);
        for h in kept.iter().filter(|&&h| h != gh) {
          if let Some(s) = self.stats(*h) {
            strength = strength.max(s.strength);
            count += s.count;
          }
        }
        let doc = centered(&unpack(embedding), &center().doc_center);
        self
          .mem
          .upsert_episode(&doc, gh, strength, count.max(1), true);
        self.gists.insert(gh, text.clone());
        self.log.insert(
          gh,
          Entry {
            place: gist_place(gh),
            kind: Kind::Gist,
            novelty: 0.0,
            target: None,
            resolved: None,
            forgotten: false,
            secs: at.secs,
          },
        );
        self.remember(gh, embedding.clone());
        // Kept members show the gist, and go when it is forgotten.
        for h in kept.iter().filter(|&&h| h != gh) {
          if self.log.contains_key(h) {
            self.set_resolved(*h, Some(gh));
            self.merged.entry(gh).or_default().push(*h);
          }
          self.mem.remove_episode(*h);
        }
        for h in dropped.iter().filter(|&&h| h != gh) {
          self.forget(*h);
          self.mem.remove_episode(*h);
        }
        None
      }
      Fact::Remember { thread, on, recall } => {
        self.switched.insert(thread.clone());
        if *on {
          self.off.remove(thread);
        } else {
          self.off.insert(thread.clone());
        }
        if *recall && !*on {
          self.recalling.insert(thread.clone());
        } else {
          self.recalling.remove(thread);
        }
        // Its memories wait aside while it is out, and come back with it.
        let handles: Vec<u64> = self
          .by_thread
          .get(thread)
          .map(|s| s.iter().copied().collect())
          .unwrap_or_default();
        for h in handles {
          self.place(h);
        }
        None
      }
      Fact::Forget { handles } => {
        for &h in handles {
          self.erased.insert(h);
          self.credited.remove(&h);
          self.image_vectors.remove(&h);
          if let Some(r) = self.log.get(&h).and_then(|e| e.resolved) {
            self.erased.insert(r);
            self.credited.remove(&r);
            self.image_vectors.remove(&r);
          }
          let gone = self.forget(h);
          for g in gone {
            self.credited.remove(&g);
            self.image_vectors.remove(&g);
            self.mem.remove_episode(g);
          }
          self.mem.remove_episode(h);
        }
        None
      }
    }
  }

  /// After a sleep, the graph passes through engram's own snapshot, so
  /// that a checkpoint (`Folding`) is exactly what the fold goes on from:
  /// the snapshot keeps neither the recently written episodes Hebbian
  /// binding links the next one to, nor the order free slots are reused
  /// in; through it, every fold starts each day from what a snapshot
  /// holds. And the flush material engram keeps for hosts that write rows
  /// (Stitch writes none) is dropped, or it would grow with all history.
  fn settle(&mut self) {
    self.mem.drain_dirty();
    let tag = center().tag_u64;
    let mut mem = Mem::restore(&self.mem.snapshot(tag), tag, IdentityStore::new())
      .expect("engram restores its own snapshot");
    configure(&mut mem);
    self.mem = mem;
  }

  /// The thread a remembered memory's current place is in.
  fn thread_now(&self, h: u64) -> Option<String> {
    self.resolve(h).and_then(thread_of).map(str::to_owned)
  }

  /// A memory's embedding, newly observed: in the cortex, or aside when
  /// its thread is out of memory.
  fn remember(&mut self, h: u64, embedding: Vec<i8>) {
    self.parked.remove(&h);
    self.vectors.insert(h, embedding);
    if let Some(t) = self.thread_now(h) {
      self.by_thread.entry(t).or_default().insert(h);
    }
    self.place(h);
  }

  /// Puts a memory's embedding where it belongs now: the cortex, aside, or
  /// nowhere once forgotten.
  fn place(&mut self, h: u64) {
    let Some(e) = self.log.get(&h) else {
      return;
    };
    if e.forgotten {
      self.vectors.remove(&h);
      self.parked.remove(&h);
      return;
    }
    let off = self.thread_now(h).is_some_and(|t| self.off.contains(&t));
    let (from, to) = if off {
      (&mut self.vectors, &mut self.parked)
    } else {
      (&mut self.parked, &mut self.vectors)
    };
    if let Some(v) = from.remove(&h) {
      to.insert(h, v);
    }
  }

  /// Where recalling a memory leads now (a newer version, a gist).
  fn set_resolved(&mut self, h: u64, to: Option<u64>) {
    let before = self.thread_now(h);
    let Some(e) = self.log.get_mut(&h) else {
      return;
    };
    e.resolved = to;
    if e.forgotten {
      return;
    }
    let after = self.thread_now(h);
    if before != after {
      if let Some(t) = before
        && let Some(s) = self.by_thread.get_mut(&t)
      {
        s.remove(&h);
        if s.is_empty() {
          self.by_thread.remove(&t);
        }
      }
      if let Some(t) = after {
        self.by_thread.entry(t).or_default().insert(h);
      }
    }
    self.place(h);
  }

  /// Forgets a memory, and what merged into it; returns the handles newly
  /// forgotten. Any living memory that resolved to one of them (superseded
  /// by a handle now forgotten) reverts to its own place.
  fn forget(&mut self, h: u64) -> Vec<u64> {
    let mut todo = vec![h];
    let mut gone = Vec::new();
    while let Some(h) = todo.pop() {
      let before = self.thread_now(h);
      let Some(e) = self.log.get_mut(&h) else {
        continue;
      };
      if e.forgotten {
        continue;
      }
      e.forgotten = true;
      e.resolved = None;
      gone.push(h);
      if let Some(t) = before
        && let Some(s) = self.by_thread.get_mut(&t)
      {
        s.remove(&h);
        if s.is_empty() {
          self.by_thread.remove(&t);
        }
      }
      self.vectors.remove(&h);
      self.parked.remove(&h);
      self.shown.remove(&h);
      self.credited.remove(&h);
      if let Some(m) = self.merged.remove(&h) {
        todo.extend(m);
      }
    }
    if !gone.is_empty() {
      let revert: Vec<u64> = self
        .log
        .iter()
        .filter(|(_, e)| !e.forgotten && e.resolved.is_some_and(|r| gone.contains(&r)))
        .map(|(&k, _)| k)
        .collect();
      for k in revert {
        self.set_resolved(k, None);
      }
    }
    gone
  }

  /// Folds `facts` from nothing, in order.
  pub fn rebuild(facts: impl IntoIterator<Item = (At, Fact)>) -> Fold {
    let mut all: Vec<(At, Fact)> = facts.into_iter().collect();
    all.sort_by(|a, b| a.0.key().cmp(&b.0.key()));
    let mut fold = Fold::new();
    for (at, f) in &all {
      fold.apply(at, f);
    }
    fold
  }

  /// What observing these (place, raw embedding, demand), in order, would
  /// do, without changing anything: `own` decides, for each Strengthen,
  /// whether it keeps its own memory instead.
  pub fn probe(
    &self,
    items: &[(String, Vec<f32>, f32)],
    mut own: impl FnMut(&Applied) -> bool,
  ) -> Vec<(Applied, bool)> {
    let mut mem = self.mem.clone();
    items
      .iter()
      .map(|(place, raw, demand)| {
        let h = handle(place);
        let mut trial = mem.clone();
        let a = observe_in(&mut trial, raw, h, *demand, false);
        if a.kind == Kind::Strengthen && own(&a) {
          (observe_in(&mut mem, raw, h, *demand, true), true)
        } else {
          mem = trial;
          (a, false)
        }
      })
      .collect()
  }

  /// What a cue (a message about to be sent, as it will be stored) would
  /// do to the graph: its novelty, what it surfaces, whether it arms a
  /// knowledge gap. Nothing changes.
  pub fn peek(&self, place: &str, raw: &[f32], demand: f32) -> Applied {
    let mut mem = self.mem.clone();
    observe_in(&mut mem, raw, handle(place), demand, false)
  }

  /// Where a handle's memory is now: its place, or the newer version's;
  /// `None` when forgotten.
  pub fn resolve(&self, h: u64) -> Option<&str> {
    let e = self.log.get(&h)?;
    if e.forgotten {
      return None;
    }
    match e
      .resolved
      .and_then(|r| self.log.get(&r))
      .filter(|newer| !newer.forgotten)
    {
      Some(newer) => Some(&newer.place),
      None => Some(&e.place),
    }
  }

  /// Whether a memory may be recalled into `thread`: not forgotten, its
  /// (current) place neither in that thread nor in one out of memory, and
  /// (for an image attachment) its parent message not explicitly forgotten.
  pub fn eligible(&self, h: u64, thread: Option<&str>) -> bool {
    self.resolve(h).is_some_and(|p| {
      if is_image_place(p) && self.is_parent_erased(p) {
        return false;
      }
      match thread_of(p) {
        Some(t) => Some(t) != thread && !self.off.contains(t),
        None => true,
      }
    })
  }

  /// Remembered messages and gists eligible somewhere, in handle order: a
  /// handle is a hash, so the first ones are an even sample, the same on
  /// every node, which changes only as memories come and go.
  pub fn sampled(&self) -> Vec<u64> {
    let mut out: Vec<u64> = self
      .vectors
      .keys()
      .copied()
      .filter(|h| !self.is_image(*h) && self.eligible(*h, None))
      .collect();
    out.sort_unstable();
    out
  }

  /// An episode's state, when the handle has one. `used` reflects genuine
  /// recall credit (`Fact::Credit`), not gist birth durability.
  pub fn stats(&self, h: u64) -> Option<Stats> {
    let g = self.mem.graph();
    g.episode_of(&h).and_then(|e| g.get(e)).map(|e| Stats {
      strength: e.strength,
      count: e.count,
      used: e.used && self.credited.contains(&h),
    })
  }

  /// Cosine distance from a cue to a memory's stored embedding.
  pub fn distance(&self, cue: &[f32], h: u64) -> Option<f32> {
    self.vector(h).map(|v| 1.0 - cosine_i8(cue, v))
  }

  /// Whether `h` names an image attachment (`...#mN:aK`).
  pub fn is_image(&self, h: u64) -> bool {
    self.log.get(&h).is_some_and(|e| is_image_place(&e.place))
  }

  /// The place originally observed for `h`, even after sleep decay (unlike
  /// `resolve`, which returns `None` once forgotten).
  pub fn place_of(&self, h: u64) -> Option<&str> {
    self.log.get(&h).map(|e| e.place.as_str())
  }

  /// Whether an archived image `h` is eligible for visual search or recall
  /// from `thread`: neither `h` nor its parent message was explicitly
  /// forgotten (`Fact::Forget`), not from `thread`, and its thread is not out
  /// of memory.
  pub fn image_eligible(&self, h: u64, thread: Option<&str>) -> bool {
    if self.erased.contains(&h) {
      return false;
    }
    self.log.get(&h).is_some_and(|e| {
      is_image_place(&e.place)
        && !self.is_parent_erased(&e.place)
        && match thread_of(&e.place) {
          Some(t) => Some(t) != thread && !self.off.contains(t),
          None => false,
        }
    })
  }

  /// A remembered memory's stored embedding (in the cortex, aside, or the
  /// permanent image archive).
  fn vector(&self, h: u64) -> Option<&Vec<i8>> {
    self
      .vectors
      .get(&h)
      .or_else(|| self.parked.get(&h))
      .or_else(|| self.image_vectors.get(&h))
  }

  /// Centered cosine distance between `cue` (centered by `cue_center`) and
  /// stored vector `v` (centered by `doc_center`).
  fn centered_pair(cue: &[f32], cue_center: &[f32], v: &[i8]) -> Option<f32> {
    let dc = &center().doc_center;
    if cue.len() != cue_center.len() || v.len() != dc.len() {
      return None;
    }
    let (mut d, mut na, mut nb) = (0.0f32, 0.0f32, 0.0f32);
    for ((x, &y), (cm, dm)) in cue.iter().zip(v).zip(cue_center.iter().zip(dc)) {
      let (x, y) = (x - cm, f32::from(y) / 127.0 - dm);
      d += x * y;
      na += x * x;
      nb += y * y;
    }
    Some(1.0 - d / (na * nb).sqrt().max(1e-9))
  }

  /// `distance` with both sides centered by `doc_center` (for ambient
  /// doc → doc recall; see `AMBIENT_CENTERED_DISTANCE`).
  pub fn centered_distance(&self, cue: &[f32], h: u64) -> Option<f32> {
    let v = self.vector(h)?;
    Self::centered_pair(cue, &center().doc_center, v)
  }

  /// `distance` with `query` centered by `query_center` and the stored memory
  /// centered by `doc_center` (for deliberate query → doc recall and search).
  pub fn query_centered_distance(&self, query: &[f32], h: u64) -> Option<f32> {
    let v = self.vector(h)?;
    Self::centered_pair(query, &center().query_center, v)
  }

  /// The closest memories to `cue` within `max_distance` (raw) that `keep`
  /// allows, filtered before the limit; ties broken by handle. Only
  /// memories eligible somewhere are scanned (not forgotten, not of a
  /// thread out of memory): `keep` decides among them.
  pub fn cortex(
    &self,
    cue: &[f32],
    max_distance: f32,
    top: usize,
    keep: &dyn Fn(u64) -> bool,
  ) -> Vec<(u64, f32)> {
    let mut out: Vec<(u64, f32)> = self
      .vectors
      .iter()
      .filter(|(h, _)| keep(**h))
      .map(|(h, v)| (*h, cosine_i8(cue, v)))
      .filter(|(_, c)| 1.0 - c <= max_distance)
      .collect();
    out.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    out.truncate(top);
    out
  }

  /// Like `cortex`, but gates on both raw and centered distance and ranks by
  /// centered cosine (highest first), returning `(handle, raw_cosine)`.
  /// `query`: true for `QUERY_PREFIX` cues (`query_center`), false for
  /// `DOC_PREFIX` cues (`doc_center`).
  pub fn cortex_centered(
    &self,
    cue: &[f32],
    query: bool,
    max_raw_distance: f32,
    max_centered_distance: f32,
    top: usize,
    keep: &dyn Fn(u64) -> bool,
  ) -> Vec<(u64, f32)> {
    let cc = if query {
      &center().query_center
    } else {
      &center().doc_center
    };
    let mut out: Vec<(u64, f32, f32)> = self
      .vectors
      .iter()
      .filter(|(h, _)| keep(**h))
      .filter_map(|(h, v)| {
        let raw_cos = cosine_i8(cue, v);
        if 1.0 - raw_cos > max_raw_distance {
          return None;
        }
        let cdist = Self::centered_pair(cue, cc, v)?;
        if cdist > max_centered_distance {
          return None;
        }
        Some((*h, raw_cos, cdist))
      })
      .collect();
    out.sort_by(|a, b| a.2.total_cmp(&b.2).then(a.0.cmp(&b.0)));
    out.truncate(top);
    out
      .into_iter()
      .map(|(h, raw_cos, _)| (h, raw_cos))
      .collect()
  }

  /// Searches the permanent image archive (`image_vectors`) for a `QUERY_PREFIX`
  /// cue, gating on both raw and centered distance (`query_center` vs
  /// `doc_center`) and ranking by centered cosine (highest first). Returns
  /// `(handle, raw_cosine)`.
  pub fn search_images(
    &self,
    query: &[f32],
    max_raw_distance: f32,
    max_centered_distance: f32,
    top: usize,
    keep: &dyn Fn(u64) -> bool,
  ) -> Vec<(u64, f32)> {
    let qc = &center().query_center;
    let mut out: Vec<(u64, f32, f32)> = self
      .image_vectors
      .iter()
      .filter(|(h, _)| keep(**h))
      .filter_map(|(h, v)| {
        let raw_cos = cosine_i8(query, v);
        if 1.0 - raw_cos > max_raw_distance {
          return None;
        }
        let cdist = Self::centered_pair(query, qc, v)?;
        if cdist > max_centered_distance {
          return None;
        }
        Some((*h, raw_cos, cdist))
      })
      .collect();
    out.sort_by(|a, b| a.2.total_cmp(&b.2).then(a.0.cmp(&b.0)));
    out.truncate(top);
    out
      .into_iter()
      .map(|(h, raw_cos, _)| (h, raw_cos))
      .collect()
  }

  /// A deliberate recall of `query` (a raw, int8 round-tripped query
  /// embedding): the graph's associations at full demand, fused with the
  /// closest stored content; a memory survives only when it, or one it is
  /// linked to, is within the raw and centered relevance floor. `keep` hides
  /// handles (the current thread's, those out of memory). The graph is not
  /// touched.
  pub fn recall(&self, query: &[f32], keep: &dyn Fn(u64) -> bool) -> Vec<Hit> {
    if query.len() != center().dim || (self.vectors.is_empty() && self.parked.is_empty()) {
      return Vec::new();
    }
    let q = centered(query, &center().query_center);
    let mut copy = self.mem.clone();
    // Over-fetch before filtering by `keep` so same-thread or excluded
    // episodes do not crowd out associative hits.
    let mut handles: Vec<(u64, bool)> = copy
      .recall_with_demand(&q, 1.0, RECALL_TOP * 4)
      .into_iter()
      .filter(|h| keep(*h))
      .take(RECALL_TOP)
      .map(|h| (h, true))
      .collect();
    for (h, _) in self.cortex_centered(
      query,
      true,
      FUSION_MAX_DISTANCE,
      DELIBERATE_CENTERED_DISTANCE,
      FUSION_TOP,
      &|h| !self.is_image(h) && keep(h),
    ) {
      if !handles.iter().any(|(x, _)| *x == h) {
        handles.push((h, false));
      }
    }
    for (h, _) in self.cortex_centered(
      query,
      true,
      IMAGE_SEARCH_RAW_DISTANCE,
      IMAGE_CENTERED_DISTANCE,
      FUSION_TOP,
      &|h| self.is_image(h) && keep(h),
    ) {
      if !handles.iter().any(|(x, _)| *x == h) {
        handles.push((h, false));
      }
    }
    // The relevance floor: associative leaps ride on a relevant seed, any
    // remembered memory (one aside too), verified under both raw and centered
    // query → doc distance (with calibrated cross-modal gates for images).
    let qc = &center().query_center;
    let near: BTreeSet<u64> = self
      .vectors
      .iter()
      .chain(&self.parked)
      .filter(|(h, v)| {
        let Some(e) = self.log.get(h) else {
          return false;
        };
        if e.forgotten {
          return false;
        }
        let (max_raw, max_centered) = if is_image_place(&e.place) {
          (IMAGE_SEARCH_RAW_DISTANCE, IMAGE_CENTERED_DISTANCE)
        } else {
          (DELIBERATE_FLOOR_DISTANCE, DELIBERATE_CENTERED_DISTANCE)
        };
        1.0 - cosine_i8(query, v) <= max_raw
          && Self::centered_pair(query, qc, v).is_some_and(|d| d <= max_centered)
      })
      .map(|(h, _)| *h)
      .collect();
    let relation = |h: u64| {
      self
        .log
        .get(&h)
        .filter(|e| matches!(e.kind, Kind::Link | Kind::Strengthen))
        .and_then(|e| e.target)
    };
    // Linked: its own target is near, or a near memory's target is it.
    let linked = |c: u64| {
      relation(c).is_some_and(|t| near.contains(&t)) || near.iter().any(|&h| relation(h) == Some(c))
    };
    handles
      .into_iter()
      .filter(|(h, _)| near.contains(h) || linked(*h))
      .map(|(h, associative)| Hit {
        handle: h,
        cosine: self.distance(query, h).map_or(0.0, |d| 1.0 - d),
        associative,
      })
      .collect()
  }

  /// Memories the sleep audit knocks: living episodes shown at least
  /// `PENALIZE_INJECTIONS` times without ever helping, or, having helped,
  /// shown `PENALIZE_USED_INJECTIONS` times in the last fourteen days.
  fn freeloaders(&self, now: i64) -> Vec<u64> {
    let mut out: Vec<u64> = self
      .shown
      .iter()
      .filter_map(|(h, times)| {
        let s = self.stats(*h)?;
        let recent = times
          .iter()
          .filter(|&&t| t >= now - PENALIZE_WINDOW_SECS)
          .count();
        let bad = if s.used {
          recent >= PENALIZE_USED_INJECTIONS
        } else {
          times.len() >= PENALIZE_INJECTIONS
        };
        bad.then_some(*h)
      })
      .collect();
    out.sort_unstable();
    out
  }

  /// The quiet cluster due for a gist at `now`: connected components over
  /// link and strengthen relations between living episodes, the largest
  /// with at least `GIST_MIN_MEMBERS` whose newest memory is a week old;
  /// its strongest members (at most `GIST_MAX_FRAGMENTS`), none from a
  /// thread out of memory. Empty when none is due.
  pub fn gist_due(&self, now: i64) -> Vec<u64> {
    let is_image = |h: u64| {
      self
        .resolve(h)
        .and_then(msg_of)
        .is_some_and(|m| m.contains(':'))
    };
    let alive = |h: u64| self.mem.graph().episode_of(&h).is_some() && !is_image(h);
    let mut adj: BTreeMap<u64, BTreeSet<u64>> = BTreeMap::new();
    // Over the living non-image episodes, not the whole log.
    for (_, ep) in self.mem.graph().iter() {
      let h = ep.payload;
      if is_image(h) {
        continue;
      }
      if let Some(e) = self.log.get(&h)
        && let Some(t) = e.target
        && matches!(e.kind, Kind::Link | Kind::Strengthen)
        && h != t
        && alive(t)
      {
        adj.entry(h).or_default().insert(t);
        adj.entry(t).or_default().insert(h);
      }
    }
    let mut seen: BTreeSet<u64> = BTreeSet::new();
    let mut best: Option<(usize, u64, Vec<u64>)> = None;
    for &start in adj.keys() {
      if !seen.insert(start) {
        continue;
      }
      let mut comp = vec![start];
      let mut i = 0;
      while i < comp.len() {
        for &n in &adj[&comp[i]] {
          if seen.insert(n) {
            comp.push(n);
          }
        }
        i += 1;
      }
      let root = *comp.iter().min().expect("non-empty");
      let newest = comp
        .iter()
        .filter_map(|h| {
          let e = self.log.get(h)?;
          let current = e.resolved.and_then(|r| self.log.get(&r)).unwrap_or(e);
          Some(current.secs)
        })
        .max()
        .unwrap_or(now);
      if comp.len() < GIST_MIN_MEMBERS || now - newest < GIST_QUIET_DAYS * 86_400 {
        continue;
      }
      if best
        .as_ref()
        .is_none_or(|(n, r, _)| comp.len() > *n || (comp.len() == *n && root < *r))
      {
        best = Some((comp.len(), root, comp));
      }
    }
    let Some((_, _, comp)) = best else {
      return Vec::new();
    };
    let mut members: Vec<(u64, f32)> = comp
      .into_iter()
      .filter(|h| {
        self
          .resolve(*h)
          .and_then(thread_of)
          .is_none_or(|t| !self.off.contains(t))
      })
      .map(|h| (h, self.stats(h).map_or(1.0, |s| s.strength)))
      .collect();
    members.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    members.truncate(GIST_MAX_FRAGMENTS);
    if members.len() < GIST_MIN_MEMBERS {
      return Vec::new();
    }
    members.into_iter().map(|(h, _)| h).collect()
  }

  /// Decisions by novelty band, for observations since `since`: the drift
  /// check to run after any threshold or encoder change. Bands: up to the
  /// dup jaccard's complement read as novelty 0.267, to established, to
  /// novel, beyond.
  pub fn bands(&self, since: i64) -> BTreeMap<Kind, [usize; 4]> {
    let mut out: BTreeMap<Kind, [usize; 4]> = BTreeMap::new();
    for e in self.log.values().filter(|e| e.secs >= since) {
      let b = if e.novelty <= DUP_JACCARD {
        0
      } else if e.novelty <= ESTABLISHED_NOVELTY {
        1
      } else if e.novelty < NOVEL_NOVELTY {
        2
      } else {
        3
      };
      out.entry(e.kind).or_default()[b] += 1;
    }
    out
  }

  /// Living episodes' strengths, and how many memories are forgotten.
  pub fn strengths(&self) -> (Vec<f32>, usize) {
    let s = self.mem.graph().iter().map(|(_, e)| e.strength).collect();
    (s, self.log.values().filter(|e| e.forgotten).count())
  }

  /// How often a memory was shown.
  pub fn shown(&self, h: u64) -> usize {
    self.shown.get(&h).map_or(0, Vec::len)
  }
}

#[cfg(test)]
mod tests;
