//! What a contribution's payload holds (docs/spaces/product.md §3): the
//! text, and its lineage. Everything here is its author's claim: no rule
//! of the view reads a payload. A store reads it for three things: the
//! text to search, what a record replies to, and the blobs it names (to
//! drop those only it names when it is erased).
//!
//! product.md lists these fields and gives no encoding: this is one, in
//! postcard, versioned by its first field (READINGS.md 40). Payload bytes
//! that are not one are kept and served as they are, and are not indexed.

use serde::{Deserialize, Serialize};

use crate::envelope::decode_exact;
use crate::ids::RecordHash;

/// The most files a post names (READINGS.md 59): one that names more is
/// not a post (kept and served as bytes, not indexed). Each is a row of
/// a store's index that no limit on content counts.
pub const MAX_ATTACHMENTS: usize = 32;

/// The only version of `Post`.
pub const POST_VERSION: u16 = 1;

/// A file a contribution names: its bytes are a blob of the space's own
/// blob store, by its (unsalted) hash. That hash is here, in the payload,
/// and never in the header: a header outlives an erasure.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attachment {
  pub name: String,
  /// Its media type, as claimed.
  pub media: String,
  /// `blake3` of its bytes.
  pub hash: [u8; 32],
  pub len: u64,
}

/// A contribution: a `post` or an `attempt` (the kind is the header's).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Post {
  pub version: u16,
  pub title: Option<String>,
  pub text: String,
  /// The project (the hash of the act that made it) this is about.
  pub project: Option<RecordHash>,
  pub replies_to: Option<RecordHash>,
  pub supersedes: Vec<RecordHash>,
  pub disputes: Vec<RecordHash>,
  pub derived_from: Vec<RecordHash>,
  /// What was used to make it: strategy, tool, model or verifier versions.
  pub used: Vec<String>,
  pub attachments: Vec<Attachment>,
  /// The time its author claims, in seconds since the epoch.
  pub claimed_at: Option<i64>,
  /// The commit concerned.
  pub commit: Option<String>,
  /// A private source exists; what it is stays on the author's nodes.
  pub private_source: bool,
}

impl Post {
  pub fn text(text: &str) -> Post {
    Post {
      version: POST_VERSION,
      text: text.to_owned(),
      ..Post::default()
    }
  }

  pub fn encode(&self) -> Vec<u8> {
    postcard::to_stdvec(self).expect("a post serializes")
  }

  /// The post in a payload's bytes, if they are one of this version.
  pub fn decode(bytes: &[u8]) -> Option<Post> {
    match postcard::take_from_bytes::<u16>(bytes) {
      Ok((POST_VERSION, _)) => decode_exact::<Post>(bytes)
        .ok()
        .filter(|p| p.attachments.len() <= MAX_ATTACHMENTS),
      _ => None,
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_post_round_trips_and_other_bytes_are_not_one() {
    let mut p = Post::text("the fix was in the allocator");
    p.title = Some("what failed".into());
    p.replies_to = Some(RecordHash([1; 32]));
    p.attachments.push(Attachment {
      name: "trace.txt".into(),
      media: "text/plain".into(),
      hash: [2; 32],
      len: 10,
    });
    assert_eq!(Post::decode(&p.encode()), Some(p.clone()));
    assert_eq!(Post::decode(b"plain bytes"), None);
    let mut later = p.clone();
    later.version = 2;
    assert_eq!(Post::decode(&later.encode()), None);
    let mut trailing = p.encode();
    trailing.push(0);
    assert_eq!(Post::decode(&trailing), None);
  }
}
