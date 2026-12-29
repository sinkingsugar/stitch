//! The view, kept up to date instead of made again: what `view` says of
//! the statements, headers and checkpoints given so far, held in SQLite
//! and changed by what each batch touches.
//!
//! `view::view` is the specification, and this must agree with it after
//! every batch (`tests/oracle.rs` checks exactly that, on generated
//! histories in every order). How each part is kept:
//!
//! - **The roster** is evaluated whole by the caller whenever a statement
//!   comes (that set is small) and given here; the two rosters are
//!   compared log by log, and only the logs whose *basis* changed (their
//!   devices, their member's standing, pins and admissions) are judged
//!   again, whole. When the known roster heads changed, the logs with
//!   entries waiting for one are judged again from the first such entry.
//! - **A log** is judged from the lowest seq a batch touched (a new
//!   header, one newly covered by a checkpoint, the child of a header
//!   that arrived) to its tip: an entry's standing depends on the entry
//!   before it and on the roster. **Fallback:** a log that pins bound (its
//!   member removed or departed, its device revoked) is judged whole
//!   whenever anything of it changes, since a pin's place decides entries
//!   below it.
//! - **Acts.** When an entry's standing or ownership changes, the acts
//!   that could depend on it are judged again: two steps up along
//!   `target` and two down (a restore names a withdrawal, which names a
//!   contribution), then the content of what they name. **Fallback:** when
//!   the roster changes in what the space's acts are judged by (heads,
//!   admins, admissions, demotions, the founder's pins), every standing
//!   act of the space (kinds 96–127) is judged again.
//!
//! Nothing here is held in memory in proportion to the history: the
//! roster, the pins it names, and what one batch touches.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use rusqlite::{Connection, OptionalExtension, params};
use stitch_sig::{Cache, Hash, KeyBundle};

use crate::envelope::{
  Checkpoint, Header, HeaderError, KindClass, decode_exact, kind, record_hash,
};
use crate::ids::{LogId, MemberId, RecordHash, SpaceId};
use crate::statement::Pins;
use crate::store::Result;
use crate::trust::SpaceRoster;
use crate::view::{ActMark, Content, Marks, Refused, View, Waiting};

pub(crate) const SCHEMA: &str = "
CREATE TABLE h (
  id INTEGER PRIMARY KEY,
  hash BLOB NOT NULL UNIQUE,
  bytes BLOB NOT NULL,
  dec INTEGER NOT NULL,
  member BLOB, log BLOB, seq INTEGER, prev BLOB, roster BLOB,
  kind INTEGER, target BLOB, epoch INTEGER, plen INTEGER,
  newer INTEGER NOT NULL DEFAULT 0,
  covered INTEGER NOT NULL DEFAULT 0,
  placed INTEGER NOT NULL DEFAULT 0,
  st INTEGER NOT NULL,
  own INTEGER NOT NULL DEFAULT 0,
  forked INTEGER NOT NULL DEFAULT 0,
  act INTEGER,
  content INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX h_log ON h (member, log, seq, hash);
CREATE INDEX h_prev ON h (prev) WHERE prev IS NOT NULL;
CREATE INDEX h_st ON h (st);
CREATE INDEX h_target ON h (target) WHERE target IS NOT NULL;
CREATE INDEX h_waits_roster ON h (member, log, seq) WHERE st = 15;
CREATE INDEX h_space_acts ON h (member, log) WHERE kind >= 96 AND kind <= 127;
CREATE TABLE l (
  member BLOB NOT NULL, log BLOB NOT NULL, forks_at INTEGER,
  PRIMARY KEY (member, log)
) WITHOUT ROWID;
CREATE TABLE c (
  id BLOB PRIMARY KEY, member BLOB NOT NULL, log BLOB NOT NULL, head BLOB NOT NULL,
  bytes BLOB NOT NULL, verified INTEGER NOT NULL
) WITHOUT ROWID;
CREATE INDEX c_log ON c (member, log);
CREATE INDEX c_head ON c (head);
";

// How a header decoded.
const DEC_OK: i64 = 0;
const DEC_MALFORMED: i64 = 1;
const DEC_ANOTHER: i64 = 2;
const DEC_VERSION: i64 = 3;

// Where an entry is.
pub(crate) const STANDS: i64 = 0;
const W_VERSION: i64 = 10;
const W_DELEGATION: i64 = 11;
const W_UNCOVERED: i64 = 12;
const W_GAP: i64 = 13;
const W_PIN: i64 = 14;
const W_ROSTER: i64 = 15;
const W_NOT_ADMITTED: i64 = 16;
const W_AFTER: i64 = 17;
const R_MALFORMED: i64 = 20;
const R_ANOTHER: i64 = 21;
const R_LINK: i64 = 22;
const R_BACKWARDS: i64 = 23;
const R_BUILDS: i64 = 24;
const R_OUTSIDE: i64 = 25;

const OWNED: i64 = 0;
const PAUSED: i64 = 1;
const DISOWNED: i64 = 2;

pub(crate) const SHOWN: i64 = 0;
pub(crate) const WITHDRAWN: i64 = 1;
pub(crate) const ERASED: i64 = 2;

pub(crate) const COUNTS: i64 = 0;

fn act_code(a: ActMark) -> i64 {
  match a {
    ActMark::Counts => COUNTS,
    ActMark::Disowned => 1,
    ActMark::NoPower => 2,
    ActMark::NotAuthor => 3,
    ActMark::NoTarget => 4,
    ActMark::Unplaced => 5,
    ActMark::Unknown => 6,
  }
}

fn act_of(code: i64) -> ActMark {
  match code {
    COUNTS => ActMark::Counts,
    1 => ActMark::Disowned,
    2 => ActMark::NoPower,
    3 => ActMark::NotAuthor,
    4 => ActMark::NoTarget,
    5 => ActMark::Unplaced,
    _ => ActMark::Unknown,
  }
}

fn waiting_of(st: i64) -> Option<Waiting> {
  Some(match st {
    W_VERSION => Waiting::Version,
    W_DELEGATION => Waiting::Delegation,
    W_UNCOVERED => Waiting::Uncovered,
    W_GAP => Waiting::Gap,
    W_PIN => Waiting::Pin,
    W_ROSTER => Waiting::Roster,
    W_NOT_ADMITTED => Waiting::NotAdmitted,
    W_AFTER => Waiting::After,
    _ => return None,
  })
}

type LogKey = (MemberId, LogId);

/// How many of a log's entries are read at once to be judged.
const PAGE: usize = 512;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fit {
  In,
  Unplaced,
  Out,
}

impl Fit {
  fn and(self, o: Fit) -> Fit {
    match (self, o) {
      (Fit::Out, _) | (_, Fit::Out) => Fit::Out,
      (Fit::Unplaced, _) | (_, Fit::Unplaced) => Fit::Unplaced,
      _ => Fit::In,
    }
  }
  fn or(self, o: Fit) -> Fit {
    match (self, o) {
      (Fit::In, _) | (_, Fit::In) => Fit::In,
      (Fit::Unplaced, _) | (_, Fit::Unplaced) => Fit::Unplaced,
      _ => Fit::Out,
    }
  }
}

/// A header held: its bytes, whether it decoded as one of this space,
/// its `prev`.
pub(crate) type Held = (Vec<u8>, bool, Option<RecordHash>);

/// What a batch changed, for whoever keeps something derived (memory,
/// triage, a client's lists): no view is to be compared with another.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Changes {
  /// The roster is not what it was (members, admins, logs, pins, routes).
  pub roster: bool,
  /// Contributions that are now standing and shown, and were not: new,
  /// restored, or back within the pins.
  pub appeared: Vec<RecordHash>,
  /// Contributions that were shown and are now withdrawn.
  pub hidden: Vec<RecordHash>,
  /// Contributions now erased: their bytes are gone from here.
  pub erased: Vec<RecordHash>,
  /// Records that stood and no longer do (past a removal's pins, or
  /// waiting again).
  pub fell: Vec<RecordHash>,
  /// Acts that are now standing, and were not.
  pub acts: Vec<RecordHash>,
  /// Records still standing whose marks changed otherwise (forked,
  /// disowned, whether an act counts).
  pub marked: Vec<RecordHash>,
  /// Records of a kind of no class (written by a newer version) that are
  /// now standing, and were not: kept so the chain holds, no effect.
  pub carried: Vec<RecordHash>,
  /// Records standing before, whose payload came since (a store's to
  /// say: `Store::batch`, `Store::take_changes`). What derives from the
  /// bytes (memory, a client's page) reads them now.
  pub arrived: Vec<RecordHash>,
}

impl Changes {
  pub fn is_empty(&self) -> bool {
    *self == Changes::default()
  }

  /// Both, as one.
  pub fn absorb(&mut self, other: Changes) {
    self.roster |= other.roster;
    // A record in several lists is in the last that says where it is now.
    let moved: HashSet<RecordHash> = other
      .appeared
      .iter()
      .chain(&other.hidden)
      .chain(&other.erased)
      .chain(&other.fell)
      .copied()
      .collect();
    for list in [
      &mut self.appeared,
      &mut self.hidden,
      &mut self.erased,
      &mut self.fell,
    ] {
      list.retain(|h| !moved.contains(h));
    }
    self.appeared.extend(other.appeared);
    self.hidden.extend(other.hidden);
    self.erased.extend(other.erased);
    self.fell.extend(other.fell);
    for (mine, theirs) in [
      (&mut self.acts, other.acts),
      (&mut self.marked, other.marked),
      (&mut self.carried, other.carried),
      (&mut self.arrived, other.arrived),
    ] {
      let have: HashSet<RecordHash> = mine.iter().copied().collect();
      mine.extend(theirs.into_iter().filter(|h| !have.contains(h)));
    }
  }
}

/// What the engine did since it was opened: how much each batch cost, and
/// how often the fallbacks ran.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Work {
  /// Batches applied.
  pub batches: u64,
  /// Logs judged from the lowest seq touched.
  pub logs_from_seq: u64,
  /// Logs judged whole (their basis in the roster changed, or pins bound
  /// them).
  pub logs_whole: u64,
  /// Entries judged.
  pub entries: u64,
  /// Records whose acts or content were judged again.
  pub acts: u64,
  /// Batches after which every act of the space was judged again.
  pub all_space_acts: u64,
  /// Pages of a log's entries read to judge them (512 entries each): in
  /// proportion to the entries judged, never to their seqs.
  pub pages: u64,
}

/// A standing entry as a scan or the acts read it.
struct Row {
  id: i64,
  hash: RecordHash,
  seq: u64,
  prev: Option<RecordHash>,
  roster: Hash,
  covered: bool,
  placed: bool,
  st: i64,
  own: i64,
  forked: bool,
}

/// A row as the acts read it.
struct Act {
  row: Row,
  key: LogKey,
  kind: u16,
  target: Option<RecordHash>,
  newer: bool,
  act: Option<i64>,
  content: i64,
}

/// What a touched row was before the batch.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Was {
  st: i64,
  own: i64,
  forked: bool,
  act: Option<i64>,
  content: i64,
}

#[derive(Default)]
struct Run {
  /// Logs to judge, from a seq.
  dirty: BTreeMap<LogKey, i64>,
  whole: BTreeSet<LogKey>,
  /// New headers by log, and new checkpoints.
  fresh: BTreeMap<LogKey, Vec<(i64, RecordHash)>>,
  seals: BTreeMap<LogKey, Vec<Checkpoint>>,
  /// Rows whose standing or ownership changed: what acts are judged from.
  changed: BTreeSet<i64>,
  /// Logs whose space acts are all judged again (a pin of theirs moved).
  act_logs: BTreeSet<LogKey>,
  all_space_acts: bool,
  touched: HashMap<i64, Was>,
  work: Work,
}

impl Run {
  fn dirty(&mut self, key: LogKey, seq: i64) {
    let at = self.dirty.entry(key).or_insert(seq);
    *at = (*at).min(seq);
  }
}

pub(crate) type PinTips = HashMap<RecordHash, BTreeSet<LogKey>>;

/// The view of one space, kept.
pub struct Engine {
  db: Connection,
  space: SpaceId,
  roster: SpaceRoster,
  /// Every entry a pin of the roster names, with the logs it bounds.
  tips: PinTips,
  work: Work,
}

fn h32(v: Option<[u8; 32]>) -> Option<RecordHash> {
  v.map(RecordHash)
}

impl Engine {
  /// An engine with nothing given yet, in memory.
  pub fn in_memory(space: SpaceId) -> Result<Engine> {
    let db = Connection::open_in_memory()?;
    db.execute_batch(SCHEMA)?;
    Engine::over(db, space)
  }

  /// An engine over tables already made (`SCHEMA`), as they are.
  pub(crate) fn over(db: Connection, space: SpaceId) -> Result<Engine> {
    let roster = crate::trust::evaluate(&space, std::iter::empty())?;
    Ok(Engine {
      db,
      space,
      roster,
      tips: HashMap::new(),
      work: Work::default(),
    })
  }

  pub(crate) fn db(&self) -> &Connection {
    &self.db
  }

  pub fn roster(&self) -> &SpaceRoster {
    &self.roster
  }

  pub fn work(&self) -> Work {
    self.work
  }

  /// What is held in memory of the roster the tables are judged under,
  /// and the work done: for a store whose batch may not end.
  pub(crate) fn held(&self) -> (SpaceRoster, PinTips) {
    (self.roster.clone(), self.tips.clone())
  }

  /// Back to a `mark` (the tables are the caller's to roll back).
  pub(crate) fn back_to(&mut self, mark: Option<(SpaceRoster, PinTips)>, work: Work) {
    if let Some((roster, tips)) = mark {
      self.roster = roster;
      self.tips = tips;
    }
    self.work = work;
  }

  /// A route changed in the roster the tables are judged under
  /// (`SpaceRoster::set_route`): nothing is judged by a route.
  pub(crate) fn set_route(
    &mut self,
    key: &LogKey,
    old: &[Hash],
    new: Hash,
    device: stitch_sig::KeyId,
    hint: crate::trust::RouteHint,
  ) {
    self.roster.set_route(key, old, new, device, hint);
  }

  /// Takes `roster` as the one the tables were last judged under, with no
  /// judging: for a store opening an index it finds whole.
  pub(crate) fn adopt(&mut self, roster: SpaceRoster) {
    self.tips = roster.pin_tips();
    self.roster = roster;
  }

  /// Takes what came: the roster evaluated anew when a statement came
  /// (else none), headers as carried, checkpoints. In any order, each any
  /// number of times. Says what changed.
  pub fn apply(
    &mut self,
    roster: Option<SpaceRoster>,
    headers: &[Vec<u8>],
    checkpoints: &[Checkpoint],
    cache: &mut Cache,
  ) -> Result<Changes> {
    let own = self.db.is_autocommit();
    if own {
      self.db.execute_batch("BEGIN")?;
    }
    let out = self.apply_in(roster, false, headers, checkpoints, cache);
    if own {
      self
        .db
        .execute_batch(if out.is_ok() { "COMMIT" } else { "ROLLBACK" })?;
    }
    out
  }

  /// `apply`, judging every log and every act again under `roster`: for
  /// tables judged under statements that are not known any more (a
  /// store that finds statements its index was not built from).
  pub(crate) fn apply_whole(
    &mut self,
    roster: SpaceRoster,
    headers: &[Vec<u8>],
    checkpoints: &[Checkpoint],
    cache: &mut Cache,
  ) -> Result<Changes> {
    let own = self.db.is_autocommit();
    if own {
      self.db.execute_batch("BEGIN")?;
    }
    let out = self.apply_in(Some(roster), true, headers, checkpoints, cache);
    if own {
      self
        .db
        .execute_batch(if out.is_ok() { "COMMIT" } else { "ROLLBACK" })?;
    }
    out
  }

  /// Forgets a checkpoint: only one whose head another valid checkpoint
  /// held covers, so that nothing it covered is left uncovered.
  pub(crate) fn forget_checkpoint(&mut self, c: &Checkpoint) -> Result<()> {
    self
      .db
      .prepare_cached("DELETE FROM c WHERE id = ?1")?
      .execute(params![checkpoint_id(c)])?;
    Ok(())
  }

  fn log_keys(&self) -> Result<Vec<LogKey>> {
    let mut q = self.db.prepare_cached("SELECT member, log FROM l")?;
    let rows = q.query_map([], |r| Ok((MemberId(r.get(0)?), LogId(r.get(1)?))))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
  }

  fn apply_in(
    &mut self,
    roster: Option<SpaceRoster>,
    whole: bool,
    headers: &[Vec<u8>],
    checkpoints: &[Checkpoint],
    cache: &mut Cache,
  ) -> Result<Changes> {
    self.work.batches += 1;
    let mut run = Run::default();
    let mut changes = Changes::default();

    // The roster: which logs it judges otherwise.
    if let Some(new) = roster.filter(|r| whole || *r != self.roster) {
      for key in self.log_keys()? {
        if whole || self.roster.basis(&key) != new.basis(&key) {
          run.whole.insert(key);
        }
      }
      if !self.roster.knows_alike(&new) {
        let mut q = self.db.prepare_cached(
          "SELECT member, log, min(seq) FROM h WHERE st = 15 GROUP BY member, log",
        )?;
        let rows = q.query_map([], |r| {
          Ok(((MemberId(r.get(0)?), LogId(r.get(1)?)), r.get::<_, i64>(2)?))
        })?;
        for row in rows {
          let (key, seq) = row?;
          run.dirty(key, seq);
        }
      }
      run.all_space_acts = whole || !self.roster.acts_alike(&new);
      self.tips = new.pin_tips();
      self.roster = new;
      changes.roster = true;
    }

    // Headers, each once.
    for bytes in headers {
      let hash = record_hash(bytes);
      let held: Option<i64> = self
        .db
        .prepare_cached("SELECT 1 FROM h WHERE hash = ?1")?
        .query_row(params![hash.0], |r| r.get(0))
        .optional()?;
      if held.is_some() {
        continue;
      }
      let decoded = match Header::decode(bytes) {
        Err(HeaderError::Version(_)) => Err((DEC_VERSION, W_VERSION)),
        Err(_) => Err((DEC_MALFORMED, R_MALFORMED)),
        Ok(h) if h.space != self.space => Err((DEC_ANOTHER, R_ANOTHER)),
        Ok(h) => Ok(h),
      };
      match decoded {
        Err((dec, st)) => {
          self
            .db
            .prepare_cached("INSERT INTO h (hash, bytes, dec, st) VALUES (?1, ?2, ?3, ?4)")?
            .execute(params![hash.0, bytes, dec, st])?;
        }
        Ok(h) => {
          let known = matches!(
            h.kind,
            kind::POST
              | kind::ATTEMPT
              | kind::THREAD
              | kind::MESSAGE
              | kind::WITHDRAW
              | kind::PROJECT
              | kind::DESIGNATE
              | kind::ERASE
              | kind::RESTORE
          );
          let key = (h.member, h.log);
          self
            .db
            .prepare_cached(
              "INSERT INTO h (hash, bytes, dec, member, log, seq, prev, roster, kind, target, newer, st, epoch, plen)
               VALUES (?1, ?2, 0, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            )?
            .execute(params![
              hash.0,
              bytes,
              h.member.0,
              h.log.0,
              h.seq as i64,
              h.prev.map(|p| p.0),
              h.roster.0,
              h.kind as i64,
              h.target.map(|t| t.0),
              (!known || h.epoch != 0) as i64,
              W_UNCOVERED,
              h.epoch as i64,
              h.payload.len as i64,
            ])?;
          self
            .db
            .prepare_cached("INSERT OR IGNORE INTO l (member, log) VALUES (?1, ?2)")?
            .execute(params![h.member.0, h.log.0])?;
          run.dirty(key, h.seq as i64);
          run.fresh.entry(key).or_default().push((h.seq as i64, hash));
        }
      }
      // What was waiting for it: its children, in whatever log.
      let mut q = self
        .db
        .prepare_cached("SELECT member, log, seq FROM h INDEXED BY h_prev WHERE prev = ?1")?;
      let rows = q.query_map(params![hash.0], |r| {
        Ok(((MemberId(r.get(0)?), LogId(r.get(1)?)), r.get::<_, i64>(2)?))
      })?;
      for row in rows {
        let (key, seq) = row?;
        run.dirty(key, seq);
      }
      // And the logs a pin on it bounds.
      for key in self.tips.get(&hash).into_iter().flatten() {
        run.whole.insert(*key);
        run.act_logs.insert(*key);
      }
    }

    // Checkpoints, each once.
    for c in checkpoints {
      let bytes = postcard::to_stdvec(c).expect("a checkpoint serializes");
      let n = self
        .db
        .prepare_cached(
          "INSERT OR IGNORE INTO c (id, member, log, head, bytes, verified) VALUES (?1, ?2, ?3, ?4, ?5, 0)",
        )?
        .execute(params![checkpoint_id(c), c.member.0, c.log.0, c.head.0, bytes])?;
      if n > 0 && c.space == self.space {
        run
          .seals
          .entry((c.member, c.log))
          .or_default()
          .push(c.clone());
      }
    }

    // Each log touched: what its checkpoints cover, then its entries.
    let keys: BTreeSet<LogKey> = run
      .dirty
      .keys()
      .chain(&run.whole)
      .chain(run.seals.keys())
      .copied()
      .collect();
    for key in keys {
      self.judge_log(key, &mut run, cache)?;
    }
    self.judge_acts(&mut run)?;
    self.classify(&run, &mut changes)?;
    let w = run.work;
    self.work.logs_whole += w.logs_whole;
    self.work.logs_from_seq += w.logs_from_seq;
    self.work.entries += w.entries;
    self.work.acts += w.acts;
    self.work.all_space_acts += w.all_space_acts;
    self.work.pages += w.pages;
    Ok(changes)
  }

  fn exists(&self, key: &LogKey) -> Result<bool> {
    Ok(
      self
        .db
        .prepare_cached("SELECT 1 FROM l WHERE member = ?1 AND log = ?2")?
        .query_row(params![key.0.0, key.1.0], |r| r.get::<_, i64>(0))
        .optional()?
        .is_some(),
    )
  }

  /// The decoded header `hash` of this space, if held: its log, seq,
  /// `prev`, roster, whether covered and placed, where it is.
  fn brief(&self, hash: &RecordHash) -> Result<Option<(i64, LogKey, Row)>> {
    Ok(
      self
        .db
        .prepare_cached(
          "SELECT dec, id, member, log, seq, prev, roster, covered, placed, st, own, forked
           FROM h WHERE hash = ?1",
        )?
        .query_row(params![hash.0], |r| {
          let dec: i64 = r.get(0)?;
          if dec != DEC_OK {
            return Ok(Err(dec));
          }
          Ok(Ok((
            (MemberId(r.get(2)?), LogId(r.get(3)?)),
            Row {
              id: r.get(1)?,
              hash: *hash,
              seq: r.get::<_, i64>(4)? as u64,
              prev: h32(r.get(5)?),
              roster: Hash(r.get(6)?),
              covered: r.get(7)?,
              placed: r.get(8)?,
              st: r.get(9)?,
              own: r.get(10)?,
              forked: r.get(11)?,
            },
          )))
        })
        .optional()?
        .map(|x| match x {
          Ok((key, row)) => (DEC_OK, key, row),
          Err(dec) => (
            dec,
            (MemberId([0; 16]), LogId([0; 16])),
            Row {
              id: 0,
              hash: *hash,
              seq: 0,
              prev: None,
              roster: Hash([0; 32]),
              covered: false,
              placed: false,
              st: 0,
              own: 0,
              forked: false,
            },
          ),
        }),
    )
  }

  /// Marks covered `from` and what is before it in its log, down to what
  /// is covered already; the lowest seq it reached.
  fn cover(&self, key: &LogKey, from: RecordHash) -> Result<Option<i64>> {
    let mut low = None;
    let mut at = Some(from);
    while let Some(hash) = at {
      let Some((DEC_OK, k, row)) = self.brief(&hash)? else {
        break;
      };
      if k != *key || row.covered {
        break;
      }
      self
        .db
        .prepare_cached("UPDATE h SET covered = 1 WHERE id = ?1")?
        .execute(params![row.id])?;
      // The lowest, not the last: a `prev` may name a higher seq (a link
      // that does not hold), and the entry below is still to be judged.
      let seq = row.seq as i64;
      low = Some(low.map_or(seq, |l: i64| l.min(seq)));
      at = row.prev;
    }
    Ok(low)
  }

  /// Whether `c` is a checkpoint over a header held: of this log, its seq
  /// and roster the head's, signed by a device of the log.
  fn seals(
    &self,
    key: &LogKey,
    c: &Checkpoint,
    verified: bool,
    devices: &[KeyBundle],
    cache: &mut Cache,
  ) -> Result<bool> {
    if (c.member, c.log) != *key || c.space != self.space {
      return Ok(false);
    }
    let Some((DEC_OK, k, head)) = self.brief(&c.head)? else {
      return Ok(false);
    };
    if k != *key || head.seq != c.seq || head.roster != c.roster {
      return Ok(false);
    }
    if verified {
      return Ok(true);
    }
    if !devices.iter().any(|d| c.verify(d, cache)) {
      return Ok(false);
    }
    self
      .db
      .prepare_cached("UPDATE c SET verified = 1 WHERE id = ?1")?
      .execute(params![checkpoint_id(c)])?;
    Ok(true)
  }

  /// The checkpoints held of a log, or those whose head is `head`, with
  /// whether each was verified.
  fn checkpoints_of(
    &self,
    key: &LogKey,
    head: Option<&RecordHash>,
  ) -> Result<Vec<(Checkpoint, bool)>> {
    let read = |r: &rusqlite::Row| Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, bool>(1)?));
    let rows: Vec<(Vec<u8>, bool)> = match head {
      Some(h) => self
        .db
        .prepare_cached("SELECT bytes, verified FROM c WHERE head = ?1")?
        .query_map(params![h.0], read)?
        .collect::<rusqlite::Result<_>>()?,
      None => self
        .db
        .prepare_cached("SELECT bytes, verified FROM c WHERE member = ?1 AND log = ?2")?
        .query_map(params![key.0.0, key.1.0], read)?
        .collect::<rusqlite::Result<_>>()?,
    };
    Ok(
      rows
        .into_iter()
        .filter_map(|(bytes, v)| decode_exact::<Checkpoint>(&bytes).ok().map(|c| (c, v)))
        .collect(),
    )
  }

  fn judge_log(&self, key: LogKey, run: &mut Run, cache: &mut Cache) -> Result<()> {
    if !self.exists(&key)? {
      return Ok(());
    }
    let devices: Vec<KeyBundle> = self
      .roster
      .logs
      .get(&key)
      .map_or(vec![], |l| l.devices.clone());
    // Whole when its basis in the roster changed, or an entry a pin
    // names came (`run.whole`). A log pins bound is otherwise judged
    // from the seq touched, like any other: what is below keeps its
    // place, unless a pinned entry's own place changes, which `place`
    // says.
    let whole = run.whole.contains(&key) || devices.is_empty();
    let mut from = if whole {
      Some(i64::MIN)
    } else {
      run.dirty.get(&key).copied()
    };
    let low = |from: &mut Option<i64>, seq: Option<i64>| {
      if let Some(s) = seq {
        *from = Some(from.map_or(s, |f| f.min(s)));
      }
    };
    if devices.is_empty() {
      // Nothing of the log is a record yet.
    } else if whole {
      self
        .db
        .prepare_cached("UPDATE h SET covered = 0 WHERE member = ?1 AND log = ?2")?
        .execute(params![key.0.0, key.1.0])?;
      for (c, _) in self.checkpoints_of(&key, None)? {
        // Verified again: the devices may not be those it was verified by.
        self
          .db
          .prepare_cached("UPDATE c SET verified = 0 WHERE id = ?1")?
          .execute(params![checkpoint_id(&c)])?;
        if self.seals(&key, &c, false, &devices, cache)? {
          self.cover(&key, c.head)?;
        }
      }
    } else {
      for c in run.seals.get(&key).into_iter().flatten() {
        if self.seals(&key, c, false, &devices, cache)? {
          low(&mut from, self.cover(&key, c.head)?);
        }
      }
      // A new header is covered by a checkpoint held, or by a covered
      // entry that names it: the newest first, so the second is known.
      let mut fresh = run.fresh.get(&key).cloned().unwrap_or_default();
      fresh.sort_by_key(|(seq, _)| std::cmp::Reverse(*seq));
      for (_, hash) in fresh {
        let Some((DEC_OK, _, row)) = self.brief(&hash)? else {
          continue;
        };
        if row.covered {
          continue;
        }
        let mut sealed = false;
        for (c, verified) in self.checkpoints_of(&key, Some(&hash))? {
          sealed |= self.seals(&key, &c, verified, &devices, cache)?;
        }
        let child: Option<i64> = self
          .db
          .prepare_cached(
            "SELECT 1 FROM h INDEXED BY h_prev WHERE prev = ?1 AND member = ?2 AND log = ?3 AND covered = 1 LIMIT 1",
          )?
          .query_row(params![hash.0, key.0.0, key.1.0], |r| r.get(0))
          .optional()?;
        if sealed || child.is_some() {
          low(&mut from, self.cover(&key, hash)?);
        }
      }
    }
    let Some(from) = from else {
      return Ok(());
    };
    if whole {
      run.work.logs_whole += 1;
    } else {
      run.work.logs_from_seq += 1;
    }
    let pin_moved = self.place(&key, from, !devices.is_empty(), run)?;
    // A pinned entry placed, or no longer: the entries below it are
    // within the pin or not by that.
    self.stand(&key, if pin_moved { i64::MIN } else { from }, run)
  }

  /// A page of a log's entries, by seq then hash: from `from` on, or
  /// after the entry `after` (the last of the page before). Always over
  /// the rows held, never over the seqs between them: a seq is its
  /// header's word, and may be anything up to `MAX_SEQ`.
  fn page(
    &self,
    key: &LogKey,
    from: i64,
    after: Option<(i64, RecordHash)>,
    placed: bool,
  ) -> Result<Vec<Row>> {
    let read = |r: &rusqlite::Row| {
      Ok(Row {
        id: r.get(0)?,
        hash: RecordHash(r.get(1)?),
        seq: r.get::<_, i64>(2)? as u64,
        prev: h32(r.get(3)?),
        roster: Hash(r.get(4)?),
        covered: r.get(5)?,
        placed: r.get(6)?,
        st: r.get(7)?,
        own: r.get(8)?,
        forked: r.get(9)?,
      })
    };
    let rows = match after {
      None => self
        .db
        .prepare_cached(
          "SELECT id, hash, seq, prev, roster, covered, placed, st, own, forked FROM h INDEXED BY h_log
           WHERE member = ?1 AND log = ?2 AND seq >= ?3 AND placed >= ?4
           ORDER BY seq, hash LIMIT ?5",
        )?
        .query_map(
          params![key.0.0, key.1.0, from, placed as i64, PAGE as i64],
          read,
        )?
        .collect::<rusqlite::Result<_>>()?,
      Some((seq, hash)) => self
        .db
        .prepare_cached(
          "SELECT id, hash, seq, prev, roster, covered, placed, st, own, forked FROM h INDEXED BY h_log
           WHERE member = ?1 AND log = ?2 AND (seq, hash) > (?3, ?4) AND placed >= ?5
           ORDER BY seq, hash LIMIT ?6",
        )?
        .query_map(
          params![key.0.0, key.1.0, seq, hash.0, placed as i64, PAGE as i64],
          read,
        )?
        .collect::<rusqlite::Result<_>>()?,
    };
    Ok(rows)
  }

  /// The lowest seq held of a log at or above `from`.
  fn lowest(&self, key: &LogKey, from: i64) -> Result<Option<i64>> {
    Ok(
      self
        .db
        .prepare_cached("SELECT min(seq) FROM h WHERE member = ?1 AND log = ?2 AND seq >= ?3")?
        .query_row(params![key.0.0, key.1.0, from], |r| r.get(0))?,
    )
  }

  /// What the row was before this batch, kept at its first change.
  fn touch(&self, run: &mut Run, row: &Row) -> Result<()> {
    if run.touched.contains_key(&row.id) {
      return Ok(());
    }
    let (act, content): (Option<i64>, i64) = self
      .db
      .prepare_cached("SELECT act, content FROM h WHERE id = ?1")?
      .query_row(params![row.id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    run.touched.insert(
      row.id,
      Was {
        st: row.st,
        own: row.own,
        forked: row.forked,
        act,
        content,
      },
    );
    Ok(())
  }

  /// Step 2 of the view for a log, from a seq: which covered entries are
  /// chained to 0.
  fn place(&self, key: &LogKey, from: i64, delegated: bool, run: &mut Run) -> Result<bool> {
    let mut pin_moved = false;
    // The entries one seq below: hash -> (placed, where).
    let mut below: HashMap<RecordHash, (bool, i64)> = HashMap::new();
    let mut level: HashMap<RecordHash, (bool, i64)> = HashMap::new();
    let mut at_seq: Option<u64> = None;
    let mut after = None;
    loop {
      run.work.pages += 1;
      let rows = self.page(key, from, after, false)?;
      let last = rows.len() < PAGE;
      after = rows.last().map(|r| (r.seq as i64, r.hash)).or(after);
      for row in rows {
        if at_seq != Some(row.seq) {
          below = if at_seq.and_then(|s| s.checked_add(1)) == Some(row.seq) {
            std::mem::take(&mut level)
          } else {
            level.clear();
            HashMap::new()
          };
          at_seq = Some(row.seq);
        }
        run.work.entries += 1;
        let (placed, st) = if !delegated {
          (false, W_DELEGATION)
        } else if !row.covered {
          (false, W_UNCOVERED)
        } else {
          match row.prev {
            None => (true, STANDS),
            Some(prev) => {
              // Held in this log one seq below; or looked up.
              let before = match below.get(&prev) {
                Some(x) => Some((true, x.0, x.1)),
                None => match self.brief(&prev)? {
                  None | Some((DEC_VERSION, ..)) => None,
                  Some((DEC_OK, k, p)) => {
                    let linked = k == *key && p.seq.checked_add(1) == Some(row.seq);
                    Some((linked, p.placed, p.st))
                  }
                  Some(_) => Some((false, false, R_MALFORMED)),
                },
              };
              match before {
                None => (false, W_GAP),
                Some((false, _, R_MALFORMED)) => (false, R_BUILDS),
                Some((false, ..)) => (false, R_LINK),
                Some((true, true, _)) => (true, STANDS),
                Some((true, false, R_LINK | R_BUILDS)) => (false, R_BUILDS),
                Some((true, false, _)) => (false, W_GAP),
              }
            }
          }
        };
        level.insert(row.hash, (placed, st));
        if placed != row.placed && self.tips.contains_key(&row.hash) {
          // A pin's entry moved: this log's acts are within it or not.
          run.act_logs.insert(*key);
          pin_moved = true;
        }
        if placed {
          if !row.placed {
            self
              .db
              .prepare_cached("UPDATE h SET placed = 1 WHERE id = ?1")?
              .execute(params![row.id])?;
          }
        } else if row.placed || row.st != st {
          self.touch(run, &row)?;
          if row.st == STANDS {
            run.changed.insert(row.id);
          }
          self
            .db
            .prepare_cached(
              "UPDATE h SET placed = 0, st = ?2, own = 0, forked = 0, act = NULL, content = 0
               WHERE id = ?1",
            )?
            .execute(params![row.id, st])?;
        }
      }
      if last {
        break;
      }
    }
    Ok(pin_moved)
  }

  /// Whether `entry`, placed in `key` at `seq`, is the pinned `tip` or an
  /// ancestor of it.
  fn within(
    &self,
    key: &LogKey,
    entry: &RecordHash,
    seq: u64,
    tip: &RecordHash,
    tip_seq: u64,
    memo: &mut HashMap<RecordHash, HashSet<RecordHash>>,
  ) -> Result<bool> {
    if seq > tip_seq {
      return Ok(false);
    }
    if entry == tip {
      return Ok(true);
    }
    // One placed entry at that seq: the tip's ancestor there is it.
    let n: i64 = self
      .db
      .prepare_cached(
        "SELECT count(*) FROM h WHERE member = ?1 AND log = ?2 AND seq = ?3 AND placed = 1",
      )?
      .query_row(params![key.0.0, key.1.0, seq as i64], |r| r.get(0))?;
    if n == 1 {
      return Ok(true);
    }
    // A fork below the pin: the chain is walked.
    if !memo.contains_key(tip) {
      let mut set = HashSet::new();
      let mut at = Some(*tip);
      while let Some(h) = at {
        set.insert(h);
        at = match self.brief(&h)? {
          Some((DEC_OK, _, row)) => row.prev,
          _ => None,
        };
      }
      memo.insert(*tip, set);
    }
    Ok(memo[tip].contains(entry))
  }

  /// `Placed::fit` of the view.
  fn fit(
    &self,
    key: &LogKey,
    entry: &RecordHash,
    seq: u64,
    pins: &Pins,
    memo: &mut HashMap<RecordHash, HashSet<RecordHash>>,
  ) -> Result<Fit> {
    let mut fit = Fit::Out;
    let mut named = false;
    for (l, tip) in pins {
      if *l != key.1 {
        continue;
      }
      let one = match self.brief(tip)? {
        Some((DEC_OK, k, t)) if k == *key && t.placed => {
          if self.within(key, entry, seq, tip, t.seq, memo)? {
            Fit::In
          } else {
            Fit::Out
          }
        }
        // A pin on another log's entry keeps nothing of this one.
        Some((DEC_OK, k, _)) if k != *key => Fit::Out,
        _ => Fit::Unplaced,
      };
      fit = if named { fit.and(one) } else { one };
      named = true;
    }
    Ok(fit)
  }

  fn fit_all<'p>(
    &self,
    key: &LogKey,
    entry: &RecordHash,
    seq: u64,
    sets: impl IntoIterator<Item = &'p Pins>,
    memo: &mut HashMap<RecordHash, HashSet<RecordHash>>,
  ) -> Result<Fit> {
    let mut fit = Fit::In;
    for pins in sets {
      fit = fit.and(self.fit(key, entry, seq, pins, memo)?);
    }
    Ok(fit)
  }

  /// Steps 3 to 6 of the view for a log's placed entries, from a seq.
  fn stand(&self, key: &LogKey, from: i64, run: &mut Run) -> Result<()> {
    let Some(low) = self.lowest(key, from)? else {
      return Ok(());
    };
    let roster = &self.roster;
    let member = roster.members.get(&key.0);
    let own: Vec<Pins> = member
      .map(|m| m.disowns.clone())
      .into_iter()
      .flatten()
      .chain(
        roster
          .logs
          .get(key)
          .into_iter()
          .flat_map(|l| l.disowns.clone()),
      )
      .collect();
    let kept: Option<i64> = self
      .db
      .prepare_cached("SELECT forks_at FROM l WHERE member = ?1 AND log = ?2")?
      .query_row(params![key.0.0, key.1.0], |r| r.get(0))?;
    // A fork below what is judged stays where it is.
    let mut forks_at = kept.filter(|f| *f < low);
    let mut memo = HashMap::new();
    // What is known of the roster heads this log names.
    let mut heads: HashMap<Hash, (bool, bool)> = HashMap::new();
    // The entries one seq below: hash -> (stands or waits, roster).
    let mut below: HashMap<RecordHash, (Option<bool>, Hash)> = HashMap::new();
    // A page may end inside a seq (a fork of many branches): its last
    // seq is held over, and judged with the rest of it.
    let mut carry: Vec<Row> = Vec::new();
    let mut after = None;
    loop {
      run.work.pages += 1;
      let page = self.page(key, from, after, true)?;
      let last = page.len() < PAGE;
      after = page.last().map(|r| (r.seq as i64, r.hash)).or(after);
      let mut rows = std::mem::take(&mut carry);
      rows.extend(page);
      if !last && let Some(s) = rows.last().map(|r| r.seq) {
        let whole = rows.iter().rposition(|r| r.seq != s).map_or(0, |i| i + 1);
        carry = rows.split_off(whole);
      }
      let mut i = 0;
      while i < rows.len() {
        let seq = rows[i].seq;
        let n = rows[i..].iter().take_while(|r| r.seq == seq).count();
        let mut level: HashMap<RecordHash, (Option<bool>, Hash)> = HashMap::new();
        let mut verdicts: Vec<(i64, i64)> = Vec::with_capacity(n);
        for row in &rows[i..i + n] {
          let verdict = self.verdict(
            key, row, member, roster, &own, &below, &mut heads, &mut memo,
          )?;
          let state = match verdict.0 {
            STANDS => Some(true),
            W_ROSTER | W_AFTER | W_NOT_ADMITTED => Some(false),
            _ => None,
          };
          level.insert(row.hash, (state, row.roster));
          verdicts.push(verdict);
        }
        let standing = verdicts.iter().filter(|v| v.0 == STANDS).count();
        if forks_at.is_none() && standing > 1 {
          forks_at = Some(seq as i64);
        }
        let forked = forks_at.is_some_and(|f| seq as i64 >= f);
        for (row, (st, own)) in rows[i..i + n].iter().zip(verdicts) {
          let forked = forked && st == STANDS;
          if (row.st, row.own, row.forked) == (st, own, forked) {
            continue;
          }
          self.touch(run, row)?;
          if row.st != st || row.own != own {
            run.changed.insert(row.id);
          }
          if st == STANDS {
            self
              .db
              .prepare_cached("UPDATE h SET st = 0, own = ?2, forked = ?3 WHERE id = ?1")?
              .execute(params![row.id, own, forked])?;
          } else {
            self
              .db
              .prepare_cached(
                "UPDATE h SET st = ?2, own = 0, forked = 0, act = NULL, content = 0 WHERE id = ?1",
              )?
              .execute(params![row.id, st])?;
          }
        }
        below = level;
        i += n;
      }
      if last {
        break;
      }
    }
    if forks_at != kept {
      self
        .db
        .prepare_cached("UPDATE l SET forks_at = ?3 WHERE member = ?1 AND log = ?2")?
        .execute(params![key.0.0, key.1.0, forks_at])?;
    }
    Ok(())
  }

  /// Where a placed entry is, and how it is owned.
  #[allow(clippy::too_many_arguments)]
  fn verdict(
    &self,
    key: &LogKey,
    row: &Row,
    member: Option<&crate::trust::Member>,
    roster: &SpaceRoster,
    own: &[Pins],
    below: &HashMap<RecordHash, (Option<bool>, Hash)>,
    heads: &mut HashMap<Hash, (bool, bool)>,
    memo: &mut HashMap<RecordHash, HashSet<RecordHash>>,
  ) -> Result<(i64, i64)> {
    let Some(member) = member else {
      return Ok((W_NOT_ADMITTED, OWNED));
    };
    match self.fit_all(key, &row.hash, row.seq, &member.cuts, memo)? {
      Fit::Out => return Ok((R_OUTSIDE, OWNED)),
      Fit::Unplaced => return Ok((W_PIN, OWNED)),
      Fit::In => {}
    }
    // The entry before: whether it stands or waits, and its roster head.
    let before = match row.prev {
      None => None,
      Some(prev) => Some(match below.get(&prev) {
        Some(x) => *x,
        None => match self.brief(&prev)? {
          Some((DEC_OK, _, p)) => {
            let state = match (p.placed, p.st) {
              (true, STANDS) => Some(true),
              (true, W_ROSTER | W_AFTER | W_NOT_ADMITTED) => Some(false),
              _ => None,
            };
            (state, p.roster)
          }
          _ => (None, Hash([0; 32])),
        },
      }),
    };
    let (knows, admitted) = *heads.entry(row.roster).or_insert_with(|| {
      (
        roster.knows(&row.roster),
        roster.member_at(&key.0, &row.roster),
      )
    });
    let st = match before {
      Some((None, _)) => R_BUILDS,
      Some((Some(false), _)) => W_AFTER,
      _ if !knows => W_ROSTER,
      Some((_, p)) if p != row.roster && roster.descends(&row.roster, &p) != Some(true) => {
        R_BACKWARDS
      }
      _ if !admitted => W_NOT_ADMITTED,
      _ => STANDS,
    };
    if st != STANDS {
      return Ok((st, OWNED));
    }
    // The member's own pins never hide: past one the entry is disowned;
    // where one is not held, it stands and its log's acts wait.
    let how = match self.fit_all(key, &row.hash, row.seq, own, memo)? {
      Fit::In => OWNED,
      Fit::Unplaced => PAUSED,
      Fit::Out => DISOWNED,
    };
    Ok((STANDS, how))
  }

  // ---- acts ---------------------------------------------------------------

  fn ids(&self, sql: &str, param: &dyn rusqlite::ToSql) -> Result<Vec<i64>> {
    let mut q = self.db.prepare_cached(sql)?;
    let rows = q.query_map(params![param], |r| r.get(0))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
  }

  /// A row as the acts read it.
  fn act_row(&self, id: i64) -> Result<Option<Act>> {
    Ok(
      self
        .db
        .prepare_cached(
          "SELECT hash, member, log, seq, roster, kind, target, newer, st, own, forked, act, content
           FROM h WHERE id = ?1 AND dec = 0",
        )?
        .query_row(params![id], |r| {
          Ok(Act {
            key: (MemberId(r.get(1)?), LogId(r.get(2)?)),
            kind: r.get::<_, i64>(5)? as u16,
            target: h32(r.get(6)?),
            newer: r.get(7)?,
            act: r.get(11)?,
            content: r.get(12)?,
            row: Row {
              id,
              hash: RecordHash(r.get(0)?),
              seq: r.get::<_, i64>(3)? as u64,
              prev: None,
              roster: Hash(r.get(4)?),
              covered: true,
              placed: true,
              st: r.get(8)?,
              own: r.get(9)?,
              forked: r.get(10)?,
            },
          })
        })
        .optional()?,
    )
  }

  /// The row of a header held, by its hash.
  fn id_of(&self, hash: &RecordHash) -> Result<Option<i64>> {
    Ok(
      self
        .db
        .prepare_cached("SELECT id FROM h WHERE hash = ?1 AND dec = 0")?
        .query_row(params![hash.0], |r| r.get(0))
        .optional()?,
    )
  }

  /// Whose word counts, for what a batch could have changed of it.
  ///
  /// An act is judged again when it is what changed (it came, fell, or is
  /// owned otherwise), when what it names changed its standing, or when
  /// the fact that decides it did: for an erasure by someone who is not
  /// an admin, a withdrawal of its target that counts; for a restore, the
  /// withdrawal it names. Not because another act names the same record:
  /// a record a thousand acts name costs each new one itself.
  fn judge_acts(&self, run: &mut Run) -> Result<()> {
    // Acts to judge; contributions whose content is to be made again.
    let mut judge: BTreeSet<i64> = BTreeSet::new();
    let mut contents: BTreeSet<i64> = BTreeSet::new();
    // Withdrawals whose word changed (came, fell, counts or no longer).
    let mut turned: Vec<(RecordHash, Option<RecordHash>)> = Vec::new();
    let naming = "SELECT id FROM h INDEXED BY h_target WHERE target = ?1 AND st = 0";
    // What an act that changed makes of what it names.
    let touches = |e: &Engine, a: &Act, contents: &mut BTreeSet<i64>| -> Result<()> {
      let Some(t) = a.target else {
        return Ok(());
      };
      let Some(tid) = e.id_of(&t)? else {
        return Ok(());
      };
      contents.insert(tid);
      if a.kind == kind::RESTORE
        && let Some(w) = e.act_row(tid)?
        && let Some(of) = w.target
        && let Some(id) = e.id_of(&of)?
      {
        contents.insert(id);
      }
      Ok(())
    };
    for id in run.changed.clone() {
      let Some(a) = self.act_row(id)? else {
        continue;
      };
      let class = KindClass::of(a.kind);
      if class == KindClass::Contribution {
        contents.insert(id);
      }
      if class.acts() {
        judge.insert(id);
        touches(self, &a, &mut contents)?;
        if a.kind == kind::WITHDRAW {
          turned.push((a.row.hash, a.target));
        }
      }
      // What names it: judged by whether it stands, and whose it is.
      for found in self.ids(naming, &a.row.hash.0)? {
        judge.insert(found);
      }
    }
    if run.all_space_acts {
      run.work.all_space_acts += 1;
      let mut q = self
        .db
        .prepare_cached("SELECT id FROM h WHERE kind >= 96 AND kind <= 127 AND st = 0")?;
      for id in q.query_map([], |r| r.get(0))? {
        judge.insert(id?);
      }
    } else {
      for key in &run.act_logs {
        let mut q = self.db.prepare_cached(
          "SELECT id FROM h WHERE member = ?1 AND log = ?2 AND kind >= 96 AND kind <= 127 AND st = 0",
        )?;
        for id in q.query_map(params![key.0.0, key.1.0], |r| r.get(0))? {
          judge.insert(id?);
        }
      }
    }
    if judge.is_empty() && contents.is_empty() {
      return Ok(());
    }
    let mut memo = HashMap::new();
    let mut judged = 0u64;
    // The author's acts and the space's plain ones first; then erasures
    // and restores, which read them.
    for later in [false, true] {
      if later {
        // What a withdrawal that turned decides: the erasures of its
        // target, the restores of it.
        for (w, t) in std::mem::take(&mut turned) {
          for found in self.ids(
            "SELECT id FROM h INDEXED BY h_target WHERE target = ?1 AND kind = 99 AND st = 0",
            &w.0,
          )? {
            judge.insert(found);
          }
          let Some(t) = t else {
            continue;
          };
          for found in self.ids(
            "SELECT id FROM h INDEXED BY h_target WHERE target = ?1 AND kind = 98 AND st = 0",
            &t.0,
          )? {
            judge.insert(found);
          }
          contents.extend(self.id_of(&t)?);
        }
      }
      for id in judge.clone() {
        let Some(a) = self.act_row(id)? else {
          continue;
        };
        let class = KindClass::of(a.kind);
        if a.row.st != STANDS || !class.acts() {
          continue;
        }
        let waits = matches!(a.kind, kind::ERASE | kind::RESTORE)
          && a.row.own != DISOWNED
          && !a.newer
          && a.row.own != PAUSED;
        if waits != later {
          continue;
        }
        judged += 1;
        let mark = self.mark(a.kind, a.target, a.newer, &a.key, &a.row, &mut memo)?;
        let code = Some(act_code(mark));
        if a.act != code {
          self.touch(run, &a.row)?;
          self
            .db
            .prepare_cached("UPDATE h SET act = ?2 WHERE id = ?1")?
            .execute(params![a.row.id, code])?;
          touches(self, &a, &mut contents)?;
          if a.kind == kind::WITHDRAW && (a.act == Some(COUNTS)) != (code == Some(COUNTS)) {
            turned.push((a.row.hash, a.target));
          }
        }
      }
    }
    run.work.acts += judged + contents.len() as u64;
    // What is hidden and what is erased. An erasure wins over a restore.
    for id in contents {
      let Some(a) = self.act_row(id)? else {
        continue;
      };
      if a.row.st != STANDS || KindClass::of(a.kind) != KindClass::Contribution {
        continue;
      }
      let erased: Option<i64> = self
        .db
        .prepare_cached(
          "SELECT 1 FROM h INDEXED BY h_target WHERE target = ?1 AND kind = 98 AND st = 0 AND act = 0 LIMIT 1",
        )?
        .query_row(params![a.row.hash.0], |r| r.get(0))
        .optional()?;
      let content = if erased.is_some() {
        ERASED
      } else {
        let hidden: Option<i64> = self
          .db
          .prepare_cached(
            "SELECT 1 FROM h w INDEXED BY h_target WHERE w.target = ?1 AND w.kind = 64 AND w.st = 0 AND w.act = 0
               AND NOT EXISTS (SELECT 1 FROM h r INDEXED BY h_target WHERE r.target = w.hash AND r.kind = 99
                               AND r.st = 0 AND r.act = 0)
             LIMIT 1",
          )?
          .query_row(params![a.row.hash.0], |r| r.get(0))
          .optional()?;
        if hidden.is_some() { WITHDRAWN } else { SHOWN }
      };
      if content != a.content {
        self.touch(run, &a.row)?;
        self
          .db
          .prepare_cached("UPDATE h SET content = ?2 WHERE id = ?1")?
          .execute(params![a.row.id, content])?;
      }
    }
    Ok(())
  }

  /// A standing record by its hash, for an act that names it: its
  /// member, kind, and whether (an act) it counts.
  fn named(&self, hash: &RecordHash) -> Result<Option<(MemberId, u16, Option<i64>)>> {
    Ok(
      self
        .db
        .prepare_cached("SELECT member, kind, act FROM h WHERE hash = ?1 AND st = 0 AND dec = 0")?
        .query_row(params![hash.0], |r| {
          Ok((MemberId(r.get(0)?), r.get::<_, i64>(1)? as u16, r.get(2)?))
        })
        .optional()?,
    )
  }

  /// `view`'s judgement of one standing act.
  fn mark(
    &self,
    k: u16,
    target: Option<RecordHash>,
    newer: bool,
    key: &LogKey,
    row: &Row,
    memo: &mut HashMap<RecordHash, HashSet<RecordHash>>,
  ) -> Result<ActMark> {
    if row.own == DISOWNED {
      return Ok(ActMark::Disowned);
    }
    if newer {
      return Ok(ActMark::Unknown);
    }
    if row.own == PAUSED {
      return Ok(ActMark::Unplaced);
    }
    let roster = &self.roster;
    let named = match target {
      Some(t) => self.named(&t)?.map(|n| (t, n)),
      None => None,
    };
    if k == kind::WITHDRAW {
      // The author's, checked against `member`, never `log`.
      return Ok(match named {
        Some((_, (_, tk, _))) if KindClass::of(tk) != KindClass::Contribution => ActMark::NoTarget,
        Some((_, (author, ..))) if author != key.0 => ActMark::NotAuthor,
        Some(_) => ActMark::Counts,
        None => ActMark::NoTarget,
      });
    }
    let power = roster.power_at(&key.0, &row.roster);
    let admin = match &power.admin {
      Some(sets) => self.fit_all(key, &row.hash, row.seq, sets, memo)?,
      None => Fit::Out,
    };
    if !matches!(k, kind::ERASE | kind::RESTORE) {
      // `project`, `designate`: whom the roster lets, at the roster the
      // entry names, within the pins of every demotion since.
      let mut best = admin;
      for sets in &power.can_act {
        best = best.or(self.fit_all(key, &row.hash, row.seq, sets, memo)?);
      }
      return Ok(match best {
        Fit::In => ActMark::Counts,
        Fit::Unplaced => ActMark::Unplaced,
        Fit::Out => ActMark::NoPower,
      });
    }
    let erase = k == kind::ERASE;
    let Some((t, (author, tk, tact))) = named else {
      return Ok(ActMark::NoTarget);
    };
    if erase && KindClass::of(tk) != KindClass::Contribution {
      return Ok(ActMark::NoTarget);
    }
    if !erase && !(tk == kind::WITHDRAW && tact == Some(COUNTS)) {
      return Ok(ActMark::NoTarget);
    }
    let sole = |head: &Hash| {
      roster
        .admins_at(head)
        .is_some_and(|a| a.len() == 1 && a.contains(&author))
    };
    let person = roster
      .members
      .get(&key.0)
      .is_some_and(|m| m.kind.is_person());
    Ok(if !person {
      ActMark::NoPower
    } else if key.0 != author {
      let accepts = sole(&row.roster)
        && if erase {
          let asked: Option<i64> = self
            .db
            .prepare_cached(
              "SELECT 1 FROM h INDEXED BY h_target WHERE target = ?1 AND kind = 64 AND st = 0 AND act = 0 LIMIT 1",
            )?
            .query_row(params![t.0], |r| r.get(0))
            .optional()?;
          asked.is_some()
        } else {
          roster.heads.iter().all(sole)
        };
      match admin {
        Fit::In => ActMark::Counts,
        _ if accepts => ActMark::Counts,
        Fit::Unplaced => ActMark::Unplaced,
        Fit::Out => ActMark::NoPower,
      }
    } else if Some(author) == roster.founder {
      let solo = match &roster.solo {
        Some(sets) => self.fit_all(key, &row.hash, row.seq, sets, memo)?,
        None => Fit::In,
      };
      match admin.and(solo) {
        Fit::In => ActMark::Counts,
        Fit::Unplaced => ActMark::Unplaced,
        Fit::Out => ActMark::NoPower,
      }
    } else {
      ActMark::NoPower
    })
  }

  /// What each touched row became, said.
  fn classify(&self, run: &Run, changes: &mut Changes) -> Result<()> {
    let mut ids: Vec<&i64> = run.touched.keys().collect();
    ids.sort();
    for id in ids {
      let was = run.touched[id];
      let (hash, k, now): (RecordHash, i64, Was) = self
        .db
        .prepare_cached("SELECT hash, kind, st, own, forked, act, content FROM h WHERE id = ?1")?
        .query_row(params![id], |r| {
          Ok((
            RecordHash(r.get(0)?),
            r.get(1)?,
            Was {
              st: r.get(2)?,
              own: r.get(3)?,
              forked: r.get(4)?,
              act: r.get(5)?,
              content: r.get(6)?,
            },
          ))
        })?;
      if was == now {
        continue;
      }
      let stood = was.st == STANDS;
      let stands = now.st == STANDS;
      let contribution = KindClass::of(k as u16) == KindClass::Contribution;
      if !stands {
        if stood {
          changes.fell.push(hash);
        }
      } else if !contribution {
        if stood {
          changes.marked.push(hash);
        } else if KindClass::of(k as u16).acts() {
          changes.acts.push(hash);
        } else {
          changes.carried.push(hash);
        }
      } else if now.content == ERASED && !(stood && was.content == ERASED) {
        changes.erased.push(hash);
      } else if now.content == WITHDRAWN && !(stood && was.content == WITHDRAWN) {
        changes.hidden.push(hash);
      } else if now.content == SHOWN && !(stood && was.content == SHOWN) {
        changes.appeared.push(hash);
      } else {
        changes.marked.push(hash);
      }
    }
    Ok(())
  }

  // ---- for the store -----------------------------------------------------

  /// A header held, as it came, with whether it decoded as one of this
  /// space (then its `prev`).
  pub(crate) fn header(&self, hash: &RecordHash) -> Result<Option<Held>> {
    Ok(
      self
        .db
        .prepare_cached("SELECT bytes, dec, prev FROM h WHERE hash = ?1")?
        .query_row(params![hash.0], |r| {
          Ok((r.get(0)?, r.get::<_, i64>(1)? == DEC_OK, h32(r.get(2)?)))
        })
        .optional()?,
    )
  }

  /// A header held that decoded as one of this space: its log, its seq
  /// and its `prev`.
  pub(crate) fn place_of(
    &self,
    hash: &RecordHash,
  ) -> Result<Option<(LogKey, u64, Option<RecordHash>)>> {
    Ok(
      self
        .db
        .prepare_cached("SELECT member, log, seq, prev FROM h WHERE hash = ?1 AND dec = 0")?
        .query_row(params![hash.0], |r| {
          Ok((
            (MemberId(r.get(0)?), LogId(r.get(1)?)),
            r.get::<_, i64>(2)? as u64,
            h32(r.get(3)?),
          ))
        })
        .optional()?,
    )
  }

  pub(crate) fn holds(&self, hash: &RecordHash) -> Result<bool> {
    Ok(
      self
        .db
        .prepare_cached("SELECT 1 FROM h WHERE hash = ?1")?
        .query_row(params![hash.0], |r| r.get::<_, i64>(0))
        .optional()?
        .is_some(),
    )
  }

  /// Whether a header held is cut off by a removal's pins.
  pub(crate) fn cut(&self, hash: &RecordHash) -> Result<bool> {
    let st: Option<i64> = self
      .db
      .prepare_cached("SELECT st FROM h WHERE hash = ?1")?
      .query_row(params![hash.0], |r| r.get(0))
      .optional()?;
    Ok(st == Some(R_OUTSIDE))
  }

  /// The checkpoints held, by log.
  pub(crate) fn checkpoints(&self) -> Result<Vec<Checkpoint>> {
    let mut q = self
      .db
      .prepare_cached("SELECT bytes FROM c ORDER BY member, log, id")?;
    let rows = q.query_map([], |r| r.get::<_, Vec<u8>>(0))?;
    let mut out = Vec::new();
    for bytes in rows {
      out.extend(decode_exact::<Checkpoint>(&bytes?).ok());
    }
    Ok(out)
  }

  /// Forgets a log whole: its headers and checkpoints. Only one of which
  /// nothing stands.
  pub(crate) fn forget_log(&mut self, key: &LogKey) -> Result<()> {
    for sql in [
      "DELETE FROM h WHERE member = ?1 AND log = ?2",
      "DELETE FROM c WHERE member = ?1 AND log = ?2",
      "DELETE FROM l WHERE member = ?1 AND log = ?2",
    ] {
      self
        .db
        .prepare_cached(sql)?
        .execute(params![key.0.0, key.1.0])?;
    }
    Ok(())
  }

  // ---- reading ------------------------------------------------------------

  /// The acts by which a contribution is hidden (withdrawals that count,
  /// not restored) or erased.
  fn by(&self, hash: &RecordHash, erased: bool) -> Result<BTreeSet<RecordHash>> {
    let sql = if erased {
      "SELECT hash FROM h INDEXED BY h_target WHERE target = ?1 AND kind = 98 AND st = 0 AND act = 0"
    } else {
      "SELECT w.hash FROM h w INDEXED BY h_target WHERE w.target = ?1 AND w.kind = 64 AND w.st = 0 AND w.act = 0
         AND NOT EXISTS (SELECT 1 FROM h r INDEXED BY h_target WHERE r.target = w.hash AND r.kind = 99
                         AND r.st = 0 AND r.act = 0)"
    };
    let mut q = self.db.prepare_cached(sql)?;
    let rows = q.query_map(params![hash.0], |r| Ok(RecordHash(r.get(0)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
  }

  fn marks_of(
    &self,
    hash: &RecordHash,
    (own, forked, newer, act, content): (i64, bool, bool, Option<i64>, i64),
  ) -> Result<Marks> {
    Ok(Marks {
      forked,
      disowned: own == DISOWNED,
      newer,
      content: match content {
        WITHDRAWN => Content::Withdrawn {
          by: self.by(hash, false)?,
        },
        ERASED => Content::Erased {
          by: self.by(hash, true)?,
        },
        _ => Content::Shown,
      },
      act: act.map(act_of),
    })
  }

  /// A standing record: its header and its marks.
  pub fn record(&self, hash: &RecordHash) -> Result<Option<(Header, Marks)>> {
    let row = self
      .db
      .prepare_cached(
        "SELECT bytes, own, forked, newer, act, content FROM h WHERE hash = ?1 AND st = 0 AND dec = 0",
      )?
      .query_row(params![hash.0], |r| {
        Ok((
          r.get::<_, Vec<u8>>(0)?,
          (r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?),
        ))
      })
      .optional()?;
    let Some((bytes, m)) = row else {
      return Ok(None);
    };
    let Ok(header) = Header::decode(&bytes) else {
      return Ok(None);
    };
    Ok(Some((header, self.marks_of(hash, m)?)))
  }

  /// A header held that is no record: why it waits, or why it is refused.
  pub fn held_back(
    &self,
    hash: &RecordHash,
  ) -> Result<Option<std::result::Result<Waiting, Refused>>> {
    let row: Option<(Vec<u8>, i64, i64)> = self
      .db
      .prepare_cached("SELECT bytes, dec, st FROM h WHERE hash = ?1 AND st != 0")?
      .query_row(params![hash.0], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
      .optional()?;
    Ok(row.map(|(bytes, dec, st)| back(&bytes, dec, st)))
  }

  /// How many records stand, wait and are refused: one pass over an
  /// index of where each entry is, not over the headers.
  pub fn counts(&self) -> Result<(u64, u64, u64)> {
    let mut q = self
      .db
      .prepare_cached("SELECT st, count(*) FROM h INDEXED BY h_st GROUP BY st")?;
    let rows = q.query_map([], |r| {
      Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)? as u64))
    })?;
    let mut out = (0, 0, 0);
    for row in rows {
      let (st, n) = row?;
      match st {
        STANDS => out.0 += n,
        10..20 => out.1 += n,
        _ => out.2 += n,
      }
    }
    Ok(out)
  }

  /// The whole view, in memory: what `view::view` gives of all that was
  /// applied. For checking and for small spaces: it holds every header.
  pub fn view(&self) -> Result<View> {
    let mut view = View {
      roster: self.roster.clone(),
      records: BTreeMap::new(),
      marks: BTreeMap::new(),
      waiting: BTreeMap::new(),
      refused: BTreeMap::new(),
    };
    let mut q = self
      .db
      .prepare("SELECT hash, bytes, dec, st, own, forked, newer, act, content FROM h")?;
    let mut rows = q.query([])?;
    while let Some(r) = rows.next()? {
      let hash = RecordHash(r.get(0)?);
      let bytes: Vec<u8> = r.get(1)?;
      let (dec, st): (i64, i64) = (r.get(2)?, r.get(3)?);
      if st != STANDS || dec != DEC_OK {
        match back(&bytes, dec, st) {
          Ok(w) => view.waiting.insert(hash, w).map(drop),
          Err(why) => view.refused.insert(hash, why).map(drop),
        };
        continue;
      }
      let m = (r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?);
      if let Ok(header) = Header::decode(&bytes) {
        view.marks.insert(hash, self.marks_of(&hash, m)?);
        view.records.insert(hash, header);
      }
    }
    Ok(view)
  }
}

fn back(bytes: &[u8], dec: i64, st: i64) -> std::result::Result<Waiting, Refused> {
  if let Some(w) = waiting_of(st) {
    return Ok(w);
  }
  Err(match (dec, st) {
    (DEC_MALFORMED, _) => match Header::decode(bytes) {
      Err(e) => Refused::Malformed(e),
      Ok(_) => Refused::AnotherSpace,
    },
    (DEC_ANOTHER, _) => Refused::AnotherSpace,
    (_, R_LINK) => Refused::Link,
    (_, R_BACKWARDS) => Refused::RosterBackwards,
    (_, R_OUTSIDE) => Refused::OutsidePins,
    _ => Refused::BuildsOnRefused,
  })
}

pub(crate) fn checkpoint_id(c: &Checkpoint) -> [u8; 32] {
  *blake3::hash(&postcard::to_stdvec(c).expect("a checkpoint serializes")).as_bytes()
}
