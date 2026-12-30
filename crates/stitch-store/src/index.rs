//! The local index (docs/records.md §8, §10): SQLite, derived from the record
//! roots a node holds and rebuildable at any time. It holds the files and
//! their hashes (for sync), the records, the graph's edges, segments and
//! usage, and answers the derived-status questions.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use jiff::Timestamp;
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde_json::Value as Json;
use stitch_records::{
  Attachment, BlobHash, Error as FormatError, Record, RecordId, Ref, RepoId, Segment, kinds,
};

use crate::artefacts;
use crate::changes::{Change, ChangeFeed};
use crate::error::IoContext;
use crate::sync::{Fingerprint, Item, ItemSet};
use crate::{Error, ItemPath, RecordRoot, Result};

/// Bumped when the schema changes; an index with another version is rebuilt.
const SCHEMA: i64 = 5;

const TABLES: &str = "
CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE roots(repo TEXT PRIMARY KEY, dir TEXT NOT NULL);
-- Every file of every root, parsed or not (a newer format still syncs).
CREATE TABLE files(repo TEXT NOT NULL, path TEXT NOT NULL, hash BLOB NOT NULL, PRIMARY KEY(repo, path)) WITHOUT ROWID;
CREATE TABLE records(
    id TEXT PRIMARY KEY, repo TEXT NOT NULL, path TEXT NOT NULL, kind TEXT NOT NULL,
    created INTEGER NOT NULL, node TEXT NOT NULL, by_user INTEGER NOT NULL, run TEXT,
    title TEXT, fields TEXT NOT NULL);
CREATE INDEX records_kind ON records(kind, created);
CREATE INDEX records_path ON records(repo, path);
-- The graph. `derived` edges (mentions) were not written as refs.
CREATE TABLE edges(
    src TEXT NOT NULL, rel TEXT NOT NULL, dst TEXT NOT NULL, dst_sub TEXT NOT NULL,
    dst_repo TEXT, created INTEGER NOT NULL, derived INTEGER NOT NULL,
    PRIMARY KEY(src, rel, dst, dst_sub)) WITHOUT ROWID;
CREATE INDEX edges_dst ON edges(dst, rel);
CREATE INDEX edges_rel ON edges(rel, dst_sub);
CREATE TABLE attachments(record TEXT NOT NULL, hash TEXT NOT NULL, type TEXT NOT NULL, name TEXT, bytes INTEGER NOT NULL);
CREATE INDEX attachments_record ON attachments(record);
CREATE TABLE segments(
    id TEXT PRIMARY KEY, repo TEXT NOT NULL, path TEXT NOT NULL, thread TEXT NOT NULL,
    prev TEXT, created INTEGER NOT NULL, node TEXT NOT NULL, rewind TEXT);
CREATE INDEX segments_thread ON segments(thread);
CREATE TABLE usage(
    segment TEXT NOT NULL, seq INTEGER NOT NULL, thread TEXT NOT NULL, at INTEGER NOT NULL,
    model TEXT NOT NULL, input_tokens INTEGER NOT NULL, output_tokens INTEGER NOT NULL, usd REAL,
    context_tokens INTEGER, context_window INTEGER,
    PRIMARY KEY(segment, seq));
CREATE INDEX usage_thread ON usage(thread);
-- What the tool calls of a sealed segment touched (artefacts.rs), once per
-- (kind, value, verb) in a segment; messages are local IDs (`m12`).
CREATE TABLE artefacts(
    segment TEXT NOT NULL, thread TEXT NOT NULL, kind TEXT NOT NULL, value TEXT NOT NULL,
    verb TEXT NOT NULL, first_at INTEGER NOT NULL, last_at INTEGER NOT NULL, n INTEGER NOT NULL,
    first_msg TEXT, last_msg TEXT, subject TEXT,
    PRIMARY KEY(segment, kind, value, verb)) WITHOUT ROWID;
CREATE INDEX artefacts_thread ON artefacts(thread);
CREATE INDEX artefacts_value ON artefacts(kind, value);
-- The latest digest of each thread (design §2.25, step 2), filled from its
-- `digest` records as they are indexed: what a list shows without reading
-- the record (headline, counts of open questions and asks).
CREATE TABLE digests(
    thread TEXT PRIMARY KEY, record TEXT NOT NULL, created INTEGER NOT NULL, upto TEXT,
    step INTEGER, headline TEXT NOT NULL, asks INTEGER NOT NULL, questions INTEGER NOT NULL) WITHOUT ROWID;
CREATE INDEX digests_record ON digests(record);
-- Every blob a record or segment references, for pulling the ones missing.
CREATE TABLE blob_refs(owner TEXT NOT NULL, repo TEXT NOT NULL, hash TEXT NOT NULL, PRIMARY KEY(owner, hash)) WITHOUT ROWID;
CREATE INDEX blob_refs_repo ON blob_refs(repo);
";

const ALL_TABLES: [&str; 11] = [
  "blob_refs",
  "meta",
  "roots",
  "files",
  "records",
  "edges",
  "attachments",
  "segments",
  "usage",
  "artefacts",
  "digests",
];

#[derive(Clone, Debug, PartialEq)]
pub struct IndexedRecord {
  pub id: RecordId,
  pub repo: RepoId,
  pub path: String,
  pub kind: String,
  pub created: Timestamp,
  pub node: String,
  pub by_user: bool,
  pub run: Option<RecordId>,
  /// From the body; a `set` of `title` overrides it (see `Index::title`).
  pub title: Option<String>,
  /// The record's fields as JSON (date-times become RFC 3339 strings).
  pub fields: Json,
}

/// What a thread did, from its usage entries (`Index::thread_work`).
#[derive(Clone, Debug, PartialEq)]
pub struct Work {
  /// Usage entries: model steps.
  pub steps: u64,
  pub output_tokens: u64,
  /// `None` when no entry has a cost.
  pub usd: Option<f64>,
  /// Milliseconds since the epoch of the first and the last entry.
  pub first_at: i64,
  pub last_at: i64,
}

/// What a thread did to one artefact (`Index::artefacts`): `kind` and `verb`
/// as `artefacts::Kind::as_str` and `Verb::as_str` say them; the messages
/// are local IDs (`m12`) of that thread.
#[derive(Clone, Debug, PartialEq)]
pub struct Touch {
  pub thread: RecordId,
  pub kind: String,
  pub value: String,
  pub verb: String,
  pub first_at: Timestamp,
  pub last_at: Timestamp,
  pub n: u32,
  pub first_msg: Option<String>,
  pub last_msg: Option<String>,
  pub subject: Option<String>,
}

/// A thread's latest digest as the index keeps it (`Index::digests`): what
/// a list shows; the whole digest is the record `record`.
#[derive(Clone, Debug, PartialEq)]
pub struct DigestRow {
  pub thread: RecordId,
  pub record: RecordId,
  pub created: Timestamp,
  /// The last message it covers (`<thread>#<id>`).
  pub upto: Option<String>,
  /// The thread's latest segment when it was read: later activity makes
  /// the digest stale.
  pub step: Option<Timestamp>,
  pub headline: String,
  pub asks: u32,
  pub questions: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Edge {
  pub src: RecordId,
  pub rel: String,
  pub dst: Ref,
  pub created: Timestamp,
  pub derived: bool,
}

#[derive(Clone, Debug, Default)]
pub struct RefreshReport {
  pub records: usize,
  pub segments: usize,
  /// Files in a format newer than this node reads: kept and synced, not indexed.
  pub newer: Vec<String>,
  /// Files that failed verification, moved out of the layout.
  pub quarantined: Vec<(String, String)>,
  /// Files gone from the root since the last refresh.
  pub removed: usize,
}

/// The files of a root as `Index::scan` found them on disk, sorted by path.
#[derive(Clone, Debug, Default)]
pub struct Scanned {
  /// Root-relative, sorted; not yet checked against the layout.
  paths: Vec<String>,
}

impl Scanned {
  /// How many files were found (some may not fit the layout).
  pub fn len(&self) -> usize {
    self.paths.len()
  }

  pub fn is_empty(&self) -> bool {
    self.paths.is_empty()
  }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskStatus {
  Open,
  Running,
  Waiting,
  OverBudget,
  ToReview,
  Done,
  Dropped,
  Failed,
}

impl TaskStatus {
  pub fn as_str(self) -> &'static str {
    match self {
      TaskStatus::Open => "open",
      TaskStatus::Running => "running",
      TaskStatus::Waiting => "waiting",
      TaskStatus::OverBudget => "over-budget",
      TaskStatus::ToReview => "to-review",
      TaskStatus::Done => "done",
      TaskStatus::Dropped => "dropped",
      TaskStatus::Failed => "failed",
    }
  }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FindingStatus {
  Open,
  Addressed,
  Verified,
  StillFailing,
}

impl FindingStatus {
  pub fn as_str(self) -> &'static str {
    match self {
      FindingStatus::Open => "open",
      FindingStatus::Addressed => "addressed",
      FindingStatus::Verified => "verified",
      FindingStatus::StillFailing => "still-failing",
    }
  }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AssignmentStatus {
  Unclaimed,
  Claimed { node: String, until: Timestamp },
  Expired { node: String, until: Timestamp },
}

#[derive(Clone, Debug, PartialEq)]
pub struct SetValue {
  pub value: Json,
  pub record: RecordId,
  /// Two `set` records superseded the same value (concurrent edits); the
  /// later one won.
  pub conflict: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AttentionItem {
  Question { id: RecordId, title: Option<String> },
  Finding { finding: Ref },
  OverBudget { task: RecordId },
}

/// The index connection's page cache, in KiB: less on a phone or headset,
/// whose memory the system takes back from an app that holds much.
#[cfg(not(any(target_os = "ios", target_os = "visionos")))]
const CACHE_KIB: u32 = 64 * 1024;
#[cfg(any(target_os = "ios", target_os = "visionos"))]
const CACHE_KIB: u32 = 16 * 1024;

/// Unique ID assigned to each `Index` instance.
static NEXT_INDEX_ID: AtomicU64 = AtomicU64::new(1);

/// Minimum age of a directory's timestamps relative to the start of a scan
/// before its entry list is considered settled (guarding against same-tick /
/// coarse-mtime filesystem races).
const MTIME_SETTLE: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DirStamp {
  modified: Option<SystemTime>,
  #[cfg(unix)]
  ctime_sec: i64,
  #[cfg(unix)]
  ctime_nsec: i64,
  #[cfg(unix)]
  dev: u64,
  #[cfg(unix)]
  ino: u64,
}

fn dir_stamp(path: &Path) -> std::io::Result<Option<DirStamp>> {
  match std::fs::metadata(path) {
    Ok(m) => {
      #[cfg(unix)]
      let stamp = {
        use std::os::unix::fs::MetadataExt;
        DirStamp {
          modified: m.modified().ok(),
          ctime_sec: m.ctime(),
          ctime_nsec: m.ctime_nsec(),
          dev: m.dev(),
          ino: m.ino(),
        }
      };
      #[cfg(not(unix))]
      let stamp = DirStamp {
        modified: m.modified().ok(),
      };
      Ok(Some(stamp))
    }
    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
    Err(e) => Err(e),
  }
}

fn is_settled(stamp: &DirStamp, scan_started: SystemTime) -> bool {
  let Some(modified) = stamp.modified else {
    return false;
  };
  let Ok(age) = scan_started.duration_since(modified) else {
    return false;
  };
  if age < MTIME_SETTLE {
    return false;
  }
  #[cfg(unix)]
  {
    if let Ok(since_epoch) = scan_started.duration_since(SystemTime::UNIX_EPOCH) {
      let ctime = Duration::new(
        stamp.ctime_sec.max(0) as u64,
        stamp.ctime_nsec.clamp(0, 999_999_999) as u32,
      );
      if since_epoch.saturating_sub(ctime) < MTIME_SETTLE {
        return false;
      }
    }
  }
  true
}

/// Sorted two-pointer diff: pushes elements only in `new` into `added`, and
/// elements only in `old` into `removed`.
fn diff_sorted(old: &[String], new: &[String], added: &mut Vec<String>, removed: &mut Vec<String>) {
  let (mut i, mut j) = (0, 0);
  while i < old.len() && j < new.len() {
    match old[i].cmp(&new[j]) {
      std::cmp::Ordering::Equal => {
        i += 1;
        j += 1;
      }
      std::cmp::Ordering::Less => {
        removed.push(old[i].clone());
        i += 1;
      }
      std::cmp::Ordering::Greater => {
        added.push(new[j].clone());
        j += 1;
      }
    }
  }
  removed.extend(old[i..].iter().cloned());
  added.extend(new[j..].iter().cloned());
}

#[derive(Clone, Debug, Default)]
struct SubdirCache {
  stamp: Option<DirStamp>,
  settled: bool,
  files: Vec<String>,
}

#[derive(Clone, Debug, Default)]
struct TopCache {
  stamp: Option<DirStamp>,
  settled: bool,
  subdirs: BTreeMap<String, SubdirCache>,
}

/// What changed on disk since a `ScanCache`'s previous scan.
#[derive(Clone, Debug, Default)]
pub struct ScanDelta {
  full: bool,
  added: Vec<String>,
  removed: Vec<String>,
  dirs_read: usize,
}

impl ScanDelta {
  /// Number of directories on which `read_dir` was actually called.
  pub fn dirs_read(&self) -> usize {
    self.dirs_read
  }

  /// Whether any files were added or removed relative to the previous scan
  /// (always false on the first full scan; check `is_full()`).
  pub fn is_empty(&self) -> bool {
    !self.full && self.added.is_empty() && self.removed.is_empty()
  }

  /// Whether this scan populated the cache for the first time.
  pub fn is_full(&self) -> bool {
    self.full
  }
}

/// Directory-metadata cache for incremental root scanning (`ScanCache::scan`
/// + `Index::refresh_cached`).
///
/// Files in a `RecordRoot` are immutable once created and live strictly two
/// levels deep under `records/` and `threads/`. A directory whose metadata
/// (`mtime`, `ctime`, `dev`, `ino`) has not changed and was already at least
/// `MTIME_SETTLE` older than the previous scan cannot have gained or lost
/// entries, so its `read_dir` is skipped.
#[derive(Clone, Debug, Default)]
pub struct ScanCache {
  dir: PathBuf,
  initialized: bool,
  tops: [TopCache; 2],
  /// `(index_id, repo_gen, data_version)` at which this cache was last
  /// reconciled with an `Index`.
  synced: Option<(u64, u64, i64)>,
}

impl ScanCache {
  pub fn new() -> Self {
    Self::default()
  }

  /// Walks `root`, skipping `read_dir` on settled unchanged directories, and
  /// returns the incremental delta since the previous scan.
  pub fn scan(&mut self, root: &RecordRoot) -> Result<ScanDelta> {
    self.scan_at(root, SystemTime::now())
  }

  fn scan_at(&mut self, root: &RecordRoot, scan_started: SystemTime) -> Result<ScanDelta> {
    if !self.initialized || self.dir != root.dir() {
      self.dir = root.dir().to_owned();
      self.tops = Default::default();
      self.initialized = false;
      self.synced = None;
    }
    let first = !self.initialized;
    let mut delta = ScanDelta {
      full: first,
      added: Vec::new(),
      removed: Vec::new(),
      dirs_read: 0,
    };
    for (idx, top) in ["records", "threads"].iter().enumerate() {
      let top_path = root.dir().join(top);
      let cur_top = dir_stamp(&top_path).at(&top_path)?;
      let top_cache = &mut self.tops[idx];
      let Some(top_stamp) = cur_top else {
        if !first {
          for sub in top_cache.subdirs.values() {
            delta.removed.extend(sub.files.iter().cloned());
          }
        }
        top_cache.subdirs.clear();
        top_cache.stamp = None;
        top_cache.settled = false;
        continue;
      };
      if !(top_cache.settled && top_cache.stamp == Some(top_stamp)) {
        let entries = match std::fs::read_dir(&top_path) {
          Ok(e) => {
            delta.dirs_read += 1;
            Some(e)
          }
          Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
          Err(e) => return Err(e).at(&top_path),
        };
        let mut present = BTreeSet::new();
        if let Some(entries) = entries {
          for sub in entries {
            let sub = sub.at(&top_path)?;
            if !sub.file_type().at(&sub.path())?.is_dir() {
              continue;
            }
            let sub_name = sub.file_name();
            let Some(sub_name) = sub_name.to_str() else {
              continue;
            };
            present.insert(sub_name.to_owned());
          }
        }
        let dropped: Vec<String> = top_cache
          .subdirs
          .keys()
          .filter(|k| !present.contains(*k))
          .cloned()
          .collect();
        for k in dropped {
          if let Some(sub) = top_cache.subdirs.remove(&k)
            && !first
          {
            delta.removed.extend(sub.files);
          }
        }
        for sub_name in present {
          top_cache.subdirs.entry(sub_name).or_default();
        }
        top_cache.stamp = Some(top_stamp);
        top_cache.settled = is_settled(&top_stamp, scan_started);
      }

      let mut vanished = Vec::new();
      for (sub_name, sub_cache) in &mut top_cache.subdirs {
        let sub_path = top_path.join(sub_name);
        let cur_sub = dir_stamp(&sub_path).at(&sub_path)?;
        let Some(sub_stamp) = cur_sub else {
          vanished.push(sub_name.clone());
          continue;
        };
        if sub_cache.settled && sub_cache.stamp == Some(sub_stamp) {
          continue;
        }
        let entries = match std::fs::read_dir(&sub_path) {
          Ok(f) => {
            delta.dirs_read += 1;
            f
          }
          Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            vanished.push(sub_name.clone());
            continue;
          }
          Err(e) => return Err(e).at(&sub_path),
        };
        let mut new_files = Vec::new();
        for file in entries {
          let file = file.at(&sub_path)?;
          let name = file.file_name();
          let Some(name) = name.to_str() else { continue };
          new_files.push(format!("{top}/{sub_name}/{name}"));
        }
        new_files.sort_unstable();
        if !first {
          diff_sorted(
            &sub_cache.files,
            &new_files,
            &mut delta.added,
            &mut delta.removed,
          );
        }
        sub_cache.files = new_files;
        sub_cache.stamp = Some(sub_stamp);
        sub_cache.settled = is_settled(&sub_stamp, scan_started);
      }
      if !vanished.is_empty() {
        for v in vanished {
          if let Some(sub) = top_cache.subdirs.remove(&v)
            && !first
          {
            delta.removed.extend(sub.files);
          }
        }
        top_cache.settled = false;
      }
    }
    self.initialized = true;
    Ok(delta)
  }

  /// Every cached root-relative path, sorted.
  fn all_paths(&self) -> Vec<String> {
    let total: usize = self
      .tops
      .iter()
      .flat_map(|t| t.subdirs.values())
      .map(|s| s.files.len())
      .sum();
    let mut out = Vec::with_capacity(total);
    for top in &self.tops {
      for sub in top.subdirs.values() {
        out.extend(sub.files.iter().cloned());
      }
    }
    out.sort_unstable();
    out
  }
}

pub struct Index {
  pub(crate) conn: Connection,
  /// Unique ID of this `Index` instance (for `ScanCache` reconciliation).
  id: u64,
  /// Bumped on `reset` (all repos) and per repo on `forget` so `ScanCache`s
  /// know when rows were dropped from SQLite while files remain on disk.
  generation: u64,
  repo_gens: HashMap<String, u64>,
  /// Per-index atomic counter bumped on `reset` and `forget`, shareable with
  /// callers that check freshness without locking the index.
  invalidations: Arc<AtomicU64>,
  /// Per-repo directory scan caches used by `Index::refresh` / `refresh_from`.
  scan_caches: HashMap<String, ScanCache>,
  /// Who is told of what comes in (`changes`).
  feed: ChangeFeed,
  /// Each repository's whole fingerprint, kept once asked for and brought
  /// up to date as files come in.
  fingerprints: HashMap<String, Fingerprint>,
  /// `PRAGMA data_version` at the last `poll_changes`.
  polled: Option<i64>,
  /// What `records_shared` and derived lookup tables read, while the index has
  /// not changed.
  pub(crate) kept: std::cell::RefCell<Kept>,
}

#[derive(Default)]
pub(crate) struct Kept {
  pub(crate) stamp: Option<(i64, u64)>,
  pub(crate) kinds: HashMap<String, Arc<Vec<IndexedRecord>>>,
  pub(crate) set_targets: HashMap<String, Arc<HashSet<RecordId>>>,
  pub(crate) deleted: Option<Arc<BTreeSet<RecordId>>>,
}

impl Kept {
  pub(crate) fn sync(&mut self, stamp: (i64, u64)) {
    if self.stamp != Some(stamp) {
      self.stamp = Some(stamp);
      self.kinds.clear();
      self.set_targets.clear();
      self.deleted = None;
    }
  }
}

fn ms(t: Timestamp) -> i64 {
  t.as_millisecond()
}

fn from_ms(v: i64) -> Timestamp {
  Timestamp::from_millisecond(v).unwrap_or(Timestamp::UNIX_EPOCH)
}

fn toml_to_json(v: &toml::Value) -> Json {
  match v {
    toml::Value::String(s) => Json::String(s.clone()),
    toml::Value::Integer(i) => Json::from(*i),
    toml::Value::Float(f) => serde_json::Number::from_f64(*f).map_or(Json::Null, Json::Number),
    toml::Value::Boolean(b) => Json::Bool(*b),
    toml::Value::Datetime(d) => Json::String(d.to_string()),
    toml::Value::Array(a) => Json::Array(a.iter().map(toml_to_json).collect()),
    toml::Value::Table(t) => Json::Object(
      t.iter()
        .map(|(k, v)| (k.clone(), toml_to_json(v)))
        .collect(),
    ),
  }
}

/// `stitch:<ref>` links in a body.
fn mentions(body: &str) -> Vec<Ref> {
  let mut out = Vec::new();
  for (start, _) in body.match_indices("stitch:") {
    let rest = &body[start + "stitch:".len()..];
    let end = rest
      .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | ':' | '#' | '_')))
      .unwrap_or(rest.len());
    if let Ok(r) = rest[..end].parse() {
      out.push(r);
    }
  }
  out
}

fn record_id(s: String) -> rusqlite::Result<RecordId> {
  s.parse().map_err(|e: FormatError| {
    rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
  })
}

impl Index {
  /// A value this node keeps for itself (never synced, lost with the
  /// index): a loop's step not written yet, say. `None` removes it.
  pub fn set_local(&self, key: &str, value: Option<&str>) -> Result<()> {
    let key = format!("local:{key}");
    match value {
      Some(v) => self.conn.execute(
        "INSERT INTO meta(key, value) VALUES (?1, ?2) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        rusqlite::params![key, v],
      )?,
      None => self
        .conn
        .execute("DELETE FROM meta WHERE key = ?1", [key])?,
    };
    Ok(())
  }

  /// What `set_local` kept under `key`.
  pub fn local(&self, key: &str) -> Result<Option<String>> {
    use rusqlite::OptionalExtension;
    Ok(
      self
        .conn
        .query_row(
          "SELECT value FROM meta WHERE key = ?1",
          [format!("local:{key}")],
          |r| r.get(0),
        )
        .optional()?,
    )
  }

  pub fn open(path: &Path) -> Result<Self> {
    Index::with(Connection::open(path)?)
  }

  /// A short-lived reader of an already initialized index. A single WAL
  /// snapshot for a multi-query projection, without holding up other reads on
  /// the writer's mutex or acquiring a new SQLite read lock per statement.
  /// Drop promptly to let checkpoints advance.
  pub fn snapshot(path: &Path) -> Result<Self> {
    let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    conn.execute_batch("BEGIN; SELECT 1 FROM records LIMIT 1;")?;
    conn.set_prepared_statement_cache_capacity(64);
    Ok(Index {
      conn,
      id: NEXT_INDEX_ID.fetch_add(1, Ordering::Relaxed),
      generation: 0,
      repo_gens: HashMap::new(),
      invalidations: Arc::new(AtomicU64::new(0)),
      scan_caches: HashMap::new(),
      feed: ChangeFeed::default(),
      fingerprints: HashMap::new(),
      polled: None,
      kept: Default::default(),
    })
  }

  pub fn open_in_memory() -> Result<Self> {
    Index::with(Connection::open_in_memory()?)
  }

  fn with(conn: Connection) -> Result<Self> {
    // The node and short-lived commands of the same binary share the file.
    conn.busy_timeout(std::time::Duration::from_secs(10))?;
    conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;")?;
    // SQLite's default page cache is 2 MB: smaller than the records
    // table alone, so every pass over a kind's records (a list's, each
    // second while a client follows the node) read its pages again from
    // the OS, hundreds of MB a second on a large index. Pages are only
    // held once read, so a small index costs no more.
    conn.execute_batch(&format!("PRAGMA cache_size = -{CACHE_KIB};"))?;
    conn.set_prepared_statement_cache_capacity(64);
    let version: Option<i64> = conn
      .query_row("SELECT value FROM meta WHERE key = 'schema'", [], |r| {
        r.get::<_, String>(0)
      })
      .optional()
      .unwrap_or(None)
      .and_then(|v| v.parse().ok());
    let mut index = Index {
      conn,
      id: NEXT_INDEX_ID.fetch_add(1, Ordering::Relaxed),
      generation: 0,
      repo_gens: HashMap::new(),
      invalidations: Arc::new(AtomicU64::new(0)),
      scan_caches: HashMap::new(),
      feed: ChangeFeed::default(),
      fingerprints: HashMap::new(),
      polled: None,
      kept: Default::default(),
    };
    if version != Some(SCHEMA) {
      index.reset()?;
    }
    // Added to the schema without a new version (no rebuild): `attention`
    // (each second while a client listens) found the `verifies` edges by
    // scanning every edge.
    index
      .conn
      .execute_batch("CREATE INDEX IF NOT EXISTS edges_rel ON edges(rel, dst_sub);")?;
    // Likewise `usage.context_tokens` (2026-12-11) and
    // `usage.context_window` (2026-12-13): the steps indexed before have
    // none, as they had none to give; an older build names its columns
    // and leaves them empty.
    for column in ["context_tokens", "context_window"] {
      let has: bool = index.conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('usage') WHERE name = ?1",
        [column],
        |r| r.get::<_, i64>(0).map(|n| n > 0),
      )?;
      if !has
        && let Err(e) = index
          .conn
          .execute_batch(&format!("ALTER TABLE usage ADD COLUMN {column} INTEGER;"))
        // Another process sharing the file added it meanwhile.
        && !e.to_string().contains("duplicate column")
      {
        return Err(e.into());
      }
    }
    Ok(index)
  }

  /// Empties the index (its tables dropped and made again, in one
  /// transaction), to be filled again by `refresh`. Done through SQLite,
  /// never by deleting the files: other processes (the node, a TUI) keep
  /// the database open, and a WAL file or shared memory deleted under them
  /// corrupts what they read.
  pub fn reset(&mut self) -> Result<()> {
    let tx = self.conn.transaction()?;
    for t in ALL_TABLES {
      tx.execute_batch(&format!("DROP TABLE IF EXISTS {t};"))?;
    }
    tx.execute_batch(TABLES)?;
    tx.execute(
      "INSERT INTO meta(key, value) VALUES ('schema', ?1)",
      [SCHEMA.to_string()],
    )?;
    tx.commit()?;
    self.fingerprints.clear();
    self.generation = self.generation.wrapping_add(1);
    self.repo_gens.clear();
    self.scan_caches.clear();
    self.invalidations.fetch_add(1, Ordering::Release);
    Ok(())
  }

  /// A shareable atomic counter bumped whenever this index drops rows while
  /// files remain on disk (`reset`, `forget`), so external freshness caches
  /// can detect invalidation without locking the index.
  pub fn invalidation_counter(&self) -> Arc<AtomicU64> {
    self.invalidations.clone()
  }

  /// The feed that tells of files coming in (`changes`).
  pub fn changes(&self) -> ChangeFeed {
    self.feed.clone()
  }

  /// A repository's whole fingerprint, from what the index holds.
  pub fn fingerprint(&mut self, repo: &RepoId) -> Result<Fingerprint> {
    if let Some(f) = self.fingerprints.get(repo.as_str()) {
      return Ok(*f);
    }
    let f = self.items(repo)?.summary();
    self.fingerprints.insert(repo.to_string(), f);
    Ok(f)
  }

  /// What another process indexed since the last call (the index is
  /// shared: a command's `refresh` makes files known here without this
  /// one seeing them come): each repository whose fingerprint was kept and
  /// is no longer the same is told to the feed. The first call only notes
  /// where things are.
  pub fn poll_changes(&mut self) -> Result<Vec<RepoId>> {
    let version = self.data_version()?;
    let first = self.polled.is_none();
    if self.polled == Some(version) {
      return Ok(Vec::new());
    }
    self.polled = Some(version);
    if first {
      return Ok(Vec::new());
    }
    let mut changed = Vec::new();
    let repos: Vec<String> = self.fingerprints.keys().cloned().collect();
    for repo in repos {
      let Ok(id) = repo.parse::<RepoId>() else {
        continue;
      };
      let now = self.items(&id)?.summary();
      if self.fingerprints.insert(repo, now) != Some(now) {
        self.feed.emit(&Change {
          repo: id.clone(),
          added: Vec::new(),
          removed: 0,
          origin: None,
        });
        changed.push(id);
      }
    }
    Ok(changed)
  }

  /// Brings the index up to date with a root: new files are hashed, parsed
  /// and indexed (files are immutable, so known ones are not reread), and
  /// files gone from disk are dropped.
  pub fn refresh(&mut self, root: &RecordRoot) -> Result<RefreshReport> {
    self.refresh_from(root, None)
  }

  /// `refresh`, for files a sync with `origin` brought: the change it
  /// reports says where they came from.
  pub fn refresh_from(&mut self, root: &RecordRoot, origin: Option<&str>) -> Result<RefreshReport> {
    let repo = root.repo().to_string();
    let mut cache = self.scan_caches.remove(&repo).unwrap_or_default();
    let delta = cache.scan(root)?;
    let report = self.refresh_cached(root, &mut cache, &delta, origin)?;
    self.scan_caches.insert(repo, cache);
    Ok(report)
  }

  /// Current invalidation generation for `repo` (changes on `reset` or
  /// `forget` of `repo`).
  fn repo_gen(&self, repo: &str) -> u64 {
    self
      .generation
      .wrapping_mul(31)
      .wrapping_add(self.repo_gens.get(repo).copied().unwrap_or(0))
  }

  /// Indexes specific root-relative `paths` already written to `root`, without
  /// walking any directory. Paths already in `files`, paths that do not fit the
  /// layout, or files gone from disk are skipped.
  pub fn index_paths(
    &mut self,
    root: &RecordRoot,
    paths: &[String],
    origin: Option<&str>,
  ) -> Result<RefreshReport> {
    if paths.is_empty() {
      return Ok(RefreshReport::default());
    }
    let repo = root.repo().to_string();
    let mut seen = HashSet::with_capacity(paths.len());
    let mut new = Vec::new();
    {
      let mut st = self
        .conn
        .prepare_cached("SELECT 1 FROM files WHERE repo = ?1 AND path = ?2")?;
      for p in paths {
        if !seen.insert(p.as_str()) {
          continue;
        }
        let Some(item) = ItemPath::parse(p) else {
          continue;
        };
        if !st.exists(params![repo, p])? {
          new.push((p.clone(), item));
        }
      }
    }
    let dir = root.dir().display().to_string();
    if new.is_empty() {
      let stored: Option<String> = self
        .conn
        .prepare_cached("SELECT dir FROM roots WHERE repo = ?1")?
        .query_row([&repo], |r| r.get(0))
        .optional()?;
      if stored.as_deref() == Some(dir.as_str()) {
        return Ok(RefreshReport::default());
      }
    }
    self.index_files(root, &dir, new.iter(), &[], origin)
  }

  /// Applies an incremental `ScanDelta` produced by `cache.scan(root)` without
  /// re-reading all rows of `files` when `cache` is already reconciled with
  /// this index and no external SQLite writer changed `data_version`.
  pub fn refresh_cached(
    &mut self,
    root: &RecordRoot,
    cache: &mut ScanCache,
    delta: &ScanDelta,
    origin: Option<&str>,
  ) -> Result<RefreshReport> {
    let repo = root.repo().to_string();
    let cur_dv = self.data_version()?;
    let cur_rgen = self.repo_gen(&repo);
    let expected = Some((self.id, cur_rgen, cur_dv));
    if !delta.full && cache.synced == expected {
      if delta.added.is_empty() && delta.removed.is_empty() {
        return Ok(RefreshReport::default());
      }
      let mut new = Vec::new();
      let mut gone = Vec::new();
      {
        let mut st = self
          .conn
          .prepare_cached("SELECT 1 FROM files WHERE repo = ?1 AND path = ?2")?;
        for p in &delta.added {
          let Some(item) = ItemPath::parse(p) else {
            continue;
          };
          if !st.exists(params![repo, p])? {
            new.push((p.clone(), item));
          }
        }
        for p in &delta.removed {
          if !root.dir().join(p.as_str()).exists() && st.exists(params![repo, p])? {
            gone.push(p.clone());
          }
        }
      }
      if new.is_empty() && gone.is_empty() {
        return Ok(RefreshReport::default());
      }
      let dir = root.dir().display().to_string();
      let report = match self.index_files(root, &dir, new.iter(), &gone, origin) {
        Ok(r) => r,
        Err(e) => {
          cache.synced = None;
          return Err(e);
        }
      };
      cache.synced = Some((self.id, self.repo_gen(&repo), self.data_version()?));
      return Ok(report);
    }

    // Full reconciliation (first scan, or after reset / forget / external
    // SQLite write). Leave `self.fingerprints` intact so `poll_changes` still
    // detects external SQLite writes on tracked repositories.
    let scanned = Scanned {
      paths: cache.all_paths(),
    };
    let report = match self.refresh_scanned(root, &scanned, origin) {
      Ok(r) => r,
      Err(e) => {
        cache.synced = None;
        return Err(e);
      }
    };
    cache.synced = Some((self.id, self.repo_gen(&repo), self.data_version()?));
    Ok(report)
  }

  /// What a root holds on disk, for `refresh_scanned`: the slow part of
  /// a refresh (the walk of every directory), which needs no index, so a
  /// caller sharing the index (behind a lock) does it without holding it.
  /// A directory gone meanwhile (a thread purged) is skipped.
  pub fn scan(root: &RecordRoot) -> Result<Scanned> {
    let mut paths = Vec::new();
    for top in ["records", "threads"] {
      let dir = root.dir().join(top);
      let Ok(entries) = std::fs::read_dir(&dir) else {
        continue;
      };
      for sub in entries {
        let sub = sub.at(&dir)?;
        if !sub.file_type().at(&sub.path())?.is_dir() {
          continue;
        }
        let sub_name = sub.file_name();
        let Some(sub_name) = sub_name.to_str() else {
          continue;
        };
        let files = match std::fs::read_dir(sub.path()) {
          Ok(f) => f,
          Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
          Err(e) => return Err(e).at(&sub.path()),
        };
        for file in files {
          let file = file.at(&sub.path())?;
          let name = file.file_name();
          let Some(name) = name.to_str() else { continue };
          // Parsed (`ItemPath::parse`) only when not indexed yet: a known
          // path was when it was indexed.
          paths.push(format!("{top}/{sub_name}/{name}"));
        }
      }
    }
    // Sorted by path, as `RecordRoot::scan` is (files are indexed in that
    // order); the paths are made once, not again for each comparison.
    paths.sort_unstable();
    Ok(Scanned { paths })
  }

  /// `refresh_from`, with what a `scan` of the root found: files it lists
  /// that are not indexed are, and indexed files it does not list are
  /// dropped. The scan may be older than what the index has (another
  /// refresh ran in between): a file it lists that is gone by now is
  /// skipped, and one it does not list is dropped only if it is gone from
  /// disk; the next refresh catches up.
  pub fn refresh_scanned(
    &mut self,
    root: &RecordRoot,
    scanned: &Scanned,
    origin: Option<&str>,
  ) -> Result<RefreshReport> {
    let repo = root.repo().to_string();
    let known: HashSet<String> = {
      let mut st = self
        .conn
        .prepare_cached("SELECT path FROM files WHERE repo = ?1")?;
      st.query_map([&repo], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?
    };
    // Known paths were parsed when indexed; only the others are, and
    // those that do not fit the layout are left out.
    let mut listed = 0;
    let mut new = Vec::new();
    for p in &scanned.paths {
      if known.contains(p) {
        listed += 1;
      } else if let Some(item) = ItemPath::parse(p) {
        new.push((p.clone(), item));
      }
    }
    // Paths are unique on disk: every known one listed when as many are.
    let gone: Vec<String> = if listed == known.len() {
      Vec::new()
    } else {
      let present: HashSet<&str> = scanned.paths.iter().map(String::as_str).collect();
      known
        .iter()
        .filter(|p| !present.contains(p.as_str()) && !root.dir().join(p.as_str()).exists())
        .cloned()
        .collect()
    };
    let dir = root.dir().display().to_string();
    if new.is_empty() && gone.is_empty() {
      // Nothing new, nothing gone, the root where it was: no write, so
      // other connections' `data_version` (what a TUI watches) stays.
      let stored: Option<String> = self
        .conn
        .prepare_cached("SELECT dir FROM roots WHERE repo = ?1")?
        .query_row([&repo], |r| r.get(0))
        .optional()?;
      if stored.as_deref() == Some(dir.as_str()) {
        return Ok(RefreshReport::default());
      }
    }
    self.index_files(root, &dir, new.iter(), &gone, origin)
  }

  /// Seals every open turn of `root` (`RecordRoot::seal_all_segments`) and indexes the
  /// segments sealed, without a scan of the root: one holding the index
  /// (behind its lock) while it does so keeps a reader that takes the
  /// indexed segments and the open one together from seeing neither.
  /// Returns how many were sealed.
  pub fn seal_open(&mut self, root: &RecordRoot) -> Result<usize> {
    // One thread failing to seal leaves the others sealed: index those,
    // then tell of it.
    let (sealed, result) = root.seal_each();
    let sealed: Vec<(String, ItemPath)> = sealed
      .into_iter()
      .map(|(thread, segment)| {
        let item = ItemPath::Segment { thread, segment };
        (item.to_string(), item)
      })
      .collect();
    if sealed.is_empty() {
      return result.map(|()| 0);
    }
    let repo = root.repo().to_string();
    let mut new = Vec::new();
    {
      let mut st = self
        .conn
        .prepare_cached("SELECT 1 FROM files WHERE repo = ?1 AND path = ?2")?;
      for s in &sealed {
        if !st.exists(params![repo, s.0])? {
          new.push(s);
        }
      }
    }
    let dir = root.dir().display().to_string();
    self.index_files(root, &dir, new.into_iter(), &[], None)?;
    result.map(|()| sealed.len())
  }

  /// Indexes `new` files of `root` (read, parsed, hashed) and drops
  /// `gone` ones, in one transaction; the change feed is told.
  fn index_files<'a>(
    &mut self,
    root: &RecordRoot,
    dir: &str,
    new: impl Iterator<Item = &'a (String, ItemPath)>,
    gone: &[String],
    origin: Option<&str>,
  ) -> Result<RefreshReport> {
    let repo = root.repo().to_string();
    let mut report = RefreshReport::default();
    let tx = self.conn.transaction()?;
    tx.execute(
      "INSERT INTO roots(repo, dir) VALUES (?1, ?2) ON CONFLICT(repo) DO UPDATE SET dir = ?2",
      params![repo, dir],
    )?;
    for gone in gone {
      remove_path(&tx, &repo, gone)?;
      report.removed += 1;
    }
    let mut added = Vec::new();
    for (path, item) in new {
      let path = path.clone();
      let bytes = match root.read(item) {
        Ok(b) => b,
        // Gone since the scan (a thread purged): the next refresh drops it.
        Err(Error::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => continue,
        Err(e) => return Err(e),
      };
      let parsed = std::str::from_utf8(&bytes)
        .map_err(|_| "not UTF-8".to_owned())
        .and_then(|text| match item {
          ItemPath::Record(id) => match Record::parse(text) {
            Ok(r) if &r.id == id => Ok(Some(Parsed::Record(Box::new(r)))),
            Ok(r) => Err(format!("holds record {}", r.id)),
            Err(FormatError::Version(_)) => Ok(None),
            Err(e) => Err(e.to_string()),
          },
          ItemPath::Segment { thread, segment } => match Segment::parse(text) {
            Ok(s) if &s.header.segment == segment && &s.header.thread == thread => {
              Ok(Some(Parsed::Segment(Box::new(s))))
            }
            Ok(_) => Err("IDs do not match the path".to_owned()),
            Err(FormatError::Version(_)) => Ok(None),
            Err(e) => Err(e.to_string()),
          },
        });
      match parsed {
        Err(why) => {
          root.quarantine(item)?;
          report.quarantined.push((path, why));
          continue;
        }
        Ok(None) => report.newer.push(path.clone()),
        Ok(Some(Parsed::Record(r))) => {
          insert_record(&tx, &repo, &path, &r)?;
          report.records += 1;
        }
        Ok(Some(Parsed::Segment(s))) => {
          insert_segment(&tx, &repo, &path, &s)?;
          report.segments += 1;
        }
      }
      let hash = *BlobHash::of(&bytes).0.as_bytes();
      tx.execute(
        "INSERT OR REPLACE INTO files(repo, path, hash) VALUES (?1, ?2, ?3)",
        params![repo, path, hash.as_slice()],
      )?;
      added.push(Item { key: path, hash });
    }
    tx.commit()?;
    if report.removed > 0 {
      self.fingerprints.remove(&repo);
    } else if let Some(f) = self.fingerprints.get_mut(&repo) {
      for item in &added {
        f.add(item);
      }
    }
    if !added.is_empty() || report.removed > 0 {
      self.feed.emit(&Change {
        repo: root.repo().clone(),
        added: added.into_iter().map(|i| i.key).collect(),
        removed: report.removed,
        origin: origin.map(str::to_owned),
      });
    }
    Ok(report)
  }

  /// The sync item set of a repository, from the hashes already known.
  pub fn items(&self, repo: &RepoId) -> Result<ItemSet> {
    let mut st = self
      .conn
      .prepare("SELECT path, hash FROM files WHERE repo = ?1")?;
    let items = st
      .query_map([repo.as_str()], |r| {
        let hash: Vec<u8> = r.get(1)?;
        Ok(Item {
          key: r.get(0)?,
          hash: hash.try_into().unwrap_or([0; 32]),
        })
      })?
      .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(ItemSet::new(items))
  }

  pub fn record(&self, id: &RecordId) -> Result<Option<IndexedRecord>> {
    Ok(
      self
        .conn
        .prepare_cached(&format!("{SELECT_RECORD} WHERE id = ?1"))?
        .query_row([id.as_str()], row_record)
        .optional()?,
    )
  }

  /// Records of a kind (all when `None`), oldest first.
  pub fn records(&self, kind: Option<&str>) -> Result<Vec<IndexedRecord>> {
    // Two statements: `?1 IS NULL OR kind = ?1` cannot use `records_kind`
    // (the plan is made before the value is known), so every kind's read
    // scanned the whole table: the 8,000 records of a year, for the few
    // projects a live view asks for on each of its rows.
    let rows = match kind {
      Some(k) => self
        .conn
        .prepare_cached(RECORDS_OF_KIND)?
        .query_map([k], row_record)?
        .collect::<rusqlite::Result<_>>()?,
      None => self
        .conn
        .prepare_cached(&format!("{SELECT_RECORD} ORDER BY created, id"))?
        .query_map([], row_record)?
        .collect::<rusqlite::Result<_>>()?,
    };
    Ok(rows)
  }

  /// Record IDs of a kind, oldest first. Reads only the `records_kind` index
  /// without loading or parsing `fields` JSON.
  pub fn record_ids(&self, kind: &str) -> Result<Vec<RecordId>> {
    let mut st = self
      .conn
      .prepare_cached("SELECT id FROM records WHERE kind = ?1 ORDER BY created, id")?;
    let rows = st.query_map([kind], |r| record_id(r.get(0)?))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
  }

  /// Visits `(id, fields_json)` of every record of `kind` one row at a time,
  /// without materializing all rows or parsing `fields` JSON up front.
  pub fn visit_record_fields(
    &self,
    kind: &str,
    mut visit: impl FnMut(RecordId, &str),
  ) -> Result<()> {
    let mut st = self
      .conn
      .prepare_cached("SELECT id, fields FROM records WHERE kind = ?1 ORDER BY created, id")?;
    let mut rows = st.query([kind])?;
    while let Some(row) = rows.next()? {
      let id = record_id(row.get(0)?)?;
      let fields = row.get_ref(1)?.as_str().map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(1, rusqlite::types::Type::Text, Box::new(e))
      })?;
      visit(id, fields);
    }
    Ok(())
  }

  /// Visits `(id, fields_json)` for each ID in `ids` present in the index,
  /// one row at a time.
  pub fn visit_record_fields_by_ids(
    &self,
    ids: &[RecordId],
    mut visit: impl FnMut(RecordId, &str),
  ) -> Result<()> {
    if ids.is_empty() {
      return Ok(());
    }
    let mut st = self
      .conn
      .prepare_cached("SELECT fields FROM records WHERE id = ?1")?;
    for id in ids {
      let mut rows = st.query([id.as_str()])?;
      if let Some(row) = rows.next()? {
        let fields = row.get_ref(0)?.as_str().map_err(|e| {
          rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
        })?;
        visit(id.clone(), fields);
      }
    }
    Ok(())
  }

  /// Drops cached `records_shared` snapshots and asks SQLite to release as
  /// much page-cache memory as possible (e.g. when an app enters the
  /// background or receives a memory warning).
  pub fn shrink_memory(&self) {
    let mut kept = self.kept.borrow_mut();
    kept.stamp = None;
    kept.kinds.clear();
    kept.kinds.shrink_to_fit();
    kept.set_targets.clear();
    kept.set_targets.shrink_to_fit();
    kept.deleted = None;
    drop(kept);
    let _ = self.conn.execute_batch("PRAGMA shrink_memory;");
  }

  /// `records(Some(kind))`, shared: read once and kept until the index
  /// changes (a write here, or another connection's), for the readers that
  /// ask for the same kind again and again (a list asks for the `place`
  /// records once per place it counts, and each holds its skills whole).
  /// SQLite reads a large value's overflow pages from the file every time,
  /// past its page cache, so `records` of such a kind reads megabytes each
  /// call however large the cache.
  pub fn records_shared(&self, kind: &str) -> Result<Arc<Vec<IndexedRecord>>> {
    if !self.conn.is_autocommit() {
      return Ok(Arc::new(self.records(Some(kind))?));
    }
    let stamp = self.stamp()?;
    {
      let mut kept = self.kept.borrow_mut();
      kept.sync(stamp);
      if let Some(v) = kept.kinds.get(kind) {
        return Ok(v.clone());
      }
    }
    let v = Arc::new(self.records(Some(kind))?);
    let mut kept = self.kept.borrow_mut();
    kept.sync(stamp);
    kept.kinds.insert(kind.to_owned(), v.clone());
    Ok(v)
  }

  /// Target IDs that have at least one `set` record for `field`, cached until
  /// the index changes: lets bulk list queries skip `current_value` for the
  /// vast majority of threads that have never had that field set.
  fn set_targets(&self, field: &str) -> Result<Arc<HashSet<RecordId>>> {
    let autocommit = self.conn.is_autocommit();
    let stamp = if autocommit {
      let s = self.stamp()?;
      let mut kept = self.kept.borrow_mut();
      kept.sync(s);
      if let Some(v) = kept.set_targets.get(field) {
        return Ok(v.clone());
      }
      Some(s)
    } else {
      None
    };
    let mut st = self.conn.prepare_cached(
      "SELECT DISTINCT e.dst
       FROM records r JOIN edges e ON e.src = r.id
       WHERE r.kind = ?1 AND e.rel = 'target'
         AND json_extract(r.fields, '$.field') = ?2",
    )?;
    let rows = st.query_map(params![kinds::SET, field], |r| r.get::<_, String>(0))?;
    let set: HashSet<RecordId> = rows
      .collect::<rusqlite::Result<Vec<_>>>()?
      .into_iter()
      .filter_map(|s| s.parse().ok())
      .collect();
    let v = Arc::new(set);
    if let Some(s) = stamp {
      let mut kept = self.kept.borrow_mut();
      kept.sync(s);
      kept.set_targets.insert(field.to_owned(), v.clone());
    }
    Ok(v)
  }

  /// Unclaimed assignments targeting `node` (by `node` or `host`), oldest
  /// first: excludes any assignment that already has a `thread` (`assignment`
  /// edge) or `claim` (`claims` edge), and any non-continue, non-room-round
  /// assignment with a `cancelled` or `failed` `report` (`assignment` edge).
  pub fn unclaimed_assignments(&self, node: &str) -> Result<Vec<IndexedRecord>> {
    let mut st = self.conn.prepare_cached(
      "SELECT a.id, a.repo, a.path, a.kind, a.created, a.node, a.by_user, a.run, a.title, a.fields
       FROM records a
       WHERE a.kind = ?1
         AND (json_extract(a.fields, '$.node') = ?2 OR json_extract(a.fields, '$.host') = ?2)
         AND NOT EXISTS (
           SELECT 1 FROM edges e JOIN records t ON t.id = e.src
           WHERE e.dst = a.id AND e.rel = 'assignment' AND t.kind = ?3
         )
         AND NOT EXISTS (
           SELECT 1 FROM edges e JOIN records c ON c.id = e.src
           WHERE e.dst = a.id AND e.rel = 'claims' AND c.kind = ?4
         )
         AND (
           json_type(a.fields, '$.continue') = 'true'
           OR json_type(a.fields, '$.room_round') = 'true'
           OR NOT EXISTS (
             SELECT 1 FROM edges e JOIN records r ON r.id = e.src
             WHERE e.dst = a.id AND e.rel = 'assignment' AND r.kind = ?5
               AND json_extract(r.fields, '$.outcome') IN ('cancelled', 'failed')
           )
         )
       ORDER BY a.created, a.id",
    )?;
    let rows = st.query_map(
      params![
        kinds::ASSIGNMENT,
        node,
        kinds::THREAD,
        kinds::CLAIM,
        kinds::REPORT
      ],
      row_record,
    )?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
  }

  /// What moves whenever the index changes: `PRAGMA data_version` (other
  /// connections' commits) and this connection's own changes.
  pub(crate) fn stamp(&self) -> Result<(i64, u64)> {
    Ok((self.data_version()?, self.conn.total_changes()))
  }

  /// Where the records and segments stand: their counts and largest
  /// rowids (`[records, max, segments, max]`), for a reader that follows
  /// what came in since (`records_since`, `segment_threads_since`): rows
  /// are only added, so a count that is not the last one plus what came
  /// since says rows were removed or replaced.
  pub fn cursor(&self) -> Result<[i64; 4]> {
    let (a, b) = self.conn.query_row(
      "SELECT COUNT(*), COALESCE(MAX(rowid), 0) FROM records",
      [],
      |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let (c, d) = self.conn.query_row(
      "SELECT COUNT(*), COALESCE(MAX(rowid), 0) FROM segments",
      [],
      |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok([a, b, c, d])
  }

  /// The records indexed after rowid `after`, with their kind, oldest first.
  pub fn records_since(&self, after: i64) -> Result<Vec<(RecordId, String)>> {
    let mut st = self
      .conn
      .prepare_cached("SELECT id, kind FROM records WHERE rowid > ?1 ORDER BY rowid")?;
    let rows = st.query_map([after], |r| Ok((record_id(r.get(0)?)?, r.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
  }

  /// The threads of the segments indexed after rowid `after`.
  pub fn segment_threads_since(&self, after: i64) -> Result<Vec<RecordId>> {
    let mut st = self
      .conn
      .prepare_cached("SELECT DISTINCT thread FROM segments WHERE rowid > ?1")?;
    let rows = st.query_map([after], |r| record_id(r.get(0)?))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
  }

  /// Every edge, for the graph.
  pub fn edges(&self) -> Result<Vec<Edge>> {
    self.query_edges(
      "SELECT src, rel, dst, dst_sub, dst_repo, created, derived FROM edges ORDER BY created",
      [],
    )
  }

  pub fn edges_from(&self, id: &RecordId) -> Result<Vec<Edge>> {
    self.query_edges(
            "SELECT src, rel, dst, dst_sub, dst_repo, created, derived FROM edges WHERE src = ?1 ORDER BY rel",
            [id.as_str()],
        )
  }

  pub fn edges_to(&self, id: &RecordId) -> Result<Vec<Edge>> {
    self.query_edges(
            "SELECT src, rel, dst, dst_sub, dst_repo, created, derived FROM edges WHERE dst = ?1 ORDER BY created",
            [id.as_str()],
        )
  }

  fn query_edges<P: rusqlite::Params>(&self, sql: &str, p: P) -> Result<Vec<Edge>> {
    let mut st = self.conn.prepare_cached(sql)?;
    let rows = st.query_map(p, |r| {
      let sub: String = r.get(3)?;
      let repo: Option<String> = r.get(4)?;
      Ok(Edge {
        src: record_id(r.get(0)?)?,
        rel: r.get(1)?,
        dst: Ref {
          repo: repo.and_then(|s| s.parse().ok()),
          id: record_id(r.get(2)?)?,
          sub: (!sub.is_empty()).then_some(sub),
        },
        created: from_ms(r.get(5)?),
        derived: r.get(6)?,
      })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
  }

  /// Records of `kind` with an edge `rel` to `dst` (and `sub`, if given),
  /// oldest first.
  pub fn sources(
    &self,
    kind: &str,
    rel: &str,
    dst: &RecordId,
    sub: Option<&str>,
  ) -> Result<Vec<IndexedRecord>> {
    // From the edges to the records (`CROSS JOIN` keeps that order): with
    // `kind = ?1 AND id IN (…)` SQLite walked every record of the kind
    // through `records_kind` and tested each against the list, so a
    // field's current value read all 1,600 `set` records, and a live view
    // did that for each field of each of its rows.
    let mut st = self.conn.prepare_cached(SOURCES)?;
    let mut out: Vec<IndexedRecord> = st
      .query_map(params![kind, rel, dst.as_str(), sub], row_record)?
      .collect::<rusqlite::Result<_>>()?;
    // A record with edges to several of `dst`'s items comes once per edge
    // (side by side, by the order), where the `IN` gave it once.
    out.dedup_by(|a, b| a.id == b.id);
    Ok(out)
  }

  /// The current value of a mutable field (docs/records.md §6): follow the
  /// supersedes chain of its `set` records; concurrent heads resolve to the
  /// latest, flagged as a conflict.
  pub fn current_value(&self, target: &RecordId, field: &str) -> Result<Option<SetValue>> {
    self.value_of(target, field, false)
  }

  /// The current value of a field only the user sets (a thread's
  /// read-only mode): `set` records written by anything else (an agent's
  /// run, a node on its own) do not count.
  pub fn current_user_value(&self, target: &RecordId, field: &str) -> Result<Option<SetValue>> {
    self.value_of(target, field, true)
  }

  fn value_of(&self, target: &RecordId, field: &str, by_user: bool) -> Result<Option<SetValue>> {
    let all: Vec<IndexedRecord> = self
      .sources(kinds::SET, "target", target, None)?
      .into_iter()
      .filter(|r| r.fields.get("field").and_then(Json::as_str) == Some(field))
      .collect();
    if all.is_empty() {
      return Ok(None);
    }
    let counts = |r: &IndexedRecord| !by_user || (r.by_user && r.run.is_none());
    let sets: Vec<&IndexedRecord> = all.iter().filter(|r| counts(r)).collect();
    if sets.is_empty() {
      return Ok(None);
    }
    // What each `set` supersedes. A counted `set` also supersedes what the
    // ones it supersedes that do not count (an agent's, when only the
    // user's count) superseded in turn: the user replacing an agent's
    // ignored switch replaces the user's switch under it, whatever the
    // two timestamps say.
    let mut supersedes: std::collections::HashMap<&str, Vec<String>> =
      std::collections::HashMap::new();
    {
      let mut st = self
        .conn
        .prepare_cached("SELECT dst FROM edges WHERE src = ?1 AND rel = 'supersedes'")?;
      for s in &all {
        let mut dsts = Vec::new();
        for d in st.query_map([s.id.as_str()], |r| r.get::<_, String>(0))? {
          dsts.push(d?);
        }
        supersedes.insert(s.id.as_str(), dsts);
      }
    }
    let counted: HashSet<&str> = sets.iter().map(|s| s.id.as_str()).collect();
    let superseded: HashSet<String> = {
      let mut out = HashSet::new();
      for s in &sets {
        let mut todo: Vec<String> = supersedes[s.id.as_str()].clone();
        while let Some(d) = todo.pop() {
          if !out.insert(d.clone()) {
            continue;
          }
          if !counted.contains(d.as_str())
            && let Some(more) = supersedes.get(d.as_str())
          {
            todo.extend(more.iter().cloned());
          }
        }
      }
      out
    };
    let heads: Vec<&IndexedRecord> = sets
      .iter()
      .copied()
      .filter(|s| !superseded.contains(s.id.as_str()))
      .collect();
    let Some(winner) = heads
      .iter()
      .max_by(|a, b| (a.created, &a.id).cmp(&(b.created, &b.id)))
    else {
      return Ok(None);
    };
    Ok(Some(SetValue {
      value: winner.fields.get("value").cloned().unwrap_or(Json::Null),
      record: winner.id.clone(),
      conflict: heads.len() > 1,
    }))
  }

  /// A record's title: the current `set` of `title`, else its heading.
  pub fn title(&self, id: &RecordId) -> Result<Option<String>> {
    if let Some(v) = self.current_value(id, "title")?
      && let Some(s) = v.value.as_str()
    {
      return Ok(Some(s.to_owned()));
    }
    Ok(self.record(id)?.and_then(|r| r.title))
  }

  pub fn question_answered(&self, question: &Ref) -> Result<bool> {
    Ok(
      !self
        .sources(
          kinds::ANSWER,
          "answers",
          &question.id,
          Some(question.sub.as_deref().unwrap_or("")),
        )?
        .is_empty(),
    )
  }

  /// A run has ended when a report on it says `final = true`.
  pub fn run_ended(&self, run: &RecordId) -> Result<bool> {
    Ok(
      self
        .sources(kinds::REPORT, "run", run, None)?
        .iter()
        .any(|r| r.fields.get("final").and_then(Json::as_bool) == Some(true)),
    )
  }

  pub fn finding_status(&self, finding: &Ref) -> Result<FindingStatus> {
    let sub = finding.sub.as_deref().unwrap_or("");
    let verifications = self.sources(kinds::VERIFICATION, "verifies", &finding.id, Some(sub))?;
    let latest = verifications
      .iter()
      .max_by(|a, b| (a.created, &a.id).cmp(&(b.created, &b.id)));
    match latest
      .and_then(|v| v.fields.get("result"))
      .and_then(Json::as_str)
    {
      Some("verified") => return Ok(FindingStatus::Verified),
      Some("still-failing") => return Ok(FindingStatus::StillFailing),
      _ => {}
    }
    if !self
      .sources(kinds::RESOLUTION, "addresses", &finding.id, Some(sub))?
      .is_empty()
    {
      return Ok(FindingStatus::Addressed);
    }
    Ok(FindingStatus::Open)
  }

  pub fn assignment_status(
    &self,
    assignment: &RecordId,
    now: Timestamp,
  ) -> Result<AssignmentStatus> {
    let mut claims = self.sources(kinds::CLAIM, "claims", assignment, None)?;
    let mut i = 0;
    while i < claims.len() {
      let renewals = self.sources(kinds::CLAIM, "renews", &claims[i].id.clone(), None)?;
      claims.extend(renewals);
      i += 1;
    }
    let best = claims
      .iter()
      .filter_map(|c| {
        let until = c
          .fields
          .get("lease_until")?
          .as_str()?
          .parse::<Timestamp>()
          .ok()?;
        Some((until, c.node.clone()))
      })
      .max();
    Ok(match best {
      None => AssignmentStatus::Unclaimed,
      Some((until, node)) if until > now => AssignmentStatus::Claimed { node, until },
      Some((until, node)) => AssignmentStatus::Expired { node, until },
    })
  }

  /// Spending of a task's runs: (USD, tokens).
  pub fn task_usage(&self, task: &RecordId) -> Result<(f64, u64)> {
    let runs = self.sources(kinds::RUN, "task", task, None)?;
    let mut st = self.conn.prepare(
            "SELECT COALESCE(SUM(usd), 0), COALESCE(SUM(input_tokens + output_tokens), 0) FROM usage WHERE thread = ?1",
        )?;
    let (mut usd, mut tokens) = (0.0, 0u64);
    for run in &runs {
      let (u, t): (f64, i64) = st.query_row([run.id.as_str()], |r| Ok((r.get(0)?, r.get(1)?)))?;
      usd += u;
      tokens += t as u64;
    }
    Ok((usd, tokens))
  }

  /// docs/records.md §8: closed, then waiting, over budget, running, to
  /// review, open.
  pub fn task_status(&self, task: &RecordId) -> Result<TaskStatus> {
    let closes = self.sources(kinds::CLOSE, "closes", task, None)?;
    if let Some(c) = closes
      .iter()
      .max_by(|a, b| (a.created, &a.id).cmp(&(b.created, &b.id)))
    {
      return Ok(match c.fields.get("result").and_then(Json::as_str) {
        Some("dropped") => TaskStatus::Dropped,
        Some("failed") => TaskStatus::Failed,
        _ => TaskStatus::Done,
      });
    }
    let runs = self.sources(kinds::RUN, "task", task, None)?;
    let mut questions = self.sources(kinds::QUESTION, "task", task, None)?;
    for run in &runs {
      questions.extend(self.sources(kinds::QUESTION, "run", &run.id, None)?);
    }
    for q in &questions {
      if !self.question_answered(&Ref::to(q.id.clone()))? {
        return Ok(TaskStatus::Waiting);
      }
    }
    if let Some(task_record) = self.record(task)?
      && let Some(budget) = task_record.fields.get("budget")
    {
      let (usd, tokens) = self.task_usage(task)?;
      let over_usd = budget
        .get("usd")
        .and_then(Json::as_f64)
        .is_some_and(|b| usd > b);
      let over_tokens = budget
        .get("tokens")
        .and_then(Json::as_u64)
        .is_some_and(|b| tokens > b);
      if over_usd || over_tokens {
        return Ok(TaskStatus::OverBudget);
      }
    }
    if runs.is_empty() {
      return Ok(TaskStatus::Open);
    }
    for run in &runs {
      if !self.run_ended(&run.id)? {
        return Ok(TaskStatus::Running);
      }
    }
    Ok(TaskStatus::ToReview)
  }

  /// What is blocked on the user (design §2.3): open questions, findings
  /// still failing, tasks over budget.
  pub fn attention(&self) -> Result<Vec<AttentionItem>> {
    let mut out: Vec<AttentionItem> = self
      .open_questions()?
      .into_iter()
      .map(|(id, title)| AttentionItem::Question { id, title })
      .collect();
    let findings: Vec<(String, String)> = {
      let mut st = self.conn.prepare(
        "SELECT DISTINCT dst, dst_sub FROM edges WHERE rel = 'verifies' AND dst_sub != ''",
      )?;
      st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?
    };
    for (dst, sub) in findings {
      let Ok(id) = dst.parse() else { continue };
      let finding = Ref::item(id, &sub)?;
      if self.finding_status(&finding)? == FindingStatus::StillFailing {
        out.push(AttentionItem::Finding { finding });
      }
    }
    for t in self.records(Some(kinds::TASK))? {
      if self.task_status(&t.id)? == TaskStatus::OverBudget {
        out.push(AttentionItem::OverBudget { task: t.id });
      }
    }
    Ok(out)
  }

  /// The questions no answer answers, the oldest first, with their
  /// titles: `attention`'s first part alone, for a reader that shows only
  /// those (the phone's approvals, read every few seconds), without the
  /// findings and tasks.
  pub fn open_questions(&self) -> Result<Vec<(RecordId, Option<String>)>> {
    self.first_open_questions(u32::MAX)
  }

  /// Limit before resolving titles and loading any question details.
  pub fn first_open_questions(&self, limit: u32) -> Result<Vec<(RecordId, Option<String>)>> {
    // In one query (one per question took 37 ms of a TUI's every refresh
    // with 465 of them). Probe by destination: SQLite otherwise picked
    // edges_rel and scanned every answer for each question (~300 ms for
    // 3,000 questions instead of 2 ms).
    let open: Vec<String> = {
      let mut st = self.conn.prepare(
        "SELECT q.id FROM records q WHERE q.kind = ?1 AND NOT EXISTS (
           SELECT 1 FROM edges e INDEXED BY edges_dst CROSS JOIN records a ON a.id = e.src
           WHERE e.dst = q.id AND e.rel = 'answers' AND e.dst_sub = '' AND a.kind = ?2)
         ORDER BY q.created, q.id LIMIT ?3",
      )?;
      st.query_map((kinds::QUESTION, kinds::ANSWER, limit), |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?
    };
    let mut out = Vec::new();
    for id in open {
      let Ok(id) = id.parse::<RecordId>() else {
        continue;
      };
      out.push((id.clone(), self.title(&id)?));
    }
    Ok(out)
  }

  /// Attachments of a record: what a phone fetches lazily.
  pub fn attachments(&self, id: &RecordId) -> Result<Vec<Attachment>> {
    let mut st = self
      .conn
      .prepare("SELECT hash, type, name, bytes FROM attachments WHERE record = ?1")?;
    let rows = st.query_map([id.as_str()], |r| {
      Ok((
        r.get::<_, String>(0)?,
        r.get(1)?,
        r.get(2)?,
        r.get::<_, i64>(3)?,
      ))
    })?;
    let mut out = Vec::new();
    for row in rows {
      let (hash, media_type, name, bytes) = row?;
      out.push(Attachment {
        hash: hash.parse()?,
        media_type,
        name,
        bytes: bytes as u64,
      });
    }
    Ok(out)
  }

  /// The user's nodes admitted by `peer` records and not revoked since
  /// (docs/records.md §7): the shared part of every node's allowlist.
  pub fn peer_records(&self) -> Result<Vec<IndexedRecord>> {
    let mut out = Vec::new();
    for r in self.records(Some(kinds::PEER))? {
      if self
        .sources(kinds::REVOKE, "revokes", &r.id, None)?
        .is_empty()
      {
        out.push(r);
      }
    }
    Ok(out)
  }

  /// The v1 `peer` records not revoked, as (name, endpoint): only those
  /// with both as text, in one query (a home workspace flooded with
  /// `peer` records of other shapes costs a scan, not a query each).
  pub fn v1_peer_endpoints(&self, home: &RepoId) -> Result<Vec<(String, String)>> {
    let mut st = self.conn.prepare_cached(
      "SELECT json_extract(r.fields, '$.name'), json_extract(r.fields, '$.endpoint')
       FROM records r
       WHERE r.kind = ?1 AND r.repo = ?3
         AND json_type(r.fields, '$.name') = 'text'
         AND json_type(r.fields, '$.endpoint') = 'text'
         AND NOT EXISTS (
           SELECT 1 FROM edges e CROSS JOIN records s ON s.id = e.src
           WHERE e.dst = r.id AND e.rel = 'revokes' AND s.kind = ?2)
       ORDER BY r.created, r.id",
    )?;
    let out = st
      .query_map(params![kinds::PEER, kinds::REVOKE, home.as_str()], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
      })?
      .collect::<rusqlite::Result<_>>()?;
    Ok(out)
  }

  /// Each text value of `field` in the records of `kind` held in `repo`,
  /// one row at a time (trust records: design §2.6, Peer identity v2): `f`
  /// gets the value's length in bytes and the value itself only when it is
  /// at most `max` bytes, so an oversized value is never read into memory.
  /// `f` returns false to stop. Records without the field, or with another
  /// type there, are skipped.
  pub fn each_text_field(
    &self,
    repo: &RepoId,
    kind: &str,
    field: &str,
    max: usize,
    mut f: impl FnMut(usize, Option<&str>) -> bool,
  ) -> Result<()> {
    self
      .each_text_field_after(repo, kind, field, max, 0, |_, len, v| f(len, v))
      .map(|_| ())
  }

  /// `each_text_field`, only of the rows indexed after row `after` (the
  /// highest row a previous call returned: a reader of trust records goes
  /// on from where it stopped instead of reading them all again), in row
  /// order; `f` also gets each row's number. Returns the highest row read.
  /// Row numbers are the index's own: a rebuilt index numbers anew, so a
  /// reader also reads everything again from time to time.
  pub fn each_text_field_after(
    &self,
    repo: &RepoId,
    kind: &str,
    field: &str,
    max: usize,
    after: i64,
    mut f: impl FnMut(i64, usize, Option<&str>) -> bool,
  ) -> Result<i64> {
    let path = format!("$.\"{}\"", field.replace('"', ""));
    let mut stmt = self.conn.prepare_cached(
      "SELECT r, length(CAST(v AS BLOB)),
              CASE WHEN length(CAST(v AS BLOB)) <= ?4 THEN v END
       FROM (SELECT rowid AS r, json_extract(fields, ?3) AS v FROM records
             WHERE kind = ?1 AND repo = ?2 AND rowid > ?5 AND json_type(fields, ?3) = 'text')
       ORDER BY r",
    )?;
    let mut rows = stmt.query(rusqlite::params![
      kind,
      repo.as_str(),
      path,
      max as i64,
      after
    ])?;
    let mut last = after;
    while let Some(row) = rows.next()? {
      let at: i64 = row.get(0)?;
      let len: i64 = row.get(1)?;
      let value: Option<String> = row.get(2)?;
      last = last.max(at);
      if !f(at, len.max(0) as usize, value.as_deref()) {
        break;
      }
    }
    Ok(last)
  }

  /// The highest row number of the records table (0 when empty).
  pub fn last_record_row(&self) -> Result<i64> {
    Ok(
      self
        .conn
        .query_row("SELECT COALESCE(MAX(rowid), 0) FROM records", [], |r| {
          r.get(0)
        })?,
    )
  }

  /// Threads by last activity (their newest segment, else their creation),
  /// newest first.
  pub fn threads(&self) -> Result<Vec<(IndexedRecord, Timestamp)>> {
    let out = self.threads_active()?;
    let pinned_targets = self.set_targets("pinned")?;
    // Pinned first (a `set` of `pinned`), then the latest.
    Ok(
      self
        .pinned_first(out, |r| {
          pinned_targets.contains(&r.id) && self.pinned(&r.id)
        })
        .into_iter()
        .map(|(r, t, _)| (r, t))
        .collect(),
    )
  }

  /// Latest segment timestamp per thread, in one pass.
  pub fn last_segment_times(&self) -> Result<HashMap<RecordId, Timestamp>> {
    let mut st = self
      .conn
      .prepare_cached("SELECT thread, MAX(created) FROM segments GROUP BY thread")?;
    let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
    let mut out = HashMap::new();
    for row in rows {
      let (thread, ts) = row?;
      if let Ok(id) = thread.parse() {
        out.insert(id, from_ms(ts));
      }
    }
    Ok(out)
  }

  /// Threads that have been compacted into a newer thread, in one pass.
  pub fn compacted_away(&self) -> Result<HashSet<RecordId>> {
    let mut st = self.conn.prepare_cached(
      "SELECT DISTINCT e.dst
       FROM records r JOIN edges e ON e.src = r.id
       WHERE r.kind = ?1
         AND json_type(r.fields, '$.compacted') = 'true'
         AND e.rel = 'continues'
         AND e.dst != r.id",
    )?;
    let rows = st.query_map([kinds::THREAD], |r| r.get::<_, String>(0))?;
    Ok(
      rows
        .collect::<rusqlite::Result<Vec<_>>>()?
        .into_iter()
        .filter_map(|s| s.parse().ok())
        .collect(),
    )
  }

  /// Counts of immutable segments and rewind records by thread. A change
  /// invalidates search even on out-of-order sync or equal timestamps.
  pub fn search_versions(&self) -> Result<HashMap<String, usize>> {
    let mut stmt = self
      .conn
      .prepare_cached("SELECT thread, count(*) FROM segments GROUP BY thread")?;
    let mut counts = stmt
      .query_map([], |r| Ok((r.get(0)?, r.get::<_, i64>(1)? as usize)))?
      .collect::<rusqlite::Result<HashMap<String, usize>>>()?;
    let mut rewinds = self.conn.prepare_cached("SELECT e.dst FROM records r JOIN edges e ON e.src = r.id WHERE r.kind = ?1 AND e.rel = 'thread'")?;
    for id in rewinds.query_map([kinds::REWIND], |r| r.get::<_, String>(0))? {
      *counts.entry(id?).or_default() += 1;
    }
    Ok(counts)
  }

  /// Every thread with its last activity (its newest segment, else its
  /// creation), in no order.
  fn threads_active(&self) -> Result<Vec<(IndexedRecord, Timestamp)>> {
    let latest = self.last_segment_times()?;
    let threads = self.records_shared(kinds::THREAD)?;
    let mut out = Vec::with_capacity(threads.len());
    for r in threads.iter() {
      let at = latest.get(&r.id).copied().unwrap_or(r.created);
      out.push((r.clone(), at));
    }
    Ok(out)
  }

  /// Whether a thread's own `pinned` is set.
  fn pinned(&self, thread: &RecordId) -> bool {
    self
      .current_value(thread, "pinned")
      .ok()
      .flatten()
      .is_some_and(|v| v.value.as_bool() == Some(true))
  }

  fn pinned_first(
    &self,
    threads: Vec<(IndexedRecord, Timestamp)>,
    pinned: impl Fn(&IndexedRecord) -> bool,
  ) -> Vec<(IndexedRecord, Timestamp, bool)> {
    let mut out: Vec<(IndexedRecord, Timestamp, bool)> = threads
      .into_iter()
      .map(|(r, at)| {
        let p = pinned(&r);
        (r, at, p)
      })
      .collect();
    out.sort_by(|a, b| (b.2, b.1, &b.0.id).cmp(&(a.2, a.1, &a.0.id)));
    out
  }

  /// The threads as lists show them (design §2.15, "One conversation"):
  /// `threads`, with each compaction chain as one row, its newest thread;
  /// the threads compacted into another are left out. Pinned first by
  /// `lineage_pinned`, then the latest.
  pub fn listed_threads(&self) -> Result<Vec<(IndexedRecord, Timestamp)>> {
    Ok(
      self
        .listed_with_pins()?
        .into_iter()
        .map(|(r, t, _)| (r, t))
        .collect(),
    )
  }

  /// As `listed_threads`, retaining the pin already resolved for sorting.
  pub fn listed_with_pins(&self) -> Result<Vec<(IndexedRecord, Timestamp, bool)>> {
    let all = self.threads_active()?;
    let mut compacted_away: HashSet<RecordId> = HashSet::new();
    let mut compactions: HashSet<RecordId> = HashSet::new();
    for (r, _) in &all {
      if let Some(prev) = self.compacted_from_record(r)? {
        compacted_away.insert(prev);
        compactions.insert(r.id.clone());
      }
    }
    let shown: Vec<_> = all
      .into_iter()
      .filter(|(r, _)| !compacted_away.contains(&r.id))
      .collect();
    let pinned_targets = self.set_targets("pinned")?;
    // A thread never compacted is its own chain: its own pin.
    Ok(self.pinned_first(shown, |r| {
      if pinned_targets.is_empty() {
        return false;
      }
      if compactions.contains(&r.id) {
        self.lineage_pinned_among(&r.id, &pinned_targets)
      } else {
        pinned_targets.contains(&r.id) && self.pinned(&r.id)
      }
    }))
  }

  fn lineage_pinned_among(&self, thread: &RecordId, candidates: &HashSet<RecordId>) -> bool {
    self
      .compaction_lineage(thread)
      .iter()
      .filter(|t| candidates.contains(*t))
      .filter_map(|t| self.current_value(t, "pinned").ok().flatten())
      .max_by_key(|v| {
        let at = self.record(&v.record).ok().flatten().map(|r| r.created);
        (at, v.record.clone())
      })
      .is_some_and(|v| v.value.as_bool() == Some(true))
  }

  /// The thread a compaction continues: what `r` continues, when it is
  /// marked `compacted = true` (design §2.15).
  fn compacted_from_record(&self, r: &IndexedRecord) -> Result<Option<RecordId>> {
    if r.fields.get("compacted").and_then(Json::as_bool) != Some(true) {
      return Ok(None);
    }
    Ok(
      self
        .edges_from(&r.id)?
        .into_iter()
        .find(|e| e.rel == "continues")
        .map(|e| e.dst.id)
        .filter(|p| p != &r.id),
    )
  }

  /// The thread `thread` was compacted from, if it is a compaction.
  pub fn compacted_from(&self, thread: &RecordId) -> Option<RecordId> {
    let r = self.record(thread).ok().flatten()?;
    self.compacted_from_record(&r).ok().flatten()
  }

  /// The latest thread compacted from `thread` (the newest `compacted`
  /// record continuing it), if any: one step of `compaction_newest`.
  pub fn compacted_into(&self, thread: &RecordId) -> Option<RecordId> {
    self.try_compacted_into(thread).ok().flatten()
  }

  fn try_compacted_into(&self, thread: &RecordId) -> Result<Option<RecordId>> {
    Ok(
      self
        .sources(kinds::THREAD, "continues", thread, None)?
        .into_iter()
        .filter(|t| t.fields.get("compacted").and_then(Json::as_bool) == Some(true))
        .max_by_key(|t| t.created)
        .map(|t| t.id)
        .filter(|t| t != thread),
    )
  }

  /// What `thread` continues in now: its compactions followed to the
  /// newest (itself when it was never compacted).
  pub fn compaction_newest(&self, thread: &RecordId) -> RecordId {
    self.follow_compactions(thread, false).expect("best effort")
  }

  /// Like `compaction_newest`, but never treat an index error as the end of the chain.
  pub fn try_compaction_newest(&self, thread: &RecordId) -> Result<RecordId> {
    self.follow_compactions(thread, true)
  }

  fn follow_compactions(&self, thread: &RecordId, strict: bool) -> Result<RecordId> {
    let mut id = thread.clone();
    let mut seen = vec![id.clone()];
    for _ in 0..64 {
      let next = if strict {
        self.try_compacted_into(&id)?
      } else {
        self.compacted_into(&id)
      };
      match next {
        Some(n) if !seen.contains(&n) => {
          seen.push(n.clone());
          id = n;
        }
        _ => break,
      }
    }
    Ok(id)
  }

  /// The compaction chain `thread` is in, oldest first: back to the
  /// thread the first compaction continued, then forward to the newest.
  pub fn compaction_lineage(&self, thread: &RecordId) -> Vec<RecordId> {
    let mut first = thread.clone();
    let mut back = vec![first.clone()];
    for _ in 0..64 {
      match self.compacted_from(&first) {
        Some(p) if !back.contains(&p) => {
          back.push(p.clone());
          first = p;
        }
        _ => break,
      }
    }
    let mut out = vec![first];
    for _ in 0..64 {
      let last = out.last().expect("one").clone();
      match self.compacted_into(&last) {
        Some(n) if !out.contains(&n) => out.push(n),
        _ => break,
      }
    }
    out
  }

  /// A field's current value over a compaction chain: the latest `set`
  /// of it on any of its threads (by when that `set` was written), so a
  /// pin or a title given before a compaction carries over, and one
  /// given after it, on whichever thread, wins.
  pub fn lineage_value(&self, thread: &RecordId, field: &str) -> Option<SetValue> {
    self
      .compaction_lineage(thread)
      .iter()
      .filter_map(|t| self.current_value(t, field).ok().flatten())
      .max_by_key(|v| {
        let at = self.record(&v.record).ok().flatten().map(|r| r.created);
        (at, v.record.clone())
      })
  }

  /// Like `lineage_value`, counting only `set` records written by the user
  /// (`current_user_value`): for user-only overrides such as `ttl_secs`.
  pub fn lineage_user_value(&self, thread: &RecordId, field: &str) -> Option<SetValue> {
    self
      .compaction_lineage(thread)
      .iter()
      .filter_map(|t| self.current_user_value(t, field).ok().flatten())
      .max_by_key(|v| {
        let at = self.record(&v.record).ok().flatten().map(|r| r.created);
        (at, v.record.clone())
      })
  }

  /// Whether a compaction chain is pinned (`lineage_value` of `pinned`).
  pub fn lineage_pinned(&self, thread: &RecordId) -> bool {
    self
      .lineage_value(thread, "pinned")
      .is_some_and(|v| v.value.as_bool() == Some(true))
  }

  /// Whether a compaction chain is pinned by the user (`lineage_user_value`
  /// of `pinned`).
  pub fn lineage_user_pinned(&self, thread: &RecordId) -> bool {
    self
      .lineage_user_value(thread, "pinned")
      .is_some_and(|v| v.value.as_bool() == Some(true))
  }

  /// Thread IDs that carry a positive `ttl_secs` on their record or have a
  /// user `set` with a positive `ttl_secs`: the only threads that can ever
  /// expire, so the reaper never scans permanent conversations.
  pub fn ephemeral_candidate_threads(&self) -> Result<Vec<RecordId>> {
    let mut st = self.conn.prepare(
      "SELECT id FROM records
       WHERE kind = ?1
         AND CAST(json_extract(fields, '$.ttl_secs') AS INTEGER) > 0
       UNION
       SELECT e.dst FROM edges e JOIN records r ON r.id = e.src
       WHERE r.kind = ?2 AND r.by_user = 1
         AND e.rel = 'target' AND e.derived = 0
         AND json_extract(r.fields, '$.field') = 'ttl_secs'
         AND CAST(json_extract(r.fields, '$.value') AS INTEGER) > 0",
    )?;
    let rows = st.query_map(params![kinds::THREAD, kinds::SET], |r| {
      r.get::<_, String>(0)
    })?;
    Ok(
      rows
        .collect::<rusqlite::Result<Vec<_>>>()?
        .into_iter()
        .filter_map(|s| s.parse().ok())
        .collect(),
    )
  }

  /// A compaction chain's title: the latest `title` set on any of its
  /// threads (`rename`, or the one generated for its first exchange),
  /// else its newest thread's own, without the ✂ a compaction's carries
  /// (it is the same conversation; a fork the user made keeps its prefix).
  pub fn lineage_title(&self, thread: &RecordId) -> Option<String> {
    if let Some(v) = self.lineage_value(thread, "title")
      && let Some(s) = v.value.as_str()
    {
      return Some(s.to_owned());
    }
    let newest = self.compaction_newest(thread);
    let title = self.record(&newest).ok().flatten()?.title?;
    if self.compacted_from(&newest).is_some() {
      Some(title.trim_start_matches(['✂', ' ']).to_owned())
    } else {
      Some(title)
    }
  }

  /// What the given threads touched (the tool calls of their sealed
  /// segments, `artefacts.rs`), one row per `(kind, value, verb, thread)`,
  /// the latest first. `kind` and `value` narrow it to one artefact.
  pub fn artefacts(
    &self,
    threads: &[RecordId],
    what: Option<(artefacts::Kind, &str)>,
  ) -> Result<Vec<Touch>> {
    let mut rows: BTreeMap<(String, String, String, String), Touch> = BTreeMap::new();
    let mut fold = |r: &rusqlite::Row<'_>| -> rusqlite::Result<()> {
      let t = Touch {
        thread: record_id(r.get(0)?)?,
        kind: r.get(1)?,
        value: r.get(2)?,
        verb: r.get(3)?,
        first_at: from_ms(r.get(4)?),
        last_at: from_ms(r.get(5)?),
        n: r.get(6)?,
        first_msg: r.get(7)?,
        last_msg: r.get(8)?,
        subject: r.get(9)?,
      };
      let key = (
        t.thread.to_string(),
        t.kind.clone(),
        t.value.clone(),
        t.verb.clone(),
      );
      match rows.get_mut(&key) {
        None => {
          rows.insert(key, t);
        }
        Some(a) => {
          a.n += t.n;
          if t.first_at < a.first_at {
            a.first_at = t.first_at;
            a.first_msg = t.first_msg;
          }
          if t.last_at >= a.last_at {
            a.last_at = t.last_at;
            a.last_msg = t.last_msg;
            if t.subject.is_some() {
              a.subject = t.subject;
            }
          }
        }
      }
      Ok(())
    };
    const COLS: &str =
      "thread, kind, value, verb, first_at, last_at, n, first_msg, last_msg, subject";
    match what {
      Some((kind, value)) => {
        let mut st = self.conn.prepare_cached(&format!(
          "SELECT {COLS} FROM artefacts WHERE kind = ?1 AND value = ?2"
        ))?;
        let mut q = st.query(params![kind.as_str(), value])?;
        while let Some(r) = q.next()? {
          fold(r)?;
        }
      }
      None => {
        let mut st = self
          .conn
          .prepare_cached(&format!("SELECT {COLS} FROM artefacts WHERE thread = ?1"))?;
        for t in threads {
          let mut q = st.query([t.as_str()])?;
          while let Some(r) = q.next()? {
            fold(r)?;
          }
        }
      }
    }
    let mut out: Vec<Touch> = rows.into_values().collect();
    out.sort_by(|a, b| {
      b.last_at
        .cmp(&a.last_at)
        .then_with(|| a.value.cmp(&b.value))
    });
    Ok(out)
  }

  /// Every thread's latest digest, in one read (a list of threads takes
  /// its rows' digests from it, not one query per row).
  pub fn digests(&self) -> Result<Vec<DigestRow>> {
    let mut st = self.conn.prepare_cached(
      "SELECT thread, record, created, upto, step, headline, asks, questions FROM digests",
    )?;
    let rows = st.query_map([], digest_row)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
  }

  /// One thread's latest digest.
  pub fn digest(&self, thread: &RecordId) -> Result<Option<DigestRow>> {
    let mut st = self.conn.prepare_cached(
      "SELECT thread, record, created, upto, step, headline, asks, questions FROM digests WHERE thread = ?1",
    )?;
    let mut rows = st.query_map([thread.as_str()], digest_row)?;
    Ok(rows.next().transpose()?)
  }

  /// Every blob the records and segments of a repository reference.
  pub fn blob_refs(&self, repo: &RepoId) -> Result<Vec<BlobHash>> {
    let mut st = self
      .conn
      .prepare("SELECT DISTINCT hash FROM blob_refs WHERE repo = ?1 ORDER BY hash")?;
    let hashes = st
      .query_map([repo.as_str()], |r| r.get::<_, String>(0))?
      .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(hashes.into_iter().filter_map(|h| h.parse().ok()).collect())
  }

  /// Segments of a thread in chain order; forks come out in creation order.
  pub fn thread_segments(
    &self,
    thread: &RecordId,
  ) -> Result<Vec<(RecordId, Option<RecordId>, String)>> {
    let mut st = self
      .conn
      .prepare("SELECT id, prev, path FROM segments WHERE thread = ?1 ORDER BY created, id")?;
    let rows = st.query_map([thread.as_str()], |r| {
      let prev: Option<String> = r.get(1)?;
      Ok((
        record_id(r.get(0)?)?,
        prev.map(record_id).transpose()?,
        r.get(2)?,
      ))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
  }

  /// The segments of a thread that start a branch from a rewind: (segment,
  /// the rewind).
  pub fn segment_rewinds(&self, thread: &RecordId) -> Result<Vec<(RecordId, RecordId)>> {
    let mut st = self
      .conn
      .prepare("SELECT id, rewind FROM segments WHERE thread = ?1 AND rewind IS NOT NULL")?;
    let rows = st.query_map([thread.as_str()], |r| {
      Ok((record_id(r.get(0)?)?, record_id(r.get(1)?)?))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
  }

  /// The user's rewinds of a thread, oldest first (one a node or an
  /// agent's run wrote counts for nothing).
  pub fn rewinds(&self, thread: &RecordId) -> Result<Vec<IndexedRecord>> {
    Ok(
      self
        .sources(kinds::REWIND, "thread", thread, None)?
        .into_iter()
        .filter(|r| r.by_user)
        .collect(),
    )
  }

  /// Forgets files of a repository, so the next refresh reads them again
  /// (their content changed: a migration rewrote them).
  pub fn forget(&mut self, repo: &RepoId, paths: &[String]) -> Result<()> {
    let tx = self.conn.transaction()?;
    for p in paths {
      remove_path(&tx, repo.as_str(), p)?;
    }
    tx.commit()?;
    self.fingerprints.remove(repo.as_str());
    *self.repo_gens.entry(repo.to_string()).or_insert(0) += 1;
    self.invalidations.fetch_add(1, Ordering::Release);
    Ok(())
  }

  /// When a thread's latest segment was written; `None` before its first.
  pub fn last_segment_at(&self, thread: &RecordId) -> Result<Option<Timestamp>> {
    let at: Option<i64> = self.conn.query_row(
      "SELECT MAX(created) FROM segments WHERE thread = ?1",
      [thread.as_str()],
      |r| r.get(0),
    )?;
    Ok(at.map(from_ms))
  }

  /// The model of a thread's latest usage entry (as the entry names it:
  /// `provider/model`, or the model alone) in its
  /// sealed segments: the model it last ran on; `None` before its first.
  /// What tools spent under a name that is no model's ("threads waited
  /// for") is left out.
  pub fn last_usage_model(&self, thread: &RecordId) -> Result<Option<String>> {
    let model = self
      .conn
      .query_row(
        "SELECT model FROM usage WHERE thread = ?1 AND model != '' AND instr(model, ' ') = 0
         ORDER BY at DESC, segment DESC, seq DESC LIMIT 1",
        [thread.as_str()],
        |r| r.get(0),
      )
      .optional()?;
    Ok(model)
  }

  /// What a thread did, from its usage entries (its sealed segments);
  /// `None` before its first.
  pub fn thread_work(&self, thread: &RecordId) -> Result<Option<Work>> {
    let work = self.conn.query_row(
      "SELECT COUNT(*), COALESCE(SUM(output_tokens), 0), SUM(usd), MIN(at), MAX(at)
       FROM usage WHERE thread = ?1",
      [thread.as_str()],
      |r| {
        let steps: i64 = r.get(0)?;
        Ok((steps > 0).then(|| Work {
          steps: steps as u64,
          output_tokens: r.get::<_, i64>(1).unwrap_or(0).max(0) as u64,
          usd: r.get(2).unwrap_or(None),
          first_at: r.get(3).unwrap_or(0),
          last_at: r.get(4).unwrap_or(0),
        }))
      },
    )?;
    Ok(work)
  }

  /// The size of a thread's conversation after its latest step that
  /// measured it (`Usage::context_tokens`, in its sealed segments);
  /// `None` before its first.
  pub fn context_tokens(&self, thread: &RecordId) -> Result<Option<u64>> {
    let found = self
      .conn
      .query_row(
        "SELECT context_tokens FROM usage WHERE thread = ?1 AND context_tokens IS NOT NULL
         ORDER BY at DESC, segment DESC, seq DESC LIMIT 1",
        [thread.as_str()],
        |r| r.get::<_, i64>(0),
      )
      .optional()?;
    Ok(found.map(|t| t as u64))
  }

  /// The window the node running a thread measured its model against, as
  /// its latest step that said wrote it (`Usage::context_window`); `None`
  /// before one did (steps of older builds, a provider of no known
  /// window).
  pub fn context_window(&self, thread: &RecordId) -> Result<Option<u64>> {
    let found = self
      .conn
      .query_row(
        "SELECT context_window FROM usage WHERE thread = ?1 AND context_window IS NOT NULL
         ORDER BY at DESC, segment DESC, seq DESC LIMIT 1",
        [thread.as_str()],
        |r| r.get::<_, i64>(0),
      )
      .optional()?;
    Ok(found.map(|t| t as u64))
  }

  /// A cheap mark of what the index holds of `kinds` and of transcripts:
  /// the count and latest row of those records, and of segments. It
  /// changes when one is added or removed (apps' live data, design §2.10).
  pub fn mark(&self, kinds: &[&str]) -> Result<[i64; 4]> {
    let marks = kinds.iter().map(|_| "?").collect::<Vec<_>>().join(",");
    let (n, last): (i64, i64) = self.conn.query_row(
      &format!("SELECT COUNT(*), COALESCE(MAX(rowid), 0) FROM records WHERE kind IN ({marks})"),
      rusqlite::params_from_iter(kinds.iter()),
      |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let (segs, seg_last): (i64, i64) = self.conn.query_row(
      "SELECT COUNT(*), COALESCE(MAX(rowid), 0) FROM segments",
      [],
      |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok([n, last, segs, seg_last])
  }

  /// Like `mark`, for the records of `kinds` alone: transcript segments do
  /// not move it (every model step writes one), so a list that does not
  /// show them is not told of each.
  pub fn mark_records(&self, kinds: &[&str]) -> Result<[i64; 2]> {
    let marks = kinds.iter().map(|_| "?").collect::<Vec<_>>().join(",");
    let (n, last): (i64, i64) = self.conn.query_row(
      &format!("SELECT COUNT(*), COALESCE(MAX(rowid), 0) FROM records WHERE kind IN ({marks})"),
      rusqlite::params_from_iter(kinds.iter()),
      |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok([n, last])
  }

  /// SQLite's `data_version` of this connection: it changes when another
  /// connection (the node, another command) commits to the index, so a
  /// reader polling it re-reads only when something was written.
  pub fn data_version(&self) -> Result<i64> {
    Ok(
      self
        .conn
        .query_row("PRAGMA data_version", [], |r| r.get(0))?,
    )
  }

  /// Repositories the index knows, with their record root.
  pub fn roots(&self) -> Result<BTreeMap<String, String>> {
    let mut st = self.conn.prepare("SELECT repo, dir FROM roots")?;
    Ok(
      st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?,
    )
  }
}

enum Parsed {
  Record(Box<Record>),
  Segment(Box<Segment>),
}

const SELECT_RECORD: &str =
  "SELECT id, repo, path, kind, created, node, by_user, run, title, fields FROM records";
const RECORDS_OF_KIND: &str =
  "SELECT id, repo, path, kind, created, node, by_user, run, title, fields
   FROM records WHERE kind = ?1 ORDER BY created, id";
const SOURCES: &str =
  "SELECT r.id, r.repo, r.path, r.kind, r.created, r.node, r.by_user, r.run, r.title, r.fields
   FROM edges e CROSS JOIN records r ON r.id = e.src
   WHERE e.dst = ?3 AND e.rel = ?2 AND (?4 IS NULL OR e.dst_sub = ?4) AND r.kind = ?1
   ORDER BY r.created, r.id";

fn row_record(r: &rusqlite::Row<'_>) -> rusqlite::Result<IndexedRecord> {
  let repo: String = r.get(1)?;
  let run: Option<String> = r.get(7)?;
  let fields: String = r.get(9)?;
  Ok(IndexedRecord {
    id: record_id(r.get(0)?)?,
    repo: repo.parse().map_err(|e: FormatError| {
      rusqlite::Error::FromSqlConversionFailure(1, rusqlite::types::Type::Text, Box::new(e))
    })?,
    path: r.get(2)?,
    kind: r.get(3)?,
    created: from_ms(r.get(4)?),
    node: r.get(5)?,
    by_user: r.get(6)?,
    run: run.map(record_id).transpose()?,
    title: r.get(8)?,
    fields: serde_json::from_str(&fields).unwrap_or(Json::Null),
  })
}

/// The kind of a thread's digest record (`stitch-node`'s `digests.rs`).
pub const DIGEST_KIND: &str = "digest";

/// A `digest` record's row: the thread's latest by when it was written (the
/// greater ID on a tie); an older one indexed later leaves it alone.
fn insert_digest(tx: &Transaction<'_>, r: &Record) -> Result<()> {
  let Some(thread) = r.fields.get("thread").and_then(toml::Value::as_str) else {
    return Ok(());
  };
  let count = |kind: &str| {
    r.fields
      .get("items")
      .and_then(toml::Value::as_array)
      .map_or(0, |a| {
        a.iter()
          .filter(|i| i.get("kind").and_then(toml::Value::as_str) == Some(kind))
          .count()
      }) as i64
  };
  let step = r
    .fields
    .get("step")
    .and_then(toml::Value::as_str)
    .and_then(|v| v.parse::<Timestamp>().ok())
    .map(ms);
  tx.execute(
    "INSERT INTO digests(thread, record, created, upto, step, headline, asks, questions)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(thread) DO UPDATE SET record = excluded.record, created = excluded.created,
           upto = excluded.upto, step = excluded.step, headline = excluded.headline,
           asks = excluded.asks, questions = excluded.questions
         WHERE excluded.created > created OR (excluded.created = created AND excluded.record > record)",
    params![
      thread,
      r.id.as_str(),
      ms(r.created),
      r.fields.get("upto").and_then(toml::Value::as_str),
      step,
      r.fields
        .get("headline")
        .and_then(toml::Value::as_str)
        .unwrap_or_default(),
      count("ask"),
      count("question"),
    ],
  )?;
  Ok(())
}

fn digest_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<DigestRow> {
  Ok(DigestRow {
    thread: record_id(r.get(0)?)?,
    record: record_id(r.get(1)?)?,
    created: from_ms(r.get(2)?),
    upto: r.get(3)?,
    step: r.get::<_, Option<i64>>(4)?.map(from_ms),
    headline: r.get(5)?,
    asks: r.get(6)?,
    questions: r.get(7)?,
  })
}

fn insert_record(tx: &Transaction<'_>, repo: &str, path: &str, r: &Record) -> Result<()> {
  let fields = Json::Object(
    r.fields
      .iter()
      .map(|(k, v)| (k.clone(), toml_to_json(v)))
      .collect(),
  );
  tx.execute(
        "INSERT OR IGNORE INTO records(id, repo, path, kind, created, node, by_user, run, title, fields)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            r.id.as_str(),
            repo,
            path,
            r.kind.as_str(),
            ms(r.created),
            r.author.node.as_str(),
            r.author.user,
            r.author.run.as_ref().map(RecordId::as_str),
            r.title(),
            fields.to_string(),
        ],
    )?;
  if r.kind == DIGEST_KIND {
    insert_digest(tx, r)?;
  }
  let mut edge = tx.prepare_cached(
    "INSERT OR IGNORE INTO edges(src, rel, dst, dst_sub, dst_repo, created, derived)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
  )?;
  for (rel, target) in r.refs.iter() {
    edge.execute(params![
      r.id.as_str(),
      rel,
      target.id.as_str(),
      target.sub.as_deref().unwrap_or(""),
      target.repo.as_ref().map(RepoId::as_str),
      ms(r.created),
      false
    ])?;
  }
  for target in mentions(&r.body) {
    edge.execute(params![
      r.id.as_str(),
      "mentions",
      target.id.as_str(),
      target.sub.as_deref().unwrap_or(""),
      target.repo.as_ref().map(RepoId::as_str),
      ms(r.created),
      true
    ])?;
  }
  let mut att = tx.prepare_cached(
    "INSERT INTO attachments(record, hash, type, name, bytes) VALUES (?1, ?2, ?3, ?4, ?5)",
  )?;
  let mut blob =
    tx.prepare_cached("INSERT OR IGNORE INTO blob_refs(owner, repo, hash) VALUES (?1, ?2, ?3)")?;
  for a in &r.attachments {
    att.execute(params![
      r.id.as_str(),
      a.hash.to_string(),
      a.media_type,
      a.name,
      a.bytes as i64
    ])?;
    blob.execute(params![r.id.as_str(), repo, a.hash.to_string()])?;
  }
  Ok(())
}

fn insert_segment(tx: &Transaction<'_>, repo: &str, path: &str, s: &Segment) -> Result<()> {
  let h = &s.header;
  tx.execute(
        "INSERT OR IGNORE INTO segments(id, repo, path, thread, prev, created, node, rewind) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            h.segment.as_str(),
            repo,
            path,
            h.thread.as_str(),
            h.prev.as_ref().map(RecordId::as_str),
            ms(h.created),
            h.node.as_str(),
            h.rewind.as_ref().map(RecordId::as_str)
        ],
    )?;
  let mut st = tx.prepare_cached(
    "INSERT OR IGNORE INTO usage(segment, seq, thread, at, model, input_tokens, output_tokens, usd, context_tokens, context_window)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
  )?;
  for (seq, u) in s.usage().enumerate() {
    st.execute(params![
      h.segment.as_str(),
      seq as i64,
      h.thread.as_str(),
      ms(u.at),
      u.model,
      u.input_tokens as i64,
      u.output_tokens as i64,
      u.usd,
      u.context_tokens.map(|t| t as i64),
      u.context_window.map(|t| t as i64)
    ])?;
  }
  let mut art = tx.prepare_cached(
    "INSERT OR IGNORE INTO artefacts(segment, thread, kind, value, verb, first_at, last_at, n, first_msg, last_msg, subject)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
  )?;
  for r in artefacts::segment_rows(s) {
    art.execute(params![
      h.segment.as_str(),
      h.thread.as_str(),
      r.kind.as_str(),
      r.value,
      r.verb.as_str(),
      ms(r.first_at),
      ms(r.last_at),
      r.n,
      r.first_msg,
      r.last_msg,
      r.subject
    ])?;
  }
  let mut blob =
    tx.prepare_cached("INSERT OR IGNORE INTO blob_refs(owner, repo, hash) VALUES (?1, ?2, ?3)")?;
  for hash in s.blob_refs() {
    blob.execute(params![h.segment.as_str(), repo, hash.to_string()])?;
  }
  Ok(())
}

fn remove_path(tx: &Transaction<'_>, repo: &str, path: &str) -> Result<()> {
  tx.execute(
    "DELETE FROM files WHERE repo = ?1 AND path = ?2",
    params![repo, path],
  )?;
  match ItemPath::parse(path) {
    Some(ItemPath::Record(id)) => {
      tx.execute(
        "DELETE FROM records WHERE id = ?1 AND repo = ?2",
        params![id.as_str(), repo],
      )?;
      tx.execute("DELETE FROM edges WHERE src = ?1", [id.as_str()])?;
      tx.execute("DELETE FROM digests WHERE record = ?1", [id.as_str()])?;
      tx.execute("DELETE FROM attachments WHERE record = ?1", [id.as_str()])?;
      tx.execute("DELETE FROM blob_refs WHERE owner = ?1", [id.as_str()])?;
    }
    Some(ItemPath::Segment { segment, .. }) => {
      tx.execute("DELETE FROM segments WHERE id = ?1", [segment.as_str()])?;
      tx.execute("DELETE FROM usage WHERE segment = ?1", [segment.as_str()])?;
      tx.execute(
        "DELETE FROM artefacts WHERE segment = ?1",
        [segment.as_str()],
      )?;
      tx.execute("DELETE FROM blob_refs WHERE owner = ?1", [segment.as_str()])?;
    }
    None => return Err(Error::InvalidPath(path.to_owned())),
  }
  Ok(())
}

#[cfg(test)]
mod context_column {
  use super::*;

  /// An index of the same schema from before `usage.context_tokens` (and
  /// `usage.context_window`) gets the columns when opened, without a rebuild, and opens again after.
  #[test]
  fn an_older_index_gets_the_column() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("index.sqlite");
    {
      let index = Index::open(&path).unwrap();
      index
        .conn
        .execute_batch(
          "DROP TABLE usage;
           CREATE TABLE usage(
             segment TEXT NOT NULL, seq INTEGER NOT NULL, thread TEXT NOT NULL, at INTEGER NOT NULL,
             model TEXT NOT NULL, input_tokens INTEGER NOT NULL, output_tokens INTEGER NOT NULL, usd REAL,
             PRIMARY KEY(segment, seq));
           INSERT INTO usage VALUES ('s', 0, 't', 1, 'm', 1, 1, NULL);
           INSERT INTO meta(key, value) VALUES ('marker', 'kept');",
        )
        .unwrap();
    }
    let index = Index::open(&path).unwrap();
    let kept: String = index
      .conn
      .query_row("SELECT value FROM meta WHERE key = 'marker'", [], |r| {
        r.get(0)
      })
      .unwrap();
    assert_eq!(kept, "kept", "not rebuilt");
    let t: RecordId = "2026-12-11T170026Z-mbp-xujx".parse().unwrap();
    assert_eq!(index.context_tokens(&t).unwrap(), None);
    assert_eq!(index.context_window(&t).unwrap(), None);
    index
      .conn
      .execute(
        "INSERT INTO usage VALUES ('s', 1, ?1, 2, 'm', 1, 1, NULL, 1234, 872000)",
        [t.as_str()],
      )
      .unwrap();
    assert_eq!(index.context_tokens(&t).unwrap(), Some(1234));
    assert_eq!(index.context_window(&t).unwrap(), Some(872_000));
    drop(index);
    Index::open(&path).unwrap();
  }
}

#[cfg(test)]
mod work {
  use super::*;

  #[test]
  fn a_threads_work_sums_its_usage() {
    let index = Index::open_in_memory().unwrap();
    let t: RecordId = "2026-12-11T170026Z-mbp-xujx".parse().unwrap();
    assert_eq!(index.thread_work(&t).unwrap(), None);
    for (seq, at, out, usd) in [
      (0, 1000, 10, "NULL"),
      (1, 5000, 20, "0.5"),
      (2, 3000, 30, "0.25"),
    ] {
      index
        .conn
        .execute(
          &format!(
            "INSERT INTO usage(segment, seq, thread, at, model, input_tokens, output_tokens, usd)
             VALUES ('s', {seq}, ?1, {at}, 'm', 1, {out}, {usd})"
          ),
          [t.as_str()],
        )
        .unwrap();
    }
    let w = index.thread_work(&t).unwrap().unwrap();
    assert_eq!((w.steps, w.output_tokens), (3, 60));
    assert_eq!(w.usd, Some(0.75));
    assert_eq!((w.first_at, w.last_at), (1000, 5000));
    index
      .conn
      .execute("UPDATE usage SET usd = NULL", [])
      .unwrap();
    assert_eq!(index.thread_work(&t).unwrap().unwrap().usd, None);
  }
}

#[cfg(test)]
mod plans {
  use super::*;

  /// SQLite's plan for `sql`, one step a line.
  fn plan(index: &Index, sql: &str) -> String {
    let mut st = index
      .conn
      .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
      .unwrap();
    let n = st.parameter_count();
    let args: Vec<Option<String>> = (0..n).map(|_| Some("x".into())).collect();
    st.query_map(rusqlite::params_from_iter(args), |r| r.get::<_, String>(3))
      .unwrap()
      .collect::<rusqlite::Result<Vec<_>>>()
      .unwrap()
      .join("\n")
  }

  /// The reads live views make for each of their rows find their records
  /// through an index, never by walking a table (a node spent a core,
  /// 6 GB/s of reads from the page cache, on those walks).
  #[test]
  fn artefact_reads_use_an_index() {
    let index = Index::open_in_memory().unwrap();
    for sql in [
      "SELECT thread FROM artefacts WHERE thread = ?1",
      "SELECT thread FROM artefacts WHERE kind = ?1 AND value = ?2",
    ] {
      let p = plan(&index, sql);
      assert!(p.contains("USING"), "{sql}: {p}");
    }
  }

  /// The time of each index read a thread row makes, over every thread of a
  /// copy of an index file: `STITCH_INDEX_COPY=<index.sqlite copy> cargo test
  /// -p stitch-store --release row_reads -- --ignored --nocapture`.
  #[test]
  #[ignore]
  fn row_reads() {
    let path = std::env::var("STITCH_INDEX_COPY").expect("STITCH_INDEX_COPY");
    let index = Index::open(Path::new(&path)).unwrap();
    let time = |what: &str, f: &dyn Fn()| {
      let t = std::time::Instant::now();
      f();
      println!("{what}: {:?}", t.elapsed());
    };
    let listed = index.listed_threads().unwrap();
    println!("listed: {}", listed.len());
    time("listed_threads", &|| {
      index.listed_threads().unwrap();
    });
    let ids: Vec<RecordId> = listed.iter().map(|(r, _)| r.id.clone()).collect();
    time("is_deleted", &|| {
      ids.iter().for_each(|i| {
        index.is_deleted(i).unwrap();
      })
    });
    time("record", &|| {
      ids.iter().for_each(|i| {
        index.record(i).unwrap();
      })
    });
    time("edges_from", &|| {
      ids.iter().for_each(|i| {
        index.edges_from(i).unwrap();
      })
    });
    time("compaction_newest", &|| {
      ids.iter().for_each(|i| {
        index.compaction_newest(i);
      })
    });
    time("compaction_lineage", &|| {
      ids.iter().for_each(|i| {
        index.compaction_lineage(i);
      })
    });
    time("lineage_title", &|| {
      ids.iter().for_each(|i| {
        index.lineage_title(i);
      })
    });
    time("lineage_pinned", &|| {
      ids.iter().for_each(|i| {
        index.lineage_pinned(i);
      })
    });
    time("last_segment_at", &|| {
      ids.iter().for_each(|i| {
        index.last_segment_at(i).unwrap();
      })
    });
    time("digests", &|| {
      index.digests().unwrap();
    });
  }

  /// `STITCH_HOME_COPY=<record roots, colon-separated> cargo test -p
  /// stitch-store --release artefact_sizes -- --ignored --nocapture`:
  /// the time of a full index build and the size of the artefacts table.
  #[test]
  #[ignore]
  fn artefact_sizes() {
    let dir = std::env::var("STITCH_HOME_COPY").expect("STITCH_HOME_COPY");
    let roots: Vec<_> = dir
      .split(':')
      .map(|d| crate::RecordRoot::open(Path::new(d)).unwrap())
      .collect();
    let mut index = Index::open_in_memory().unwrap();
    let t = std::time::Instant::now();
    for root in &roots {
      index.refresh(root).unwrap();
    }
    println!("full refresh: {:?}", t.elapsed());
    let q = |sql: &str| -> i64 { index.conn.query_row(sql, [], |r| r.get(0)).unwrap() };
    println!("segments: {}", q("SELECT COUNT(*) FROM segments"));
    println!("usage rows: {}", q("SELECT COUNT(*) FROM usage"));
    println!("artefact rows: {}", q("SELECT COUNT(*) FROM artefacts"));
    for k in ["path", "url", "commit", "thread"] {
      println!(
        "  {k}: {} rows, {} distinct values, {} bytes of values",
        q(&format!(
          "SELECT COUNT(*) FROM artefacts WHERE kind = '{k}'"
        )),
        q(&format!(
          "SELECT COUNT(DISTINCT value) FROM artefacts WHERE kind = '{k}'"
        )),
        q(&format!(
          "SELECT COALESCE(SUM(LENGTH(value)),0) FROM artefacts WHERE kind = '{k}'"
        )),
      );
    }
    println!(
      "payload bytes (all columns): {}",
      q(
        "SELECT SUM(LENGTH(segment)+LENGTH(thread)+LENGTH(kind)+LENGTH(value)+LENGTH(verb)+16+COALESCE(LENGTH(first_msg),0)+COALESCE(LENGTH(last_msg),0)+COALESCE(LENGTH(subject),0)) FROM artefacts"
      )
    );
    println!(
      "threads with rows: {}",
      q("SELECT COUNT(DISTINCT thread) FROM artefacts")
    );
    println!(
      "max rows in one thread: {}",
      q("SELECT MAX(c) FROM (SELECT COUNT(*) c FROM artefacts GROUP BY thread)")
    );
    println!(
      "rows if deduped per thread: {}",
      q("SELECT COUNT(*) FROM (SELECT 1 FROM artefacts GROUP BY thread, kind, value, verb)")
    );
    if let Ok(pages) = index.conn.query_row(
      "SELECT SUM(pgsize) FROM dbstat WHERE name LIKE 'artefacts%'",
      [],
      |r| r.get::<_, i64>(0),
    ) {
      println!("artefacts pages bytes (table+indexes): {pages}");
      let all: i64 = index
        .conn
        .query_row("SELECT SUM(pgsize) FROM dbstat", [], |r| r.get(0))
        .unwrap();
      println!("whole index bytes: {all}");
    }
  }

  #[test]
  fn per_row_reads_use_an_index() {
    let index = Index::open_in_memory().unwrap();
    for sql in [RECORDS_OF_KIND, SOURCES] {
      let p = plan(&index, sql);
      assert!(!p.contains("SCAN"), "{sql}\n{p}");
    }
    // From the edges: not every record of the kind, tested one by one.
    let p = plan(&index, SOURCES);
    assert!(p.lines().next().unwrap().contains("edges_dst"), "{p}");
    assert!(!p.contains("records_kind"), "{p}");
  }
}

#[cfg(test)]
mod scanned {
  use super::*;
  use crate::Role;
  use stitch_records::{Author, Draft, NodeName};

  fn publish(root: &RecordRoot, text: &str) -> ItemPath {
    let node: NodeName = "beast".parse().unwrap();
    let r = root
      .publish(
        &node,
        Draft::new("note", Author::user(node.clone()))
          .unwrap()
          .body(text),
      )
      .unwrap();
    ItemPath::Record(r.id)
  }

  fn paths(index: &Index, root: &RecordRoot) -> Vec<String> {
    let mut v: Vec<String> = index
      .items(root.repo())
      .unwrap()
      .items()
      .iter()
      .map(|i| i.key.clone())
      .collect();
    v.sort();
    v
  }

  /// A refresh from a scan done beforehand indexes what a refresh does;
  /// a scan older than the index (a file gone since, one indexed since)
  /// neither fails nor drops what is there.
  #[test]
  fn a_refresh_from_an_earlier_scan() {
    let dir = tempfile::tempdir().unwrap();
    let root =
      RecordRoot::init(&dir.path().join("r"), "home".parse().unwrap(), Role::Home).unwrap();
    let mut index = Index::open_in_memory().unwrap();
    let mut whole = Index::open_in_memory().unwrap();
    let a = publish(&root, "a");
    let b = publish(&root, "b");
    // Not of the layout: left out.
    std::fs::write(root.dir().join(a.to_string()).with_extension("txt"), "x").unwrap();

    let scanned = Index::scan(&root).unwrap();
    assert_eq!(scanned.len(), 3);
    let r = index.refresh_scanned(&root, &scanned, None).unwrap();
    assert_eq!(r.records, 2);
    whole.refresh(&root).unwrap();
    assert_eq!(paths(&index, &root), paths(&whole, &root));
    assert_eq!(root.scan().unwrap().len(), 2);
    // Nothing new.
    let r = index.refresh_scanned(&root, &scanned, None).unwrap();
    assert_eq!((r.records, r.removed), (0, 0));

    // Added and removed, as a refresh finds them.
    let c = publish(&root, "c");
    std::fs::remove_file(root.path_of(&a)).unwrap();
    let r = index
      .refresh_scanned(&root, &Index::scan(&root).unwrap(), None)
      .unwrap();
    assert_eq!((r.records, r.removed), (1, 1));
    whole.refresh(&root).unwrap();
    assert_eq!(paths(&index, &root), paths(&whole, &root));

    // A file deleted between the scan and the refresh is skipped; one
    // indexed after the scan (by another refresh) stays.
    let d = publish(&root, "d");
    let scanned = Index::scan(&root).unwrap();
    std::fs::remove_file(root.path_of(&d)).unwrap();
    let e = publish(&root, "e");
    index.refresh(&root).unwrap();
    let r = index.refresh_scanned(&root, &scanned, None).unwrap();
    assert_eq!((r.records, r.removed), (0, 0));
    let mut want = vec![b.to_string(), c.to_string(), e.to_string()];
    want.sort();
    assert_eq!(paths(&index, &root), want);
    // A file that vanished after the scan and was never indexed: skipped.
    let f = publish(&root, "f");
    let scanned = Index::scan(&root).unwrap();
    std::fs::remove_file(root.path_of(&f)).unwrap();
    let r = index.refresh_scanned(&root, &scanned, None).unwrap();
    assert_eq!((r.records, r.removed), (0, 0));
    assert_eq!(paths(&index, &root), want);
    // And a refresh after catches up as before.
    index.refresh(&root).unwrap();
    whole.refresh(&root).unwrap();
    assert_eq!(paths(&index, &root), paths(&whole, &root));
  }

  /// Open turns are sealed and the sealed segments indexed, with no scan.
  #[test]
  fn open_turns_sealed_and_indexed() {
    let dir = tempfile::tempdir().unwrap();
    let root =
      RecordRoot::init(&dir.path().join("r"), "home".parse().unwrap(), Role::Home).unwrap();
    let mut index = Index::open_in_memory().unwrap();
    let node: NodeName = "beast".parse().unwrap();
    let thread = RecordId::random(Timestamp::now(), &node);
    assert_eq!(index.seal_open(&root).unwrap(), 0);
    let seg = root.append_step(&node, &thread, None, Vec::new()).unwrap();
    assert_eq!(index.seal_open(&root).unwrap(), 1);
    assert!(root.open_segment(&thread).unwrap().is_none());
    let segments = index.thread_segments(&thread).unwrap();
    assert_eq!(segments.len(), 1);
    assert_eq!(segments[0].0, seg);
    // What a refresh then finds is the same.
    let r = index.refresh(&root).unwrap();
    assert_eq!((r.segments, r.removed), (0, 0));
  }

  #[test]
  fn ephemeral_candidates_and_user_pinned_queries() {
    let dir = tempfile::tempdir().unwrap();
    let root =
      RecordRoot::init(&dir.path().join("r"), "home".parse().unwrap(), Role::Home).unwrap();
    let mut index = Index::open_in_memory().unwrap();
    let node: NodeName = "beast".parse().unwrap();

    let perm = root
      .publish(
        &node,
        Draft::new(kinds::THREAD, Author::user(node.clone())).unwrap(),
      )
      .unwrap()
      .id;
    let eph = root
      .publish(
        &node,
        Draft::new(kinds::THREAD, Author::user(node.clone()))
          .unwrap()
          .field("ttl_secs", 3600i64)
          .unwrap(),
      )
      .unwrap()
      .id;
    let set_by_user = root
      .publish(
        &node,
        Draft::new(kinds::THREAD, Author::user(node.clone())).unwrap(),
      )
      .unwrap()
      .id;
    let set_by_agent = root
      .publish(
        &node,
        Draft::new(kinds::THREAD, Author::user(node.clone())).unwrap(),
      )
      .unwrap()
      .id;

    // User sets positive ttl_secs on `set_by_user`.
    root
      .publish(
        &node,
        Draft::new(kinds::SET, Author::user(node.clone()))
          .unwrap()
          .field("field", "ttl_secs")
          .unwrap()
          .field("value", 7200i64)
          .unwrap()
          .reference("target", Ref::to(set_by_user.clone()))
          .unwrap(),
      )
      .unwrap();
    // Agent tries to set ttl_secs and pinned on `set_by_agent`: both ignored.
    let agent_run = RecordId::random(Timestamp::now(), &node);
    root
      .publish(
        &node,
        Draft::new(kinds::SET, Author::run(node.clone(), agent_run.clone()))
          .unwrap()
          .field("field", "ttl_secs")
          .unwrap()
          .field("value", 3600i64)
          .unwrap()
          .reference("target", Ref::to(set_by_agent.clone()))
          .unwrap(),
      )
      .unwrap();
    root
      .publish(
        &node,
        Draft::new(kinds::SET, Author::run(node.clone(), agent_run))
          .unwrap()
          .field("field", "pinned")
          .unwrap()
          .field("value", true)
          .unwrap()
          .reference("target", Ref::to(set_by_agent.clone()))
          .unwrap(),
      )
      .unwrap();
    // User pins `eph`.
    root
      .publish(
        &node,
        Draft::new(kinds::SET, Author::user(node.clone()))
          .unwrap()
          .field("field", "pinned")
          .unwrap()
          .field("value", true)
          .unwrap()
          .reference("target", Ref::to(eph.clone()))
          .unwrap(),
      )
      .unwrap();

    index.refresh(&root).unwrap();
    let cands = index.ephemeral_candidate_threads().unwrap();
    assert!(cands.contains(&eph));
    assert!(cands.contains(&set_by_user));
    assert!(!cands.contains(&perm));
    assert!(!cands.contains(&set_by_agent));

    assert!(index.lineage_user_pinned(&eph));
    assert!(!index.lineage_user_pinned(&set_by_agent));
    assert!(!index.lineage_user_pinned(&perm));
  }

  #[test]
  fn scan_cache_skips_settled_dirs_and_catches_changes_and_invalidation() {
    let dir = tempfile::tempdir().unwrap();
    let root =
      RecordRoot::init(&dir.path().join("r"), "home".parse().unwrap(), Role::Home).unwrap();
    let mut index = Index::open_in_memory().unwrap();
    let a = publish(&root, "a");
    let b = publish(&root, "b");

    // First scan reads top dirs + records/<month>.
    let mut cache = ScanCache::new();
    let d1 = cache.scan(&root).unwrap();
    assert!(d1.is_full());
    assert!(d1.dirs_read() >= 2);
    let r1 = index.refresh_cached(&root, &mut cache, &d1, None).unwrap();
    assert_eq!(r1.records, 2);

    // Immediately after creation (< MTIME_SETTLE): directory is not settled yet,
    // so a same-tick write is always caught.
    let c = publish(&root, "c");
    let d2 = cache.scan(&root).unwrap();
    assert!(!d2.is_full());
    assert!(d2.dirs_read() >= 1);
    let r2 = index.refresh_cached(&root, &mut cache, &d2, None).unwrap();
    assert_eq!(r2.records, 1);
    assert_eq!(index.items(root.repo()).unwrap().len(), 3);

    // Once the scan runs past MTIME_SETTLE, dirs become settled; the next scan
    // skips every `read_dir` (`dirs_read() == 0`) and finds an empty delta.
    let future = SystemTime::now() + MTIME_SETTLE + Duration::from_secs(5);
    let d3 = cache.scan_at(&root, future).unwrap();
    assert!(d3.is_empty());
    let d4 = cache
      .scan_at(&root, future + Duration::from_secs(1))
      .unwrap();
    assert_eq!(d4.dirs_read(), 0);
    assert!(d4.is_empty());
    let r4 = index.refresh_cached(&root, &mut cache, &d4, None).unwrap();
    assert_eq!((r4.records, r4.segments, r4.removed), (0, 0, 0));

    // Wait briefly or write/remove so dir mtime/ctime changes -> cache misses
    // immediately even if settled.
    std::fs::remove_file(root.path_of(&a)).unwrap();
    let d5 = cache.scan(&root).unwrap();
    let r5 = index.refresh_cached(&root, &mut cache, &d5, None).unwrap();
    assert_eq!(r5.removed, 1);
    let mut want = vec![b.to_string(), c.to_string()];
    want.sort();
    assert_eq!(paths(&index, &root), want);

    // `forget` and `reset` bump the index invalidation counter and force full
    // reconciliation on the next `refresh_cached`.
    let inval = index.invalidation_counter();
    let g0 = inval.load(Ordering::Acquire);
    index.forget(root.repo(), &[b.to_string()]).unwrap();
    assert!(inval.load(Ordering::Acquire) > g0);
    let d6 = cache.scan(&root).unwrap();
    let r6 = index.refresh_cached(&root, &mut cache, &d6, None).unwrap();
    assert_eq!(r6.records, 1);
    assert_eq!(paths(&index, &root), want);

    let g1 = inval.load(Ordering::Acquire);
    index.reset().unwrap();
    assert!(inval.load(Ordering::Acquire) > g1);
    let d7 = cache.scan(&root).unwrap();
    let r7 = index.refresh_cached(&root, &mut cache, &d7, None).unwrap();
    assert_eq!(r7.records, 2);
    assert_eq!(paths(&index, &root), want);
  }

  #[test]
  fn index_paths_indexes_only_given_files_with_origin() {
    let dir = tempfile::tempdir().unwrap();
    let root =
      RecordRoot::init(&dir.path().join("r"), "home".parse().unwrap(), Role::Home).unwrap();
    let mut index = Index::open_in_memory().unwrap();
    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    {
      let events = events.clone();
      index.changes().subscribe(move |c| {
        events.lock().unwrap().push(c.clone());
      });
    }

    // Empty slice is a no-op and emits nothing.
    let r0 = index.index_paths(&root, &[], Some("peer-a")).unwrap();
    assert_eq!((r0.records, r0.segments, r0.removed), (0, 0, 0));
    assert!(events.lock().unwrap().is_empty());

    let a = publish(&root, "a");
    let _b = publish(&root, "b");
    let a_path = a.to_string();

    // Index only `a` (plus a duplicate and an invalid path); `b` stays unindexed.
    let r1 = index
      .index_paths(
        &root,
        &[a_path.clone(), a_path.clone(), "not/a/record.txt".into()],
        Some("peer-a"),
      )
      .unwrap();
    assert_eq!(r1.records, 1);
    assert_eq!(paths(&index, &root), vec![a_path.clone()]);
    {
      let mut evs = events.lock().unwrap();
      assert_eq!(evs.len(), 1);
      assert_eq!(evs[0].origin.as_deref(), Some("peer-a"));
      assert_eq!(evs[0].added, vec![a_path.clone()]);
      evs.clear();
    }

    // Re-indexing the same path is a no-op.
    let r2 = index.index_paths(&root, &[a_path], Some("peer-b")).unwrap();
    assert_eq!(r2.records, 0);
    assert!(events.lock().unwrap().is_empty());

    // Subsequent `refresh` catches `b` cleanly.
    let r3 = index.refresh(&root).unwrap();
    assert_eq!(r3.records, 1);
    assert_eq!(index.items(root.repo()).unwrap().len(), 2);
  }

  #[test]
  fn streaming_record_queries_and_shrink_memory() {
    let dir = tempfile::tempdir().unwrap();
    let root = RecordRoot::init(dir.path(), "home".parse().unwrap(), Role::Home).unwrap();
    let node: stitch_records::NodeName = "n".parse().unwrap();
    let mut index = Index::open_in_memory().unwrap();

    let mut published = Vec::new();
    for i in 0..3 {
      let rec = root
        .publish(
          &node,
          Draft::new(kinds::MEMORY, Author::node(node.clone()))
            .unwrap()
            .field("seq", i as i64)
            .unwrap(),
        )
        .unwrap();
      published.push(rec.id);
    }
    index.refresh(&root).unwrap();

    let ids = index.record_ids(kinds::MEMORY).unwrap();
    assert_eq!(ids.len(), 3);
    for id in &published {
      assert!(ids.contains(id));
    }

    let mut visited = Vec::new();
    index
      .visit_record_fields(kinds::MEMORY, |id, raw| {
        visited.push((id, raw.to_owned()));
      })
      .unwrap();
    assert_eq!(visited.len(), 3);
    assert!(visited.iter().all(|(_, raw)| raw.contains("\"seq\"")));

    let subset = vec![ids[0].clone(), ids[2].clone()];
    let mut by_id = Vec::new();
    index
      .visit_record_fields_by_ids(&subset, |id, raw| {
        by_id.push((id, raw.to_owned()));
      })
      .unwrap();
    assert_eq!(by_id.len(), 2);
    assert_eq!(by_id[0].0, subset[0]);
    assert_eq!(by_id[1].0, subset[1]);

    // `records_shared` populates `kept`; `shrink_memory` drops it.
    let shared = index.records_shared(kinds::MEMORY).unwrap();
    assert_eq!(shared.len(), 3);
    assert!(!index.kept.borrow().kinds.is_empty());
    index.shrink_memory();
    assert!(index.kept.borrow().kinds.is_empty());
    assert!(index.kept.borrow().stamp.is_none());
  }

  #[test]
  fn unclaimed_assignments_and_cached_deleted_and_pinned() {
    let dir = tempfile::tempdir().unwrap();
    let root =
      RecordRoot::init(&dir.path().join("r"), "home".parse().unwrap(), Role::Home).unwrap();
    let mut index = Index::open_in_memory().unwrap();
    let gamer: NodeName = "gamer".parse().unwrap();
    let mac: NodeName = "mac".parse().unwrap();

    // Two threads: t1 (will be pinned, then deleted), t2 (will be compacted into t3).
    let t1 = root
      .publish(
        &mac,
        Draft::new(kinds::THREAD, Author::user(mac.clone()))
          .unwrap()
          .body("# T1"),
      )
      .unwrap()
      .id;
    let t2 = root
      .publish(
        &mac,
        Draft::new(kinds::THREAD, Author::user(mac.clone()))
          .unwrap()
          .body("# T2"),
      )
      .unwrap()
      .id;
    let t3 = root
      .publish(
        &mac,
        Draft::new(kinds::THREAD, Author::user(mac.clone()))
          .unwrap()
          .body("# T3")
          .field("compacted", true)
          .unwrap()
          .reference("continues", Ref::to(t2.clone()))
          .unwrap(),
      )
      .unwrap()
      .id;
    index.refresh(&root).unwrap();

    // Compacted away detects t2 without touching t1 or t3.
    let away = index.compacted_away().unwrap();
    assert!(away.contains(&t2));
    assert!(!away.contains(&t1));
    assert!(!away.contains(&t3));

    // Pin t2 (ancestor of t3): listed_threads must put t3 first; then explicit
    // unpin (value = false) on t3 must override the inherited pin.
    let _pin_t2 = root
      .publish(
        &mac,
        Draft::new(kinds::SET, Author::user(mac.clone()))
          .unwrap()
          .field("field", "pinned")
          .unwrap()
          .field("value", true)
          .unwrap()
          .reference("target", Ref::to(t2.clone()))
          .unwrap(),
      )
      .unwrap();
    index.refresh(&root).unwrap();
    let listed = index.listed_threads().unwrap();
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0].0.id, t3);

    std::thread::sleep(std::time::Duration::from_millis(5));
    let _unpin_t3 = root
      .publish(
        &mac,
        Draft::new(kinds::SET, Author::user(mac.clone()))
          .unwrap()
          .field("field", "pinned")
          .unwrap()
          .field("value", false)
          .unwrap()
          .reference("target", Ref::to(t3.clone()))
          .unwrap(),
      )
      .unwrap();
    index.refresh(&root).unwrap();
    assert!(!index.lineage_pinned(&t3));
    // Pin t1 so t1 now sorts before unpinned t3.
    let _pin_t1 = root
      .publish(
        &mac,
        Draft::new(kinds::SET, Author::user(mac.clone()))
          .unwrap()
          .field("field", "pinned")
          .unwrap()
          .field("value", true)
          .unwrap()
          .reference("target", Ref::to(t1.clone()))
          .unwrap(),
      )
      .unwrap();
    index.refresh(&root).unwrap();
    let listed = index.listed_threads().unwrap();
    assert_eq!(listed[0].0.id, t1);

    // Rollback must not poison `Kept`: a deletion queried inside a rolled-back
    // transaction must not persist after ROLLBACK.
    index.conn.execute_batch("BEGIN").unwrap();
    index
      .conn
      .execute(
        "INSERT INTO records(id, repo, path, kind, created, node, by_user, run, title, fields)
         VALUES ('2026-12-30T000099Z-mac-rb01', 'home', 'records/rb.md', 'deletion', 1, 'mac', 1, NULL, NULL, '{}')",
        [],
      )
      .unwrap();
    index
      .conn
      .execute(
        "INSERT INTO edges(src, rel, dst, dst_sub, dst_repo, created, derived)
         VALUES ('2026-12-30T000099Z-mac-rb01', 'deletes', ?1, '', NULL, 1, 0)",
        [t3.as_str()],
      )
      .unwrap();
    assert!(index.is_deleted(&t3).unwrap());
    assert!(index.deleted_threads_shared().unwrap().contains(&t3));
    index.conn.execute_batch("ROLLBACK").unwrap();
    assert!(!index.is_deleted(&t3).unwrap());
    assert!(!index.deleted_threads_shared().unwrap().contains(&t3));

    // Deleted cache starts empty, then reflects an expiry deletion tombstone.
    assert!(!index.is_deleted(&t1).unwrap());
    let _del_t1 = root
      .publish(
        &mac,
        Draft::new(kinds::DELETION, Author::node(mac.clone()))
          .unwrap()
          .field("reason", "expired")
          .unwrap()
          .reference("deletes", Ref::to(t1.clone()))
          .unwrap(),
      )
      .unwrap();
    index.refresh(&root).unwrap();
    assert!(index.is_deleted(&t1).unwrap());
    assert!(!index.is_deleted(&t3).unwrap());

    // Unclaimed assignments: keep live pending + continue + room_round, exclude
    // those with a thread, claim, or cancelled/failed report.
    let pending = root
      .publish(
        &gamer,
        Draft::new(kinds::ASSIGNMENT, Author::node(gamer.clone()))
          .unwrap()
          .field("node", "mac")
          .unwrap()
          .field("thread", "2026-12-30T000001Z-mac-aaaa")
          .unwrap(),
      )
      .unwrap()
      .id;
    let claimed = root
      .publish(
        &gamer,
        Draft::new(kinds::ASSIGNMENT, Author::node(gamer.clone()))
          .unwrap()
          .field("node", "mac")
          .unwrap()
          .field("thread", "2026-12-30T000002Z-mac-bbbb")
          .unwrap(),
      )
      .unwrap()
      .id;
    let _claim = root
      .publish(
        &mac,
        Draft::new(kinds::CLAIM, Author::node(mac.clone()))
          .unwrap()
          .reference("claims", Ref::to(claimed.clone()))
          .unwrap(),
      )
      .unwrap();
    let cancelled = root
      .publish(
        &gamer,
        Draft::new(kinds::ASSIGNMENT, Author::node(gamer.clone()))
          .unwrap()
          .field("node", "mac")
          .unwrap()
          .field("thread", "2026-12-30T000003Z-mac-cccc")
          .unwrap(),
      )
      .unwrap()
      .id;
    let _cancel_rep = root
      .publish(
        &gamer,
        Draft::new(kinds::REPORT, Author::node(gamer.clone()))
          .unwrap()
          .field("outcome", "cancelled")
          .unwrap()
          .reference("assignment", Ref::to(cancelled.clone()))
          .unwrap(),
      )
      .unwrap();
    let other_node = root
      .publish(
        &gamer,
        Draft::new(kinds::ASSIGNMENT, Author::node(gamer.clone()))
          .unwrap()
          .field("node", "beast")
          .unwrap()
          .field("thread", "2026-12-30T000004Z-beast-dddd")
          .unwrap(),
      )
      .unwrap()
      .id;
    index.refresh(&root).unwrap();

    let unclaimed: Vec<RecordId> = index
      .unclaimed_assignments("mac")
      .unwrap()
      .into_iter()
      .map(|r| r.id)
      .collect();
    assert_eq!(unclaimed, vec![pending]);
    assert!(!unclaimed.contains(&other_node));

    index.shrink_memory();
    assert!(index.kept.borrow().set_targets.is_empty());
    assert!(index.kept.borrow().deleted.is_none());
  }
}
