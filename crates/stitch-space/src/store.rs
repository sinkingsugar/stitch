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
//!   index.sqlite        derived: the view, kept; what is wanted; search
//! ```
//!
//! Nothing here is one of the node's own records, and nothing of the
//! node's store is reachable from here. No network: what a protocol
//! carries goes in and out through plain calls (`ingest_*`, `statements`,
//! `checkpoints`, `headers_from`, `payload_for_peer`, `blob_for_peer`).
//! No clock and no timer: what may be fetched now is the caller's to say
//! (`Allowance`), and so is when a batch ends.
//!
//! **Nothing unauthenticated is stored.** A checkpoint is taken only when
//! a device the roster binds to its log signed it; a header only when
//! its hash is a checkpoint's head or the `prev` of a header held (so
//! from the newest back); a payload only against its header's salted
//! reference; a blob only when a payload held names it; a statement only
//! when someone of the space signed it.
//!
//! **The view is kept, not made again** (`engine`): a batch costs what it
//! touches, and an opening costs the roster (the trust statements, whose
//! signatures are not verified twice) and a look at each log's files.
//! `index.sqlite` is derived: it carries a format version and, for every
//! file it was built from, its name and length; an opening that finds
//! files it does not know (a crash between writing them and committing
//! the index) takes them in, and one that finds the index ahead of the
//! files, or of another version, makes it again from the files.
//!
//! **Batches.** Every call that takes something is a batch of its own:
//! one transaction, the engine applied once, files synced. A sync session
//! should use `Store::batch`: many calls, one transaction and one
//! application at its end, and one account of what changed (`Changes`),
//! from which a node updates what it derives (memory, triage, a client's
//! lists) without comparing views. There is no timer here: to coalesce in
//! time (a batch a second, say) is the caller's. Inside `batch` files are
//! written and not forced to disk: what a power failure loses of a peer's
//! is fetched again. What this node publishes is forced.
//!
//! **Crashes.** Files are written before the index commits that it
//! knows them, and deleted only after it commits that they are gone, so
//! an index is never ahead of the files by a batch that did not end. An
//! opening takes in what the index does not know: the tails of packs
//! (a torn or zero-filled tail is cut off), checkpoints and statements
//! by their names, and, when the marker `dirty` is there (content files
//! were written or deleted since the store was last closed in order),
//! the payloads and blobs, each only if it is what its header or its
//! name says. A batch whose commit fails, or in which the caller
//! panics, is rolled back, and what it changed in memory (statements,
//! roster, counts) is put back as it was, so that what is in memory is
//! never ahead of the index. The index
//! is made again only when it is of another version or cannot be read
//! as a database: a lock another connection holds past the timeout is
//! an error (`Error::Index`), and deletes nothing.
//!
//! **Who can write the directory** (`Local`). Everything in the
//! directory but the index authenticates itself when it is read: a
//! statement by its signer's key, a checkpoint by its device's, a header
//! by the chain from a checkpoint, a payload by its header's salted
//! hash, a blob by its name. So whoever can write the files (on a
//! platform where a sandboxed shell can, say) can **delete** and
//! **withhold** (a statement, a checkpoint, a payload: the store shows
//! what the rest makes, as a node that never received them), can put
//! back what was held before (an old copy of the files; the payload of
//! a record erased since, if they kept it: it is deleted again at the
//! next opening that looks, and was theirs to keep anyway), and cannot
//! make anything count as signed by a key they lack. Two things here
//! are not self-authenticating, and are this node's to protect:
//!
//! - *the signature checks remembered across openings* are each keyed
//!   with `Local::secret` (a keyed hash), which the caller holds outside
//!   the directory; an entry without the secret's word is ignored, and
//!   with no secret given nothing is remembered: every opening verifies
//!   again;
//! - *the index* is what the store judged, kept: rows written into it
//!   directly are believed until it is made again or `audit` is asked.
//!   A node that cannot keep others from writing the directory gives
//!   `Local::index`, a place of its own for it; then nothing in the
//!   directory is trusted.
//!
//! The pin (`space`) names the space: replacing it and the files makes
//! this another space's store, which the caller's own record of the
//! space it opened tells apart (`Store::space`).
//!
//! **What is in memory:** the trust statements and the roster (bounded by
//! their signers), the signature memo, and what one batch touches. No
//! header of the space is held to answer a query, except by `view`, which
//! makes the whole `View` and is for tests and small spaces.

use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};

use data_encoding::HEXLOWER;
use rusqlite::{Connection, OptionalExtension, params};
use stitch_sig::{Cache, Hash, KeyId, SecretBundle};

use crate::content::Post;
use crate::engine::{self, Changes, Engine, Work};
use crate::envelope::{
  Checkpoint, Header, KindClass, MAX_HEADER, Payload, PayloadRef, decode_exact, record_hash,
};
use crate::ids::{LogId, MemberId, RecordHash, SpaceId};
use crate::statement::{MAX_STATEMENT, Signed};
use crate::trust::{Limits, Overflow, SpaceRoster};
use crate::view::{Content, Marks, View};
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

/// Writes a file whole: a temporary beside it, renamed; forced to disk
/// first when `sync`.
fn write_whole(path: &Path, bytes: &[u8], sync: bool) -> Result<()> {
  write_file(path, bytes, sync, false)
}

/// `write_whole`; with `dir`, the directory is forced too, so that the
/// file's name is as durable as its bytes: for what this node itself
/// publishes, which nobody can give it again.
fn write_file(path: &Path, bytes: &[u8], sync: bool, dir: bool) -> Result<()> {
  let tmp = path.with_extension("tmp");
  let mut f = fs::File::create(&tmp).map_err(io(&tmp))?;
  f.write_all(bytes).map_err(io(&tmp))?;
  if sync {
    f.sync_all().map_err(io(&tmp))?;
  }
  fs::rename(&tmp, path).map_err(io(path))?;
  if sync && dir {
    sync_dir(path)?;
  }
  Ok(())
}

/// Forces the directory holding `path` to disk: a file made or renamed
/// there is not durable before its name is.
fn sync_dir(path: &Path) -> Result<()> {
  let Some(dir) = path.parent() else {
    return Ok(());
  };
  match fs::File::open(dir) {
    Ok(d) => d.sync_all().or_else(|e| {
      // Not every platform lets a directory be forced.
      if e.kind() == std::io::ErrorKind::InvalidInput
        || e.kind() == std::io::ErrorKind::PermissionDenied
      {
        Ok(())
      } else {
        Err(io(dir)(e))
      }
    }),
    Err(e) => Err(io(dir)(e)),
  }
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

fn len_of(path: &Path) -> Result<u64> {
  match fs::metadata(path) {
    Ok(m) => Ok(m.len()),
    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(0),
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
  /// Statements kept of one signer that cannot be verified yet (their
  /// roster head is not held).
  pub pending_statements: usize,
  /// Statements kept of one signer of a kind or version this build does
  /// not know.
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
  /// Logs no longer cut off (the pins were widened): their time is
  /// forgotten, and starts again if they are cut off again.
  pub cleared: usize,
}

/// What became of a batch of statements.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Ingested {
  /// New here and kept.
  pub kept: usize,
  /// Set aside, and why (a bad signature, another space, not by whom it
  /// must be). Not kept.
  pub rejected: BTreeMap<Hash, String>,
  /// Not kept: its signer is over their bound, or nobody of the space is
  /// known to have signed it. They can be offered again.
  pub dropped: usize,
}

/// A log's standing tip.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tip {
  pub member: MemberId,
  pub log: LogId,
  pub seq: u64,
  pub record: RecordHash,
}

/// What an opening found and did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Opened {
  /// The index was made again from the files (none, another version, or
  /// ahead of the files).
  pub rebuilt: bool,
  /// Files the index did not know (written, and the index not committed):
  /// taken in. Headers, checkpoints, statements, and (after a batch that
  /// did not end) payloads and blobs.
  pub repaired: usize,
  /// Signatures verified by the opening: none when nothing is new, since
  /// what was verified once is remembered in the index.
  pub verified: usize,
}

type LogKey = (MemberId, LogId);

/// The index's format: another is made again.
const VERSION: i64 = 5;

const SCHEMA: &str = "
CREATE TABLE meta (k TEXT PRIMARY KEY, v) WITHOUT ROWID;
CREATE TABLE stmts (hash BLOB PRIMARY KEY, size INTEGER NOT NULL) WITHOUT ROWID;
CREATE TABLE packs (
  member BLOB NOT NULL, log BLOB NOT NULL,
  peer_len INTEGER NOT NULL DEFAULT 0, own_len INTEGER NOT NULL DEFAULT 0, own_tip BLOB,
  PRIMARY KEY (member, log)
) WITHOUT ROWID;
CREATE TABLE ck (
  name TEXT NOT NULL, member BLOB NOT NULL, log BLOB NOT NULL, device BLOB NOT NULL,
  head BLOB NOT NULL, seq INTEGER NOT NULL, roster BLOB NOT NULL,
  PRIMARY KEY (member, log, name)
) WITHOUT ROWID;
CREATE TABLE wanted (
  hash BLOB NOT NULL, member BLOB NOT NULL, log BLOB NOT NULL,
  PRIMARY KEY (hash, member, log)
) WITHOUT ROWID;
CREATE INDEX wanted_log ON wanted (member, log);
CREATE TABLE p (record BLOB PRIMARY KEY, len INTEGER NOT NULL) WITHOUT ROWID;
CREATE TABLE unavailable (record BLOB PRIMARY KEY) WITHOUT ROWID;
CREATE TABLE need (
  record BLOB PRIMARY KEY, member BLOB NOT NULL, log BLOB NOT NULL, seq INTEGER NOT NULL,
  len INTEGER NOT NULL
) WITHOUT ROWID;
CREATE INDEX need_log ON need (member, log, seq, record);
CREATE TABLE blobs (hash BLOB PRIMARY KEY, len INTEGER NOT NULL) WITHOUT ROWID;
CREATE TABLE names (record BLOB NOT NULL, blob BLOB NOT NULL, len INTEGER NOT NULL);
CREATE INDEX names_blob ON names (blob);
CREATE INDEX names_record ON names (record);
CREATE TABLE replies (record BLOB PRIMARY KEY, target BLOB NOT NULL) WITHOUT ROWID;
CREATE INDEX replies_target ON replies (target, record);
CREATE VIRTUAL TABLE texts USING fts5 (title, text);
CREATE TABLE indexed (id INTEGER PRIMARY KEY);
CREATE TABLE kept (member BLOB PRIMARY KEY, bytes INTEGER NOT NULL) WITHOUT ROWID;
CREATE TABLE verified (key BLOB PRIMARY KEY, mac BLOB NOT NULL) WITHOUT ROWID;
CREATE INDEX h_kind ON h (kind, hash) WHERE st = 0;
CREATE INDEX h_cut ON h (member, log) WHERE st = 25;
";

const PACK: &str = "headers.pack";
const OWN_PACK: &str = "own.pack";

/// The records of a pack from `from`: `[u32 length, little-endian][bytes]`,
/// one after the other, and where the last whole one ends. A torn last
/// record (a crash while appending) is not one.
fn read_pack(path: &Path, from: u64) -> Result<(Vec<Vec<u8>>, u64)> {
  let mut f = match fs::File::open(path) {
    Ok(f) => f,
    Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((vec![], from)),
    Err(e) => return Err(io(path)(e)),
  };
  f.seek(std::io::SeekFrom::Start(from)).map_err(io(path))?;
  let mut bytes = Vec::new();
  f.read_to_end(&mut bytes).map_err(io(path))?;
  let mut out = Vec::new();
  let mut at = 0usize;
  while bytes.len() - at >= 4 {
    let n = u32::from_le_bytes(bytes[at..at + 4].try_into().expect("four bytes")) as usize;
    // No header is empty: a length of zero is a tail the file system
    // filled with zeros after a power failure, not a record.
    if n == 0 || n > MAX_HEADER || bytes.len() - at < 4 + n {
      break;
    }
    out.push(bytes[at + 4..at + 4 + n].to_vec());
    at += 4 + n;
  }
  Ok((out, from + at as u64))
}

/// Appends records to a pack at `at` (what is past it is a torn write);
/// where it then ends.
fn append_pack(path: &Path, at: u64, records: &[Vec<u8>], sync: bool) -> Result<u64> {
  let mut f = fs::OpenOptions::new()
    .create(true)
    .truncate(false)
    .write(true)
    .open(path)
    .map_err(io(path))?;
  let made = sync && f.metadata().map_err(io(path))?.len() == 0;
  f.set_len(at).map_err(io(path))?;
  let mut buf = Vec::new();
  for r in records {
    buf.extend_from_slice(&(r.len() as u32).to_le_bytes());
    buf.extend_from_slice(r);
  }
  f.seek(std::io::SeekFrom::End(0)).map_err(io(path))?;
  f.write_all(&buf).map_err(io(path))?;
  if sync {
    f.sync_all().map_err(io(path))?;
  }
  if made {
    sync_dir(path)?;
  }
  Ok(at + buf.len() as u64)
}

/// Cuts a pack's torn tail off: what is past its last whole record.
fn cut_tail(path: &Path, end: u64, len: u64) -> Result<()> {
  if end < len {
    let f = fs::OpenOptions::new()
      .write(true)
      .open(path)
      .map_err(io(path))?;
    f.set_len(end).map_err(io(path))?;
  }
  Ok(())
}

/// This node's word that the signature check `key` was made here, for
/// this space: a keyed hash nobody without the secret can make.
fn vouch(secret: &[u8; 32], space: &SpaceId, key: &[u8; 32]) -> [u8; 32] {
  let mut k = blake3::Hasher::new_derive_key("stitch space verified 1");
  k.update(secret);
  k.update(&space.0);
  *blake3::keyed_hash(k.finalize().as_bytes(), key).as_bytes()
}

/// What a batch has taken that the engine has not been given yet.
#[derive(Default)]
struct Pending {
  roster: bool,
  /// Every log is to be judged again: the statements are not those the
  /// index was judged under.
  whole: bool,
  headers: Vec<Vec<u8>>,
  held: HashSet<RecordHash>,
  checkpoints: Vec<Checkpoint>,
  /// Headers to append to each log's pack at the batch's end.
  packs: BTreeMap<LogKey, Vec<Vec<u8>>>,
  /// Files and directories to delete once the index has committed that
  /// they are gone: never before, so that a batch that does not end
  /// leaves every file its index knows.
  unlink: BTreeSet<PathBuf>,
  rmdirs: BTreeSet<PathBuf>,
}

/// What is this node's alone about a store, held **outside** the store's
/// directory (see the module's "Who can write the directory").
#[derive(Clone, Default)]
pub struct Local {
  /// A secret of this node's. With it, the signature checks made are
  /// remembered across openings (each entry keyed with it); without, no
  /// check is remembered on disk and every opening verifies again.
  pub secret: Option<[u8; 32]>,
  /// A directory for this space's index alone (`index.sqlite`), instead
  /// of the store's own.
  pub index: Option<PathBuf>,
}

impl std::fmt::Debug for Local {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("Local")
      .field("secret", &self.secret.map(|_| "…"))
      .field("index", &self.index)
      .finish()
  }
}

/// How long a query waits for another connection's lock before it fails
/// (`Error::Index`, busy): never taken for a reason to make the index
/// again.
const BUSY_MS: u64 = 5_000;
const DIRTY: &str = "dirty";

/// One space's store.
pub struct Store {
  dir: PathBuf,
  space: SpaceId,
  caps: Caps,
  /// Each statement held, with every signature seen for it.
  statements: BTreeMap<Hash, Vec<Signed>>,
  roster: SpaceRoster,
  engine: Engine,
  /// The logs this node publishes, as far as it wrote them.
  writers: BTreeMap<LogKey, LogWriter>,
  kept: BTreeMap<MemberId, u64>,
  blob_bytes: u64,
  backlog: BTreeMap<LogKey, u64>,
  cache: Cache,
  view: OnceCell<View>,
  pending: Pending,
  changes: Changes,
  /// Open batches (a call inside `batch` is one inside another).
  depth: usize,
  /// Whether files are forced to disk as they are written.
  sync: bool,
  /// What is being written is this node's own publication: its
  /// directories are forced too.
  own: bool,
  opened: Opened,
  local: Local,
  /// The marker of content files written or to be deleted, and the index
  /// not committed yet, is there.
  dirty: bool,
  /// A batch failed and what is on disk could not be read again: every
  /// call that takes something tries again, and fails until it can.
  unclean: bool,
  /// How many times each log's route changed since `refill_routes`.
  route_changes: BTreeMap<LogKey, u32>,
  /// Signature checks made and not yet written to the index.
  unsaved: Vec<[u8; 32]>,
  /// What the open batch changed in memory, to put back if it cannot end.
  undo: Undo,
  fail_commits: usize,
  crashed: bool,
}

/// What an open batch changed of what the store holds in memory: each
/// thing as it was when the batch first touched it.
#[derive(Default)]
struct Undo {
  statements: BTreeMap<Hash, Option<Vec<Signed>>>,
  roster: Option<SpaceRoster>,
  kept: BTreeMap<MemberId, Option<u64>>,
  blob_bytes: Option<u64>,
  writers: BTreeMap<LogKey, Option<LogWriter>>,
  engine: Option<(SpaceRoster, engine::PinTips)>,
  work: Option<Work>,
  changes: Changes,
}

impl Drop for Store {
  /// Closed in order: the index is forced to disk, and only then does
  /// the marker go that says content files may be ahead of it. A commit
  /// is not forced by itself (WAL, `synchronous = NORMAL`), so the
  /// marker cannot go at each commit: after a power failure the index
  /// may be one batch behind files that were forced.
  fn drop(&mut self) {
    if !self.dirty || self.unclean || self.depth > 0 || self.crashed {
      return;
    }
    let busy: rusqlite::Result<i64> = self
      .db()
      .query_row("PRAGMA wal_checkpoint(FULL)", [], |r| r.get(0));
    if busy == Ok(0) {
      let _ = remove(&self.dir.join(DIRTY));
    }
  }
}

impl Store {
  /// A new space, founded here: `genesis` is its first statement
  /// (`statement::found`).
  pub fn create(dir: &Path, genesis: &Signed, caps: Caps) -> Result<Store> {
    Store::create_with(dir, genesis, caps, Local::default())
  }

  /// `create`, with what is this node's alone.
  pub fn create_with(dir: &Path, genesis: &Signed, caps: Caps, local: Local) -> Result<Store> {
    let space = SpaceId::of_genesis(genesis.hash());
    let mut store = Store::join_with(dir, space, caps, local)?;
    store.ingest_statements(std::slice::from_ref(genesis))?;
    Ok(store)
  }

  /// A space joined: its ID is pinned, and everything else arrives.
  pub fn join(dir: &Path, space: SpaceId, caps: Caps) -> Result<Store> {
    Store::join_with(dir, space, caps, Local::default())
  }

  /// `join`, with what is this node's alone.
  pub fn join_with(dir: &Path, space: SpaceId, caps: Caps, local: Local) -> Result<Store> {
    for sub in ["statements", "logs", "payloads", "blobs"] {
      let d = dir.join(sub);
      fs::create_dir_all(&d).map_err(io(&d))?;
    }
    let pin = dir.join("space");
    match read_opt(&pin)? {
      Some(_) => return refused("a space is already kept there"),
      None => write_whole(&pin, space.to_string().as_bytes(), true)?,
    }
    Store::open_with(dir, caps, local)
  }

  /// The space kept in `dir`. The index is taken as it is when it is of
  /// this version and knows every file there; files it does not know are
  /// taken in; otherwise it is made again from the files.
  ///
  /// Without a `Local::secret` no signature check is remembered on disk:
  /// every opening verifies the trust statements and the checkpoints'
  /// signatures it needs again (`open_with` to remember them).
  pub fn open(dir: &Path, caps: Caps) -> Result<Store> {
    Store::open_with(dir, caps, Local::default())
  }

  /// `open`, with what is this node's alone: a secret to remember
  /// signature checks under, a place for the index.
  pub fn open_with(dir: &Path, caps: Caps, local: Local) -> Result<Store> {
    let pin = dir.join("space");
    let text = read_opt(&pin)?.ok_or_else(|| Error::Corrupt("no space is kept there".into()))?;
    let space = std::str::from_utf8(&text)
      .ok()
      .and_then(|t| unhex::<32>(t.trim()))
      .map(SpaceId)
      .ok_or_else(|| Error::Corrupt("the pin is not a space's ID".into()))?;
    let at = match &local.index {
      Some(d) => {
        fs::create_dir_all(d).map_err(io(d))?;
        d.join("index.sqlite")
      }
      None => dir.join("index.sqlite"),
    };
    let (db, fresh) = Store::index(&at, &space, false)?;
    let mut store = Store::over(dir, space, caps, db, local.clone())?;
    store.opened.rebuilt = fresh;
    match store.catch_up(fresh) {
      Ok(true) => Ok(store),
      // The index is ahead of the files: made again.
      Ok(false) => {
        drop(store);
        let (db, _) = Store::index(&at, &space, true)?;
        let mut store = Store::over(dir, space, caps, db, local)?;
        store.opened.rebuilt = true;
        if !store.catch_up(true)? {
          return Err(Error::Corrupt(
            "the files changed while they were read".into(),
          ));
        }
        Ok(store)
      }
      Err(e) => Err(e),
    }
  }

  /// The index's database: as it is when it is this version's and this
  /// space's, else (or when `anew`) made empty. It is made again only
  /// when it is of another version or space, or is not a database that
  /// can be read (corrupt, not one, without its tables): any other
  /// failure (another connection's lock held past the timeout, the disk)
  /// is the caller's to hear, and deletes nothing.
  fn index(path: &Path, space: &SpaceId, anew: bool) -> Result<(Connection, bool)> {
    let open = |path: &Path| -> Result<Connection> {
      let db = Connection::open(path)?;
      db.busy_timeout(std::time::Duration::from_millis(BUSY_MS))?;
      db.execute_batch(
        "PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL; PRAGMA cache_size = -32000;
         PRAGMA temp_store = MEMORY;",
      )?;
      db.set_prepared_statement_cache_capacity(256);
      Ok(db)
    };
    // Whether a failure says the file is no index to keep.
    let unreadable = |e: &rusqlite::Error| match e {
      rusqlite::Error::SqliteFailure(f, msg) => {
        matches!(
          f.code,
          rusqlite::ErrorCode::NotADatabase | rusqlite::ErrorCode::DatabaseCorrupt
        ) || (f.code == rusqlite::ErrorCode::Unknown
          && msg.as_deref().is_some_and(|m| m.contains("no such table")))
      }
      rusqlite::Error::InvalidColumnType(..)
      | rusqlite::Error::FromSqlConversionFailure(..)
      | rusqlite::Error::QueryReturnedNoRows => true,
      _ => false,
    };
    if !anew && path.exists() {
      let found = open(path).and_then(|db| {
        let at: (Option<i64>, Option<Vec<u8>>) = db.query_row(
          "SELECT (SELECT v FROM meta WHERE k = 'version'), (SELECT v FROM meta WHERE k = 'space')",
          [],
          |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok((db, at))
      });
      match found {
        Ok((db, (Some(VERSION), Some(s)))) if s == space.0 => return Ok((db, false)),
        Ok(_) => {}
        Err(Error::Index(e)) if unreadable(&e) => {}
        Err(e) => return Err(e),
      }
    }
    for suffix in ["", "-wal", "-shm"] {
      let mut name = path.as_os_str().to_owned();
      name.push(suffix);
      remove(Path::new(&name))?;
    }
    let db = open(path)?;
    db.execute_batch("BEGIN")?;
    db.execute_batch(engine::SCHEMA)?;
    db.execute_batch(SCHEMA)?;
    db.execute(
      "INSERT INTO meta (k, v) VALUES ('version', ?1), ('space', ?2), ('blob_bytes', 0)",
      params![VERSION, space.0],
    )?;
    db.execute_batch("COMMIT")?;
    Ok((db, true))
  }

  fn over(dir: &Path, space: SpaceId, caps: Caps, db: Connection, local: Local) -> Result<Store> {
    let engine = Engine::over(db, space)?;
    let roster = engine.roster().clone();
    Ok(Store {
      dir: dir.to_owned(),
      space,
      caps,
      statements: BTreeMap::new(),
      roster,
      engine,
      writers: BTreeMap::new(),
      kept: BTreeMap::new(),
      blob_bytes: 0,
      backlog: BTreeMap::new(),
      cache: Cache::default(),
      view: OnceCell::new(),
      pending: Pending::default(),
      changes: Changes::default(),
      depth: 0,
      sync: true,
      own: false,
      opened: Opened::default(),
      local,
      dirty: false,
      unclean: false,
      route_changes: BTreeMap::new(),
      unsaved: Vec::new(),
      undo: Undo::default(),
      fail_commits: 0,
      crashed: false,
    })
  }

  fn db(&self) -> &Connection {
    self.engine.db()
  }

  /// Holds the files against the index, and takes in what it does not
  /// know. False: the index knows of something the files lack.
  fn catch_up(&mut self, fresh: bool) -> Result<bool> {
    let dir = self.dir.clone();
    // What was verified once is not verified again: only what this
    // node's secret vouches for. Whoever can write the directory can
    // write this table, and cannot make an entry of it count.
    if let Some(secret) = self.local.secret {
      let mut q = self.engine.db().prepare("SELECT key, mac FROM verified")?;
      let rows: Vec<([u8; 32], Vec<u8>)> = q
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
      for (k, mac) in rows {
        if mac.as_slice() == vouch(&secret, &self.space, &k) {
          self.cache.remember(k);
        }
      }
    }
    let (kept, blob_bytes) = {
      let db = self.db();
      let mut q = db.prepare("SELECT member, bytes FROM kept")?;
      let rows = q.query_map([], |r| {
        Ok((MemberId(r.get(0)?), r.get::<_, i64>(1)? as u64))
      })?;
      let kept: BTreeMap<MemberId, u64> = rows.collect::<rusqlite::Result<_>>()?;
      let blob_bytes: i64 = db.query_row("SELECT v FROM meta WHERE k = 'blob_bytes'", [], |r| {
        r.get(0)
      })?;
      (kept, blob_bytes as u64)
    };
    self.kept = kept;
    self.blob_bytes = blob_bytes;
    self.backlog = match read_opt(&dir.join("backlog"))? {
      Some(bytes) => decode_exact::<Vec<(MemberId, LogId, u64)>>(&bytes)
        .map_err(Error::Corrupt)?
        .into_iter()
        .map(|(m, l, s)| ((m, l), s))
        .collect(),
      None => BTreeMap::new(),
    };
    self.begin()?;
    let ok = self.catch_up_in(fresh);
    match ok {
      Ok(true) => {
        self.opened.verified = self.cache.fresh();
        self.depth -= 1;
        if let Err(e) = self.finish() {
          let _ = self.db().execute_batch("ROLLBACK");
          return Err(e);
        }
        self.changes = Changes::default();
        Ok(true)
      }
      other => {
        self.depth = 0;
        self.pending = Pending::default();
        let _ = self.db().execute_batch("ROLLBACK");
        other
      }
    }
  }

  fn catch_up_in(&mut self, fresh: bool) -> Result<bool> {
    let dir = self.dir.clone();
    // The statements: those the index was judged under, or not.
    let known: BTreeMap<Hash, u64> = {
      let mut q = self.db().prepare("SELECT hash, size FROM stmts")?;
      let rows = q.query_map([], |r| Ok((Hash(r.get(0)?), r.get::<_, i64>(1)? as u64)))?;
      rows.collect::<rusqlite::Result<_>>()?
    };
    let sdir = dir.join("statements");
    let mut on_disk: BTreeMap<Hash, u64> = BTreeMap::new();
    for name in names(&sdir)? {
      let path = sdir.join(&name);
      let bytes = fs::read(&path).map_err(io(&path))?;
      let Ok(variants) = decode_exact::<Vec<Signed>>(&bytes) else {
        continue; // a torn file: offered again by a peer
      };
      if let Some(first) = variants.first() {
        on_disk.insert(first.hash(), bytes.len() as u64);
        self.statements.insert(first.hash(), variants);
      }
    }
    if known.keys().any(|h| !on_disk.contains_key(h)) {
      return Ok(false);
    }
    self.roster = self.evaluate()?;
    if known == on_disk && !fresh {
      self.engine.adopt(self.roster.clone());
    } else {
      // Statements the index was not judged under: everything is judged
      // again, under the roster they make.
      self.opened.repaired += on_disk.len() - known.len().min(on_disk.len());
      self.pending.roster = true;
      self.pending.whole = true;
      for (h, size) in &on_disk {
        self
          .db()
          .prepare_cached("INSERT OR REPLACE INTO stmts (hash, size) VALUES (?1, ?2)")?
          .execute(params![h.0, *size as i64])?;
      }
    }

    // The logs: each pack no shorter than the index knows, each
    // checkpoint it knows there.
    let mut seen: BTreeSet<LogKey> = BTreeSet::new();
    let ldir = dir.join("logs");
    for m in names(&ldir)? {
      let Some(member) = unhex::<16>(&m).map(MemberId) else {
        continue;
      };
      for l in names(&ldir.join(&m))? {
        let Some(log) = unhex::<16>(&l).map(LogId) else {
          continue;
        };
        let key = (member, log);
        seen.insert(key);
        let d = ldir.join(&m).join(&l);
        let (peer_len, own_len) = self.pack_lens(&key)?;
        let (peer_at, own_at) = (len_of(&d.join(PACK))?, len_of(&d.join(OWN_PACK))?);
        if peer_at < peer_len || own_at < own_len {
          return Ok(false);
        }
        if peer_at > peer_len {
          let (tail, end) = read_pack(&d.join(PACK), peer_len)?;
          cut_tail(&d.join(PACK), end, peer_at)?;
          self.opened.repaired += tail.len();
          for bytes in tail {
            self.take_header(key, bytes, false)?;
          }
          self.set_pack(&key, Some(end), None, None)?;
        }
        if own_at > own_len {
          let (tail, end) = read_pack(&d.join(OWN_PACK), own_len)?;
          cut_tail(&d.join(OWN_PACK), end, own_at)?;
          self.opened.repaired += tail.len();
          let mut tip = None;
          for bytes in tail {
            tip = Some(record_hash(&bytes));
            self.take_header(key, bytes, false)?;
          }
          self.set_pack(&key, None, Some(end), tip)?;
        }
        let cdir = d.join("checkpoints");
        let have: BTreeSet<String> = {
          let mut q = self
            .db()
            .prepare_cached("SELECT name FROM ck WHERE member = ?1 AND log = ?2")?;
          let rows = q.query_map(params![member.0, log.0], |r| r.get(0))?;
          rows.collect::<rusqlite::Result<_>>()?
        };
        let there: BTreeSet<String> = names(&cdir)?.into_iter().collect();
        if have.iter().any(|n| !there.contains(n)) {
          return Ok(false);
        }
        for name in there.difference(&have) {
          let path = cdir.join(name);
          let bytes = fs::read(&path).map_err(io(&path))?;
          if let Ok((device, c)) = decode_exact::<(KeyId, Checkpoint)>(&bytes) {
            self.opened.repaired += 1;
            self.note_checkpoint(key, device, &c, name)?;
          }
        }
      }
    }
    let indexed: Vec<LogKey> = {
      let mut q = self.db().prepare("SELECT member, log FROM packs")?;
      let rows = q.query_map([], |r| Ok((MemberId(r.get(0)?), LogId(r.get(1)?))))?;
      rows.collect::<rusqlite::Result<_>>()?
    };
    if indexed.iter().any(|k| !seen.contains(k)) {
      return Ok(false);
    }
    self.settle()?;
    // Payloads and blobs: all of them for an index made again; after a
    // batch that did not end (its marker is there), those the index does
    // not know.
    self.dirty = self.dir.join(DIRTY).exists();
    if fresh || self.dirty {
      self.scan_content()?;
    }
    Ok(true)
  }

  /// The payloads and blobs the files hold and the index does not know
  /// (all of them, for an index made again): each taken in only if it is
  /// what its name says. A payload of no header held, or of an erased
  /// record, and a file that is not what it is named for (torn by a
  /// power failure) go.
  fn scan_content(&mut self) -> Result<()> {
    let pdir = self.dir.join("payloads");
    for name in names(&pdir)? {
      if let Some(h) = name.strip_suffix(".none").and_then(unhex::<32>) {
        self
          .db()
          .prepare_cached("INSERT OR IGNORE INTO unavailable (record) VALUES (?1)")?
          .execute(params![h])?;
        continue;
      }
      let Some(record) = unhex::<32>(&name).map(RecordHash) else {
        continue;
      };
      if self.holds_payload(&record)? {
        continue;
      }
      let path = pdir.join(&name);
      let named = self
        .engine
        .header(&record)?
        .and_then(|(b, ..)| Header::decode(&b).ok());
      let erased = self
        .row(
          "SELECT 1 FROM h WHERE hash = ?1 AND st = 0 AND content = 2",
          params![record.0],
          |r| r.get::<_, i64>(0),
        )?
        .is_some();
      let bytes = fs::read(&path).map_err(io(&path))?;
      let is = bytes.len() >= 32
        && named.is_some_and(|h| {
          let mut salt = [0u8; 32];
          salt.copy_from_slice(&bytes[..32]);
          let p = Payload {
            salt,
            bytes: bytes[32..].to_vec(),
          };
          p.is(&h.payload)
        });
      if erased || !is {
        self.unlink_later(path);
        continue;
      }
      self.opened.repaired += 1;
      self.note_payload(&record, bytes.len() as u64)?;
    }
    let bdir = self.dir.join("blobs");
    for name in names(&bdir)? {
      let Some(h) = unhex::<32>(&name) else {
        continue;
      };
      if self.holds_blob(&h)? {
        continue;
      }
      let path = bdir.join(&name);
      let mut f = fs::File::open(&path).map_err(io(&path))?;
      let mut hasher = blake3::Hasher::new();
      let len = std::io::copy(&mut f, &mut hasher).map_err(io(&path))?;
      if *hasher.finalize().as_bytes() != h {
        self.unlink_later(path);
        continue;
      }
      self.opened.repaired += 1;
      self.note_blob(&h, len)?;
    }
    // What a stream left when the process died.
    if let Ok(entries) = fs::read_dir(&bdir) {
      for e in entries.flatten() {
        if e.file_name().to_str().is_some_and(|n| n.ends_with(".tmp")) {
          let _ = fs::remove_file(e.path());
        }
      }
    }
    Ok(())
  }

  /// A file to delete once the index has committed that it is gone.
  fn unlink_later(&mut self, path: PathBuf) {
    self.pending.unlink.insert(path);
  }

  /// A file of content (a payload, a blob) is about to be written, or
  /// deleted after the commit: the marker that says the index may not
  /// know the files is put first. An opening that finds it looks at
  /// them all (`scan_content`).
  fn touch_content(&mut self) -> Result<()> {
    if !self.dirty {
      write_file(&self.dir.join(DIRTY), b"", self.sync, self.own)?;
      self.dirty = true;
    }
    Ok(())
  }

  /// A file was written: it is not to be deleted after the commit.
  fn wrote(&mut self, path: &Path) {
    self.pending.unlink.remove(path);
  }

  /// Ends as a process that dies does: nothing forced, the marker of
  /// content files the index may not know left where it is. For tests.
  #[doc(hidden)]
  pub fn crash(mut self) {
    self.crashed = true;
  }

  /// Makes the next `n` commits fail, as a full disk would: for tests of
  /// what a failed batch leaves.
  #[doc(hidden)]
  pub fn fail_commits(&mut self, n: usize) {
    self.fail_commits = n;
  }

  pub fn space(&self) -> SpaceId {
    self.space
  }

  pub fn caps(&self) -> &Caps {
    &self.caps
  }

  /// What the opening found.
  pub fn opened(&self) -> Opened {
    self.opened
  }

  /// The roster: who is in the space, as the statements held make it.
  pub fn roster(&self) -> &SpaceRoster {
    &self.roster
  }

  /// What the engine did since the store was opened: how much was judged,
  /// and how often whole.
  pub fn work(&self) -> Work {
    self.engine.work()
  }

  /// The whole space in memory, as `view::view` gives it of what is held.
  /// **In proportion to the space** (every header is read), and made
  /// again after every change: for tests and small spaces. What a
  /// protocol or a client needs is asked for instead: `roster`, `record`,
  /// `read`, `tips`, `pins`, `counts`, `search`, `by_kind`, `by_member`,
  /// `naming`, `replies`, `plan`, `wanted_headers`.
  pub fn view(&self) -> &View {
    self
      .view
      .get_or_init(|| self.engine.view().expect("the index is read"))
  }

  /// Holds the index against the files: makes the view again from the
  /// statements, packs and checkpoints on disk (`view::view`) and says
  /// whether what is kept is that. In proportion to the space: for
  /// tests, and for a node that doubts its index (which it then deletes:
  /// the next opening makes it again).
  pub fn audit(&self) -> Result<bool> {
    let statements = self.statements();
    let mut headers = Vec::new();
    let mut checkpoints = Vec::new();
    let ldir = self.dir.join("logs");
    for m in names(&ldir)? {
      for l in names(&ldir.join(&m))? {
        let d = ldir.join(&m).join(&l);
        headers.extend(read_pack(&d.join(PACK), 0)?.0);
        headers.extend(read_pack(&d.join(OWN_PACK), 0)?.0);
        for name in names(&d.join("checkpoints"))? {
          let path = d.join("checkpoints").join(&name);
          let bytes = fs::read(&path).map_err(io(&path))?;
          checkpoints.extend(
            decode_exact::<(KeyId, Checkpoint)>(&bytes)
              .ok()
              .map(|x| x.1),
          );
        }
      }
    }
    let made = crate::view::view(&self.space, &statements, &headers, &checkpoints)?;
    Ok(made == self.engine.view()?)
  }

  /// A standing record: its header and its marks.
  pub fn record(&self, hash: &RecordHash) -> Result<Option<(Header, Marks)>> {
    self.engine.record(hash)
  }

  /// A header held that is no record: why it waits, or why it is refused.
  pub fn held_back(
    &self,
    hash: &RecordHash,
  ) -> Result<Option<std::result::Result<crate::view::Waiting, crate::view::Refused>>> {
    self.engine.held_back(hash)
  }

  /// How many records stand, wait, and are refused.
  pub fn counts(&self) -> Result<(u64, u64, u64)> {
    self.engine.counts()
  }

  /// Each log's standing tip (of a forked log, the greatest).
  pub fn tips(&self) -> Result<Vec<Tip>> {
    let db = self.db();
    let mut logs = db.prepare_cached("SELECT member, log FROM l")?;
    let keys: Vec<LogKey> = logs
      .query_map([], |r| Ok((MemberId(r.get(0)?), LogId(r.get(1)?))))?
      .collect::<rusqlite::Result<_>>()?;
    let mut out = Vec::new();
    for (member, log) in keys {
      let tip: Option<(i64, [u8; 32])> = db
        .prepare_cached(
          "SELECT seq, hash FROM h WHERE member = ?1 AND log = ?2 AND st = 0
           ORDER BY seq DESC, hash DESC LIMIT 1",
        )?
        .query_row(params![member.0, log.0], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
      if let Some((seq, hash)) = tip {
        out.push(Tip {
          member,
          log,
          seq: seq as u64,
          record: RecordHash(hash),
        });
      }
    }
    Ok(out)
  }

  /// The pins a statement about `member` states, as this node has their
  /// logs (`View::pins`, without the view): of each log its standing tip;
  /// of a forked log the last entry before its branches part; and, when
  /// `own`, no further than what the member still owns.
  pub fn pins(&self, member: &MemberId, own: bool) -> Result<crate::statement::Pins> {
    let db = self.db();
    let mut logs =
      db.prepare_cached("SELECT log, forks_at FROM l WHERE member = ?1 ORDER BY log")?;
    let rows: Vec<([u8; 16], Option<i64>)> = logs
      .query_map(params![member.0], |r| Ok((r.get(0)?, r.get(1)?)))?
      .collect::<rusqlite::Result<_>>()?;
    let mut pins = Vec::new();
    for (log, forks_at) in rows {
      let mut below = forks_at.unwrap_or(i64::MAX);
      if own {
        let disowned: Option<i64> = db
          .prepare_cached(
            "SELECT min(seq) FROM h WHERE member = ?1 AND log = ?2 AND st = 0 AND own = 2",
          )?
          .query_row(params![member.0, log], |r| r.get(0))?;
        below = below.min(disowned.unwrap_or(i64::MAX));
      }
      let tip: Option<[u8; 32]> = db
        .prepare_cached(
          "SELECT hash FROM h WHERE member = ?1 AND log = ?2 AND st = 0 AND seq < ?3
           ORDER BY seq DESC LIMIT 1",
        )?
        .query_row(params![member.0, log, below], |r| r.get(0))
        .optional()?;
      if let Some(h) = tip {
        pins.push((LogId(log), RecordHash(h)));
      }
    }
    Ok(pins)
  }

  /// Of the contributions held of a member, how many a removal keeping
  /// what is held (`pins`) leaves, and how many it cuts: those past where
  /// a log parts, and those waiting for something not here.
  pub fn kept_and_cut(&self, member: &MemberId) -> Result<(u64, u64)> {
    let db = self.db();
    let mut kept = 0i64;
    for (log, tip) in self.pins(member, false)? {
      kept += db
        .prepare_cached(
          "SELECT count(*) FROM h WHERE member = ?1 AND log = ?2 AND st = 0
           AND kind BETWEEN 1 AND 63 AND seq <= (SELECT seq FROM h WHERE hash = ?3)",
        )?
        .query_row(params![member.0, log.0, tip.0], |r| r.get::<_, i64>(0))?;
    }
    let all: i64 = db
      .prepare_cached(
        "SELECT count(*) FROM h WHERE member = ?1 AND st < 20 AND kind BETWEEN 1 AND 63",
      )?
      .query_row(params![member.0], |r| r.get(0))?;
    Ok((kept as u64, (all - kept).max(0) as u64))
  }

  // ---- batches ----------------------------------------------------------

  /// Many calls as one: one transaction, the engine applied once at the
  /// end (and before anything in it reads the view), files written and
  /// not forced to disk, and one account of what changed. What `f` took
  /// before it failed is kept all the same. There is no timer here: a
  /// node coalesces what arrives into batches as it sees fit (one a sync
  /// session; one a second while a flood lasts).
  pub fn batch<T>(&mut self, f: impl FnOnce(&mut Batch<'_>) -> Result<T>) -> Result<(T, Changes)> {
    let nested = self.depth > 0;
    let sync = self.sync;
    self.begin()?;
    if !nested {
      // What single calls changed before is not this batch's.
      self.changes = Changes::default();
    }
    self.sync = false;
    let out = self.guarded(|s| f(&mut Batch { store: s }));
    self.sync = sync;
    self.end()?;
    // When `f` failed, what it took before is kept all the same, and what
    // that changed is not lost: `take_changes` gives it.
    let t = out?;
    let changes = if nested {
      Changes::default()
    } else {
      std::mem::take(&mut self.changes)
    };
    Ok((t, changes))
  }

  /// What changed since this was last asked (or the last `batch` that
  /// ended well), by calls made outside one, and by a `batch` whose
  /// closure failed after taking something.
  pub fn take_changes(&mut self) -> Changes {
    std::mem::take(&mut self.changes)
  }

  /// Runs `f`; if it panics, the batch is abandoned (nothing of it is
  /// committed, the handle reads the disk again) before the panic goes
  /// on, so that a caller who catches it holds no open transaction.
  fn guarded<T>(&mut self, f: impl FnOnce(&mut Store) -> T) -> T {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(self))) {
      Ok(t) => t,
      Err(panic) => {
        self.abandon();
        std::panic::resume_unwind(panic)
      }
    }
  }

  fn begin(&mut self) -> Result<()> {
    if self.depth == 0 {
      self.db().execute_batch("BEGIN IMMEDIATE")?;
      self.undo = Undo {
        changes: self.changes.clone(),
        ..Undo::default()
      };
    }
    self.depth += 1;
    Ok(())
  }

  fn end(&mut self) -> Result<()> {
    self.depth = self.depth.saturating_sub(1);
    if self.depth > 0 {
      return Ok(());
    }
    let done = self.finish();
    match done {
      Ok(()) => self.undo = Undo::default(),
      Err(_) => self.abandon(),
    }
    done
  }

  /// A batch that cannot end (its commit failed, or the caller panicked
  /// inside it): the index goes back to where it was, and so does what
  /// is in memory (the statements, the roster, the counts, the writers,
  /// what the engine holds). No file the index knows was deleted
  /// (deletions wait for the commit); files the batch wrote and the
  /// index does not know are written again when their content comes
  /// again, or taken in by the next opening.
  fn abandon(&mut self) {
    let _ = self.db().execute_batch("ROLLBACK");
    self.depth = 0;
    self.pending = Pending::default();
    let undo = std::mem::take(&mut self.undo);
    for (h, was) in undo.statements {
      match was {
        Some(v) => self.statements.insert(h, v),
        None => self.statements.remove(&h),
      };
    }
    if let Some(r) = undo.roster {
      self.roster = r;
    }
    for (m, was) in undo.kept {
      match was {
        Some(n) => self.kept.insert(m, n),
        None => self.kept.remove(&m),
      };
    }
    if let Some(n) = undo.blob_bytes {
      self.blob_bytes = n;
    }
    for (k, was) in undo.writers {
      match was {
        Some(w) => self.writers.insert(k, w),
        None => self.writers.remove(&k),
      };
    }
    if let Some(work) = undo.work {
      self.engine.back_to(undo.engine, work);
    }
    self.changes = undo.changes;
    self.view.take();
    self.sync = true;
    self.own = false;
    // The marker stays when the store is closed: files may be there
    // that the index does not know.
    self.unclean = true;
  }

  fn finish(&mut self) -> Result<()> {
    self.settle()?;
    // The files first, then the index that knows of them.
    for (key, records) in std::mem::take(&mut self.pending.packs) {
      let dir = self.log_dir(&key);
      fs::create_dir_all(&dir).map_err(io(&dir))?;
      let (at, _) = self.pack_lens(&key)?;
      let end = append_pack(&dir.join(PACK), at, &records, self.sync)?;
      self.set_pack(&key, Some(end), None, None)?;
    }
    // The checks made since the last commit that held (one that failed
    // lost none of them: they are remembered in memory, and written with
    // the next).
    let fresh = self.cache.take_fresh();
    if let Some(secret) = self.local.secret {
      self.unsaved.extend(fresh);
      for key in &self.unsaved {
        let mac = vouch(&secret, &self.space, key);
        self
          .db()
          .prepare_cached("INSERT OR REPLACE INTO verified (key, mac) VALUES (?1, ?2)")?
          .execute(params![key, mac])?;
      }
    }
    if self.fail_commits > 0 {
      self.fail_commits -= 1;
      return Err(Error::Corrupt("a commit made to fail".into()));
    }
    self.db().execute_batch("COMMIT")?;
    self.unsaved.clear();
    // Committed: what the index no longer knows goes from the disk. A
    // failure here loses nothing: the marker stays (it goes only when
    // the store is closed, the index forced to disk), and the next
    // opening finds what was left.
    for path in std::mem::take(&mut self.pending.unlink) {
      let _ = remove(&path);
    }
    for dir in std::mem::take(&mut self.pending.rmdirs) {
      let _ = fs::remove_dir_all(&dir);
    }
    Ok(())
  }

  /// A call of its own batch.
  fn once<T>(&mut self, f: impl FnOnce(&mut Store) -> Result<T>) -> Result<T> {
    self.begin()?;
    let out = self.guarded(f);
    let ended = self.end();
    let out = out?;
    ended?;
    Ok(out)
  }

  /// Gives the engine what was taken since it was last applied, and does
  /// what the changes ask: the search index, what is wanted, and the
  /// bytes of what is erased.
  fn settle(&mut self) -> Result<()> {
    let p = &mut self.pending;
    if !p.roster && p.headers.is_empty() && p.checkpoints.is_empty() {
      return Ok(());
    }
    let roster = std::mem::take(&mut p.roster).then(|| self.roster.clone());
    let whole = std::mem::take(&mut p.whole);
    let headers = std::mem::take(&mut p.headers);
    let checkpoints = std::mem::take(&mut p.checkpoints);
    p.held.clear();
    self.undo.work.get_or_insert(self.engine.work());
    if (roster.is_some() || whole) && self.undo.engine.is_none() {
      self.undo.engine = Some(self.engine.held());
    }
    let changes = if whole {
      self
        .engine
        .apply_whole(self.roster.clone(), &headers, &checkpoints, &mut self.cache)?
    } else {
      self
        .engine
        .apply(roster, &headers, &checkpoints, &mut self.cache)?
    };
    self.view.take();
    for h in changes.appeared.iter().chain(&changes.acts) {
      self.show(h)?;
    }
    for h in changes.hidden.iter().chain(&changes.fell) {
      self.hide(h)?;
    }
    for h in &changes.erased {
      self.hide(h)?;
      self.drop_payload(h)?;
    }
    self.changes.absorb(changes);
    Ok(())
  }

  fn row<T>(
    &self,
    sql: &str,
    params: impl rusqlite::Params,
    f: impl FnOnce(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
  ) -> Result<Option<T>> {
    Ok(
      self
        .db()
        .prepare_cached(sql)?
        .query_row(params, f)
        .optional()?,
    )
  }

  /// A standing contribution: its place, and what fetching it needs.
  fn standing(&self, record: &RecordHash) -> Result<Option<Standing>> {
    self.row(
      "SELECT id, member, log, seq, kind, content, epoch, plen FROM h WHERE hash = ?1 AND st = 0",
      params![record.0],
      |r| {
        Ok(Standing {
          id: r.get(0)?,
          member: MemberId(r.get(1)?),
          log: LogId(r.get(2)?),
          seq: r.get::<_, i64>(3)? as u64,
          kind: r.get::<_, i64>(4)? as u16,
          content: r.get(5)?,
          epoch: r.get(6)?,
          plen: r.get::<_, i64>(7)? as u32,
        })
      },
    )
  }

  fn holds_payload(&self, record: &RecordHash) -> Result<bool> {
    Ok(
      self
        .row(
          "SELECT 1 FROM p WHERE record = ?1",
          params![record.0],
          |r| r.get::<_, i64>(0),
        )?
        .is_some(),
    )
  }

  /// A contribution is standing and shown: searched if its bytes are
  /// here, wanted if not.
  fn show(&mut self, record: &RecordHash) -> Result<()> {
    let Some(s) = self.standing(record)? else {
      return Ok(());
    };
    let class = KindClass::of(s.kind);
    if !(class == KindClass::Contribution || class.acts()) || s.content != engine::SHOWN {
      return Ok(());
    }
    if class.acts() {
      // An act's payload (a designation that says why) is fetched like a
      // contribution's, and not searched.
      if !self.holds_payload(record)? && s.epoch == 0 && s.plen > 0 {
        self
          .db()
          .prepare_cached(
            "INSERT OR REPLACE INTO need (record, member, log, seq, len) VALUES (?1, ?2, ?3, ?4, ?5)",
          )?
          .execute(params![record.0, s.member.0, s.log.0, s.seq as i64, s.plen])?;
      }
      return Ok(());
    }
    if self.holds_payload(record)? {
      let already = self
        .row("SELECT 1 FROM indexed WHERE id = ?1", params![s.id], |r| {
          r.get::<_, i64>(0)
        })?
        .is_some();
      if already {
        return Ok(());
      }
      let Some(post) = self.post_of(record)? else {
        return Ok(());
      };
      let db = self.db();
      db.prepare_cached("INSERT INTO indexed (id) VALUES (?1)")?
        .execute(params![s.id])?;
      db.prepare_cached("INSERT INTO texts (rowid, title, text) VALUES (?1, ?2, ?3)")?
        .execute(params![
          s.id,
          post.title.as_deref().unwrap_or(""),
          post.text
        ])?;
      if let Some(to) = post.replies_to {
        db.prepare_cached("INSERT OR REPLACE INTO replies (record, target) VALUES (?1, ?2)")?
          .execute(params![record.0, to.0])?;
      }
    } else if s.epoch == 0 && s.plen > 0 {
      self
        .db()
        .prepare_cached(
          "INSERT OR REPLACE INTO need (record, member, log, seq, len) VALUES (?1, ?2, ?3, ?4, ?5)",
        )?
        .execute(params![record.0, s.member.0, s.log.0, s.seq as i64, s.plen])?;
    }
    Ok(())
  }

  /// A record is no longer standing and shown: out of search at once,
  /// and not wanted.
  fn hide(&mut self, record: &RecordHash) -> Result<()> {
    let db = self.db();
    db.prepare_cached("DELETE FROM need WHERE record = ?1")?
      .execute(params![record.0])?;
    let id: Option<i64> = db
      .prepare_cached("SELECT h.id FROM h JOIN indexed i ON i.id = h.id WHERE h.hash = ?1")?
      .query_row(params![record.0], |r| r.get(0))
      .optional()?;
    if let Some(id) = id {
      db.prepare_cached("DELETE FROM texts WHERE rowid = ?1")?
        .execute(params![id])?;
      db.prepare_cached("DELETE FROM indexed WHERE id = ?1")?
        .execute(params![id])?;
      db.prepare_cached("DELETE FROM replies WHERE record = ?1")?
        .execute(params![record.0])?;
    }
    Ok(())
  }

  /// The payload of a record goes, with its salt and the blobs only it
  /// named. The header stays.
  fn drop_payload(&mut self, record: &RecordHash) -> Result<bool> {
    // Whatever the index says: no byte of it may stay. (Deleted once the
    // index has committed; an opening after a crash between the two
    // finds the file and deletes it.)
    self.touch_content()?;
    let path = self.payload_path(record);
    self.unlink_later(path);
    let len: Option<i64> = self.row(
      "SELECT len FROM p WHERE record = ?1",
      params![record.0],
      |r| r.get(0),
    )?;
    let blobs: Vec<[u8; 32]> = {
      let mut q = self
        .db()
        .prepare_cached("SELECT DISTINCT blob FROM names WHERE record = ?1")?;
      let rows = q.query_map(params![record.0], |r| r.get(0))?;
      rows.collect::<rusqlite::Result<_>>()?
    };
    self
      .db()
      .prepare_cached("DELETE FROM names WHERE record = ?1")?
      .execute(params![record.0])?;
    for blob in blobs {
      let named = self
        .row(
          "SELECT 1 FROM names WHERE blob = ?1 LIMIT 1",
          params![blob],
          |r| r.get::<_, i64>(0),
        )?
        .is_some();
      if !named {
        self.drop_blob(&blob)?;
      }
    }
    let Some(len) = len else {
      return Ok(false);
    };
    self
      .db()
      .prepare_cached("DELETE FROM p WHERE record = ?1")?
      .execute(params![record.0])?;
    let member: Option<[u8; 16]> = self.row(
      "SELECT member FROM h WHERE hash = ?1",
      params![record.0],
      |r| r.get(0),
    )?;
    if let Some(m) = member {
      self.count(&MemberId(m), -len)?;
    }
    Ok(true)
  }

  fn drop_blob(&mut self, blob: &[u8; 32]) -> Result<()> {
    self.touch_content()?;
    let path = self.blob_path(blob);
    self.unlink_later(path);
    let len: Option<i64> = self.row(
      "SELECT len FROM blobs WHERE hash = ?1",
      params![blob],
      |r| r.get(0),
    )?;
    if let Some(len) = len {
      self
        .db()
        .prepare_cached("DELETE FROM blobs WHERE hash = ?1")?
        .execute(params![blob])?;
      self.undo.blob_bytes.get_or_insert(self.blob_bytes);
      self.blob_bytes = self.blob_bytes.saturating_sub(len as u64);
      self.save_blob_bytes()?;
    }
    Ok(())
  }

  fn save_blob_bytes(&self) -> Result<()> {
    self
      .db()
      .prepare_cached("UPDATE meta SET v = ?1 WHERE k = 'blob_bytes'")?
      .execute(params![self.blob_bytes as i64])?;
    Ok(())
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

  fn pack_lens(&self, key: &LogKey) -> Result<(u64, u64)> {
    Ok(
      self
        .row(
          "SELECT peer_len, own_len FROM packs WHERE member = ?1 AND log = ?2",
          params![key.0.0, key.1.0],
          |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64)),
        )?
        .unwrap_or((0, 0)),
    )
  }

  fn set_pack(
    &self,
    key: &LogKey,
    peer: Option<u64>,
    own: Option<u64>,
    tip: Option<RecordHash>,
  ) -> Result<()> {
    let db = self.db();
    db.prepare_cached("INSERT OR IGNORE INTO packs (member, log) VALUES (?1, ?2)")?
      .execute(params![key.0.0, key.1.0])?;
    if let Some(n) = peer {
      db.prepare_cached("UPDATE packs SET peer_len = ?3 WHERE member = ?1 AND log = ?2")?
        .execute(params![key.0.0, key.1.0, n as i64])?;
    }
    if let Some(n) = own {
      db.prepare_cached("UPDATE packs SET own_len = ?3 WHERE member = ?1 AND log = ?2")?
        .execute(params![key.0.0, key.1.0, n as i64])?;
    }
    if let Some(t) = tip {
      db.prepare_cached("UPDATE packs SET own_tip = ?3 WHERE member = ?1 AND log = ?2")?
        .execute(params![key.0.0, key.1.0, t.0])?;
    }
    Ok(())
  }

  // ---- limits ---------------------------------------------------------

  /// What is kept of `member`: headers, checkpoints and payloads, in bytes.
  pub fn kept(&self, member: &MemberId) -> u64 {
    self.kept.get(member).copied().unwrap_or(0)
  }

  /// The content kept of the space, in bytes: headers, checkpoints,
  /// payloads and blobs. Trust statements are not in it: they are
  /// bounded by their signers and take nothing from this.
  pub fn total(&self) -> u64 {
    self.kept.values().sum::<u64>() + self.blob_bytes
  }

  fn count(&mut self, member: &MemberId, by: i64) -> Result<()> {
    let was = self.kept.get(member).copied();
    self.undo.kept.entry(*member).or_insert(was);
    let of = self.kept.entry(*member).or_default();
    *of = of.saturating_add_signed(by);
    let now = *of as i64;
    self
      .db()
      .prepare_cached("INSERT OR REPLACE INTO kept (member, bytes) VALUES (?1, ?2)")?
      .execute(params![member.0, now])?;
    Ok(())
  }

  /// An equal share of the space's total: when the total is full, the
  /// members who hold more than this are stopped, and nobody below it.
  /// (So what is kept can pass the total, by less than as much again.)
  fn share(&self) -> u64 {
    self.caps.space_total / self.roster.members.len().max(1) as u64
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
    write_whole(&self.dir.join("backlog"), &bytes, true)
  }

  /// Whether a standing record is backlog: at or before its log's tip at
  /// joining.
  pub fn is_backlog(&self, record: &RecordHash) -> bool {
    self.standing(record).ok().flatten().is_some_and(|s| {
      self
        .backlog
        .get(&(s.member, s.log))
        .is_some_and(|tip| s.seq <= *tip)
    })
  }

  /// The payloads to fetch now: of standing contributions that are shown
  /// (never of what is withdrawn or erased), not held. The backlog first,
  /// newest first, members in turn, under the space's total; then what is
  /// new, each member's in order, within `allowance`. In proportion to
  /// what is missing, not to the space.
  pub fn plan(&self, allowance: &Allowance) -> Plan {
    self.plan_some(allowance, usize::MAX)
  }

  /// `plan`, of at most `most` payloads: a join fetches in rounds.
  pub fn plan_some(&self, allowance: &Allowance, most: usize) -> Plan {
    let mut plan = Plan::default();
    let mut old: BTreeMap<MemberId, Vec<(u64, Fetch)>> = BTreeMap::new();
    let mut new: BTreeMap<MemberId, Vec<(u64, Fetch)>> = BTreeMap::new();
    // Of each log with something missing, at most `most` of its backlog
    // (the newest) and `most` of what is new (the oldest): whatever is
    // planned of a member is among those, and nothing else is read.
    let limit = most.min(i64::MAX as usize) as i64;
    let _ = (|| -> Result<()> {
      let db = self.db();
      let mut at: Option<LogKey> = None;
      loop {
        let next: Option<LogKey> = match at {
          None => db
            .prepare_cached(
              "SELECT member, log FROM need INDEXED BY need_log ORDER BY member, log LIMIT 1",
            )?
            .query_row([], |r| Ok((MemberId(r.get(0)?), LogId(r.get(1)?))))
            .optional()?,
          Some((m, l)) => db
            .prepare_cached(
              "SELECT member, log FROM need INDEXED BY need_log WHERE (member, log) > (?1, ?2)
               ORDER BY member, log LIMIT 1",
            )?
            .query_row(params![m.0, l.0], |r| {
              Ok((MemberId(r.get(0)?), LogId(r.get(1)?)))
            })
            .optional()?,
        };
        let Some(key) = next else {
          break;
        };
        at = Some(key);
        let tip = self
          .backlog
          .get(&key)
          .map(|t| (*t).min(i64::MAX as u64) as i64);
        let read = |r: &rusqlite::Row| {
          Ok((
            RecordHash(r.get(0)?),
            r.get::<_, i64>(1)? as u64,
            r.get::<_, i64>(2)? as u32,
          ))
        };
        if let Some(tip) = tip {
          let mut q = db.prepare_cached(
            "SELECT record, seq, len FROM need INDEXED BY need_log
             WHERE member = ?1 AND log = ?2 AND seq <= ?3 ORDER BY seq DESC, record LIMIT ?4",
          )?;
          for row in q.query_map(params![key.0.0, key.1.0, tip, limit], read)? {
            let (record, seq, len) = row?;
            let fetch = Fetch {
              record,
              member: key.0,
              len,
              backlog: true,
            };
            old.entry(key.0).or_default().push((seq, fetch));
          }
        }
        let mut q = db.prepare_cached(
          "SELECT record, seq, len FROM need INDEXED BY need_log
           WHERE member = ?1 AND log = ?2 AND seq > ?3 ORDER BY seq, record LIMIT ?4",
        )?;
        for row in q.query_map(params![key.0.0, key.1.0, tip.unwrap_or(-1), limit], read)? {
          let (record, seq, len) = row?;
          let fetch = Fetch {
            record,
            member: key.0,
            len,
            backlog: false,
          };
          new.entry(key.0).or_default().push((seq, fetch));
        }
      }
      Ok(())
    })();
    let mut total = self.total();
    let mut kept: BTreeMap<MemberId, u64> = BTreeMap::new();
    let share = self.share();
    let mut take = |f: Fetch, plan: &mut Plan| -> bool {
      if plan.payloads.len() >= most {
        return false;
      }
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
      list.sort_by_key(|(seq, f)| (std::cmp::Reverse(*seq), f.record));
    }
    let mut turn = 0;
    loop {
      let mut any = false;
      for list in old.values() {
        if let Some((_, f)) = list.get(turn) {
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

  /// The hashes of the statements held, in order: what a reconciliation
  /// compares, with nothing copied.
  pub fn statement_hashes(&self) -> Vec<Hash> {
    self.statements.keys().copied().collect()
  }

  /// The statements held of these hashes, as they came (every signature
  /// seen of each).
  pub fn statements_of(&self, hashes: &[Hash]) -> Vec<Signed> {
    let held = hashes.iter().filter_map(|h| self.statements.get(h));
    held.flatten().cloned().collect()
  }

  /// A page of the statements held, in the order of their hashes: those
  /// after `after`, of at most `limit` hashes, and the last hash of the
  /// page (to ask for the next with; none when there is no more).
  pub fn statements_after(&self, after: Option<Hash>, limit: usize) -> (Vec<Signed>, Option<Hash>) {
    use std::ops::Bound;
    let from = after.map_or(Bound::Unbounded, Bound::Excluded);
    let mut out = Vec::new();
    let mut last = None;
    let mut rest = self.statements.range((from, Bound::Unbounded));
    for (h, variants) in rest.by_ref().take(limit) {
      out.extend(variants.iter().cloned());
      last = Some(*h);
    }
    (out, last.filter(|_| rest.next().is_some()))
  }

  /// The roster of the statements held.
  fn evaluate(&mut self) -> Result<SpaceRoster> {
    let all: Vec<&Signed> = self.statements.values().flatten().collect();
    Ok(crate::trust::evaluate_with(
      &self.space,
      all,
      &mut self.cache,
      &Limits::LOCAL,
    )?)
  }

  /// How many statements a member may have signed of those kept here.
  fn quota(roster: &SpaceRoster, member: &MemberId) -> usize {
    if roster.ever_admin(member) {
      Limits::ADMIN
    } else {
      Limits::PLAIN
    }
  }

  /// The statements kept that each member signed (their devices' too).
  fn signed_by_members(&self, roster: &SpaceRoster) -> BTreeMap<MemberId, BTreeSet<Hash>> {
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
  fn always(roster: &SpaceRoster, s: &Signed, member: &MemberId) -> bool {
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

  /// A statement held is about to change in memory: as it was, kept for
  /// a batch that cannot end.
  fn touch_statement(&mut self, h: &Hash) {
    if !self.undo.statements.contains_key(h) {
      let was = self.statements.get(h).cloned();
      self.undo.statements.insert(*h, was);
    }
  }

  fn save_statement(&mut self, h: &Hash) -> Result<()> {
    let path = self.dir.join("statements").join(hex(&h.0));
    match self.statements.get(h).filter(|v| !v.is_empty()) {
      Some(variants) => {
        let bytes = postcard::to_stdvec(variants).expect("statements serialize");
        write_whole(&path, &bytes, self.sync)?;
        self.wrote(&path);
        self
          .db()
          .prepare_cached("INSERT OR REPLACE INTO stmts (hash, size) VALUES (?1, ?2)")?
          .execute(params![h.0, bytes.len() as i64])?;
      }
      None => {
        self.touch_statement(h);
        self.statements.remove(h);
        // The index first forgets it: an opening that finds a file the
        // index does not know takes it in; the reverse is an index ahead.
        self
          .db()
          .prepare_cached("DELETE FROM stmts WHERE hash = ?1")?
          .execute(params![h.0])?;
        self.unlink_later(path);
      }
    }
    Ok(())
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
    self.once(|s| s.ingest_statements_in(batch))
  }

  fn ingest_statements_in(&mut self, batch: &[Signed]) -> Result<Ingested> {
    // Routes last: the delegation of their log may be in the same batch.
    let mut out = self.ingest_plain(batch)?;
    self.ingest_routes(batch, &mut out)?;
    Ok(out)
  }

  /// Whether a statement is a route this build reads: taken by
  /// `ingest_routes`, with no evaluation of the roster.
  fn is_route(s: &Signed) -> bool {
    s.kind() == Some(crate::statement::Kind::Route)
      && matches!(
        postcard::take_from_bytes::<u32>(&s.body),
        Ok((crate::statement::VERSION, _))
      )
  }

  /// How many times a log's route may change before the caller says more
  /// may (`refill_routes`): a route costs a signature to check, and a
  /// device may sign as many as it likes.
  pub const ROUTE_CHANGES: u32 = 4;

  /// Lets every log's route change again, `ROUTE_CHANGES` times: for the
  /// caller's clock to call (hourly, say). An opening does the same.
  pub fn refill_routes(&mut self) {
    self.route_changes.clear();
  }

  /// Takes routes (where to dial a log's device): of each log the newest
  /// by `(seq, endpoint)`, signed by a device of the log, of a member who
  /// is one still. A route grants nothing, so nothing is evaluated or
  /// judged again for one: the roster's hint is set, and the statement
  /// kept in place of the log's last. Bounded: `ROUTE_CHANGES` a log
  /// until `refill_routes`, counted before the signature is checked.
  fn ingest_routes(&mut self, batch: &[Signed], out: &mut Ingested) -> Result<()> {
    use crate::statement::Route;
    let mut best: BTreeMap<LogKey, (u64, [u8; 32], &Signed)> = BTreeMap::new();
    for s in batch.iter().filter(|s| Store::is_route(s)) {
      if s.size() > MAX_STATEMENT {
        out.rejected.insert(s.hash(), "too large".into());
        continue;
      }
      let r = match s.decode::<Route>() {
        Ok(r) if r.space == self.space => r,
        Ok(_) => {
          out.rejected.insert(s.hash(), "of another space".into());
          continue;
        }
        Err(e) => {
          out.rejected.insert(s.hash(), e);
          continue;
        }
      };
      let key = (r.member, r.log);
      match best.get(&key) {
        Some((seq, endpoint, _)) if (r.seq, r.endpoint) <= (*seq, *endpoint) => out.dropped += 1,
        _ => {
          out.dropped += best.insert(key, (r.seq, r.endpoint, s)).is_some() as usize;
        }
      }
    }
    let mut signed: Option<BTreeMap<MemberId, BTreeSet<Hash>>> = None;
    for (key, (seq, endpoint, s)) in best {
      let h = s.hash();
      if self.statements.get(&h).is_some_and(|v| v.contains(s)) {
        continue;
      }
      let Some(log) = self.roster.logs.get(&key) else {
        // No delegation of its log is held (yet).
        out.dropped += 1;
        continue;
      };
      let member = self.roster.members.get(&key.0);
      if member.is_some_and(|m| m.status != crate::trust::Status::Member) {
        out
          .rejected
          .insert(h, "its member is not in the space".into());
        continue;
      }
      if log
        .route
        .as_ref()
        .is_some_and(|e| (seq, endpoint) <= (e.seq, e.endpoint))
      {
        out.dropped += 1;
        continue;
      }
      let changes = self.route_changes.entry(key).or_default();
      if *changes >= Store::ROUTE_CHANGES {
        out.dropped += 1;
        continue;
      }
      *changes += 1;
      let Some(device) = log
        .devices
        .iter()
        .find(|d| s.verify(d, &mut self.cache))
        .map(|d| d.key_id())
      else {
        out
          .rejected
          .insert(h, "not signed by a device of its log".into());
        continue;
      };
      // The log's routes held: this one takes their place.
      let old: Vec<Hash> = self
        .statements
        .iter()
        .filter(|(_, v)| {
          v.first().is_some_and(|x| {
            Store::is_route(x) && x.decode::<Route>().is_ok_and(|r| (r.member, r.log) == key)
          })
        })
        .map(|(h, _)| *h)
        .collect();
      if old.is_empty() {
        // One more statement of its member's: within their bound.
        let signed = signed.get_or_insert_with(|| self.signed_by_members(&self.roster));
        let of = signed.entry(key.0).or_default();
        if of.len() >= Store::quota(&self.roster, &key.0) {
          out.dropped += 1;
          continue;
        }
        of.insert(h);
      }
      if self.undo.roster.is_none() {
        self.undo.roster = Some(self.roster.clone());
      }
      if self.undo.engine.is_none() {
        self.undo.work.get_or_insert(self.engine.work());
        self.undo.engine = Some(self.engine.held());
      }
      for o in &old {
        self.touch_statement(o);
        self.statements.remove(o);
        self.save_statement(o)?;
      }
      self.touch_statement(&h);
      self.statements.insert(h, vec![s.clone()]);
      self.save_statement(&h)?;
      let hint = crate::trust::RouteHint { endpoint, seq };
      self.roster.set_route(&key, &old, h, device, hint.clone());
      self.engine.set_route(&key, &old, h, device, hint);
      self.view.take();
      self.changes.roster = true;
      out.kept += 1;
    }
    Ok(())
  }

  fn ingest_plain(&mut self, batch: &[Signed]) -> Result<Ingested> {
    let mut out = Ingested::default();
    let mut added: Vec<Signed> = Vec::new();
    let mut trial: BTreeMap<Hash, Vec<&Signed>> = BTreeMap::new();
    {
      // Before any signature is checked: who is over their bound.
      let roster = &self.roster;
      let mut signed = self.signed_by_members(roster);
      for s in batch.iter().filter(|s| !Store::is_route(s)) {
        if s.size() > MAX_STATEMENT {
          out.rejected.insert(s.hash(), "too large".into());
          continue;
        }
        let h = s.hash();
        let held = self.statements.get(&h).map_or(&[][..], |v| v);
        let new = trial.entry(h).or_default();
        if held.contains(s) || new.contains(&s) {
          continue;
        }
        let same = held.iter().chain(new.iter().copied());
        if same.filter(|v| v.signer == s.signer).count() >= Limits::LOCAL.sigs_per_body {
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
        new.push(s);
        added.push(s.clone());
      }
    }
    if added.is_empty() {
      return Ok(out);
    }
    let roster = {
      let all = self.statements.values().flatten().chain(added.iter());
      crate::trust::evaluate_with(&self.space, all, &mut self.cache, &Limits::LOCAL)?
    };
    let waits = |h: &Hash| !roster.used.contains(h) && !roster.newer.contains(h);
    let mut signed = self.signed_by_members(&roster);
    let mut changed = false;
    let mut displaced = false;
    let mut tallies: BTreeMap<MemberId, (usize, usize)> = BTreeMap::new();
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
          self.touch_statement(&h);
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
        // Counted once a member, then kept as their statements are taken
        // (not once a statement: a batch of thousands is one pass).
        let (waiting, unread) = *tallies.entry(member).or_insert_with(|| {
          (
            of.iter().filter(|x| waits(x)).count(),
            of.iter().filter(|x| roster.newer.contains(x)).count(),
          )
        });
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
          self.touch_statement(&victim);
          if let Some(v) = self.statements.get_mut(&victim) {
            v.retain(|x| x.signer.and_then(|k| roster.whose(&k)) != Some(member));
          }
          self.save_statement(&victim)?;
          of.remove(&victim);
          if let Some(t) = tallies.get_mut(&member) {
            t.0 -= waits(&victim) as usize;
            t.1 -= roster.newer.contains(&victim) as usize;
          }
          displaced = true;
        }
        of.insert(h);
        if let Some(t) = tallies.get_mut(&member) {
          t.0 += waits(&h) as usize;
          t.1 += roster.newer.contains(&h) as usize;
        }
      }
      self.touch_statement(&h);
      self.statements.entry(h).or_default().push(s);
      self.save_statement(&h)?;
      out.kept += fresh as usize;
      changed = true;
    }
    if !changed {
      return Ok(out);
    }
    // When what is kept is exactly what was judged, the roster that made
    // is the roster.
    let exact = out.dropped == 0 && out.rejected.is_empty() && !displaced;
    let mut judged = exact.then_some(roster);
    // The roster of what is kept; what it sets aside is not kept, so that
    // every store holds the same, whatever it was offered first. Of a
    // log's routes only the newest is.
    loop {
      let roster = match judged.take() {
        Some(r) => r,
        None => self.evaluate()?,
      };
      let mut gone: Vec<Hash> = roster.rejected.keys().copied().collect();
      for (h, variants) in &self.statements {
        let Some(Ok(r)) = variants
          .first()
          .map(|s| s.decode::<crate::statement::Route>())
        else {
          continue;
        };
        let newest = roster.logs.get(&(r.member, r.log));
        let newest = newest.and_then(|l| l.route.as_ref());
        if roster.used.contains(h)
          && newest.is_some_and(|n| (n.seq, n.endpoint) != (r.seq, r.endpoint))
        {
          gone.push(*h);
        }
      }
      if gone.is_empty() {
        if roster != self.roster {
          let was = std::mem::replace(&mut self.roster, roster);
          self.undo.roster.get_or_insert(was);
          self.pending.roster = true;
        }
        break;
      }
      for h in gone {
        self.touch_statement(&h);
        self.statements.remove(&h);
        self.save_statement(&h)?;
      }
    }
    Ok(out)
  }

  // ---- checkpoints and headers ------------------------------------------

  /// Whether `from`, cut off, still leads to an entry within the pins:
  /// then it and what is between are the proof of that entry (a
  /// checkpoint signs a tip, and the pin is below it), and are handed
  /// over as that, headers alone.
  fn links(&self, from: &RecordHash) -> Result<bool> {
    let Some((key, ..)) = self.engine.place_of(from)? else {
      return Ok(false);
    };
    let mut at = Some(*from);
    while let Some(h) = at {
      // Within its log: what stands of another proves nothing of this.
      let Some((log, _, prev)) = self.engine.place_of(&h)? else {
        return Ok(false);
      };
      if log != key {
        return Ok(false);
      }
      if !self.engine.cut(&h)? {
        return Ok(self.standing(&h)?.is_some());
      }
      at = prev;
    }
    Ok(false)
  }

  /// The checkpoints to offer a peer: for each device of each log, those
  /// of its tips. Not those over entries a removal's pins cut off, unless
  /// nothing else proves what stays of that log.
  pub fn checkpoints(&self) -> Vec<Checkpoint> {
    self.offered().unwrap_or_default()
  }

  fn offered(&self) -> Result<Vec<Checkpoint>> {
    let mut by_log: BTreeMap<LogKey, Vec<(Checkpoint, bool)>> = BTreeMap::new();
    for c in self.engine.checkpoints()? {
      let cut = self.engine.cut(&c.head)?;
      by_log.entry((c.member, c.log)).or_default().push((c, cut));
    }
    let mut out = Vec::new();
    for list in by_log.into_values() {
      let within = list.iter().any(|(_, cut)| !cut);
      for (c, cut) in list {
        if !cut || (!within && self.links(&c.head)?) {
          out.push(c);
        }
      }
    }
    Ok(out)
  }

  /// Takes a checkpoint: only when a device the roster binds to its log
  /// signed it (so the trust statements go first). Then its head, and
  /// through `prev` every header before, can be taken (`wanted_headers`).
  /// True when it is new here.
  pub fn ingest_checkpoint(&mut self, c: &Checkpoint) -> Result<bool> {
    self.once(|s| s.ingest_checkpoint_in(c))
  }

  fn ingest_checkpoint_in(&mut self, c: &Checkpoint) -> Result<bool> {
    if c.space != self.space {
      return refused("a checkpoint of another space");
    }
    let key = (c.member, c.log);
    let Some(device) = self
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
    let unnamed = self.roster.members.get(&c.member).is_some_and(|m| {
      let mut sets = m.cuts.iter();
      sets.any(|pins| !pins.iter().any(|(l, _)| *l == c.log))
    });
    if unnamed {
      return refused("its member was removed, and nothing of that log is kept");
    }
    self.room(&c.member, 3500)?;
    // Named by what it is, signature and all: two of one head that
    // differ are two files.
    let name = format!(
      "{}-{}",
      hex(&device.0[..8]),
      hex(&engine::checkpoint_id(c)[..16])
    );
    let theirs: Vec<(String, RecordHash, u64, Hash)> = {
      let mut q = self.db().prepare_cached(
        "SELECT name, head, seq, roster FROM ck WHERE member = ?1 AND log = ?2 AND device = ?3",
      )?;
      let rows = q.query_map(params![key.0.0, key.1.0, device.0], |r| {
        Ok((
          r.get(0)?,
          RecordHash(r.get(1)?),
          r.get::<_, i64>(2)? as u64,
          Hash(r.get(3)?),
        ))
      })?;
      rows.collect::<rusqlite::Result<_>>()?
    };
    // What the same device's checkpoints here cover is read from the
    // headers: when it has some, those taken so far are judged first.
    // (A log's first checkpoint, and a join's hundreds, judge nothing.)
    if !theirs.is_empty() && !self.pending.headers.is_empty() {
      self.settle()?;
    }
    // Only a checkpoint held against its head's header (its log, seq and
    // roster) proves anything: only such a one makes another needless,
    // or is made needless. One whose header is not held yet is kept; one
    // that is not its header's is refused, or dropped when found here.
    let mine = self.fits(&key, &c.head, c.seq, &c.roster)?;
    if mine == Some(false) {
      return refused("not its head's log, seq and roster");
    }
    let dir = self.log_dir(&key).join("checkpoints");
    let mut kept = Vec::new();
    for (old, head, seq, roster) in theirs {
      if self.fits(&key, &head, seq, &roster)? == Some(false) {
        self.drop_checkpoint(&key, &old)?;
      } else {
        kept.push((old, head, seq, roster));
      }
    }
    for (old, head, seq, roster) in &kept {
      // The same body signed again, or what a valid one of this device
      // already covers.
      let same = *old == name || (*head, *seq, *roster) == (c.head, c.seq, c.roster);
      let covers = mine == Some(true)
        && self.fits(&key, head, *seq, roster)? == Some(true)
        && self.reaches(&key, head, &c.head, c.seq.min(*seq))?;
      if same || covers {
        return Ok(false);
      }
    }
    fs::create_dir_all(&dir).map_err(io(&dir))?;
    let bytes = postcard::to_stdvec(&(device, c)).expect("a checkpoint serializes");
    write_file(&dir.join(&name), &bytes, self.sync, self.own)?;
    self.wrote(&dir.join(&name));
    self.note_checkpoint(key, device, c, &name)?;
    // Those of that device it covers are let go: what they covered stays
    // covered.
    if mine == Some(true) {
      for (old, head, seq, _) in kept {
        if self.reaches(&key, &c.head, &head, seq)? {
          self.drop_checkpoint(&key, &old)?;
        }
      }
    }
    Ok(true)
  }

  /// Whether a checkpoint's head is held and is its header's: of that
  /// log, with that seq and roster. None while the header is not held.
  fn fits(&self, key: &LogKey, head: &RecordHash, seq: u64, roster: &Hash) -> Result<Option<bool>> {
    Ok(self.engine.header(head)?.map(|(bytes, ours, _)| {
      ours
        && Header::decode(&bytes)
          .is_ok_and(|h| (h.member, h.log) == *key && h.seq == seq && h.roster == *roster)
    }))
  }

  /// Lets a checkpoint held go: the engine, the index, its file.
  fn drop_checkpoint(&mut self, key: &LogKey, name: &str) -> Result<()> {
    if let Some(stale) = self.checkpoint_named(key, name)? {
      self.engine.forget_checkpoint(&stale)?;
    }
    self
      .db()
      .prepare_cached("DELETE FROM ck WHERE member = ?1 AND log = ?2 AND name = ?3")?
      .execute(params![key.0.0, key.1.0, name])?;
    let path = self.log_dir(key).join("checkpoints").join(name);
    self.unlink_later(path);
    self.count(&key.0, -3500)
  }

  fn checkpoint_named(&self, key: &LogKey, name: &str) -> Result<Option<Checkpoint>> {
    let path = self.log_dir(key).join("checkpoints").join(name);
    Ok(
      read_opt(&path)?
        .and_then(|b| decode_exact::<(KeyId, Checkpoint)>(&b).ok())
        .map(|x| x.1),
    )
  }

  /// A checkpoint whose file is there: the index learns of it.
  fn note_checkpoint(
    &mut self,
    key: LogKey,
    device: KeyId,
    c: &Checkpoint,
    name: &str,
  ) -> Result<()> {
    let n = self
      .db()
      .prepare_cached(
        "INSERT OR IGNORE INTO ck (name, member, log, device, head, seq, roster)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
      )?
      .execute(params![
        name,
        key.0.0,
        key.1.0,
        device.0,
        c.head.0,
        c.seq as i64,
        c.roster.0
      ])?;
    if n == 0 {
      return Ok(());
    }
    self.count(&key.0, 3500)?;
    if !self.holds(&c.head)? {
      self
        .db()
        .prepare_cached("INSERT OR IGNORE INTO wanted (hash, member, log) VALUES (?1, ?2, ?3)")?
        .execute(params![c.head.0, key.0.0, key.1.0])?;
    }
    self.pending.checkpoints.push(c.clone());
    Ok(())
  }

  fn holds(&self, hash: &RecordHash) -> Result<bool> {
    Ok(self.pending.held.contains(hash) || self.engine.holds(hash)?)
  }

  /// Whether walking back from `tip` along `prev`, within the log `key`,
  /// reaches `other` (at `seq`): by the headers judged so far. A `prev`
  /// that leaves the log ends the walk, as it ends what a checkpoint
  /// covers.
  fn reaches(&self, key: &LogKey, tip: &RecordHash, other: &RecordHash, seq: u64) -> Result<bool> {
    let mut at = Some(*tip);
    while let Some(h) = at {
      let Some((log, at_seq, prev)) = self.engine.place_of(&h)? else {
        return Ok(false);
      };
      if log != *key {
        return Ok(false);
      }
      if h == *other {
        return Ok(true);
      }
      if at_seq <= seq {
        return Ok(false);
      }
      at = prev;
    }
    Ok(false)
  }

  /// The headers that can be taken now and are not held: for each, its
  /// log and its ID (a checkpoint's head, or the `prev` of a header held).
  pub fn wanted_headers(&self) -> Vec<(MemberId, LogId, RecordHash)> {
    (|| -> Result<_> {
      let mut q = self
        .db()
        .prepare_cached("SELECT member, log, hash FROM wanted ORDER BY member, log, hash")?;
      let rows = q.query_map([], |r| {
        Ok((MemberId(r.get(0)?), LogId(r.get(1)?), RecordHash(r.get(2)?)))
      })?;
      Ok(rows.collect::<rusqlite::Result<_>>()?)
    })()
    .unwrap_or_default()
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
    let _ = (member, log);
    (|| -> Result<_> {
      let mut out = Vec::new();
      // What a removal's pins cut off is not offered, but as the proof of
      // what is within them.
      if self.engine.cut(&from)? && !self.links(&from)? {
        return Ok(out);
      }
      let mut at = Some(from);
      while let Some(h) = at {
        if out.len() >= limit {
          break;
        }
        let Some((bytes, _, prev)) = self.engine.header(&h)? else {
          break;
        };
        out.push(bytes);
        at = prev;
      }
      Ok(out)
    })()
    .unwrap_or_default()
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
    self.once(|s| s.ingest_headers_in(member, log, headers))
  }

  fn ingest_headers_in(
    &mut self,
    member: MemberId,
    log: LogId,
    headers: &[Vec<u8>],
  ) -> Result<usize> {
    let key = (member, log);
    let mut taken = 0;
    let share = self.share();
    for bytes in headers {
      let hash = record_hash(bytes);
      let expected = self
        .row(
          "SELECT 1 FROM wanted WHERE hash = ?1 AND member = ?2 AND log = ?3",
          params![hash.0, member.0, log.0],
          |r| r.get::<_, i64>(0),
        )?
        .is_some();
      if !expected || bytes.len() > MAX_HEADER {
        // One held already ends the page (a branch has met its trunk);
        // one nothing leads to is refused.
        return match taken {
          0 if !self.holds(&hash)? => refused("a header nothing held leads to"),
          n => Ok(n),
        };
      }
      let len = bytes.len() as u64 + 4;
      let of = self.kept(&member) + len;
      let limit = if of > self.caps.kept_per_member {
        Some(format!("what is kept of {member}"))
      } else if self.total() + len > self.caps.space_total && of > share {
        Some("the space's total".into())
      } else {
        None
      };
      if let Some(why) = limit {
        return match taken {
          0 => Err(Error::Limit(why)),
          n => Ok(n),
        };
      }
      self.take_header(key, bytes.clone(), true)?;
      taken += 1;
    }
    Ok(taken)
  }

  /// A header proven (or read back from a pack): the engine is to be
  /// given it, its `prev` is wanted, and (`pack`) it goes to its log's
  /// pack at the batch's end.
  fn take_header(&mut self, key: LogKey, bytes: Vec<u8>, pack: bool) -> Result<()> {
    let hash = record_hash(&bytes);
    self
      .db()
      .prepare_cached("DELETE FROM wanted WHERE hash = ?1")?
      .execute(params![hash.0])?;
    if self.holds(&hash)? {
      return Ok(());
    }
    self.count(&key.0, bytes.len() as i64 + 4)?;
    self.pending.held.insert(hash);
    if let Ok(h) = Header::decode(&bytes)
      && let Some(prev) = h.prev
      && !self.holds(&prev)?
    {
      self
        .db()
        .prepare_cached("INSERT OR IGNORE INTO wanted (hash, member, log) VALUES (?1, ?2, ?3)")?
        .execute(params![prev.0, key.0.0, key.1.0])?;
    }
    if pack {
      self
        .pending
        .packs
        .entry(key)
        .or_default()
        .push(bytes.clone());
    }
    self.pending.headers.push(bytes);
    Ok(())
  }

  // ---- payloads and blobs -------------------------------------------------

  /// Takes the payload of a record: only of a standing contribution that
  /// is shown (not of what is withdrawn or erased), and only the one its
  /// header names. True when it is new here.
  pub fn ingest_payload(&mut self, record: RecordHash, payload: &Payload) -> Result<bool> {
    self.once(|s| s.ingest_payload_in(record, payload))
  }

  fn ingest_payload_in(&mut self, record: RecordHash, payload: &Payload) -> Result<bool> {
    self.settle()?;
    let Some((header, marks)) = self.engine.record(&record)? else {
      return refused("not a standing record");
    };
    if marks.content != Content::Shown {
      return refused("withdrawn or erased");
    }
    if !payload.is(&header.payload) {
      return refused("not the payload its header names");
    }
    if self.holds_payload(&record)? {
      return Ok(false);
    }
    self.room(&header.member, payload.bytes.len() as u64 + 32)?;
    self.put_payload(record, payload)?;
    self.show(&record)?;
    // Its header stood before: said, for what reads the bytes.
    self.changes.arrived.push(record);
    Ok(true)
  }

  fn put_payload(&mut self, record: RecordHash, payload: &Payload) -> Result<()> {
    let mut bytes = payload.salt.to_vec();
    bytes.extend_from_slice(&payload.bytes);
    self.touch_content()?;
    let path = self.payload_path(&record);
    write_file(&path, &bytes, self.sync, self.own)?;
    self.wrote(&path);
    self.note_payload(&record, bytes.len() as u64)
  }

  /// A payload whose file is there: the index learns of it, of the blobs
  /// it names, and counts it.
  fn note_payload(&mut self, record: &RecordHash, len: u64) -> Result<()> {
    let n = self
      .db()
      .prepare_cached("INSERT OR IGNORE INTO p (record, len) VALUES (?1, ?2)")?
      .execute(params![record.0, len as i64])?;
    if n == 0 {
      return Ok(());
    }
    let db = self.db();
    db.prepare_cached("DELETE FROM need WHERE record = ?1")?
      .execute(params![record.0])?;
    db.prepare_cached("DELETE FROM unavailable WHERE record = ?1")?
      .execute(params![record.0])?;
    let none = self.payload_path(record).with_extension("none");
    self.unlink_later(none);
    if let Some(post) = self.post_of(record)? {
      for a in &post.attachments {
        self
          .db()
          .prepare_cached("INSERT INTO names (record, blob, len) VALUES (?1, ?2, ?3)")?
          .execute(params![record.0, a.hash, a.len as i64])?;
      }
    }
    // Counted against its member, once its header is known (a payload
    // written here comes before its header).
    let member: Option<[u8; 16]> = self.row(
      "SELECT member FROM h WHERE hash = ?1",
      params![record.0],
      |r| r.get(0),
    )?;
    if let Some(m) = member {
      self.count(&MemberId(m), len as i64)?;
    }
    self.show(record)
  }

  fn payload(&self, record: &RecordHash) -> Result<Option<Payload>> {
    if !self.holds_payload(record)? {
      return Ok(None);
    }
    Ok(
      read_opt(&self.payload_path(record))?
        .filter(|b| b.len() >= 32)
        .map(|b| {
          let mut salt = [0u8; 32];
          salt.copy_from_slice(&b[..32]);
          Payload {
            salt,
            bytes: b[32..].to_vec(),
          }
        }),
    )
  }

  fn post_of(&self, record: &RecordHash) -> Result<Option<Post>> {
    Ok(self.payload(record)?.and_then(|p| Post::decode(&p.bytes)))
  }

  /// A payload for a peer's fetch: of a standing record that is shown.
  /// What its author withdrew is kept and not handed over.
  pub fn payload_for_peer(&self, record: &RecordHash) -> Result<Option<Payload>> {
    match self.standing(record)? {
      Some(s) if s.content == engine::SHOWN => self.checked(record),
      _ => Ok(None),
    }
  }

  /// The payload held, if it is still the one its header names (a file
  /// written and not forced to disk may not have outlived a power
  /// failure).
  fn checked(&self, record: &RecordHash) -> Result<Option<Payload>> {
    let Some(p) = self.payload(record)? else {
      return Ok(None);
    };
    let named = self
      .engine
      .header(record)?
      .and_then(|(b, ..)| Header::decode(&b).ok());
    Ok(named.is_some_and(|h| p.is(&h.payload)).then_some(p))
  }

  /// The payload held of a standing record that nothing hides, whatever
  /// its kind (`read` is for contributions): what an act carries.
  pub fn payload_of(&self, record: &RecordHash) -> Result<Option<Payload>> {
    self.payload_for_peer(record)
  }

  /// Nobody reached had this payload: said to the reader until it comes.
  pub fn mark_unavailable(&mut self, record: RecordHash) -> Result<()> {
    self.once(|s| {
      if s.standing(&record)?.is_some() && !s.holds_payload(&record)? {
        let none = s.payload_path(&record).with_extension("none");
        write_whole(&none, b"", false)?;
        s.wrote(&none);
        s.db()
          .prepare_cached("INSERT OR IGNORE INTO unavailable (record) VALUES (?1)")?
          .execute(params![record.0])?;
      }
      Ok(())
    })
  }

  /// What a reader finds of a record: none when it is not a standing
  /// contribution.
  pub fn read(&self, record: &RecordHash) -> Result<Option<Reading>> {
    let Some((h, marks)) = self.engine.record(record)? else {
      return Ok(None);
    };
    if h.class() != KindClass::Contribution {
      return Ok(None);
    }
    Ok(Some(match marks.content {
      Content::Erased { by } => Reading::Erased { by },
      Content::Withdrawn { by } => Reading::Withdrawn { by },
      Content::Shown => match self.checked(record)? {
        Some(p) => Reading::Here(p),
        None => {
          let said = self.row(
            "SELECT 1 FROM unavailable WHERE record = ?1",
            params![record.0],
            |r| r.get::<_, i64>(0),
          )?;
          if said.is_some() {
            Reading::Unavailable
          } else {
            Reading::NotFetched
          }
        }
      },
    }))
  }

  /// The blobs named by shown records held and not here, with their
  /// sizes: those no larger than `Caps::blob_unasked`, or all of them.
  pub fn wanted_blobs(&self, asked: bool) -> Result<Vec<([u8; 32], u64)>> {
    self.wanted_blobs_some(asked, None, usize::MAX)
  }

  /// `wanted_blobs`, a page of it: at most `limit`, in the order of
  /// their hashes, after `after`.
  pub fn wanted_blobs_some(
    &self,
    asked: bool,
    after: Option<[u8; 32]>,
    limit: usize,
  ) -> Result<Vec<([u8; 32], u64)>> {
    let mut q = self.db().prepare_cached(
      "SELECT DISTINCT n.blob, n.len FROM names n INDEXED BY names_blob CROSS JOIN h ON h.hash = n.record
       WHERE n.blob > ?1 AND n.len <= ?2 AND h.st = 0 AND h.content = 0
         AND NOT EXISTS (SELECT 1 FROM blobs b WHERE b.hash = n.blob)
       ORDER BY n.blob LIMIT ?3",
    )?;
    let most = if asked {
      i64::MAX
    } else {
      self.caps.blob_unasked.min(i64::MAX as u64) as i64
    };
    let from = after.map_or(vec![], |a| a.to_vec());
    let limit = limit.min(i64::MAX as usize) as i64;
    let rows = q.query_map(params![from, most, limit], |r| {
      Ok((r.get::<_, [u8; 32]>(0)?, r.get::<_, i64>(1)? as u64))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
  }

  /// Whether a shown record held names this blob, and with what size.
  fn named(&self, hash: &[u8; 32]) -> Result<Option<(MemberId, u64)>> {
    self.row(
      "SELECT h.member, n.len FROM names n CROSS JOIN h ON h.hash = n.record
       WHERE n.blob = ?1 AND h.st = 0 AND h.content = 0 ORDER BY n.record LIMIT 1",
      params![hash],
      |r| Ok((MemberId(r.get(0)?), r.get::<_, i64>(1)? as u64)),
    )
  }

  fn holds_blob(&self, hash: &[u8; 32]) -> Result<bool> {
    Ok(
      self
        .row("SELECT 1 FROM blobs WHERE hash = ?1", params![hash], |r| {
          r.get::<_, i64>(0)
        })?
        .is_some(),
    )
  }

  /// Takes a blob from a peer: only one a shown record held names, with
  /// the size it names, and (unasked) within `Caps::blob_unasked`. This
  /// and publishing here are the only ways into the space's blob store.
  pub fn ingest_blob(&mut self, bytes: &[u8], asked: bool) -> Result<bool> {
    let hash = *blake3::hash(bytes).as_bytes();
    self.ingest_blob_from(&hash, &mut &bytes[..], asked)
  }

  /// `ingest_blob`, from a stream: `hash` is what was asked for. The
  /// bytes go to a file as they come, never whole into memory, and are
  /// kept only if they are that blob, of the size its record names.
  pub fn ingest_blob_from(
    &mut self,
    hash: &[u8; 32],
    from: &mut dyn Read,
    asked: bool,
  ) -> Result<bool> {
    self.once(|s| {
      s.settle()?;
      let Some((member, len)) = s.named(hash)? else {
        return refused("no record held names that blob");
      };
      if !asked && len > s.caps.blob_unasked {
        return Err(Error::Limit("a blob nobody asked for".into()));
      }
      if s.holds_blob(hash)? {
        return Ok(false);
      }
      s.room(&member, len)?;
      s.touch_content()?;
      match s.stream_blob(from, Some(len))? {
        Some((got, tmp)) if got == *hash => {
          fs::rename(&tmp, s.blob_path(hash)).map_err(io(&tmp))?;
          s.wrote(&s.blob_path(hash));
          s.note_blob(hash, len)?;
          Ok(true)
        }
        Some((_, tmp)) => {
          remove(&tmp)?;
          refused("not the blob that was asked for")
        }
        None => refused("not the size its record names"),
      }
    })
  }

  /// Copies a stream to a temporary file in the blob store, hashing it:
  /// its hash and where it is. None (and no file) when it is not `len`
  /// bytes.
  fn stream_blob(
    &mut self,
    from: &mut dyn Read,
    len: Option<u64>,
  ) -> Result<Option<([u8; 32], PathBuf)>> {
    let tmp = self
      .dir
      .join("blobs")
      .join(format!("incoming-{}.tmp", std::process::id()));
    let mut f = fs::File::create(&tmp).map_err(io(&tmp))?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; 64 << 10];
    let mut n = 0u64;
    loop {
      let got = from.read(&mut buf).map_err(io(&tmp))?;
      if got == 0 {
        break;
      }
      n += got as u64;
      if len.is_some_and(|l| n > l) {
        break;
      }
      hasher.update(&buf[..got]);
      f.write_all(&buf[..got]).map_err(io(&tmp))?;
    }
    if len.is_some_and(|l| n != l) {
      drop(f);
      remove(&tmp)?;
      return Ok(None);
    }
    if self.sync {
      f.sync_all().map_err(io(&tmp))?;
    }
    Ok(Some((*hasher.finalize().as_bytes(), tmp)))
  }

  fn note_blob(&mut self, hash: &[u8; 32], len: u64) -> Result<()> {
    let n = self
      .db()
      .prepare_cached("INSERT OR IGNORE INTO blobs (hash, len) VALUES (?1, ?2)")?
      .execute(params![hash, len as i64])?;
    if n > 0 {
      self.undo.blob_bytes.get_or_insert(self.blob_bytes);
      self.blob_bytes += len;
      self.save_blob_bytes()?;
    }
    Ok(())
  }

  /// A blob for a peer's fetch: only one that is in this space's own
  /// blob store and that a shown record names. A hash held anywhere else
  /// on the node is nothing here, and is never said.
  pub fn blob_for_peer(&self, hash: &[u8; 32]) -> Result<Option<Vec<u8>>> {
    let Some((mut f, len)) = self.open_blob(hash)? else {
      return Ok(None);
    };
    let mut bytes = Vec::with_capacity(len as usize);
    let path = self.blob_path(hash);
    f.read_to_end(&mut bytes).map_err(io(&path))?;
    Ok(Some(bytes))
  }

  /// `blob_for_peer`, as a file to read from (and seek in, to resume)
  /// and its length: no blob is read whole into memory to be served.
  pub fn open_blob(&self, hash: &[u8; 32]) -> Result<Option<(fs::File, u64)>> {
    if !self.holds_blob(hash)? || self.named(hash)?.is_none() {
      return Ok(None);
    }
    let path = self.blob_path(hash);
    match fs::File::open(&path) {
      Ok(f) => {
        let len = f.metadata().map_err(io(&path))?.len();
        Ok(Some((f, len)))
      }
      Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
      Err(e) => Err(io(&path)(e)),
    }
  }

  /// Puts a file of this node's into the space's blob store, from a
  /// stream, before the contribution that names it is published: its
  /// hash and length, for the `Attachment`. One no record comes to name
  /// is never served.
  pub fn add_blob_from(&mut self, from: &mut dyn Read) -> Result<([u8; 32], u64)> {
    self.once(|s| {
      s.touch_content()?;
      let (hash, tmp) = s.stream_blob(from, None)?.expect("any length");
      let len = len_of(&tmp)?;
      fs::rename(&tmp, s.blob_path(&hash)).map_err(io(&tmp))?;
      if s.sync {
        sync_dir(&s.blob_path(&hash))?;
      }
      s.wrote(&s.blob_path(&hash));
      s.note_blob(&hash, len)?;
      Ok((hash, len))
    })
  }

  // ---- publishing here ----------------------------------------------------

  /// The roster head a log's next entry names: one this node holds that
  /// is the last entry's or a descendant of it. While the roster is
  /// forked a device goes on naming its own side.
  fn head_for(&self, last: Option<Hash>) -> Result<Hash> {
    let roster = &self.roster;
    roster
      .heads
      .iter()
      .find(|h| last.is_none_or(|l| roster.descends(h, &l) == Some(true)))
      .copied()
      .or(last)
      .ok_or_else(|| Error::Refused("no roster head is held".into()))
  }

  /// The writer of a log this node publishes, as far as it wrote: from
  /// the last header of its own pack, checkpointed or not, so that a
  /// crash between the two forks nothing.
  fn writer(&self, key: &LogKey) -> Result<LogWriter> {
    if let Some(w) = self.writers.get(key) {
      return Ok(w.clone());
    }
    let tip: Option<Option<[u8; 32]>> = self.row(
      "SELECT own_tip FROM packs WHERE member = ?1 AND log = ?2",
      params![key.0.0, key.1.0],
      |r| r.get(0),
    )?;
    let header = match tip.flatten() {
      Some(t) => self.own_header(&RecordHash(t))?.map(|h| (RecordHash(t), h)),
      None => None,
    };
    Ok(match header {
      Some((hash, h)) => LogWriter::resume(hash, &h),
      None => LogWriter::new(self.space, key.0, key.1),
    })
  }

  /// A header this node wrote: judged already, or about to be.
  fn own_header(&self, hash: &RecordHash) -> Result<Option<Header>> {
    if let Some(bytes) = self
      .pending
      .headers
      .iter()
      .rev()
      .find(|b| record_hash(b) == *hash)
    {
      return Ok(Header::decode(bytes).ok());
    }
    Ok(
      self
        .engine
        .header(hash)?
        .and_then(|(b, ..)| Header::decode(&b).ok()),
    )
  }

  /// The next entry of a log this node publishes, not written: its exact
  /// bytes and its ID, for what must be shown or approved first (an
  /// approval binds `Written::hash`, which covers the kind, the target
  /// and the payload's reference). `publish` then writes exactly it.
  fn drafted(
    &self,
    key: LogKey,
    kind: u16,
    payload: PayloadRef,
    target: Option<RecordHash>,
    after: &[RecordHash],
  ) -> Result<Written> {
    if !self.roster.logs.contains_key(&key) {
      return refused("no delegation of that log is held");
    }
    let mut writer = self.writer(&key)?;
    let last = match writer.tip() {
      Some((tip, _)) => self.own_header(&tip)?.map(|h| h.roster),
      None => None,
    };
    let roster = self.head_for(last)?;
    let mut header = writer.draft(roster, kind, payload);
    header.target = target;
    header.after = after.to_vec();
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
    self.drafted((member, log), kind, reference, None, &[])
  }

  /// The act `write_act` would write now, not written.
  pub fn draft_act(
    &self,
    member: MemberId,
    log: LogId,
    kind: u16,
    target: RecordHash,
  ) -> Result<Written> {
    self.drafted((member, log), kind, PayloadRef::EMPTY, Some(target), &[])
  }

  /// A space's act naming `target` and carrying `payload` (a project, a
  /// designation that says why), as `write_act_with` would write it now,
  /// not written. Not for a withdrawal, an erasure or a restore, which
  /// carry none.
  pub fn draft_act_with(
    &self,
    member: MemberId,
    log: LogId,
    kind: u16,
    target: RecordHash,
    payload: &Payload,
  ) -> Result<Written> {
    let reference = payload.reference();
    if !payload.is(&reference) {
      return refused("a payload over the limit");
    }
    if !KindClass::of(kind).acts() {
      return refused("not an act");
    }
    self.drafted((member, log), kind, reference, Some(target), &[])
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
    self.once(|s| s.publish_in(drafted, payload, blobs))
  }

  fn publish_in(
    &mut self,
    drafted: &Written,
    payload: Option<&Payload>,
    blobs: &[&[u8]],
  ) -> Result<RecordHash> {
    let h = &drafted.header;
    let key = (h.member, h.log);
    if payload.map_or(h.payload != PayloadRef::EMPTY, |p| !p.is(&h.payload)) {
      return refused("not the payload the draft names");
    }
    if !self.roster.logs.contains_key(&key) {
      return refused("no delegation of that log is held");
    }
    let size = payload.map_or(0, |p| p.bytes.len() as u64 + 32);
    self.room(&h.member, size + 300)?;
    let mut writer = self.writer(&key)?;
    let w = writer
      .commit(h.clone())
      .map_err(|e| Error::Refused(format!("the log moved since the draft: {e:?}")))?;
    if w.hash != drafted.hash || w.bytes != drafted.bytes {
      return refused("not the bytes that were drafted");
    }
    // What this node publishes is forced to disk, whatever the batch.
    let sync = std::mem::replace(&mut self.sync, true);
    self.own = true;
    let done = (|| {
      for b in blobs {
        let hash = *blake3::hash(b).as_bytes();
        if !self.holds_blob(&hash)? {
          self.touch_content()?;
          write_file(&self.blob_path(&hash), b, true, true)?;
          self.wrote(&self.blob_path(&hash));
          self.note_blob(&hash, b.len() as u64)?;
        }
      }
      if let Some(p) = payload {
        self.put_payload(w.hash, p)?;
      }
      // On disk before anything else knows of it: the tip of a log
      // published here is the last header in this file.
      let dir = self.log_dir(&key);
      fs::create_dir_all(&dir).map_err(io(&dir))?;
      let (_, at) = self.pack_lens(&key)?;
      let end = append_pack(
        &dir.join(OWN_PACK),
        at,
        std::slice::from_ref(&w.bytes),
        true,
      )?;
      self.set_pack(&key, None, Some(end), Some(w.hash))
    })();
    self.sync = sync;
    self.own = false;
    done?;
    self.take_header(key, w.bytes, false)?;
    if let Some(p) = payload {
      // Its header is known now: counted against its member.
      self.count(&h.member, p.bytes.len() as i64 + 32)?;
    }
    let was = self.writers.get(&key).cloned();
    self.undo.writers.entry(key).or_insert(was);
    self.writers.insert(key, writer);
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
    self.write_after(member, log, kind, payload, blobs, &[])
  }

  /// `write`, saying which entries of other logs the writer had seen
  /// (`Header::after`): a claim, which orders what is shown.
  pub fn write_after(
    &mut self,
    member: MemberId,
    log: LogId,
    kind: u16,
    payload: &Payload,
    blobs: &[&[u8]],
    after: &[RecordHash],
  ) -> Result<RecordHash> {
    let reference = payload.reference();
    if !payload.is(&reference) {
      return refused("a payload over the limit");
    }
    let drafted = self.drafted((member, log), kind, reference, None, after)?;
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

  /// The entry of a log published here that names this payload, sealed
  /// or not. A payload's salt is its own, so its reference tells whether
  /// what was consented to is appended already: a caller that asks first
  /// never appends it twice, whatever stopped it.
  pub fn own_entry(
    &self,
    member: MemberId,
    log: LogId,
    payload: &PayloadRef,
  ) -> Result<Option<RecordHash>> {
    // Only a log this node writes has a tip of its own.
    if self.writer(&(member, log))?.tip().is_none() {
      return Ok(None);
    }
    let mut q = self
      .db()
      .prepare_cached("SELECT bytes FROM h WHERE member = ?1 AND log = ?2 AND plen = ?3")?;
    let rows = q.query_map(params![member.0, log.0, payload.len], |r| {
      r.get::<_, Vec<u8>>(0)
    })?;
    for bytes in rows {
      let bytes = bytes?;
      if Header::decode(&bytes).is_ok_and(|h| h.payload == *payload) {
        return Ok(Some(record_hash(&bytes)));
      }
    }
    Ok(None)
  }

  /// The standing contributions whose ID is from `first` to `last`, at
  /// most `limit`: what the start of an ID names.
  pub fn contributions_between(
    &self,
    first: &RecordHash,
    last: &RecordHash,
    limit: usize,
  ) -> Result<Vec<RecordHash>> {
    let mut q = self.db().prepare_cached(
      "SELECT hash FROM h WHERE hash BETWEEN ?1 AND ?2 AND st = 0 AND kind BETWEEN 1 AND 63
       ORDER BY hash LIMIT ?3",
    )?;
    let limit = limit.min(i64::MAX as usize) as i64;
    let rows = q.query_map(params![first.0, last.0, limit], |r| {
      Ok(RecordHash(r.get(0)?))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
  }

  /// Writes an act naming `target` with a payload of its own
  /// (`draft_act_with`, then `publish`).
  pub fn write_act_with(
    &mut self,
    member: MemberId,
    log: LogId,
    kind: u16,
    target: RecordHash,
    payload: &Payload,
    blobs: &[&[u8]],
  ) -> Result<RecordHash> {
    let drafted = self.draft_act_with(member, log, kind, target, payload)?;
    self.publish(&drafted, Some(payload), blobs)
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
      .writer(&key)?
      .checkpoint(device)
      .ok_or_else(|| Error::Refused("nothing was written to that log here".into()))?;
    let sync = std::mem::replace(&mut self.sync, true);
    self.own = true;
    let done = self.once(|s| s.ingest_checkpoint_in(&c));
    self.own = false;
    self.sync = sync;
    done?;
    Ok(c)
  }

  // ---- finding --------------------------------------------------------------

  fn hashes(
    &self,
    sql: &str,
    param: &dyn rusqlite::ToSql,
    limit: usize,
  ) -> Result<Vec<RecordHash>> {
    let mut q = self.db().prepare_cached(sql)?;
    let limit = limit.min(i64::MAX as usize) as i64;
    let rows = q.query_map(params![param, limit], |r| Ok(RecordHash(r.get(0)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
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
      // (CROSS JOIN: the text index leads, whatever index of `h` covers.)
      "SELECT h.hash FROM texts CROSS JOIN h ON h.id = texts.rowid WHERE texts MATCH ?1
       ORDER BY rank, h.hash LIMIT ?2",
      &words.join(" "),
      limit,
    )
  }

  /// Standing records of a kind, shown or not, in the order of their IDs.
  pub fn by_kind(&self, kind: u16, limit: usize) -> Result<Vec<RecordHash>> {
    self.hashes(
      "SELECT hash FROM h WHERE kind = ?1 AND st = 0 ORDER BY hash LIMIT ?2",
      &(kind as i64),
      limit,
    )
  }

  /// Standing records of a member, by log and seq.
  pub fn by_member(&self, member: &MemberId, limit: usize) -> Result<Vec<RecordHash>> {
    self.hashes(
      "SELECT hash FROM h WHERE member = ?1 AND st = 0 ORDER BY log, seq, hash LIMIT ?2",
      &member.0,
      limit,
    )
  }

  /// Standing acts that name `target` (its withdrawals, erasures,
  /// designations; for a withdrawal, its restores).
  pub fn naming(&self, target: &RecordHash, limit: usize) -> Result<Vec<RecordHash>> {
    self.hashes(
      "SELECT hash FROM h INDEXED BY h_target WHERE target = ?1 AND st = 0 ORDER BY hash LIMIT ?2",
      &target.0,
      limit,
    )
  }

  /// Shown contributions held that say they reply to `record`.
  pub fn replies(&self, record: &RecordHash, limit: usize) -> Result<Vec<RecordHash>> {
    self.hashes(
      "SELECT record FROM replies WHERE target = ?1 ORDER BY record LIMIT ?2",
      &record.0,
      limit,
    )
  }

  // ---- what a removal cut off -------------------------------------------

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
    self.once(|s| s.purge_in(now))
  }

  fn purge_in(&mut self, now: i64) -> Result<Purged> {
    self.settle()?;
    let mut out = Purged::default();
    let cut_logs: BTreeSet<LogKey> = {
      let mut q = self
        .db()
        .prepare_cached("SELECT DISTINCT member, log FROM h WHERE st = 25")?;
      let rows = q.query_map([], |r| Ok((MemberId(r.get(0)?), LogId(r.get(1)?))))?;
      rows.collect::<rusqlite::Result<_>>()?
    };
    // A log no longer cut off (the pins were widened) starts again: its
    // mark goes, so that entries cut off later are kept their 30 days.
    let ldir = self.dir.join("logs");
    for m in names(&ldir)? {
      for l in names(&ldir.join(&m))? {
        let key = unhex::<16>(&m).zip(unhex::<16>(&l));
        let mark = ldir.join(&m).join(&l).join("cut-since");
        if key.is_some_and(|(m, l)| !cut_logs.contains(&(MemberId(m), LogId(l)))) && mark.exists() {
          self.unlink_later(mark);
          out.cleared += 1;
        }
      }
    }
    for key in &cut_logs {
      let mark = self.log_dir(key).join("cut-since");
      let since = read_opt(&mark)?
        .and_then(|b| String::from_utf8(b).ok())
        .and_then(|t| t.trim().parse::<i64>().ok());
      let Some(since) = since else {
        fs::create_dir_all(self.log_dir(key)).map_err(io(&mark))?;
        write_whole(&mark, now.to_string().as_bytes(), true)?;
        self.wrote(&mark);
        out.marked += 1;
        continue;
      };
      if now.saturating_sub(since) < Store::CUT_KEPT_SECS {
        continue;
      }
      let cut: Vec<RecordHash> = {
        let mut q = self
          .db()
          .prepare_cached("SELECT hash FROM h WHERE member = ?1 AND log = ?2 AND st = 25")?;
        let rows = q.query_map(params![key.0.0, key.1.0], |r| Ok(RecordHash(r.get(0)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
      };
      for record in &cut {
        out.payloads += self.drop_payload(record)? as usize;
      }
      // Nothing of the log stays: its headers prove nothing any more.
      let all: i64 = self
        .row(
          "SELECT count(*) FROM h WHERE member = ?1 AND log = ?2",
          params![key.0.0, key.1.0],
          |r| r.get(0),
        )?
        .unwrap_or(0);
      let (_, own) = self.pack_lens(key)?;
      if all as usize == cut.len() && own == 0 {
        out.headers += cut.len();
        let bytes: i64 = self
          .row(
            "SELECT coalesce(sum(length(bytes) + 4), 0) FROM h WHERE member = ?1 AND log = ?2",
            params![key.0.0, key.1.0],
            |r| r.get(0),
          )?
          .unwrap_or(0);
        let seals: i64 = self
          .row(
            "SELECT count(*) FROM ck WHERE member = ?1 AND log = ?2",
            params![key.0.0, key.1.0],
            |r| r.get(0),
          )?
          .unwrap_or(0);
        self.count(&key.0, -(bytes + seals * 3500))?;
        // The index first: an index that knows of files that are gone is
        // one ahead of them.
        for sql in [
          "DELETE FROM packs WHERE member = ?1 AND log = ?2",
          "DELETE FROM ck WHERE member = ?1 AND log = ?2",
          "DELETE FROM wanted WHERE member = ?1 AND log = ?2",
        ] {
          self
            .db()
            .prepare_cached(sql)?
            .execute(params![key.0.0, key.1.0])?;
        }
        self.engine.forget_log(key)?;
        self.view.take();
        let dir = self.log_dir(key);
        self.pending.rmdirs.insert(dir);
      }
    }
    Ok(out)
  }
}

struct Standing {
  id: i64,
  member: MemberId,
  log: LogId,
  seq: u64,
  kind: u16,
  content: i64,
  epoch: i64,
  plen: u32,
}

/// A batch being taken (`Store::batch`): what a sync session calls. Each
/// call is the store's of the same name; the engine is applied when one
/// of them needs the view (a payload is taken only of a standing record),
/// and at the end.
pub struct Batch<'a> {
  store: &'a mut Store,
}

impl Batch<'_> {
  pub fn ingest_statements(&mut self, batch: &[Signed]) -> Result<Ingested> {
    self.store.ingest_statements_in(batch)
  }

  pub fn ingest_checkpoint(&mut self, c: &Checkpoint) -> Result<bool> {
    self.store.ingest_checkpoint_in(c)
  }

  pub fn ingest_headers(
    &mut self,
    member: MemberId,
    log: LogId,
    headers: &[Vec<u8>],
  ) -> Result<usize> {
    self.store.ingest_headers_in(member, log, headers)
  }

  pub fn ingest_payload(&mut self, record: RecordHash, payload: &Payload) -> Result<bool> {
    self.store.ingest_payload_in(record, payload)
  }

  pub fn ingest_blob(&mut self, bytes: &[u8], asked: bool) -> Result<bool> {
    self.store.ingest_blob(bytes, asked)
  }

  pub fn ingest_blob_from(
    &mut self,
    hash: &[u8; 32],
    from: &mut dyn Read,
    asked: bool,
  ) -> Result<bool> {
    self.store.ingest_blob_from(hash, from, asked)
  }

  pub fn mark_unavailable(&mut self, record: RecordHash) -> Result<()> {
    self.store.settle()?;
    self.store.mark_unavailable(record)
  }

  /// The headers that can be taken next (`Store::wanted_headers`): known
  /// at once, with nothing judged, so that a log's headers are fetched
  /// round after round and judged once.
  pub fn wanted_headers(&self) -> Vec<(MemberId, LogId, RecordHash)> {
    self.store.wanted_headers()
  }

  /// The store, with everything this batch took so far applied: to read
  /// in the middle of a batch (what is wanted next, what to fetch).
  pub fn store(&mut self) -> Result<&Store> {
    self.store.settle()?;
    Ok(self.store)
  }
}
