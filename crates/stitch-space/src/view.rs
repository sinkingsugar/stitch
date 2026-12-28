//! `view` (docs/spaces/store-authority-airlock.md §2): what a space is, as
//! a pure function of the trust statements, the headers, the payloads of
//! acts and the checkpoints held. No clock, no I/O, and nothing of the
//! order they arrived in: every input is read as a set.
//!
//! For a log `(member, log)`, in this order (store §2.2):
//!
//! 1. **The delegation.** Without one valid delegation binding the log to
//!    a device bundle, nothing of it is a record yet.
//! 2. **The chain.** Only headers a checkpoint signed by that bundle
//!    covers are read at all (a store need keep no other). `prev` and
//!    `seq` exact, back to 0.
//! 3. **Removals** of the member: an entry stays only if every pin set of
//!    the roster's `cuts` names its log and it is the pinned tip or an
//!    ancestor of it. This is judged before the roster an entry names, so
//!    an entry past the pins is out whatever it names.
//! 4. **The roster it names** is a valid authority entry, the one before
//!    or a descendant of it, and the member had been admitted at it.
//! 5. **Revocations and the departure:** past their pins a contribution
//!    stands marked disowned, and an act counts for nothing.
//! 6. **Forks:** every branch stands, marked from where they part.
//!
//! Then whose word counts (store §2.3, envelope §7 rule 7): withdrawals,
//! erasures and restores, and the power behind the space's other acts.
//!
//! Where the documents left a choice, the reading here is the one that
//! lets less count; each is marked `Reading:` below and listed in the
//! crate's notes.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use stitch_sig::Cache;

use crate::envelope::{
  Act, Checkpoint, Header, HeaderError, KindClass, Payload, PayloadRef, kind, record_hash,
};
use crate::ids::{LogId, MemberId, RecordHash, SpaceId};
use crate::statement::{Pins, Signed};
use crate::trust::{Limits, Overflow, SpaceRoster, evaluate_with};

/// The content held: headers as carried (each one's bytes), and payloads.
/// The view reads only the payloads of acts (what they name); a
/// contribution's is never needed to decide anything.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Logs {
  pub headers: Vec<Vec<u8>>,
  pub payloads: Vec<Payload>,
}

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
  /// Its payload is not held, so what it names is not known yet.
  NoPayload,
  /// Its payload does not name a record.
  BadPayload,
  /// What it names does not stand (yet), or is not what such an act names.
  NoTarget,
  /// A pin it must be within is not held yet.
  Unplaced,
  /// A kind this build does not know, or another epoch: no effect.
  Unknown,
}

/// What is to be shown beside a standing record.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Marks {
  /// Its log forks at or before it.
  pub forked: bool,
  /// Its author's device was revoked, or its author left, before it.
  pub disowned: bool,
  /// Written by a newer version: an unknown kind or another epoch.
  pub newer: bool,
  pub content: Content,
  /// For an act.
  pub act: Option<ActMark>,
}

/// Why a header is held back, hidden: something not held yet may place it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Waiting {
  /// No valid delegation binds its log to one device bundle.
  Delegation,
  /// No valid checkpoint covers it: not a record.
  Uncovered,
  /// An entry before it is not held.
  Gap,
  /// A pin of its log (a removal's, a revocation's, a departure's) names
  /// a header not held.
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
  logs: &Logs,
  checkpoints: &[Checkpoint],
) -> Result<View, Overflow> {
  view_with(
    genesis,
    statements,
    logs,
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
  logs: &Logs,
  checkpoints: &[Checkpoint],
  cache: &mut Cache,
  limits: &Limits,
) -> Result<View, Overflow> {
  let roster = evaluate_with(genesis, statements, cache, limits)?;
  let mut refused: BTreeMap<RecordHash, Refused> = BTreeMap::new();
  let mut waiting: BTreeMap<RecordHash, Waiting> = BTreeMap::new();

  // Headers, each once, by the hash of the bytes carried.
  let mut held: BTreeMap<RecordHash, Header> = BTreeMap::new();
  for bytes in &logs.headers {
    let hash = record_hash(bytes);
    if held.contains_key(&hash) || refused.contains_key(&hash) {
      continue;
    }
    match Header::decode(bytes) {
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
  for (key, hashes) in &by_log {
    let device = roster.logs.get(key).and_then(|l| l.device.as_ref());
    let Some(device) = device else {
      waiting.extend(hashes.iter().map(|h| (*h, Waiting::Delegation)));
      continue;
    };
    let mut covered: HashSet<RecordHash> = HashSet::new();
    for c in checkpoints {
      if (c.member, c.log) != *key || c.space != *genesis || covered.contains(&c.head) {
        continue;
      }
      let Some(head) = held.get(&c.head) else {
        continue;
      };
      if (head.member, head.log) != *key
        || head.seq != c.seq
        || head.roster != c.roster
        || !c.verify(device, cache)
      {
        continue;
      }
      let mut at = Some(c.head);
      while let Some(h) = at {
        let Some(x) = held.get(&h).filter(|x| (x.member, x.log) == *key) else {
          break;
        };
        if !covered.insert(h) {
          break;
        }
        at = x.prev;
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
    // What the member's own word bounds: each departure's pins, each
    // revocation's (one without a pin owns nothing).
    let mut own: Vec<Pins> = member.disowns.clone();
    own.extend(
      log
        .revoked
        .iter()
        .map(|pin| pin.iter().map(|p| (key.1, *p)).collect()),
    );
    let mut standing: Vec<(RecordHash, bool)> = Vec::new();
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
          state.insert(hash, true);
          let fit = placed.fit_all(&key, &hash, &own);
          if fit == Fit::Unplaced {
            // Whether its author still owned it cannot be told yet.
            state.insert(hash, false);
            waiting.insert(hash, Waiting::Pin);
          } else {
            standing.push((hash, fit == Fit::Out));
          }
        }
      }
    }
    // Step 6: a fork marks the log from where its branches part.
    let mut seqs: BTreeMap<u64, usize> = BTreeMap::new();
    for (hash, _) in &standing {
      *seqs.entry(held[hash].seq).or_default() += 1;
    }
    let forks_at = seqs.iter().find(|(_, n)| **n > 1).map(|(s, _)| *s);
    for (hash, disowned) in standing {
      let h = &held[&hash];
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
          disowned,
          newer: !known || h.epoch != 0,
          content: Content::Shown,
          act: None,
        },
      );
      records.insert(hash, h.clone());
    }
  }

  // Whose word counts. What an act names is in its payload.
  let mut payloads: HashMap<PayloadRef, &Payload> = HashMap::new();
  for p in &logs.payloads {
    let r = p.reference();
    if p.is(&r) {
      payloads.entry(r).or_insert(p);
    }
  }
  let target = |h: &Header| -> Result<RecordHash, ActMark> {
    let p = payloads.get(&h.payload).ok_or(ActMark::NoPayload)?;
    Act::decode(&p.bytes)
      .map(|a| a.target)
      .ok_or(ActMark::BadPayload)
  };
  let mut act_marks: BTreeMap<RecordHash, ActMark> = BTreeMap::new();
  let mut later: Vec<RecordHash> = Vec::new();
  for (hash, h) in &records {
    let class = h.class();
    if !class.acts() {
      continue;
    }
    let m = &marks[hash];
    let key = (h.member, h.log);
    let mark = if m.disowned {
      ActMark::Disowned
    } else if m.newer {
      ActMark::Unknown
    } else if h.kind == kind::WITHDRAW {
      // The author's, checked against `member`, never `log`.
      match target(h).map(|t| records.get(&t)) {
        Err(why) => why,
        Ok(Some(t)) if t.class() != KindClass::Contribution => ActMark::NoTarget,
        Ok(Some(t)) if t.member != h.member => ActMark::NotAuthor,
        Ok(Some(_)) => ActMark::Counts,
        Ok(None) => ActMark::NoTarget,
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
    .filter_map(|(w, _)| target(&records[w]).ok().map(|t| (*w, t)))
    .collect();
  for hash in later {
    let h = &records[&hash];
    let key = (h.member, h.log);
    let erase = h.kind == kind::ERASE;
    // The record whose author may not be the one who accepts: for an
    // erasure the contribution, for a restore the withdrawal.
    let named = target(h).map(|t| (t, records.get(&t)));
    let mark = match named {
      Err(why) => why,
      Ok((_, None)) => ActMark::NoTarget,
      Ok((_, Some(t))) if erase && t.class() != KindClass::Contribution => ActMark::NoTarget,
      Ok((t, Some(_))) if !erase && !withdrawn.contains_key(&t) => ActMark::NoTarget,
      Ok((t, Some(of))) => {
        let author = of.member;
        let power = roster.power_at(&h.member, &h.roster);
        // Reading: an erasure or a restore needs an admin (envelope §7
        // rule 7, store §2.3), not `can_act` alone (identity §1.2 lists
        // them under it).
        let admin = power
          .admin
          .as_ref()
          .map_or(Fit::Out, |sets| placed.fit_all(&key, &hash, sets));
        let sole_admin = roster
          .admins_at(&h.roster)
          .is_some_and(|a| a.len() == 1 && a.contains(&author));
        if h.member != author {
          // Reading: where the author is the only admin, another member
          // accepts an erasure the author asked for (a withdrawal that
          // counts), and does not erase on their own.
          let accepts = sole_admin && (!erase || withdrawn.values().any(|x| *x == t));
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
    let Ok(t) = target(&records[hash]) else {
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
