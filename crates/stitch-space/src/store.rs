//! A space on disk (docs/spaces/store-authority-airlock.md §1.2, §1.3):
//!
//! ```text
//! <dir>/
//!   space               the pin: the space's ID, given out of band
//!   backlog             the tips at joining (what is not news)
//!   statements/<hash>   trust statements, as they came
//!   logs/<member>/<log>/
//!     headers.pack      headers taken from peers, each proven first
//!     own.pack          headers this node wrote (a log it publishes)
//!     checkpoints/      for each device of the log, those of its tips
//!   payloads/<record>   salt and bytes
//!   blobs/<hash>        this space's own blobs
//!   index.sqlite        derived: rebuilt from the rest
//! ```
//!
//! Nothing here is one of the node's own records, and nothing of the
//! node's store is reachable from here. No network: what a protocol
//! carries goes in and out through plain calls (`ingest_*`, `statements`,
//! `checkpoints`, `headers_from`, `payload_for_peer`, `blob_for_peer`).
//! No clock: what may be fetched now is the caller's to say (`Allowance`).
//!
//! **Nothing unauthenticated is stored.** A checkpoint is taken only when
//! a device the roster binds to its log signed it; a header only when
//! its hash is a checkpoint's head or the `prev` of a header held (so
//! from the newest back); a payload only against its header's salted
//! reference; a blob only when a payload held names it. A statement that
//! cannot be verified yet (its roster head is not held) or cannot be read
//! (a kind not known) is kept within small bounds.
//!
//! **The view is a cache**, recomputed whole from what is held after
//! every change (`View` is a pure function of it); the index is rebuilt
//! from the view. Both sit behind `refresh`, so that an incremental
//! update can replace them without a change of this API.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use data_encoding::HEXLOWER;
use rusqlite::{Connection, params};
use stitch_sig::{Cache, Hash, KeyId, SecretBundle};

use crate::content::Post;
use crate::envelope::{
  Checkpoint, Header, KindClass, MAX_HEADER, Payload, decode_exact, record_hash,
};
use crate::ids::{LogId, MemberId, RecordHash, SpaceId};
use crate::statement::{MAX_STATEMENT, Signed};
use crate::trust::{Limits, Overflow};
use crate::view::{Content, View, view_with};
use crate::write::{LogWriter, Written};

#[derive(Debug, thiserror::Error)]
pub enum Error {
  #[error("{path}: {source}")]
  Io {
    path: String,
    source: std::io::Error,
  },
  #[error("the index: {0}")]
  Index(#[from] rusqlite::Error),
  #[error(transparent)]
  Overflow(#[from] Overflow),
  /// Not taken, and why: not proven, not asked for, not this space's.
  #[error("refused: {0}")]
  Refused(String),
  /// A limit of this node's: nothing is refused for ever, the fetch
  /// stops here and goes on from the same place later.
  #[error("over a limit: {0}")]
  Limit(String),
  #[error("{0}")]
  Corrupt(String),
}

pub type Result<T> = std::result::Result<T, Error>;

fn io(path: &Path) -> impl FnOnce(std::io::Error) -> Error + '_ {
  move |source| Error::Io {
    path: path.display().to_string(),
    source,
  }
}

fn refused<T>(why: &str) -> Result<T> {
  Err(Error::Refused(why.to_owned()))
}

/// Writes a file whole: a temporary beside it, synced, renamed.
fn write_whole(path: &Path, bytes: &[u8]) -> Result<()> {
  let tmp = path.with_extension("tmp");
  let mut f = fs::File::create(&tmp).map_err(io(&tmp))?;
  f.write_all(bytes).map_err(io(&tmp))?;
  f.sync_all().map_err(io(&tmp))?;
  fs::rename(&tmp, path).map_err(io(path))
}

fn read_opt(path: &Path) -> Result<Option<Vec<u8>>> {
  match fs::read(path) {
    Ok(b) => Ok(Some(b)),
    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
    Err(e) => Err(io(path)(e)),
  }
}

fn remove(path: &Path) -> Result<()> {
  match fs::remove_file(path) {
    Ok(()) => Ok(()),
    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
    Err(e) => Err(io(path)(e)),
  }
}

fn hex(bytes: &[u8]) -> String {
  HEXLOWER.encode(bytes)
}

fn unhex<const N: usize>(name: &str) -> Option<[u8; N]> {
  HEXLOWER.decode(name.as_bytes()).ok()?.try_into().ok()
}

/// The file names in `dir`, sorted; none when it is not there.
fn names(dir: &Path) -> Result<Vec<String>> {
  let mut out = Vec::new();
  let entries = match fs::read_dir(dir) {
    Ok(e) => e,
    Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
    Err(e) => return Err(io(dir)(e)),
  };
  for e in entries {
    let e = e.map_err(io(dir))?;
    if let Some(name) = e.file_name().to_str()
      && !name.ends_with(".tmp")
    {
      out.push(name.to_owned());
    }
  }
  out.sort();
  Ok(out)
}

/// This node's own limits for one space (store §1.3). Defaults are the
/// chapter's; a member sets their own, and nobody another's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Caps {
  /// Kept of one member: headers, checkpoints and payloads.
  pub kept_per_member: u64,
  /// Everything of the space.
  pub space_total: u64,
  /// The largest blob taken without the user asking.
  pub blob_unasked: u64,
  /// Statements kept that cannot be verified yet (their roster head is
  /// not held).
  pub pending_statements: usize,
  /// Statements kept of a kind or version this build does not know.
  pub newer_statements: usize,
}

impl Default for Caps {
  fn default() -> Self {
    Caps {
      kept_per_member: 512 << 20,
      space_total: 4 << 30,
      blob_unasked: 1 << 20,
      pending_statements: 256,
      newer_statements: 64,
    }
  }
}

/// What may be fetched now, unasked, of what is new (past the tips at
/// joining): the bytes of payloads per member. The caller keeps the
/// clock: 32 MiB a day by default, accruing while away (store §1.3), less
/// what it already fetched. The backlog is under the space's total alone.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Allowance {
  /// For a member not in `per_member`.
  pub new_bytes: u64,
  pub per_member: BTreeMap<MemberId, u64>,
}

/// A payload to fetch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fetch {
  pub record: RecordHash,
  pub member: MemberId,
  pub len: u32,
  /// At or before the tips at joining: not news, and not counted against
  /// the allowance.
  pub backlog: bool,
}

/// What to fetch now, in order, and where it stopped.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Plan {
  pub payloads: Vec<Fetch>,
  /// Members with new payloads past the allowance: nothing more of theirs
  /// is fetched for now. To be said once.
  pub over: Vec<MemberId>,
  /// The space's total is reached.
  pub full: bool,
}

/// What a reader finds of a standing contribution (envelope §7).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reading {
  Here(Payload),
  NotFetched,
  /// Asked for, and nobody reached had it.
  Unavailable,
  /// Hidden by its author; the bytes, if held, stay.
  Withdrawn {
    by: BTreeSet<RecordHash>,
  },
  /// Erased by the space: the bytes are gone from here.
  Erased {
    by: BTreeSet<RecordHash>,
  },
}

/// What `Store::purge` did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Purged {
  /// Logs found with entries cut off for the first time: their 30 days
  /// start now.
  pub marked: usize,
  /// Payloads dropped.
  pub payloads: usize,
  /// Headers dropped (of logs of which nothing stays).
  pub headers: usize,
}

/// What became of a batch of statements.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Ingested {
  /// New here and kept.
  pub kept: usize,
  /// Set aside, and why (a bad signature, another space, not by whom it
  /// must be). Not kept.
  pub rejected: BTreeMap<Hash, String>,
  /// Not kept: the bound on what cannot be verified or read yet is
  /// reached. They can be offered again.
  pub dropped: usize,
}

type LogKey = (MemberId, LogId);

#[derive(Default)]
struct LogData {
  /// Header bytes by ID, from peers and (for a log published here) own.
  headers: BTreeMap<RecordHash, Vec<u8>>,
  decoded: HashMap<RecordHash, Header>,
  /// By the device that signed each.
  checkpoints: Vec<(KeyId, Checkpoint)>,
  /// A log this node publishes: its tip, from `own.pack` alone.
  writer: Option<LogWriter>,
}

/// One space's store.
pub struct Store {
  dir: PathBuf,
  space: SpaceId,
  caps: Caps,
  /// Each statement held, with every signature seen for it.
  statements: BTreeMap<Hash, Vec<Signed>>,
  logs: BTreeMap<LogKey, LogData>,
  /// Records whose payload is held, with its size on disk.
  payloads: HashMap<RecordHash, u64>,
  unavailable: HashSet<RecordHash>,
  blobs: HashMap<[u8; 32], u64>,
  backlog: BTreeMap<LogKey, u64>,
  cache: Cache,
  view: View,
  index: Connection,
}

const PACK: &str = "headers.pack";
const OWN_PACK: &str = "own.pack";

/// The records of a pack: `[u32 length, little-endian][bytes]`, one after
/// the other. A torn last record (a crash while appending) is not one.
fn read_pack(path: &Path) -> Result<Vec<Vec<u8>>> {
  let Some(bytes) = read_opt(path)? else {
    return Ok(vec![]);
  };
  let mut out = Vec::new();
  let mut rest = bytes.as_slice();
  while rest.len() >= 4 {
    let n = u32::from_le_bytes(rest[..4].try_into().expect("four bytes")) as usize;
    if n > MAX_HEADER || rest.len() < 4 + n {
      break;
    }
    out.push(rest[4..4 + n].to_vec());
    rest = &rest[4 + n..];
  }
  Ok(out)
}

/// Appends records to a pack, synced before it returns.
fn append_pack(path: &Path, records: &[&[u8]]) -> Result<()> {
  // What a crash left of a torn record goes first, or what follows would
  // be read as part of it.
  let good: usize = read_pack(path)?.iter().map(|r| 4 + r.len()).sum();
  let mut f = fs::OpenOptions::new()
    .create(true)
    .truncate(false)
    .write(true)
    .open(path)
    .map_err(io(path))?;
  f.set_len(good as u64).map_err(io(path))?;
  let mut buf = Vec::new();
  for r in records {
    buf.extend_from_slice(&(r.len() as u32).to_le_bytes());
    buf.extend_from_slice(r);
  }
  use std::io::Seek;
  f.seek(std::io::SeekFrom::End(0)).map_err(io(path))?;
  f.write_all(&buf).map_err(io(path))?;
  f.sync_all().map_err(io(path))
}

impl Store {
  /// A new space, founded here: `genesis` is its first statement
  /// (`statement::found`).
  pub fn create(dir: &Path, genesis: &Signed, caps: Caps) -> Result<Store> {
    let space = SpaceId::of_genesis(genesis.hash());
    let mut store = Store::join(dir, space, caps)?;
    store.ingest_statements(std::slice::from_ref(genesis))?;
    Ok(store)
  }

  /// A space joined: its ID is pinned, and everything else arrives.
  pub fn join(dir: &Path, space: SpaceId, caps: Caps) -> Result<Store> {
    for sub in ["statements", "logs", "payloads", "blobs"] {
      let d = dir.join(sub);
      fs::create_dir_all(&d).map_err(io(&d))?;
    }
    let pin = dir.join("space");
    match read_opt(&pin)? {
      Some(_) => return refused("a space is already kept there"),
      None => write_whole(&pin, space.to_string().as_bytes())?,
    }
    Store::open(dir, caps)
  }

  /// The space kept in `dir`. The index is made again from the rest.
  pub fn open(dir: &Path, caps: Caps) -> Result<Store> {
    let pin = dir.join("space");
    let text = read_opt(&pin)?.ok_or_else(|| Error::Corrupt("no space is kept there".into()))?;
    let space = std::str::from_utf8(&text)
      .ok()
      .and_then(|t| unhex::<32>(t.trim()))
      .map(SpaceId)
      .ok_or_else(|| Error::Corrupt("the pin is not a space's ID".into()))?;

    let mut statements: BTreeMap<Hash, Vec<Signed>> = BTreeMap::new();
    let sdir = dir.join("statements");
    for name in names(&sdir)? {
      let path = sdir.join(&name);
      let bytes = fs::read(&path).map_err(io(&path))?;
      let Ok(variants) = decode_exact::<Vec<Signed>>(&bytes) else {
        continue; // a torn file: offered again by a peer
      };
      if let Some(first) = variants.first() {
        statements.insert(first.hash(), variants);
      }
    }

    let mut logs: BTreeMap<LogKey, LogData> = BTreeMap::new();
    let ldir = dir.join("logs");
    for m in names(&ldir)? {
      let Some(member) = unhex::<16>(&m).map(MemberId) else {
        continue;
      };
      for l in names(&ldir.join(&m))? {
        let Some(log) = unhex::<16>(&l).map(LogId) else {
          continue;
        };
        let d = ldir.join(&m).join(&l);
        let mut data = LogData::default();
        for bytes in read_pack(&d.join(PACK))? {
          data.put(bytes);
        }
        let own = d.join(OWN_PACK);
        if own.exists() {
          // The tip of a log published here is the last header this node
          // wrote, checkpointed or not: a crash between the two must not
          // make the next entry a fork.
          let mut writer = LogWriter::new(space, member, log);
          for bytes in read_pack(&own)? {
            let hash = record_hash(&bytes);
            if let Ok(h) = Header::decode(&bytes) {
              writer = LogWriter::resume(hash, &h);
            }
            data.put(bytes);
          }
          data.writer = Some(writer);
        }
        let cdir = d.join("checkpoints");
        for name in names(&cdir)? {
          let path = cdir.join(&name);
          let bytes = fs::read(&path).map_err(io(&path))?;
          if let Ok(pair) = decode_exact::<(KeyId, Checkpoint)>(&bytes) {
            data.checkpoints.push(pair);
          }
        }
        logs.insert((member, log), data);
      }
    }

    let mut payloads = HashMap::new();
    let mut unavailable = HashSet::new();
    let pdir = dir.join("payloads");
    for name in names(&pdir)? {
      let path = pdir.join(&name);
      if let Some(h) = name.strip_suffix(".none").and_then(unhex::<32>) {
        unavailable.insert(RecordHash(h));
      } else if let Some(h) = unhex::<32>(&name) {
        let len = fs::metadata(&path).map_err(io(&path))?.len();
        payloads.insert(RecordHash(h), len);
      }
    }
    let mut blobs = HashMap::new();
    let bdir = dir.join("blobs");
    for name in names(&bdir)? {
      if let Some(h) = unhex::<32>(&name) {
        let path = bdir.join(&name);
        blobs.insert(h, fs::metadata(&path).map_err(io(&path))?.len());
      }
    }
    let backlog = match read_opt(&dir.join("backlog"))? {
      Some(bytes) => decode_exact::<Vec<(MemberId, LogId, u64)>>(&bytes)
        .map_err(Error::Corrupt)?
        .into_iter()
        .map(|(m, l, s)| ((m, l), s))
        .collect(),
      None => BTreeMap::new(),
    };

    // The index is derived: whatever is there is replaced.
    let ipath = dir.join("index.sqlite");
    remove(&ipath)?;
    let index = Connection::open(&ipath)?;
    index.execute_batch(
      "PRAGMA journal_mode = MEMORY; PRAGMA synchronous = OFF;
       CREATE TABLE records (
         hash BLOB PRIMARY KEY, member BLOB NOT NULL, log BLOB NOT NULL, seq INTEGER NOT NULL,
         kind INTEGER NOT NULL, target BLOB, replies_to BLOB, shown INTEGER NOT NULL
       ) WITHOUT ROWID;
       CREATE INDEX records_kind ON records (kind);
       CREATE INDEX records_member ON records (member);
       CREATE INDEX records_target ON records (target);
       CREATE INDEX records_replies ON records (replies_to);
       CREATE TABLE names (record BLOB NOT NULL, blob BLOB NOT NULL, len INTEGER NOT NULL);
       CREATE INDEX names_blob ON names (blob);
       CREATE VIRTUAL TABLE texts USING fts5 (title, text, hash UNINDEXED);",
    )?;

    let mut cache = Cache::default();
    let view = view_with(&space, &[], &[], &[], &mut cache, &Limits::LOCAL)?;
    let mut store = Store {
      dir: dir.to_owned(),
      space,
      caps,
      statements,
      logs,
      payloads,
      unavailable,
      blobs,
      backlog,
      cache,
      view,
      index,
    };
    store.refresh()?;
    Ok(store)
  }

  pub fn space(&self) -> SpaceId {
    self.space
  }

  /// The space, as what is held makes it.
  pub fn view(&self) -> &View {
    &self.view
  }

  pub fn caps(&self) -> &Caps {
    &self.caps
  }

  fn log_dir(&self, key: &LogKey) -> PathBuf {
    self
      .dir
      .join("logs")
      .join(hex(&key.0.0))
      .join(hex(&key.1.0))
  }

  fn payload_path(&self, record: &RecordHash) -> PathBuf {
    self.dir.join("payloads").join(hex(&record.0))
  }

  fn blob_path(&self, hash: &[u8; 32]) -> PathBuf {
    self.dir.join("blobs").join(hex(hash))
  }

  /// The view and the index again, from what is held; then what the view
  /// says to do: statements it set aside go, and so do the bytes of what
  /// is erased, with the blobs only they named.
  fn refresh(&mut self) -> Result<()> {
    loop {
      let statements: Vec<Signed> = self.statements.values().flatten().cloned().collect();
      let headers: Vec<Vec<u8>> = self
        .logs
        .values()
        .flat_map(|l| l.headers.values().cloned())
        .collect();
      let checkpoints: Vec<Checkpoint> = self
        .logs
        .values()
        .flat_map(|l| l.checkpoints.iter().map(|(_, c)| c.clone()))
        .collect();
      self.view = view_with(
        &self.space,
        &statements,
        &headers,
        &checkpoints,
        &mut self.cache,
        &Limits::LOCAL,
      )?;
      // What the roster set aside is not kept: every store then holds the
      // same statements, whatever it was offered first.
      let gone: Vec<Hash> = self.view.roster.rejected.keys().copied().collect();
      if gone.is_empty() {
        break;
      }
      for h in gone {
        self.statements.remove(&h);
        remove(&self.dir.join("statements").join(hex(&h.0)))?;
      }
    }
    // Erased: the payload and its salt go; the header stays.
    let erased: Vec<RecordHash> = self
      .view
      .marks
      .iter()
      .filter(|(h, m)| matches!(m.content, Content::Erased { .. }) && self.payloads.contains_key(h))
      .map(|(h, _)| *h)
      .collect();
    let mut orphans: BTreeSet<[u8; 32]> = BTreeSet::new();
    for record in erased {
      if let Some(post) = self.post_of(&record)? {
        orphans.extend(post.attachments.iter().map(|a| a.hash));
      }
      remove(&self.payload_path(&record))?;
      self.payloads.remove(&record);
    }
    self.reindex()?;
    // The blobs only an erased record named.
    for blob in orphans {
      let named: i64 = self.index.query_row(
        "SELECT count(*) FROM names WHERE blob = ?1",
        params![blob.as_slice()],
        |r| r.get(0),
      )?;
      if named == 0 && self.blobs.remove(&blob).is_some() {
        remove(&self.blob_path(&blob))?;
      }
    }
    Ok(())
  }

  fn reindex(&mut self) -> Result<()> {
    let tx = self.index.unchecked_transaction()?;
    tx.execute_batch("DELETE FROM records; DELETE FROM names; DELETE FROM texts;")?;
    {
      let mut record = tx.prepare(
        "INSERT INTO records (hash, member, log, seq, kind, target, replies_to, shown)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
      )?;
      let mut name = tx.prepare("INSERT INTO names (record, blob, len) VALUES (?1, ?2, ?3)")?;
      let mut text = tx.prepare("INSERT INTO texts (title, text, hash) VALUES (?1, ?2, ?3)")?;
      for (hash, h) in &self.view.records {
        let shown = self.view.marks[hash].content == Content::Shown;
        // A payload is read only for what stands and is shown: what is
        // withdrawn is out of search at once.
        let post = if shown && h.class() == KindClass::Contribution {
          read_post(&self.payload_path(hash), self.payloads.contains_key(hash))?
        } else {
          None
        };
        record.execute(params![
          hash.0.as_slice(),
          h.member.0.as_slice(),
          h.log.0.as_slice(),
          h.seq as i64,
          h.kind as i64,
          h.target.map(|t| t.0.to_vec()),
          post
            .as_ref()
            .and_then(|p| p.replies_to)
            .map(|t| t.0.to_vec()),
          shown as i64,
        ])?;
        if let Some(post) = post {
          text.execute(params![
            post.title.as_deref().unwrap_or(""),
            post.text,
            hash.0.as_slice()
          ])?;
          for a in &post.attachments {
            name.execute(params![hash.0.as_slice(), a.hash.as_slice(), a.len as i64])?;
          }
        }
      }
    }
    tx.commit()?;
    Ok(())
  }

  fn post_of(&self, record: &RecordHash) -> Result<Option<Post>> {
    read_post(
      &self.payload_path(record),
      self.payloads.contains_key(record),
    )
  }

  // ---- limits ---------------------------------------------------------

  /// What is kept of `member`: headers, checkpoints and payloads, in bytes.
  pub fn kept(&self, member: &MemberId) -> u64 {
    let mut n = 0;
    for ((m, _), l) in &self.logs {
      if m != member {
        continue;
      }
      n += l.headers.values().map(|h| h.len() as u64 + 4).sum::<u64>();
      n += l.checkpoints.len() as u64 * 3500;
      n += l
        .headers
        .keys()
        .filter_map(|h| self.payloads.get(h))
        .sum::<u64>();
    }
    n
  }

  /// The content kept of the space, in bytes: headers, checkpoints,
  /// payloads and blobs. Trust statements are not in it: they are
  /// bounded by their signers and take nothing from this.
  pub fn total(&self) -> u64 {
    let members: BTreeSet<MemberId> = self.logs.keys().map(|k| k.0).collect();
    members.iter().map(|m| self.kept(m)).sum::<u64>() + self.blobs.values().sum::<u64>()
  }

  /// An equal share of the space's total: when the total is full, the
  /// members who hold more than this are stopped, and nobody below it.
  /// (So what is kept can pass the total, by less than as much again.)
  fn share(&self) -> u64 {
    self.caps.space_total / self.view.roster.members.len().max(1) as u64
  }

  fn room(&self, member: &MemberId, more: u64) -> Result<()> {
    let of = self.kept(member) + more;
    if of > self.caps.kept_per_member {
      return Err(Error::Limit(format!("what is kept of {member}")));
    }
    if self.total() + more > self.caps.space_total && of > self.share() {
      return Err(Error::Limit("the space's total".into()));
    }
    Ok(())
  }

  /// The tips at joining (the welcome's): what is at or before them is
  /// backlog, fetched under the space's total alone and never news. They
  /// are the inviter's word and decide this node's pace, no view.
  pub fn set_backlog(&mut self, tips: &[(MemberId, LogId, u64)]) -> Result<()> {
    self.backlog = tips.iter().map(|(m, l, s)| ((*m, *l), *s)).collect();
    let bytes = postcard::to_stdvec(&tips.to_vec()).expect("tips serialize");
    write_whole(&self.dir.join("backlog"), &bytes)
  }

  /// Whether a standing record is backlog: at or before its log's tip at
  /// joining.
  pub fn is_backlog(&self, record: &RecordHash) -> bool {
    self.view.records.get(record).is_some_and(|h| {
      self
        .backlog
        .get(&(h.member, h.log))
        .is_some_and(|tip| h.seq <= *tip)
    })
  }

  /// The payloads to fetch now: of standing contributions that are shown
  /// (never of what is withdrawn or erased), not held. The backlog first,
  /// newest first, members in turn, under the space's total; then what is
  /// new, each member's in order, within `allowance`.
  pub fn plan(&self, allowance: &Allowance) -> Plan {
    let mut plan = Plan::default();
    let mut old: BTreeMap<MemberId, Vec<Fetch>> = BTreeMap::new();
    let mut new: BTreeMap<MemberId, Vec<(u64, Fetch)>> = BTreeMap::new();
    for (hash, h) in &self.view.records {
      if h.class() != KindClass::Contribution
        || h.epoch != 0
        || h.payload.len == 0
        || self.view.marks[hash].content != Content::Shown
        || self.payloads.contains_key(hash)
      {
        continue;
      }
      let fetch = Fetch {
        record: *hash,
        member: h.member,
        len: h.payload.len,
        backlog: self.is_backlog(hash),
      };
      if fetch.backlog {
        old.entry(h.member).or_default().push(fetch);
      } else {
        new.entry(h.member).or_default().push((h.seq, fetch));
      }
    }
    let mut total = self.total();
    let mut kept: BTreeMap<MemberId, u64> = BTreeMap::new();
    let share = self.share();
    let mut take = |f: Fetch, plan: &mut Plan| -> bool {
      let len = f.len as u64 + 32;
      let of = kept.entry(f.member).or_insert_with(|| self.kept(&f.member));
      if total + len > self.caps.space_total {
        plan.full = true;
        // The heaviest are stopped first: nobody below an equal share.
        if *of + len > share {
          return false;
        }
      }
      if *of + len > self.caps.kept_per_member {
        if !plan.over.contains(&f.member) {
          plan.over.push(f.member);
        }
        return false;
      }
      total += len;
      *of += len;
      plan.payloads.push(f);
      true
    };
    // Backlog: the newest of each member, in turn.
    for list in old.values_mut() {
      list.sort_by_key(|f| std::cmp::Reverse(self.view.records[&f.record].seq));
    }
    let mut turn = 0;
    loop {
      let mut any = false;
      for list in old.values() {
        if let Some(f) = list.get(turn) {
          any = true;
          take(*f, &mut plan);
        }
      }
      if !any {
        break;
      }
      turn += 1;
    }
    // New: in order, within what each member may take now.
    for (member, mut list) in new {
      list.sort_by_key(|(seq, f)| (*seq, f.record));
      let mut left = *allowance
        .per_member
        .get(&member)
        .unwrap_or(&allowance.new_bytes);
      for (_, f) in list {
        if (f.len as u64) > left {
          if !plan.over.contains(&member) {
            plan.over.push(member);
          }
          break;
        }
        if !take(f, &mut plan) {
          break;
        }
        left -= f.len as u64;
      }
    }
    plan
  }

  // ---- trust statements -----------------------------------------------

  /// Every statement held, as it came (one of a kind not known too): what
  /// a peer is offered.
  pub fn statements(&self) -> Vec<Signed> {
    self.statements.values().flatten().cloned().collect()
  }

  /// How many statements a member may have signed of those kept here.
  fn quota(roster: &crate::trust::SpaceRoster, member: &MemberId) -> usize {
    if roster.ever_admin(member) {
      Limits::ADMIN
    } else {
      Limits::PLAIN
    }
  }

  /// The statements kept that each member signed (their devices' too).
  fn signed_by_members(
    &self,
    roster: &crate::trust::SpaceRoster,
  ) -> BTreeMap<MemberId, BTreeSet<Hash>> {
    let mut out: BTreeMap<MemberId, BTreeSet<Hash>> = BTreeMap::new();
    for (h, variants) in &self.statements {
      for s in variants {
        if let Some(m) = s.signer.and_then(|k| roster.whose(&k)) {
          out.entry(m).or_default().insert(*h);
        }
      }
    }
    out
  }

  /// What is always taken of a member, whatever they have filled: their
  /// departure, and the delegation of a log a removal of them pins.
  fn always(roster: &crate::trust::SpaceRoster, s: &Signed, member: &MemberId) -> bool {
    use crate::statement::{Delegation, Departure, Kind};
    match s.kind() {
      Some(Kind::Departure) => s.decode::<Departure>().is_ok_and(|d| d.member == *member),
      Some(Kind::Delegation) => s.decode::<Delegation>().is_ok_and(|d| {
        d.member == *member
          && roster.members.get(member).is_some_and(|m| {
            let mut pins = m.cuts.iter().flatten();
            pins.any(|(l, _)| *l == d.log)
          })
      }),
      _ => false,
    }
  }

  fn save_statement(&mut self, h: &Hash) -> Result<()> {
    let path = self.dir.join("statements").join(hex(&h.0));
    match self.statements.get(h).filter(|v| !v.is_empty()) {
      Some(variants) => {
        let bytes = postcard::to_stdvec(variants).expect("statements serialize");
        write_whole(&path, &bytes)
      }
      None => {
        self.statements.remove(h);
        remove(&path)
      }
    }
  }

  /// Takes trust statements, in any order.
  ///
  /// **Every bound is its signer's** (store §1.3): a statement counts
  /// against the member who signed it (a device's against its log's
  /// member), 256 for a plain member and 16,384 for one who is or was an
  /// admin, and there is no bound on the whole for one member to use up.
  /// Past theirs, a member's further statements are not taken (and not
  /// even verified), except their departure and the delegation of a log
  /// a removal of them pins, for which another of theirs gives way.
  ///
  /// Kept: what the roster counts, what is of a kind not known and
  /// verifies against its signer, and what a member of the space signed
  /// that waits for a roster head (within `Caps`, per signer). Not kept:
  /// what the roster sets aside, what nobody of the space signed (it can
  /// be offered again once its signer is known), a route that is not its
  /// log's newest.
  pub fn ingest_statements(&mut self, batch: &[Signed]) -> Result<Ingested> {
    let mut out = Ingested::default();
    let mut added: Vec<Signed> = Vec::new();
    let mut trial = self.statements.clone();
    {
      // Before any signature is checked: who is over their bound.
      let roster = &self.view.roster;
      let mut signed = self.signed_by_members(roster);
      for s in batch {
        if s.size() > MAX_STATEMENT {
          out.rejected.insert(s.hash(), "too large".into());
          continue;
        }
        let h = s.hash();
        let variants = trial.entry(h).or_default();
        if variants.contains(s) {
          continue;
        }
        let same = variants.iter().filter(|v| v.signer == s.signer).count();
        if same >= Limits::LOCAL.sigs_per_body {
          out.dropped += 1;
          continue;
        }
        if let Some(m) = s.signer.and_then(|k| roster.whose(&k)) {
          let of = signed.entry(m).or_default();
          let mine = matches!(
            s.kind(),
            Some(crate::statement::Kind::Departure | crate::statement::Kind::Delegation)
          );
          if !of.contains(&h) && of.len() >= Store::quota(roster, &m) && !mine {
            out.dropped += 1;
            continue;
          }
          of.insert(h);
        }
        variants.push(s.clone());
        added.push(s.clone());
      }
    }
    if added.is_empty() {
      return Ok(out);
    }
    let all: Vec<&Signed> = trial.values().flatten().collect();
    let roster = crate::trust::evaluate_with(
      &self.space,
      all.iter().copied(),
      &mut self.cache,
      &Limits::LOCAL,
    )?;
    drop(trial);
    let waits = |h: &Hash| !roster.used.contains(h) && !roster.newer.contains(h);
    let mut signed = self.signed_by_members(&roster);
    let mut changed = false;
    added.sort_by_key(|s| (s.hash(), s.signer));
    for s in added {
      let h = s.hash();
      if let Some(why) = roster.rejected.get(&h) {
        out.rejected.insert(h, why.clone());
        continue;
      }
      let fresh = !self.statements.contains_key(&h);
      let Some(signer) = s.signer else {
        // A re-issue batch: kept when a valid entry names it.
        if roster.used.contains(&h) && fresh {
          self.statements.insert(h, vec![s]);
          self.save_statement(&h)?;
          out.kept += 1;
          changed = true;
        } else {
          out.dropped += fresh as usize;
        }
        continue;
      };
      if !waits(&h) && !roster.counts(&h, &signer) {
        out
          .rejected
          .insert(h, "not signed by whom it must be".into());
        continue;
      }
      let Some(member) = roster.whose(&signer) else {
        // Nobody of the space vouches for it (yet).
        out.dropped += 1;
        continue;
      };
      let of = signed.entry(member).or_default();
      if !of.contains(&h) {
        let over = of.len() >= Store::quota(&roster, &member);
        let waiting = of.iter().filter(|x| waits(x)).count();
        let unread = of.iter().filter(|x| roster.newer.contains(x)).count();
        if (waits(&h) && waiting >= self.caps.pending_statements)
          || (roster.newer.contains(&h) && unread >= self.caps.newer_statements)
        {
          out.dropped += 1;
          continue;
        }
        if over {
          // Their departure, and the delegation of a log a removal pins,
          // are always taken: another of theirs gives way.
          let victim = if Store::always(&roster, &s, &member) {
            let mut theirs = of.iter().rev().filter(|x| {
              let held = self.statements.get(x).into_iter().flatten();
              !held.clone().any(|v| Store::always(&roster, v, &member))
            });
            theirs.next().copied()
          } else {
            None
          };
          let Some(victim) = victim else {
            out.dropped += 1;
            continue;
          };
          if let Some(v) = self.statements.get_mut(&victim) {
            v.retain(|x| x.signer.and_then(|k| roster.whose(&k)) != Some(member));
          }
          self.save_statement(&victim)?;
          of.remove(&victim);
        }
        of.insert(h);
      }
      self.statements.entry(h).or_default().push(s);
      self.save_statement(&h)?;
      out.kept += fresh as usize;
      changed = true;
    }
    if changed {
      self.refresh()?;
      // Of a log's routes only the newest is kept.
      let mut old = Vec::new();
      for (h, variants) in &self.statements {
        let Some(Ok(r)) = variants
          .first()
          .map(|s| s.decode::<crate::statement::Route>())
        else {
          continue;
        };
        let newest = self.view.roster.logs.get(&(r.member, r.log));
        let newest = newest.and_then(|l| l.route.as_ref());
        if self.view.roster.used.contains(h)
          && newest.is_some_and(|n| (n.seq, n.endpoint) != (r.seq, r.endpoint))
        {
          old.push(*h);
        }
      }
      for h in &old {
        self.statements.remove(h);
        self.save_statement(h)?;
      }
      if !old.is_empty() {
        self.refresh()?;
      }
    }
    Ok(out)
  }

  // ---- checkpoints and headers ------------------------------------------

  /// Whether an entry is cut off by a removal's pins.
  fn cut(&self, hash: &RecordHash) -> bool {
    self.view.refused.get(hash) == Some(&crate::view::Refused::OutsidePins)
  }

  /// Whether `from`, cut off, still leads to an entry within the pins:
  /// then it and what is between are the proof of that entry (a
  /// checkpoint signs a tip, and the pin is below it), and are handed
  /// over as that, headers alone.
  fn links(&self, l: &LogData, from: &RecordHash) -> bool {
    let mut at = Some(*from);
    while let Some(h) = at {
      if !self.cut(&h) {
        return self.view.records.contains_key(&h);
      }
      at = l.decoded.get(&h).and_then(|x| x.prev);
    }
    false
  }

  /// The checkpoints to offer a peer: for each device of each log, those
  /// of its tips. Not those over entries a removal's pins cut off, unless
  /// nothing else proves what stays of that log.
  pub fn checkpoints(&self) -> Vec<Checkpoint> {
    let mut out = Vec::new();
    for l in self.logs.values() {
      let within = l.checkpoints.iter().any(|(_, c)| !self.cut(&c.head));
      for (_, c) in &l.checkpoints {
        if !self.cut(&c.head) || (!within && self.links(l, &c.head)) {
          out.push(c.clone());
        }
      }
    }
    out
  }

  /// What entries a removal's pins cut off are kept before `purge` drops
  /// them: 30 days, for the user to look at (store §1.3).
  pub const CUT_KEPT_SECS: i64 = 30 * 24 * 3600;

  /// Drops what removals' pins cut off and has been kept long enough.
  /// `now` is the caller's clock, in seconds: there is none here. A log's
  /// time starts at the first call that finds entries of it cut off, so
  /// this is to be called now and then (daily), and after a removal.
  /// Dropped: the payloads of entries cut off, with the blobs only they
  /// named; and of a log of which nothing stays, the headers and
  /// checkpoints too. Headers between a pinned entry and the checkpoint
  /// over it stay: they are what proves the entry.
  pub fn purge(&mut self, now: i64) -> Result<Purged> {
    let mut out = Purged::default();
    let keys: Vec<LogKey> = self.logs.keys().copied().collect();
    let mut changed = false;
    for key in keys {
      let l = &self.logs[&key];
      let cut: Vec<RecordHash> = l.headers.keys().filter(|h| self.cut(h)).copied().collect();
      let mark = self.log_dir(&key).join("cut-since");
      if cut.is_empty() {
        remove(&mark)?;
        continue;
      }
      let since = read_opt(&mark)?
        .and_then(|b| String::from_utf8(b).ok())
        .and_then(|t| t.trim().parse::<i64>().ok());
      let Some(since) = since else {
        fs::create_dir_all(self.log_dir(&key)).map_err(io(&mark))?;
        write_whole(&mark, now.to_string().as_bytes())?;
        out.marked += 1;
        continue;
      };
      if now.saturating_sub(since) < Store::CUT_KEPT_SECS {
        continue;
      }
      let mut orphans: BTreeSet<[u8; 32]> = BTreeSet::new();
      for record in &cut {
        if self.payloads.contains_key(record) {
          if let Some(post) = self.post_of(record)? {
            orphans.extend(post.attachments.iter().map(|a| a.hash));
          }
          remove(&self.payload_path(record))?;
          self.payloads.remove(record);
          out.payloads += 1;
        }
      }
      // Nothing of the log stays: its headers prove nothing any more.
      let l = &self.logs[&key];
      if cut.len() == l.headers.len() && l.writer.is_none() {
        out.headers += cut.len();
        let dir = self.log_dir(&key);
        fs::remove_dir_all(&dir).map_err(io(&dir))?;
        self.logs.remove(&key);
        changed = true;
      }
      self.reindex()?;
      for blob in orphans {
        let named: i64 = self.index.query_row(
          "SELECT count(*) FROM names WHERE blob = ?1",
          params![blob.as_slice()],
          |r| r.get(0),
        )?;
        if named == 0 && self.blobs.remove(&blob).is_some() {
          remove(&self.blob_path(&blob))?;
        }
      }
    }
    if changed {
      self.refresh()?;
    }
    Ok(out)
  }

  /// Takes a checkpoint: only when a device the roster binds to its log
  /// signed it (so the trust statements go first). Then its head, and
  /// through `prev` every header before, can be taken (`wanted_headers`).
  /// True when it is new here.
  pub fn ingest_checkpoint(&mut self, c: &Checkpoint) -> Result<bool> {
    if c.space != self.space {
      return refused("a checkpoint of another space");
    }
    let key = (c.member, c.log);
    let Some(device) = self
      .view
      .roster
      .logs
      .get(&key)
      .and_then(|l| l.signer(c, &mut self.cache))
      .map(|d| d.key_id())
    else {
      return refused("no device the roster binds to that log signed it");
    };
    // Of a removed member, a log the removal does not name keeps nothing:
    // nothing of it is fetched again.
    let unnamed = self.view.roster.members.get(&c.member).is_some_and(|m| {
      let mut sets = m.cuts.iter();
      sets.any(|pins| !pins.iter().any(|(l, _)| *l == c.log))
    });
    if unnamed {
      return refused("its member was removed, and nothing of that log is kept");
    }
    self.room(&c.member, 3500)?;
    if !self.keep_checkpoint(key, device, c.clone())? {
      return Ok(false);
    }
    self.refresh()?;
    Ok(true)
  }

  /// Keeps `c` unless the same device's checkpoints already cover its
  /// head, and lets go of those of that device it covers.
  fn keep_checkpoint(&mut self, key: LogKey, device: KeyId, c: Checkpoint) -> Result<bool> {
    let dir = self.log_dir(&key).join("checkpoints");
    let data = self.logs.entry(key).or_default();
    // Only a checkpoint that is its head's (seq and roster) covers what
    // is before it.
    let whole = data
      .decoded
      .get(&c.head)
      .is_some_and(|h| h.seq == c.seq && h.roster == c.roster);
    let covers = |tip: &RecordHash, other: &RecordHash| {
      (*tip != c.head || whole) && data.ancestors(tip).contains(other)
    };
    if data
      .checkpoints
      .iter()
      .any(|(d, k)| *d == device && (k.head == c.head || covers(&k.head, &c.head)))
    {
      return Ok(false);
    }
    let name = |d: &KeyId, head: &RecordHash| format!("{}-{}", hex(&d.0[..8]), hex(&head.0));
    let stale: Vec<RecordHash> = data
      .checkpoints
      .iter()
      .filter(|(d, k)| *d == device && covers(&c.head, &k.head))
      .map(|(_, k)| k.head)
      .collect();
    fs::create_dir_all(&dir).map_err(io(&dir))?;
    let bytes = postcard::to_stdvec(&(device, &c)).expect("a checkpoint serializes");
    write_whole(&dir.join(name(&device, &c.head)), &bytes)?;
    data.checkpoints.push((device, c));
    for head in stale {
      data
        .checkpoints
        .retain(|(d, k)| !(*d == device && k.head == head));
      remove(&dir.join(name(&device, &head)))?;
    }
    Ok(true)
  }

  /// The headers that can be taken now and are not held: for each, its
  /// log and its ID (a checkpoint's head, or the `prev` of a header held).
  pub fn wanted_headers(&self) -> Vec<(MemberId, LogId, RecordHash)> {
    let mut out = Vec::new();
    for (key, l) in &self.logs {
      for h in l.expected() {
        out.push((key.0, key.1, h));
      }
    }
    out
  }

  /// Headers of a log held here, from `from` back along `prev`: what a
  /// peer that holds the checkpoint asks for.
  pub fn headers_from(
    &self,
    member: MemberId,
    log: LogId,
    from: RecordHash,
    limit: usize,
  ) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let Some(l) = self.logs.get(&(member, log)) else {
      return out;
    };
    // What a removal's pins cut off is not offered, but as the proof of
    // what is within them.
    if self.cut(&from) && !self.links(l, &from) {
      return out;
    }
    let mut at = Some(from);
    while let Some(h) = at {
      let Some(bytes) = l.headers.get(&h) else {
        break;
      };
      if out.len() >= limit {
        break;
      }
      out.push(bytes.clone());
      at = l.decoded.get(&h).and_then(|x| x.prev);
    }
    out
  }

  /// Takes headers of a log, each only if it is expected: its hash a
  /// checkpoint's head or the `prev` of a header held, so from the newest
  /// back. The first that is not ends the batch (what came before it is
  /// kept). The number taken.
  pub fn ingest_headers(
    &mut self,
    member: MemberId,
    log: LogId,
    headers: &[Vec<u8>],
  ) -> Result<usize> {
    let key = (member, log);
    let dir = self.log_dir(&key);
    let mut taken: Vec<&[u8]> = Vec::new();
    let mut result = Ok(());
    // Room is counted once, then as the batch grows.
    let mut of_member = self.kept(&member);
    let share = self.share();
    let mut total = self.total();
    // The next expected is most often the `prev` of the one just taken.
    let mut next: Option<RecordHash> = None;
    for bytes in headers {
      let hash = record_hash(bytes);
      let expected = next == Some(hash)
        || self
          .logs
          .get(&key)
          .is_some_and(|l| l.expected().contains(&hash));
      if !expected || bytes.len() > MAX_HEADER {
        result = refused("a header nothing held leads to");
        break;
      }
      let len = bytes.len() as u64 + 4;
      if of_member + len > self.caps.kept_per_member {
        result = Err(Error::Limit(format!("what is kept of {member}")));
        break;
      }
      if total + len > self.caps.space_total && of_member + len > share {
        result = Err(Error::Limit("the space's total".into()));
        break;
      }
      of_member += len;
      total += len;
      let data = self.logs.get_mut(&key).expect("expected");
      data.put(bytes.clone());
      next = data.decoded.get(&hash).and_then(|h| h.prev);
      taken.push(bytes);
    }
    if !taken.is_empty() {
      fs::create_dir_all(&dir).map_err(io(&dir))?;
      append_pack(&dir.join(PACK), &taken)?;
      self.refresh()?;
    }
    result.map(|()| taken.len())
  }

  // ---- payloads and blobs -------------------------------------------------

  /// Takes the payload of a record: only of a standing contribution that
  /// is shown (not of what is withdrawn or erased), and only the one its
  /// header names. True when it is new here.
  pub fn ingest_payload(&mut self, record: RecordHash, payload: &Payload) -> Result<bool> {
    let Some(h) = self.view.records.get(&record) else {
      return refused("not a standing record");
    };
    if self.view.marks[&record].content != Content::Shown {
      return refused("withdrawn or erased");
    }
    if !payload.is(&h.payload) {
      return refused("not the payload its header names");
    }
    if self.payloads.contains_key(&record) {
      return Ok(false);
    }
    let member = h.member;
    self.room(&member, payload.bytes.len() as u64 + 32)?;
    self.put_payload(record, payload)?;
    self.reindex()?;
    Ok(true)
  }

  fn put_payload(&mut self, record: RecordHash, payload: &Payload) -> Result<()> {
    let mut bytes = payload.salt.to_vec();
    bytes.extend_from_slice(&payload.bytes);
    write_whole(&self.payload_path(&record), &bytes)?;
    self.payloads.insert(record, bytes.len() as u64);
    if self.unavailable.remove(&record) {
      remove(&self.payload_path(&record).with_extension("none"))?;
    }
    Ok(())
  }

  fn payload(&self, record: &RecordHash) -> Result<Option<Payload>> {
    if !self.payloads.contains_key(record) {
      return Ok(None);
    }
    read_payload(&self.payload_path(record))
  }

  /// A payload for a peer's fetch: of a standing record that is shown.
  /// What its author withdrew is kept and not handed over.
  pub fn payload_for_peer(&self, record: &RecordHash) -> Result<Option<Payload>> {
    match self.view.marks.get(record) {
      Some(m) if m.content == Content::Shown => self.payload(record),
      _ => Ok(None),
    }
  }

  /// Nobody reached had this payload: said to the reader until it comes.
  pub fn mark_unavailable(&mut self, record: RecordHash) -> Result<()> {
    if self.view.records.contains_key(&record) && !self.payloads.contains_key(&record) {
      write_whole(&self.payload_path(&record).with_extension("none"), b"")?;
      self.unavailable.insert(record);
    }
    Ok(())
  }

  /// What a reader finds of a record: none when it is not a standing
  /// contribution.
  pub fn read(&self, record: &RecordHash) -> Result<Option<Reading>> {
    let Some(h) = self.view.records.get(record) else {
      return Ok(None);
    };
    if h.class() != KindClass::Contribution {
      return Ok(None);
    }
    Ok(Some(match &self.view.marks[record].content {
      Content::Erased { by } => Reading::Erased { by: by.clone() },
      Content::Withdrawn { by } => Reading::Withdrawn { by: by.clone() },
      Content::Shown => match self.payload(record)? {
        Some(p) => Reading::Here(p),
        None if self.unavailable.contains(record) => Reading::Unavailable,
        None => Reading::NotFetched,
      },
    }))
  }

  /// The blobs named by shown records held and not here, with their
  /// sizes: those no larger than `Caps::blob_unasked`, or all of them.
  pub fn wanted_blobs(&self, asked: bool) -> Result<Vec<([u8; 32], u64)>> {
    let mut q = self
      .index
      .prepare("SELECT DISTINCT blob, len FROM names ORDER BY blob")?;
    let rows = q.query_map([], |r| Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, i64>(1)?)))?;
    let mut out = Vec::new();
    for row in rows {
      let (blob, len) = row?;
      let Ok(hash) = <[u8; 32]>::try_from(blob) else {
        continue;
      };
      if !self.blobs.contains_key(&hash) && (asked || len as u64 <= self.caps.blob_unasked) {
        out.push((hash, len as u64));
      }
    }
    Ok(out)
  }

  /// Whether a shown record held names this blob, and with what size.
  fn named(&self, hash: &[u8; 32]) -> Result<Option<(RecordHash, u64)>> {
    let mut q = self
      .index
      .prepare("SELECT record, len FROM names WHERE blob = ?1 ORDER BY record LIMIT 1")?;
    let mut rows = q.query(params![hash.as_slice()])?;
    Ok(match rows.next()? {
      Some(r) => {
        let record: Vec<u8> = r.get(0)?;
        let len: i64 = r.get(1)?;
        <[u8; 32]>::try_from(record)
          .ok()
          .map(|h| (RecordHash(h), len as u64))
      }
      None => None,
    })
  }

  /// Takes a blob from a peer: only one a shown record held names, with
  /// the size it names, and (unasked) within `Caps::blob_unasked`. This
  /// and publishing here are the only ways into the space's blob store.
  pub fn ingest_blob(&mut self, bytes: &[u8], asked: bool) -> Result<bool> {
    let hash = *blake3::hash(bytes).as_bytes();
    let Some((record, len)) = self.named(&hash)? else {
      return refused("no record held names that blob");
    };
    if len != bytes.len() as u64 {
      return refused("not the size its record names");
    }
    if !asked && len > self.caps.blob_unasked {
      return Err(Error::Limit("a blob nobody asked for".into()));
    }
    if self.blobs.contains_key(&hash) {
      return Ok(false);
    }
    let member = self.view.records[&record].member;
    self.room(&member, len)?;
    self.put_blob(hash, bytes)?;
    Ok(true)
  }

  fn put_blob(&mut self, hash: [u8; 32], bytes: &[u8]) -> Result<()> {
    write_whole(&self.blob_path(&hash), bytes)?;
    self.blobs.insert(hash, bytes.len() as u64);
    Ok(())
  }

  /// A blob for a peer's fetch: only one that is in this space's own
  /// blob store and that a shown record names. A hash held anywhere else
  /// on the node is nothing here, and is never said.
  pub fn blob_for_peer(&self, hash: &[u8; 32]) -> Result<Option<Vec<u8>>> {
    if !self.blobs.contains_key(hash) || self.named(hash)?.is_none() {
      return Ok(None);
    }
    read_opt(&self.blob_path(hash))
  }

  // ---- publishing here ----------------------------------------------------

  /// The roster head a log's next entry names: one this node holds that
  /// is the last entry's or a descendant of it. While the roster is
  /// forked a device goes on naming its own side.
  fn head_for(&self, last: Option<Hash>) -> Result<Hash> {
    let roster = &self.view.roster;
    roster
      .heads
      .iter()
      .find(|h| last.is_none_or(|l| roster.descends(h, &l) == Some(true)))
      .copied()
      .or(last)
      .ok_or_else(|| Error::Refused("no roster head is held".into()))
  }

  fn writer(&mut self, key: LogKey) -> Result<&mut LogWriter> {
    if !self.view.roster.logs.contains_key(&key) {
      return refused("no delegation of that log is held");
    }
    let space = self.space;
    let data = self.logs.entry(key).or_default();
    Ok(
      data
        .writer
        .get_or_insert_with(|| LogWriter::new(space, key.0, key.1)),
    )
  }

  fn wrote(&mut self, key: LogKey, bytes: Vec<u8>) -> Result<()> {
    let dir = self.log_dir(&key);
    fs::create_dir_all(&dir).map_err(io(&dir))?;
    // On disk before anything else knows of it: the tip of a log
    // published here is the last header in this file.
    append_pack(&dir.join(OWN_PACK), &[&bytes])?;
    self.logs.get_mut(&key).expect("a writer").put(bytes);
    Ok(())
  }

  /// The next entry of a log this node publishes, not written: its exact
  /// bytes and its ID, for what must be shown or approved first (an
  /// approval binds `Written::hash`, which covers the kind, the target
  /// and the payload's reference). `publish` then writes exactly it.
  fn drafted(
    &self,
    key: LogKey,
    kind: u16,
    payload: crate::envelope::PayloadRef,
    target: Option<RecordHash>,
  ) -> Result<Written> {
    if !self.view.roster.logs.contains_key(&key) {
      return refused("no delegation of that log is held");
    }
    let roster = self.head_for(self.last_roster(&key))?;
    let mut writer = self
      .logs
      .get(&key)
      .and_then(|l| l.writer.clone())
      .unwrap_or_else(|| LogWriter::new(self.space, key.0, key.1));
    let mut header = writer.draft(roster, kind, payload);
    header.target = target;
    writer
      .commit(header)
      .map_err(|e| Error::Refused(format!("{e:?}")))
  }

  /// The contribution `write` would write now, not written.
  pub fn draft(
    &self,
    member: MemberId,
    log: LogId,
    kind: u16,
    payload: &Payload,
  ) -> Result<Written> {
    let reference = payload.reference();
    if !payload.is(&reference) {
      return refused("a payload over the limit");
    }
    self.drafted((member, log), kind, reference, None)
  }

  /// The act `write_act` would write now, not written.
  pub fn draft_act(
    &self,
    member: MemberId,
    log: LogId,
    kind: u16,
    target: RecordHash,
  ) -> Result<Written> {
    let empty = crate::envelope::PayloadRef::EMPTY;
    self.drafted((member, log), kind, empty, Some(target))
  }

  /// Writes exactly what was drafted, byte for byte: refused when the
  /// log has moved since (draft again, and ask again). A contribution
  /// with its payload and the blobs it names, written first. It is a
  /// record once `seal` has signed a checkpoint over it; a crash before
  /// that loses nothing and forks nothing.
  pub fn publish(
    &mut self,
    drafted: &Written,
    payload: Option<&Payload>,
    blobs: &[&[u8]],
  ) -> Result<RecordHash> {
    let h = &drafted.header;
    let key = (h.member, h.log);
    if payload.map_or(h.payload != crate::envelope::PayloadRef::EMPTY, |p| {
      !p.is(&h.payload)
    }) {
      return refused("not the payload the draft names");
    }
    let size = payload.map_or(0, |p| p.bytes.len() as u64 + 32);
    self.room(&h.member, size + 300)?;
    let mut writer = self.writer(key)?.clone();
    let w = writer
      .commit(h.clone())
      .map_err(|e| Error::Refused(format!("the log moved since the draft: {e:?}")))?;
    if w.hash != drafted.hash || w.bytes != drafted.bytes {
      return refused("not the bytes that were drafted");
    }
    for b in blobs {
      self.put_blob(*blake3::hash(b).as_bytes(), b)?;
    }
    if let Some(p) = payload {
      self.put_payload(w.hash, p)?;
    }
    self.wrote(key, w.bytes)?;
    self.logs.get_mut(&key).expect("a writer").writer = Some(writer);
    Ok(w.hash)
  }

  /// Writes a contribution to a log this node publishes (`draft`, then
  /// `publish`).
  pub fn write(
    &mut self,
    member: MemberId,
    log: LogId,
    kind: u16,
    payload: &Payload,
    blobs: &[&[u8]],
  ) -> Result<RecordHash> {
    let drafted = self.draft(member, log, kind, payload)?;
    self.publish(&drafted, Some(payload), blobs)
  }

  /// Writes an act naming `target` (a withdrawal, an erasure, a restore,
  /// a designation) to a log this node publishes (`draft_act`, then
  /// `publish`).
  pub fn write_act(
    &mut self,
    member: MemberId,
    log: LogId,
    kind: u16,
    target: RecordHash,
  ) -> Result<RecordHash> {
    let drafted = self.draft_act(member, log, kind, target)?;
    self.publish(&drafted, None, &[])
  }

  fn last_roster(&self, key: &LogKey) -> Option<Hash> {
    let l = self.logs.get(key)?;
    let (tip, _) = l.writer.as_ref()?.tip()?;
    l.decoded.get(&tip).map(|h| h.roster)
  }

  /// Signs the tip of a log this node publishes, with a device the log
  /// is delegated to: what was written since the last checkpoint becomes
  /// records, here and for whoever is given it. One signature a batch.
  pub fn seal(
    &mut self,
    member: MemberId,
    log: LogId,
    device: &SecretBundle,
  ) -> Result<Checkpoint> {
    let key = (member, log);
    let c = self
      .logs
      .get(&key)
      .and_then(|l| l.writer.as_ref())
      .and_then(|w| w.checkpoint(device))
      .ok_or_else(|| Error::Refused("nothing was written to that log here".into()))?;
    self.ingest_checkpoint(&c)?;
    // What it shows may hide or erase: the view was made again.
    Ok(c)
  }

  // ---- finding --------------------------------------------------------------

  fn hashes(
    &self,
    sql: &str,
    param: &dyn rusqlite::ToSql,
    limit: usize,
  ) -> Result<Vec<RecordHash>> {
    let mut q = self.index.prepare(sql)?;
    let rows = q.query_map(params![param, limit as i64], |r| r.get::<_, Vec<u8>>(0))?;
    let mut out = Vec::new();
    for row in rows {
      if let Ok(h) = <[u8; 32]>::try_from(row?) {
        out.push(RecordHash(h));
      }
    }
    Ok(out)
  }

  /// The standing, shown contributions whose title or text has every
  /// word of `query`, the best first. No model: SQLite's FTS5.
  pub fn search(&self, query: &str, limit: usize) -> Result<Vec<RecordHash>> {
    // Each word as a quoted string: nothing a user types is syntax.
    let words: Vec<String> = query
      .split_whitespace()
      .map(|w| format!("\"{}\"", w.replace('"', "\"\"")))
      .collect();
    if words.is_empty() {
      return Ok(vec![]);
    }
    self.hashes(
      "SELECT hash FROM texts WHERE texts MATCH ?1 ORDER BY rank, hash LIMIT ?2",
      &words.join(" "),
      limit,
    )
  }

  /// Standing records of a kind, shown or not, in the order of their IDs.
  pub fn by_kind(&self, kind: u16, limit: usize) -> Result<Vec<RecordHash>> {
    self.hashes(
      "SELECT hash FROM records WHERE kind = ?1 ORDER BY hash LIMIT ?2",
      &(kind as i64),
      limit,
    )
  }

  /// Standing records of a member, by log and seq.
  pub fn by_member(&self, member: &MemberId, limit: usize) -> Result<Vec<RecordHash>> {
    self.hashes(
      "SELECT hash FROM records WHERE member = ?1 ORDER BY log, seq, hash LIMIT ?2",
      &member.0.as_slice(),
      limit,
    )
  }

  /// Standing acts that name `target` (its withdrawals, erasures,
  /// designations; for a withdrawal, its restores).
  pub fn naming(&self, target: &RecordHash, limit: usize) -> Result<Vec<RecordHash>> {
    self.hashes(
      "SELECT hash FROM records WHERE target = ?1 ORDER BY hash LIMIT ?2",
      &target.0.as_slice(),
      limit,
    )
  }

  /// Shown contributions held that say they reply to `record`.
  pub fn replies(&self, record: &RecordHash, limit: usize) -> Result<Vec<RecordHash>> {
    self.hashes(
      "SELECT hash FROM records WHERE replies_to = ?1 AND shown = 1 ORDER BY hash LIMIT ?2",
      &record.0.as_slice(),
      limit,
    )
  }
}

fn read_payload(path: &Path) -> Result<Option<Payload>> {
  Ok(read_opt(path)?.filter(|b| b.len() >= 32).map(|b| {
    let mut salt = [0u8; 32];
    salt.copy_from_slice(&b[..32]);
    Payload {
      salt,
      bytes: b[32..].to_vec(),
    }
  }))
}

fn read_post(path: &Path, held: bool) -> Result<Option<Post>> {
  if !held {
    return Ok(None);
  }
  Ok(read_payload(path)?.and_then(|p| Post::decode(&p.bytes)))
}

impl LogData {
  fn put(&mut self, bytes: Vec<u8>) {
    let hash = record_hash(&bytes);
    if let Ok(h) = Header::decode(&bytes) {
      self.decoded.insert(hash, h);
    }
    self.headers.insert(hash, bytes);
  }

  /// `tip` and every header held before it.
  fn ancestors(&self, tip: &RecordHash) -> HashSet<RecordHash> {
    let mut set = HashSet::new();
    let mut at = Some(*tip);
    while let Some(h) = at {
      if !self.headers.contains_key(&h) || !set.insert(h) {
        break;
      }
      at = self.decoded.get(&h).and_then(|x| x.prev);
    }
    set
  }

  /// What can be taken next: checkpoints' heads and the `prev` of headers
  /// held, not held themselves.
  fn expected(&self) -> BTreeSet<RecordHash> {
    self
      .checkpoints
      .iter()
      .map(|(_, c)| c.head)
      .chain(self.decoded.values().filter_map(|h| h.prev))
      .filter(|h| !self.headers.contains_key(h))
      .collect()
  }
}
