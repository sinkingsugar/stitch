//! Changing who is in a space: what an admin signs to remove a member or
//! to change the admins, and what a member signs to leave, planned from
//! the roster and the logs as a store holds them (identity §1.3–1.5).
//!
//! A plan is shown to a person before it is signed (`RosterChange` is all
//! that would be), and signing writes nothing: the caller gives the
//! statements to its store, in one batch, and to the others.
//!
//! What an entry of the authority chain must not forget is here, once:
//!
//! - its parents are **all** the heads held, so that it settles a fork;
//! - whoever was let in by an admin it does not list is **re-issued**, or
//!   they would lapse (`Member::active` asks for a signer who is still an
//!   admin); so is whoever lapsed already, or has two admissions;
//! - an admin it drops has their acts so far pinned (`demoted_pins`), or
//!   none of them would count;
//! - who re-issues is among the admins it lists: an admin who stops being
//!   one cannot do it for those who hang on them, and another has to.

use std::collections::BTreeSet;

use serde::Serialize;

use crate::ids::{MemberId, SpaceId};
use crate::statement::{Admin, MAX_STATEMENT, Pins, ReissuedBatch, ReissuedMember, VERSION};
use crate::store::{Error, Result, Store};
use crate::trust::Status;
use crate::write::Signer;
use crate::{Hash, SecretBundle, Signed};

/// A new entry of the authority chain.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct EntryChange {
  pub parents: Vec<Hash>,
  pub admins: Vec<Admin>,
  /// The admins it drops, with their logs' tips.
  pub dropped: Vec<(MemberId, Pins)>,
  /// The admissions it carries forward.
  pub carried: Vec<ReissuedMember>,
}

/// A member who goes, with what stays of their logs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Going {
  pub member: MemberId,
  pub pins: Pins,
}

/// What would be signed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RosterChange {
  pub space: SpaceId,
  /// Who signs.
  pub by: MemberId,
  pub entry: Option<EntryChange>,
  /// The head a removal or a departure is under, when no entry is made.
  pub under: Option<Hash>,
  /// Removed; or `by`, who leaves.
  pub going: Option<Going>,
}

fn refused<T>(why: impl Into<String>) -> Result<T> {
  Err(Error::Refused(why.into()))
}

impl RosterChange {
  /// Signs it with `by`'s key: the statements, to be taken as one batch.
  pub fn sign(&self, key: &SecretBundle, issued_at: i64) -> Result<Vec<Signed>> {
    let signer = Signer::new(self.space, key, issued_at);
    if signer.member != self.by {
      return refused("not the key of the member who signs");
    }
    let mut out = Vec::new();
    let mut head = self.under;
    if let Some(e) = &self.entry {
      let mut a = signer.authority(&e.parents, e.admins.clone());
      a.demoted_pins = e.dropped.clone();
      if !e.carried.is_empty() {
        let batch = Signed::batch(&self.batch(e));
        a.reissued = Some(batch.hash());
        out.push(batch);
      }
      let entry = signer.sign(&a);
      head = Some(entry.hash());
      out.insert(0, entry);
    }
    if let Some(g) = &self.going {
      let Some(head) = head else {
        return refused("no roster head to sign under");
      };
      out.push(if g.member == self.by {
        signer.sign(&signer.departure(head, g.pins.clone()))
      } else {
        signer.sign(&signer.removal(head, g.member, g.pins.clone()))
      });
    }
    Ok(out)
  }

  fn batch(&self, e: &EntryChange) -> ReissuedBatch {
    ReissuedBatch {
      version: VERSION,
      space: self.space,
      items: e.carried.clone(),
    }
  }
}

impl Store {
  /// The entry that makes `admins` the admins, signed by `by`; `without`
  /// is removed (or leaves) with it, and so not carried forward.
  fn entry(
    &self,
    by: MemberId,
    admins: &BTreeSet<MemberId>,
    without: Option<MemberId>,
  ) -> Result<EntryChange> {
    let roster = self.roster();
    if roster.frozen() {
      return refused(
        "the roster is frozen: its admins removed each other, and nobody can change it now",
      );
    }
    if !roster.admins.contains_key(&by) {
      return refused("only an admin does that");
    }
    if admins.is_empty() {
      return refused("a space needs an admin");
    }
    let mut listed = Vec::new();
    for m in admins {
      let member = roster
        .members
        .get(m)
        .filter(|x| x.status == Status::Member)
        .ok_or_else(|| Error::Refused("an admin has to be a member".into()))?;
      if !member.kind.is_person() {
        return refused("a machine is never an admin");
      }
      listed.push(Admin {
        member: *m,
        bundle: member.key.clone(),
      });
    }
    let carried: Vec<ReissuedMember> = roster
      .to_carry(admins)
      .into_iter()
      .filter(|r| Some(r.member) != without)
      .collect();
    if !carried.is_empty() && !admins.contains(&by) {
      return refused(
        "members hang on the admission this admin gave them, and only an admin who stays one can \
         carry it on",
      );
    }
    let mut dropped = Vec::new();
    for m in roster.listed_admins() {
      if !admins.contains(&m) {
        dropped.push((m, self.pins(&m, false)?));
      }
    }
    let entry = EntryChange {
      parents: roster.heads.iter().copied().collect(),
      admins: listed,
      dropped,
      carried,
    };
    let size = |v: std::result::Result<Vec<u8>, postcard::Error>| v.map_or(usize::MAX, |b| b.len());
    // Their signatures beside them, some 4 KB.
    if size(postcard::to_stdvec(&entry.carried)) + 1024 > MAX_STATEMENT
      || size(postcard::to_stdvec(&(&entry.admins, &entry.dropped))) + 8192 > MAX_STATEMENT
    {
      return refused("too many members to carry forward in one statement");
    }
    Ok(entry)
  }

  /// Makes `admins` the space's admins. Also settles a fork of the roster
  /// and lets back in who lapsed, when they are the admins already.
  pub fn plan_admins(&self, by: MemberId, admins: &BTreeSet<MemberId>) -> Result<RosterChange> {
    Ok(RosterChange {
      space: self.space(),
      by,
      entry: Some(self.entry(by, admins, None)?),
      under: None,
      going: None,
    })
  }

  /// Removes `member`, admin or not, keeping what is held of their logs:
  /// ask the others for their tips first. An admin's removal is an entry
  /// without them and the removal; so is any while the roster is forked.
  pub fn plan_removal(&self, by: MemberId, member: MemberId) -> Result<RosterChange> {
    let roster = self.roster();
    if member == by {
      return refused("nobody removes themselves: leave the space");
    }
    if !roster.admins.contains_key(&by) && !roster.frozen() {
      return refused("only an admin removes a member");
    }
    match roster.members.get(&member) {
      None => return refused("not a member of this space"),
      Some(m) if m.status == Status::Removed => return refused("removed already"),
      Some(_) => {}
    }
    let entry =
      if roster.frozen() || roster.heads.len() != 1 || roster.listed_admins().contains(&member) {
        let admins = roster.admins.keys().filter(|m| **m != member);
        Some(self.entry(by, &admins.copied().collect(), Some(member))?)
      } else {
        None
      };
    Ok(RosterChange {
      space: self.space(),
      by,
      under: entry
        .is_none()
        .then(|| roster.heads.first().copied())
        .flatten(),
      entry,
      going: Some(Going {
        member,
        pins: self.pins(&member, false)?,
      }),
    })
  }

  /// `by` leaves by their own word, with their own tips. An admin stops
  /// being one with the same signature; refused when nobody else is one,
  /// or when others hang on the admission they gave (`Refused`: another
  /// admin drops them first).
  pub fn plan_departure(&self, by: MemberId) -> Result<RosterChange> {
    let roster = self.roster();
    let entry = if roster.admins.contains_key(&by) {
      let others = roster
        .admins
        .keys()
        .copied()
        .filter(|m| *m != by && roster.members.get(m).is_some_and(|x| x.active));
      Some(self.entry(by, &others.collect(), Some(by))?)
    } else {
      None
    };
    Ok(RosterChange {
      space: self.space(),
      by,
      under: roster
        .heads
        .iter()
        .copied()
        .find(|h| roster.member_at(&by, h)),
      entry,
      going: Some(Going {
        member: by,
        pins: self.pins(&by, true)?,
      }),
    })
  }
}
