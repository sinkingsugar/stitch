//! Writing a space: the bodies of trust statements with their fields
//! filled as the rules read them, the next header of a log, and the
//! checkpoint over its tip. What a store, the protocol and a client sign
//! with; nothing here reads a clock, a disk or the network (a claimed
//! time is given, randomness is the caller's).
//!
//! Pins are the part that is easy to get wrong: `View::pins` gives, for a
//! member, the tip of each log as this node's view has it, which is what
//! a removal, a departure, a rotation, a demotion and the first
//! admission's `solo_pins` state.

use stitch_sig::{Hash, KeyBundle, KeyId, SecretBundle};

use crate::envelope::{Checkpoint, CheckpointBody, Header, HeaderError, PayloadRef, kind};
use crate::ids::{LogId, MemberId, RecordHash, SpaceId};
use crate::statement::{
  Admin, Admission, Authority, Body, Delegation, Departure, DeviceReason, DeviceRevocation,
  KeyRotation, Pins, Removal, RemovalReason, Route, Signed, VERSION, Visibility,
};
use crate::view::View;

/// Who signs: a member of a space, with the bundle they sign with now.
#[derive(Clone, Copy, Debug)]
pub struct Signer<'k> {
  pub space: SpaceId,
  pub member: MemberId,
  pub key: &'k SecretBundle,
  /// The time the statements claim. No rule reads it.
  pub issued_at: i64,
}

impl<'k> Signer<'k> {
  /// The member `first_bundle` makes in `space`, signing with it.
  pub fn first(space: SpaceId, first_bundle: &'k SecretBundle, issued_at: i64) -> Signer<'k> {
    Signer {
      space,
      member: MemberId::derive(&space, first_bundle.public()),
      key: first_bundle,
      issued_at,
    }
  }

  /// A member who rotated: the same ID, the current bundle.
  pub fn with_key(self, key: &'k SecretBundle) -> Signer<'k> {
    Signer { key, ..self }
  }

  fn key_id(&self) -> KeyId {
    self.key.key_id()
  }

  /// Signs a body made here (or edited since).
  pub fn sign<B: Body>(&self, body: &B) -> Signed {
    Signed::sign(self.key, body)
  }

  /// This member as an authority entry lists them: with the bundle they
  /// sign with.
  pub fn admin(&self) -> Admin {
    Admin {
      member: self.member,
      bundle: self.key.public().clone(),
    }
  }

  /// A new roster head over `parents`, listing `admins`, signed by this
  /// admin. To drop an admin who stays a member, state their
  /// `demoted_pins` (`View::pins`): without them none of their acts under
  /// earlier heads count. To restate a removed member's pins, set
  /// `pin_resolutions`.
  pub fn authority(&self, parents: &[Hash], admins: Vec<Admin>) -> Authority {
    Authority {
      version: VERSION,
      space: self.space,
      parents: parents.to_vec(),
      admins,
      visibility: Visibility::FullHistory,
      founding: None,
      reissued: None,
      demoted_pins: vec![],
      pin_resolutions: vec![],
      endorser: None,
      issued_at: self.issued_at,
      signer: self.key_id(),
    }
  }

  /// An admission of the member `first_bundle` makes, under the head
  /// `authority`, by this admin. `solo_pins` must be the founder's tips
  /// (`View::pins` of the founder) on every admission of anyone else
  /// signed under the first head that has one; `demoted_pins` the
  /// member's own when this lowers `can_act`.
  pub fn admission(
    &self,
    authority: Hash,
    first_bundle: &KeyBundle,
    name: &str,
    seq: u64,
    can_act: bool,
  ) -> Admission {
    Admission {
      version: VERSION,
      space: self.space,
      member: MemberId::derive(&self.space, first_bundle),
      name: name.to_owned(),
      initial_bundle: first_bundle.clone(),
      seq,
      authority,
      can_act,
      demoted_pins: vec![],
      solo_pins: vec![],
      issued_at: self.issued_at,
      signer: self.key_id(),
    }
  }

  /// A removal of `member` by this admin, under the head `authority`,
  /// of every admission so far. `pins` are what stays: a log they do not
  /// name keeps nothing.
  pub fn removal(&self, authority: Hash, member: MemberId, pins: Pins) -> Removal {
    Removal {
      version: VERSION,
      space: self.space,
      member,
      through_seq: u64::MAX,
      authority,
      pins,
      reason: RemovalReason::Removed,
      issued_at: self.issued_at,
      signer: self.key_id(),
    }
  }

  /// This member leaving by their own word: past `pins`
  /// (`View::own_pins`) what they wrote is disowned. Signed by the
  /// current bundle: by one since replaced it is no departure, and
  /// disputes the key.
  pub fn departure(&self, authority: Hash, pins: Pins) -> Departure {
    Departure {
      version: VERSION,
      space: self.space,
      member: self.member,
      through_seq: u64::MAX,
      authority,
      pins,
      issued_at: self.issued_at,
      signer: self.key_id(),
    }
  }

  /// Binds `log` of this member to `device`.
  pub fn delegation(&self, log: LogId, device: &KeyBundle) -> Delegation {
    Delegation {
      version: VERSION,
      space: self.space,
      member: self.member,
      log,
      device_bundle: device.clone(),
      issued_at: self.issued_at,
      signer: self.key_id(),
    }
  }

  /// Ends `log`: past `pin` its entries are disowned (none: all). Read
  /// from the current bundle only.
  pub fn revocation(
    &self,
    authority: Hash,
    log: LogId,
    pin: Option<RecordHash>,
    reason: DeviceReason,
  ) -> DeviceRevocation {
    DeviceRevocation {
      version: VERSION,
      space: self.space,
      member: self.member,
      log,
      pin,
      authority,
      reason,
      issued_at: self.issued_at,
      signer: self.key_id(),
    }
  }

  /// This member's next bundle, signed by the current one and by `new`.
  /// `rotation_seq` is 1 for the first rotation. `pins` are how far each
  /// of this member's logs is still owned (`View::own_pins`): they are
  /// the old bundle's last word. Its revocations are not read afterwards,
  /// and what it delegated is owned up to them unless the new bundle
  /// delegates the device again.
  pub fn rotation(
    &self,
    authority: Hash,
    new: &SecretBundle,
    rotation_seq: u64,
    pins: Pins,
  ) -> Signed {
    Signed::sign_rotation(
      self.key,
      new,
      &KeyRotation {
        version: VERSION,
        space: self.space,
        member: self.member,
        prev_key: self.key_id(),
        new_bundle: new.public().clone(),
        rotation_seq,
        pins,
        authority,
        issued_at: self.issued_at,
      },
    )
  }
}

/// Where to dial a log's device, signed by that device's bundle.
pub fn route(
  space: SpaceId,
  member: MemberId,
  log: LogId,
  device: &SecretBundle,
  endpoint: [u8; 32],
  seq: u64,
) -> Signed {
  Signed::sign(
    device,
    &Route {
      version: VERSION,
      space,
      member,
      log,
      endpoint,
      seq,
    },
  )
}

/// A header written: its ID, itself, and the bytes to carry and keep.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Written {
  pub hash: RecordHash,
  pub header: Header,
  pub bytes: Vec<u8>,
}

/// One device's log, being written: it knows its tip, and makes the next
/// header and the checkpoint over it. A clone of it at an earlier tip
/// would write a fork: a device keeps one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogWriter {
  space: SpaceId,
  member: MemberId,
  log: LogId,
  tip: Option<CheckpointBody>,
}

impl LogWriter {
  /// A log with no entry yet.
  pub fn new(space: SpaceId, member: MemberId, log: LogId) -> LogWriter {
    LogWriter {
      space,
      member,
      log,
      tip: None,
    }
  }

  /// A log whose tip is `header`, with the ID `hash`.
  pub fn resume(hash: RecordHash, header: &Header) -> LogWriter {
    LogWriter {
      space: header.space,
      member: header.member,
      log: header.log,
      tip: Some(CheckpointBody {
        space: header.space,
        member: header.member,
        log: header.log,
        seq: header.seq,
        head: hash,
        roster: header.roster,
      }),
    }
  }

  pub fn member(&self) -> MemberId {
    self.member
  }

  pub fn log(&self) -> LogId {
    self.log
  }

  /// The tip's ID and seq.
  pub fn tip(&self) -> Option<(RecordHash, u64)> {
    self.tip.as_ref().map(|t| (t.head, t.seq))
  }

  /// The next header, not written yet: for a caller that sets more of it
  /// before `commit`.
  pub fn draft(&self, roster: Hash, kind: u16, payload: PayloadRef) -> Header {
    Header {
      version: crate::envelope::HEADER_VERSION,
      space: self.space,
      member: self.member,
      log: self.log,
      seq: self.tip.as_ref().map_or(0, |t| t.seq + 1),
      prev: self.tip.as_ref().map(|t| t.head),
      roster,
      after: vec![],
      kind,
      target: None,
      epoch: 0,
      payload,
    }
  }

  /// Writes `header` as the next entry: refused, the log unchanged, when
  /// it is not one every node would take as this log's next (its shape,
  /// its place in the chain). Whether `roster` moves forward is the
  /// caller's to know: a writer names the head its node holds.
  pub fn commit(&mut self, header: Header) -> Result<Written, HeaderError> {
    let next = self.draft(header.roster, header.kind, header.payload);
    if (
      header.space,
      header.member,
      header.log,
      header.seq,
      header.prev,
    ) != (next.space, next.member, next.log, next.seq, next.prev)
    {
      return Err(HeaderError::PrevAndSeq);
    }
    let bytes = header.encode();
    let header = Header::decode(&bytes)?;
    let hash = crate::envelope::record_hash(&bytes);
    *self = LogWriter::resume(hash, &header);
    Ok(Written {
      hash,
      header,
      bytes,
    })
  }

  /// A contribution (kinds 1–63) whose payload is `payload`.
  pub fn contribution(
    &mut self,
    roster: Hash,
    kind: u16,
    payload: PayloadRef,
  ) -> Result<Written, HeaderError> {
    self.commit(self.draft(roster, kind, payload))
  }

  /// An act naming `target`, with no payload: `kind::WITHDRAW` (the
  /// author's own contribution), `kind::ERASE` (a contribution),
  /// `kind::RESTORE` (a withdrawal).
  pub fn act(
    &mut self,
    roster: Hash,
    kind: u16,
    target: RecordHash,
  ) -> Result<Written, HeaderError> {
    let mut h = self.draft(roster, kind, PayloadRef::EMPTY);
    h.target = Some(target);
    self.commit(h)
  }

  pub fn withdraw(&mut self, roster: Hash, target: RecordHash) -> Result<Written, HeaderError> {
    self.act(roster, kind::WITHDRAW, target)
  }

  pub fn erase(&mut self, roster: Hash, target: RecordHash) -> Result<Written, HeaderError> {
    self.act(roster, kind::ERASE, target)
  }

  pub fn restore(&mut self, roster: Hash, withdrawal: RecordHash) -> Result<Written, HeaderError> {
    self.act(roster, kind::RESTORE, withdrawal)
  }

  /// The checkpoint over the tip, signed by a device bundle the log is
  /// delegated to. None for a log with no entry.
  pub fn checkpoint(&self, device: &SecretBundle) -> Option<Checkpoint> {
    self.tip.as_ref().map(|t| Checkpoint::sign_body(device, t))
  }
}

impl View {
  /// The pins a statement about `member` states, as this view has their
  /// logs: for each log with a standing entry, its tip; for a forked
  /// log, the last entry before its branches part (none: the log is left
  /// out, and keeps nothing). A removal by these keeps what this node
  /// shows; ask the others for their tips first (identity §1.5).
  pub fn pins(&self, member: &MemberId) -> Pins {
    self.pins_while(member, |_| true)
  }

  /// The pins a member states of their own logs (a rotation, a
  /// departure): as `pins`, and no further than what they still own. A
  /// rotation's pins are all that remains of the revocations its old key
  /// signed (envelope §7, rule 5), so they must not reach past them.
  pub fn own_pins(&self, member: &MemberId) -> Pins {
    self.pins_while(member, |hash| !self.marks[hash].disowned)
  }

  fn pins_while(&self, member: &MemberId, keep: impl Fn(&RecordHash) -> bool) -> Pins {
    use std::collections::BTreeMap;
    // Per log: the standing entries by seq; a seq with two is the fork.
    let mut logs: BTreeMap<LogId, BTreeMap<u64, Vec<RecordHash>>> = BTreeMap::new();
    for (hash, h) in &self.records {
      if h.member == *member {
        logs
          .entry(h.log)
          .or_default()
          .entry(h.seq)
          .or_default()
          .push(*hash);
      }
    }
    let mut pins = Pins::new();
    for (log, seqs) in logs {
      let last = seqs
        .values()
        .take_while(|at| at.len() == 1 && keep(&at[0]))
        .last();
      if let Some(at) = last {
        pins.push((log, at[0]));
      }
    }
    pins
  }
}
