//! The names of a space's things (docs/spaces/envelope.md §2,
//! identity-protocol-memory.md §1.1). None holds a node name, a thread ID
//! or a path, and none is shared with the node's own records.

use std::fmt;

use data_encoding::{BASE32_NOPAD, HEXLOWER};
use serde::{Deserialize, Serialize};
use stitch_sig::{Hash, KeyBundle};

macro_rules! id {
  ($name:ident, $len:expr, $doc:literal) => {
    #[doc = $doc]
    #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
    pub struct $name(pub [u8; $len]);

    impl fmt::Debug for $name {
      fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}({self})", stringify!($name))
      }
    }
  };
}

id!(
  SpaceId,
  32,
  "A space: the hash of its genesis statement, pinned out of band."
);
id!(
  MemberId,
  16,
  "A member of one space: derived from the member's first key bundle there, so nobody can re-issue it under another key."
);
id!(
  LogId,
  16,
  "One publishing device's log in one space: random. A log is `(member, log)`, never `log` alone."
);
id!(
  RecordHash,
  32,
  "A content record's ID: `blake3::derive_key(\"stitch space record 1\", header bytes)`."
);

macro_rules! hex {
  ($name:ident) => {
    impl fmt::Display for $name {
      fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&HEXLOWER.encode(&self.0))
      }
    }
  };
}

hex!(SpaceId);
hex!(LogId);
hex!(RecordHash);

/// `mid-` and 26 lower case base32 characters.
impl fmt::Display for MemberId {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    write!(
      f,
      "mid-{}",
      BASE32_NOPAD.encode(&self.0).to_ascii_lowercase()
    )
  }
}

impl SpaceId {
  /// The placeholder a genesis carries where every other statement carries
  /// the space: a genesis cannot hold its own hash.
  pub const UNSET: SpaceId = SpaceId([0; 32]);

  /// The space a genesis statement of this hash founds.
  pub fn of_genesis(hash: Hash) -> SpaceId {
    SpaceId(hash.0)
  }

  /// The genesis statement's hash.
  pub fn genesis(&self) -> Hash {
    Hash(self.0)
  }
}

impl MemberId {
  /// The placeholder a genesis carries for its founder, whose ID depends
  /// on the genesis's own hash.
  pub const UNSET: MemberId = MemberId([0; 16]);

  /// The member a first key bundle makes in a space:
  /// `blake3::derive_key("stitch space member 1", space ‖ key ID)[..16]`.
  pub fn derive(space: &SpaceId, initial_bundle: &KeyBundle) -> MemberId {
    MemberId::derive_as(space, initial_bundle, 0)
  }

  /// The member a key bundle makes in a space as a member of `kind` (the
  /// number an admission carries: 0 a person, 1 a machine). The kind is
  /// in the ID (for a person, as `derive`: nothing is added), so an ID
  /// says by itself, to whoever holds the bundle, what kind it is of: a
  /// machine's can never be listed where a person's must be, and one key
  /// is a different member as a person and as a machine.
  pub fn derive_as(space: &SpaceId, initial_bundle: &KeyBundle, kind: u8) -> MemberId {
    let mut h = blake3::Hasher::new_derive_key("stitch space member 1");
    h.update(&space.0);
    h.update(&initial_bundle.key_id().0);
    if kind != 0 {
      h.update(&[kind]);
    }
    let mut out = [0u8; 16];
    out.copy_from_slice(&h.finalize().as_bytes()[..16]);
    MemberId(out)
  }
}
