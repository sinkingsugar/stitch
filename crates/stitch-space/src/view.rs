//! `view` (docs/spaces/store-authority-airlock.md §2): what a space is, as
//! a pure function of the trust statements, the headers and the
//! checkpoints held. No payload is read: what an act names is in its
//! header. No clock, no I/O, and nothing of the
//! order they arrived in: every input is read as a set.
//!
//! For a log `(member, log)`, in this order (store §2.2):
//!
//! 1. **The delegation.** Without a valid delegation binding the log to
//!    a device bundle, nothing of it is a record yet. Two that bind it to
//!    different devices both hold.
//! 2. **The chain.** Only headers a checkpoint signed by such a bundle
//!    covers are read at all (a store need keep no other). `prev` and
//!    `seq` exact, back to 0.
//! 3. **Removals** of the member: an entry stays only if every pin set of
//!    the roster's `cuts` names its log and it is the pinned tip or an
//!    ancestor of it. This is judged before the roster an entry names, so
//!    an entry past the pins is out whatever it names.
//! 4. **The roster it names** is a valid authority entry, the one before
//!    or a descendant of it, and the member had been admitted at it.
//! 5. **The member's own word** (a revocation, a departure, a key
//!    rotation's pins, a disputed key): past its pins a contribution
//!    stands marked disowned, and an act counts for nothing. It never
//!    hides: where such a pin is not held, contributions stand and the
//!    log's acts do not count until it is. An entry is owned through a
//!    device: one the current key delegates, or one a key since replaced
//!    did, within the pins of the rotation that replaced it. With a
//!    disputed key, past the pins of what ended it, a withdrawal still
//!    counts: doubt falls on the side of hidden.
//! 6. **Forks:** every branch stands, marked from where they part.
//!
//! Then whose word counts (store §2.3, envelope §7 rule 7): withdrawals,
//! erasures and restores, and the power behind the space's other acts.
//!
//! Where the documents left a choice, the reading here is the one that
//! lets less count; each is listed in the crate's `READINGS.md`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use stitch_sig::Cache;

use crate::envelope::{Checkpoint, Header, HeaderError, KindClass, kind, record_hash};
use crate::ids::{LogId, MemberId, RecordHash, SpaceId};
use crate::statement::{Pins, Signed};
use crate::trust::{Hold, Limits, Overflow, SpaceRoster, evaluate_with};

/// What a reader is shown of a contribution.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Content {
  /// Nothing hides it. (Whether its bytes are here is the store's to say.)
  #[default]
  Shown,
  /// Hidden by its author, by these withdrawals; the bytes stay.
  Withdrawn { by: BTreeSet<RecordHash> },
  /// Erased by the space, by these erasures: the payload, its salt and
  /// the blobs only it names are to be dropped.
  Erased { by: BTreeSet<RecordHash> },
}

/// What became of an act (kinds 64–127).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ActMark {
  /// Its word counts.
  Counts,
  /// Past its author's pins (a revoked device, a departure): it speaks
  /// and does not act.
  Disowned,
  /// Its author had no power for it at the roster it names, or it is past
  /// the pins of a demotion, or of the first admission for a founder's
  /// own erasure.
  NoPower,
  /// A withdrawal of someone else's record.
  NotAuthor,
  /// What it names does not stand (yet), or is not what such an act names.
  NoTarget,
  /// A pin it must be within is not held yet (a demotion's, the first
  /// admission's, or one of its author's own on its log): it does not
  /// count until that header is.
  Unplaced,
  /// A kind this build does not know, or another epoch: no effect.
  Unknown,
}

/// What is to be shown beside a standing record.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Marks {
  /// Its log forks at or before it.
  pub forked: bool,
  /// Past its author's own pins: a device revoked, a key replaced, a
  /// departure, a disputed key. It speaks and does not act.
  pub disowned: bool,
  /// Disowned because its author's key is disputed, and for that alone:
  /// a withdrawal here still counts.
  pub disputed: bool,
  /// Written by a newer version: an unknown kind or another epoch.
  pub newer: bool,
  pub content: Content,
  /// For an act.
  pub act: Option<ActMark>,
}

/// Why a header is held back, hidden: something not held yet may place it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Waiting {
  /// A version of the header this build does not know: kept, with what
  /// follows it, for the build that does.
  Version,
  /// No valid delegation binds its log to a device bundle.
  Delegation,
  /// No valid checkpoint covers it: not a record.
  Uncovered,
  /// An entry before it is not held.
  Gap,
  /// A removal's pin of its log names a header not held.
  Pin,
  /// The roster head it names is not a valid authority entry held.
  Roster,
  /// Its member had not been admitted at the roster it names.
  NotAdmitted,
  /// An entry before it waits.
  After,
}

/// Why a header is no record.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Refused {
  Malformed(HeaderError),
  AnotherSpace,
  /// Its `prev` is not the entry before it in its log.
  Link,
  /// Its roster head is not its predecessor's or a descendant of it.
  RosterBackwards,
  /// It builds on a refused entry.
  BuildsOnRefused,
  /// Its member was removed and it is not within the pins: kept aside as
  /// evidence, out of the view.
  OutsidePins,
}

/// A space, as the bytes held make it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct View {
  pub roster: SpaceRoster,
  /// The standing records.
  pub records: BTreeMap<RecordHash, Header>,
  /// One per standing record.
  pub marks: BTreeMap<RecordHash, Marks>,
  pub waiting: BTreeMap<RecordHash, Waiting>,
  pub refused: BTreeMap<RecordHash, Refused>,
}

impl View {
  /// The contributions a reader sees: standing, not withdrawn, not erased.
  pub fn visible(&self) -> impl Iterator<Item = (&RecordHash, &Header)> {
    self.records.iter().filter(|(h, r)| {
      r.class() == KindClass::Contribution && self.marks[h].content == Content::Shown
    })
  }
}

/// How a standing entry is its author's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Own {
  Owned,
  /// A pin of its author's own word on its log is not held: it stands,
  /// and no act of it counts yet.
  Paused,
  /// A pin of a statement that disputes its author's key is not held:
  /// only a withdrawal counts yet.
  DisputePaused,
  /// Past the pins of a disputed key: disowned, a withdrawal still counts.
  Disputed,
  /// Past its author's pins: it speaks and does not act.
  Disowned,
}

/// Whether an entry is within a pin set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fit {
  In,
  /// A pin naming its log is not placed yet.
  Unplaced,
  Out,
}

impl Fit {
  /// Out if any is out, else unplaced if any is, else in.
  fn and(self, o: Fit) -> Fit {
    match (self, o) {
      (Fit::Out, _) | (_, Fit::Out) => Fit::Out,
      (Fit::Unplaced, _) | (_, Fit::Unplaced) => Fit::Unplaced,
      _ => Fit::In,
    }
  }
}

type LogKey = (MemberId, LogId);

/// The placed entries (covered, chained to 0) of every log, and ancestry
/// among them.
struct Placed<'a> {
  held: &'a BTreeMap<RecordHash, Header>,
  logs: BTreeMap<LogKey, HashSet<RecordHash>>,
  /// Ancestors (and itself) of a pinned tip, once asked.
  memo: HashMap<RecordHash, HashSet<RecordHash>>,
}

impl Placed<'_> {
  fn ancestors(&mut self, tip: RecordHash) -> &HashSet<RecordHash> {
    let held = self.held;
    self.memo.entry(tip).or_insert_with(|| {
      let mut set = HashSet::new();
      let mut at = Some(tip);
      while let Some(h) = at {
        set.insert(h);
        at = held.get(&h).and_then(|x| x.prev);
      }
      set
    })
  }

  /// Whether `entry`, placed in `log`, is within `pins`: its log named,
  /// and for each pin naming it, the pinned tip or an ancestor of it.
  fn fit(&mut self, log: &LogKey, entry: &RecordHash, pins: &Pins) -> Fit {
    let mut fit = Fit::Out;
    let mut named = false;
    for (l, tip) in pins {
      if *l != log.1 {
        continue;
      }
      let one = if self.logs.get(log).is_some_and(|p| p.contains(tip)) {
        if self.ancestors(*tip).contains(entry) {
          Fit::In
        } else {
          Fit::Out
        }
      } else if self
        .held
        .get(tip)
        .is_some_and(|h| (h.member, h.log) != *log)
      {
        // A pin on another log's entry keeps nothing of this one.
        Fit::Out
      } else {
        Fit::Unplaced
      };
      fit = if named { fit.and(one) } else { one };
      named = true;
    }
    fit
  }

  fn fit_all<'p>(
    &mut self,
    log: &LogKey,
    entry: &RecordHash,
    sets: impl IntoIterator<Item = &'p Pins>,
  ) -> Fit {
    sets
      .into_iter()
      .fold(Fit::In, |acc, pins| acc.and(self.fit(log, entry, pins)))
  }
}

/// The view, within `Limits::LOCAL` for the statements.
pub fn view(
  genesis: &SpaceId,
  statements: &[Signed],
  headers: &[Vec<u8>],
  checkpoints: &[Checkpoint],
) -> Result<View, Overflow> {
  view_with(
    genesis,
    statements,
    headers,
    checkpoints,
    &mut Cache::default(),
    &Limits::LOCAL,
  )
}

/// `view`, with signature checks remembered in `cache` (only a memo: the
/// view is the same without it), the statements within `limits`.
pub fn view_with(
  genesis: &SpaceId,
  statements: &[Signed],
  headers: &[Vec<u8>],
  checkpoints: &[Checkpoint],
  cache: &mut Cache,
  limits: &Limits,
) -> Result<View, Overflow> {
  let roster = evaluate_with(genesis, statements, cache, limits)?;
  let mut refused: BTreeMap<RecordHash, Refused> = BTreeMap::new();
  let mut waiting: BTreeMap<RecordHash, Waiting> = BTreeMap::new();

  // Headers, each once, by the hash of the bytes carried.
  let mut held: BTreeMap<RecordHash, Header> = BTreeMap::new();
  for bytes in headers {
    let hash = record_hash(bytes);
    if held.contains_key(&hash) || refused.contains_key(&hash) {
      continue;
    }
    match Header::decode(bytes) {
      Err(HeaderError::Version(_)) => {
        waiting.insert(hash, Waiting::Version);
      }
      Err(e) => {
        refused.insert(hash, Refused::Malformed(e));
      }
      Ok(h) if h.space != *genesis => {
        refused.insert(hash, Refused::AnotherSpace);
      }
      Ok(h) => {
        held.insert(hash, h);
      }
    }
  }
  let mut by_log: BTreeMap<LogKey, Vec<RecordHash>> = BTreeMap::new();
  for (hash, h) in &held {
    by_log.entry((h.member, h.log)).or_default().push(*hash);
  }

  // Steps 1 and 2: the delegation, the checkpoints, the links.
  let mut placed = Placed {
    held: &held,
    logs: BTreeMap::new(),
    memo: HashMap::new(),
  };
  // The devices (by their place in the log's list) whose checkpoints
  // cover each entry.
  let mut through: HashMap<RecordHash, Vec<usize>> = HashMap::new();
  for (key, hashes) in &by_log {
    let devices = roster.logs.get(key).map_or(&[][..], |l| &l.devices);
    if devices.is_empty() {
      waiting.extend(hashes.iter().map(|h| (*h, Waiting::Delegation)));
      continue;
    }
    // What each device's checkpoints cover: an entry is a record under
    // any, and owned through those that hold it.
    let mut covered: HashSet<RecordHash> = HashSet::new();
    for c in checkpoints {
      if (c.member, c.log) != *key || c.space != *genesis {
        continue;
      }
      let Some(head) = held.get(&c.head) else {
        continue;
      };
      if (head.member, head.log) != *key || head.seq != c.seq || head.roster != c.roster {
        continue;
      }
      for (i, d) in devices.iter().enumerate() {
        if through.get(&c.head).is_some_and(|by| by.contains(&i)) || !c.verify(&d.bundle, cache) {
          continue;
        }
        let mut at = Some(c.head);
        while let Some(h) = at {
          let Some(x) = held.get(&h).filter(|x| (x.member, x.log) == *key) else {
            break;
          };
          let by = through.entry(h).or_default();
          if by.contains(&i) {
            break;
          }
          by.push(i);
          covered.insert(h);
          at = x.prev;
        }
      }
    }
    let mut order: Vec<(u64, RecordHash)> = Vec::new();
    for h in hashes {
      if covered.contains(h) {
        order.push((held[h].seq, *h));
      } else {
        waiting.insert(*h, Waiting::Uncovered);
      }
    }
    order.sort();
    let mut ok: HashSet<RecordHash> = HashSet::new();
    for (_, hash) in order {
      let h = &held[&hash];
      let Some(prev) = h.prev else {
        ok.insert(hash);
        continue;
      };
      match held.get(&prev) {
        None if refused.contains_key(&prev) => {
          refused.insert(hash, Refused::BuildsOnRefused);
        }
        None => {
          waiting.insert(hash, Waiting::Gap);
        }
        Some(p) if (p.member, p.log) != *key || p.seq.checked_add(1) != Some(h.seq) => {
          refused.insert(hash, Refused::Link);
        }
        // A covered entry's `prev`, held in its log, is covered too, and
        // of a lower seq: judged already.
        Some(_) if ok.contains(&prev) => {
          ok.insert(hash);
        }
        Some(_) if refused.contains_key(&prev) => {
          refused.insert(hash, Refused::BuildsOnRefused);
        }
        Some(_) => {
          waiting.insert(hash, Waiting::Gap);
        }
      }
    }
    placed.logs.insert(*key, ok);
  }

  // Steps 3 to 5, log by log, in the order of the chain.
  let mut records: BTreeMap<RecordHash, Header> = BTreeMap::new();
  let mut marks: BTreeMap<RecordHash, Marks> = BTreeMap::new();
  // How each standing entry is owned.
  let mut owned: HashMap<RecordHash, Own> = HashMap::new();
  let keys: Vec<LogKey> = placed.logs.keys().copied().collect();
  for key in keys {
    let mut order: Vec<(u64, RecordHash)> = placed.logs[&key]
      .iter()
      .map(|h| (held[h].seq, *h))
      .collect();
    order.sort();
    let Some(member) = roster.members.get(&key.0) else {
      waiting.extend(order.iter().map(|(_, h)| (*h, Waiting::NotAdmitted)));
      continue;
    };
    let log = &roster.logs[&key];
    // What the member's own word bounds: each departure's pins, and each
    // revocation's of the log.
    let mut own: Vec<Pins> = member.disowns.clone();
    own.extend(log.disowns.iter().cloned());
    let mut standing: Vec<(RecordHash, Own)> = Vec::new();
    let mut state: HashMap<RecordHash, bool> = HashMap::new(); // stands, or waits
    for (_, hash) in order {
      let h = &held[&hash];
      match placed.fit_all(&key, &hash, &member.cuts) {
        Fit::Out => {
          refused.insert(hash, Refused::OutsidePins);
          continue;
        }
        Fit::Unplaced => {
          waiting.insert(hash, Waiting::Pin);
          continue;
        }
        Fit::In => {}
      }
      let before = h.prev.map(|p| (state.get(&p).copied(), &held[&p]));
      let verdict = match before {
        Some((None, _)) => Err(Refused::BuildsOnRefused),
        Some((Some(false), _)) => Ok(Some(Waiting::After)),
        _ if !roster.knows(&h.roster) => Ok(Some(Waiting::Roster)),
        Some((_, p)) if roster.descends(&h.roster, &p.roster) != Some(true) => {
          Err(Refused::RosterBackwards)
        }
        _ if !roster.member_at(&key.0, &h.roster) => Ok(Some(Waiting::NotAdmitted)),
        _ => Ok(None),
      };
      match verdict {
        Err(why) => {
          refused.insert(hash, why);
        }
        Ok(Some(why)) => {
          state.insert(hash, false);
          waiting.insert(hash, why);
        }
        Ok(None) => {
          // The member's own pins never hide (envelope §7, rule 5): past
          // one it is disowned; where one is not held, it stands and its
          // log's acts do not count yet.
          state.insert(hash, true);
          // Owned through a device that holds it: one the current key
          // delegates, or one a replaced key did, within the pins of the
          // rotation that replaced it.
          let mut fit = Fit::Out;
          for &i in through.get(&hash).into_iter().flatten() {
            for hold in &log.devices[i].holds {
              let one = match hold {
                Hold::Live => Fit::In,
                Hold::Until(sets) => placed.fit_all(&key, &hash, sets),
              };
              fit = match (fit, one) {
                (Fit::In, _) | (_, Fit::In) => Fit::In,
                (Fit::Unplaced, _) | (_, Fit::Unplaced) => Fit::Unplaced,
                _ => Fit::Out,
              };
            }
          }
          let fit = fit.and(placed.fit_all(&key, &hash, &own));
          // A disputed key: past the pins of what ended it, disowned, a
          // withdrawal still counting.
          let dispute = if member.key_conflict {
            placed.fit_all(&key, &hash, &member.dispute)
          } else {
            Fit::In
          };
          let how = match (fit, dispute) {
            (Fit::Out, _) => Own::Disowned,
            (Fit::Unplaced, _) => Own::Paused,
            (Fit::In, Fit::Out) => Own::Disputed,
            (Fit::In, Fit::Unplaced) => Own::DisputePaused,
            (Fit::In, Fit::In) => Own::Owned,
          };
          standing.push((hash, how));
        }
      }
    }
    // Step 6: a fork marks the log from where its branches part.
    let mut seqs: BTreeMap<u64, usize> = BTreeMap::new();
    for (hash, _) in &standing {
      *seqs.entry(held[hash].seq).or_default() += 1;
    }
    let forks_at = seqs.iter().find(|(_, n)| **n > 1).map(|(s, _)| *s);
    for (hash, own) in standing {
      let h = &held[&hash];
      owned.insert(hash, own);
      let known = matches!(
        h.kind,
        kind::POST
          | kind::ATTEMPT
          | kind::WITHDRAW
          | kind::PROJECT
          | kind::DESIGNATE
          | kind::ERASE
          | kind::RESTORE
      );
      marks.insert(
        hash,
        Marks {
          forked: forks_at.is_some_and(|s| h.seq >= s),
          disowned: matches!(own, Own::Disowned | Own::Disputed),
          disputed: own == Own::Disputed,
          newer: !known || h.epoch != 0,
          content: Content::Shown,
          act: None,
        },
      );
      records.insert(hash, h.clone());
    }
  }

  // Whose word counts. What an act names is in its header.
  let mut act_marks: BTreeMap<RecordHash, ActMark> = BTreeMap::new();
  let mut later: Vec<RecordHash> = Vec::new();
  for (hash, h) in &records {
    let class = h.class();
    if !class.acts() {
      continue;
    }
    let m = &marks[hash];
    let key = (h.member, h.log);
    // In the disputed part a withdrawal still counts (hiding can be
    // undone, showing cannot), and nothing else does.
    let own = owned[hash];
    let hides = h.kind == kind::WITHDRAW && !m.newer;
    let mark = if own == Own::Disowned || (own == Own::Disputed && !hides) {
      ActMark::Disowned
    } else if m.newer {
      ActMark::Unknown
    } else if own == Own::Paused || (own == Own::DisputePaused && !hides) {
      ActMark::Unplaced
    } else if h.kind == kind::WITHDRAW {
      // The author's, checked against `member`, never `log`.
      match h.target.and_then(|t| records.get(&t)) {
        Some(t) if t.class() != KindClass::Contribution => ActMark::NoTarget,
        Some(t) if t.member != h.member => ActMark::NotAuthor,
        Some(_) => ActMark::Counts,
        None => ActMark::NoTarget,
      }
    } else if matches!(h.kind, kind::ERASE | kind::RESTORE) {
      later.push(*hash);
      continue;
    } else {
      // `project`, `designate`: whom the roster lets, at the roster the
      // entry names, within the pins of every demotion since.
      let power = roster.power_at(&h.member, &h.roster);
      let mut best = power
        .admin
        .as_ref()
        .map_or(Fit::Out, |sets| placed.fit_all(&key, hash, sets));
      for sets in &power.can_act {
        let fit = placed.fit_all(&key, hash, sets);
        best = match (best, fit) {
          (Fit::In, _) | (_, Fit::In) => Fit::In,
          (Fit::Unplaced, _) | (_, Fit::Unplaced) => Fit::Unplaced,
          _ => Fit::Out,
        };
      }
      match best {
        Fit::In => ActMark::Counts,
        Fit::Unplaced => ActMark::Unplaced,
        Fit::Out => ActMark::NoPower,
      }
    };
    act_marks.insert(*hash, mark);
  }
  let withdrawn: BTreeMap<RecordHash, RecordHash> = act_marks
    .iter()
    .filter(|(w, m)| **m == ActMark::Counts && records[*w].kind == kind::WITHDRAW)
    .filter_map(|(w, _)| records[w].target.map(|t| (*w, t)))
    .collect();
  for hash in later {
    let h = &records[&hash];
    let key = (h.member, h.log);
    let erase = h.kind == kind::ERASE;
    // The record whose author may not be the one who accepts: for an
    // erasure the contribution, for a restore the withdrawal.
    let named = h.target.and_then(|t| records.get(&t).map(|of| (t, of)));
    let mark = match named {
      None => ActMark::NoTarget,
      Some((_, t)) if erase && t.class() != KindClass::Contribution => ActMark::NoTarget,
      Some((t, _)) if !erase && !withdrawn.contains_key(&t) => ActMark::NoTarget,
      Some((t, of)) => {
        let author = of.member;
        let power = roster.power_at(&h.member, &h.roster);
        // An erasure or a restore needs an admin: `can_act` is not enough
        // (envelope §7, rule 7).
        let admin = power
          .admin
          .as_ref()
          .map_or(Fit::Out, |sets| placed.fit_all(&key, &hash, sets));
        let sole = |head: &stitch_sig::Hash| {
          roster
            .admins_at(head)
            .is_some_and(|a| a.len() == 1 && a.contains(&author))
        };
        if h.member != author {
          // Where the author is the only admin, another member accepts
          // an erasure the author asked for (a withdrawal that counts),
          // never erasing on their own; the head the entry names is
          // enough, since the author asked. A restore shows again what
          // was hidden: the author must be the only admin at every
          // current head too, or a log still naming an old head would do.
          let accepts = sole(&h.roster)
            && if erase {
              withdrawn.values().any(|x| *x == t)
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
          // Alone in the space: the founder's own, up to the pins the
          // first admission of someone else carries.
          let solo = roster
            .solo
            .as_ref()
            .map_or(Fit::In, |sets| placed.fit_all(&key, &hash, sets));
          match admin.and(solo) {
            Fit::In => ActMark::Counts,
            Fit::Unplaced => ActMark::Unplaced,
            Fit::Out => ActMark::NoPower,
          }
        } else {
          ActMark::NoPower
        }
      }
    };
    act_marks.insert(hash, mark);
  }

  // What is hidden and what is erased. An erasure wins over a restore,
  // whichever knew of the other.
  let counts = |h: &RecordHash, k: u16| act_marks[h] == ActMark::Counts && records[h].kind == k;
  let mut restored: BTreeSet<RecordHash> = BTreeSet::new();
  let mut erased: BTreeMap<RecordHash, BTreeSet<RecordHash>> = BTreeMap::new();
  for hash in act_marks.keys() {
    let Some(t) = records[hash].target else {
      continue;
    };
    if counts(hash, kind::RESTORE) {
      restored.insert(t);
    } else if counts(hash, kind::ERASE) {
      erased.entry(t).or_default().insert(*hash);
    }
  }
  let mut hidden: BTreeMap<RecordHash, BTreeSet<RecordHash>> = BTreeMap::new();
  for (w, t) in &withdrawn {
    if !restored.contains(w) {
      hidden.entry(*t).or_default().insert(*w);
    }
  }
  for (hash, mark) in act_marks {
    marks.get_mut(&hash).expect("standing").act = Some(mark);
  }
  for (t, by) in hidden {
    marks.get_mut(&t).expect("standing").content = Content::Withdrawn { by };
  }
  for (t, by) in erased {
    marks.get_mut(&t).expect("standing").content = Content::Erased { by };
  }

  Ok(View {
    roster,
    records,
    marks,
    waiting,
    refused,
  })
}
