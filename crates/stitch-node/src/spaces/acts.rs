//! Hiding, erasing and restoring (docs/spaces/envelope.md §7, rule 7): the
//! author hides, another member accepts the erasure or restores. As a
//! publication, each is shown first and approved as shown: the approval is
//! over the exact entry that would be written.

use std::path::Path;

use serde::{Deserialize, Serialize};
use stitch_space::view::{ActMark, Content};
use stitch_space::{RecordHash, Store, kind};

use super::{Hit, MAX_HITS, Open, Spaces, failed, hex, hit, record_of, refuse, resolve, standing};
use crate::api::SpaceAct;
use crate::{Error, Result};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ActPreview {
  pub act: SpaceAct,
  pub space: String,
  pub destination: String,
  pub record: Hit,
  /// What it does, said to the person.
  pub notice: String,
  pub confirm: String,
}

fn number(act: SpaceAct) -> u16 {
  match act {
    SpaceAct::Hide => kind::WITHDRAW,
    SpaceAct::Erase => kind::ERASE,
    SpaceAct::Restore => kind::RESTORE,
  }
}

fn notice(act: SpaceAct) -> &'static str {
  match act {
    SpaceAct::Hide => {
      "It goes out of view for everyone as they sync. Nothing is deleted until another member \
       accepts it; they can also restore it. Who has read it has read it."
    }
    SpaceAct::Erase => {
      "Its content is deleted on every member's node as they sync, for good. Who kept a copy \
       has it."
    }
    SpaceAct::Restore => "It is shown again to everyone as they sync.",
  }
}

/// The entries `act` on `record` takes (what each names), or why it may
/// not be done. The view has the last word; this says it beforehand.
fn targets(
  store: &Store,
  open: &Open,
  act: SpaceAct,
  record: &RecordHash,
) -> Result<Vec<RecordHash>> {
  let (header, marks) = standing(store, record)?;
  let roster = store.roster();
  let me = open.member;
  if !roster.members.get(&me).is_some_and(|m| m.active) {
    return refuse("not an active member of this space");
  }
  let author = header.member;
  if act == SpaceAct::Hide {
    return match marks.content {
      _ if author != me => refuse("only its author hides a record; an admin can erase it"),
      Content::Shown => Ok(vec![*record]),
      Content::Withdrawn { .. } => refuse("it is hidden already"),
      Content::Erased { .. } => refuse("it is erased already"),
    };
  }
  let admin = |m| roster.admins.contains_key(m);
  let sole = roster.admins.len() == 1 && admin(&author);
  let alone = roster
    .members
    .values()
    .filter(|m| m.kind.is_person())
    .count()
    == 1;
  let hidden = matches!(marks.content, Content::Withdrawn { .. });
  let may = if author == me {
    alone && admin(&me)
  } else {
    admin(&me) || (sole && hidden)
  };
  if !may {
    return refuse(if author == me {
      "another member has to accept that, not its author"
    } else if sole {
      "its author has to hide it first"
    } else {
      "only an admin does that"
    });
  }
  match (act, marks.content) {
    (_, Content::Erased { .. }) => refuse("it is erased already"),
    (SpaceAct::Restore, Content::Withdrawn { by }) => Ok(by.into_iter().collect()),
    (SpaceAct::Restore, _) => refuse("it is not hidden"),
    _ => Ok(vec![*record]),
  }
}

fn frozen(
  store: &Store,
  open: &Open,
  act: SpaceAct,
  record: &RecordHash,
) -> Result<(ActPreview, Vec<RecordHash>)> {
  let targets = targets(store, open, act, record)?;
  let entry = store
    .draft_act(open.member, open.log()?, number(act), targets[0])
    .map_err(failed)?;
  let heads: Vec<String> = store.roster().heads.iter().map(|h| hex(&h.0)).collect();
  let bound = serde_json::to_vec(&(
    open.id.to_string(),
    &open.name,
    open.member.to_string(),
    number(act),
    record.to_string(),
    targets.iter().map(|t| t.to_string()).collect::<Vec<_>>(),
    entry.hash.to_string(),
    heads,
  ))
  .map_err(|e| Error::Config(e.to_string()))?;
  let preview = ActPreview {
    act,
    space: open.id.to_string(),
    destination: open.name.clone(),
    record: hit(store, record)?,
    notice: notice(act).into(),
    confirm: hex(&blake3::derive_key("stitch space act approval 1", &bound)),
  };
  Ok((preview, targets))
}

fn opened(root: &Path, space: &str) -> Result<Open> {
  let (id, name) = resolve(root, space)?;
  Open::new(root, id, name)
}

pub(super) fn preview(
  spaces: &Spaces,
  root: &Path,
  space: &str,
  act: SpaceAct,
  record: &str,
) -> Result<ActPreview> {
  let open = opened(root, space)?;
  let entry = spaces.entry(root, open.id)?;
  let entry = entry.lock().expect("space lock");
  let record = record_of(&entry.store, record)?;
  Ok(frozen(&entry.store, &open, act, &record)?.0)
}

pub(super) fn apply(
  spaces: &Spaces,
  root: &Path,
  space: &str,
  act: SpaceAct,
  record: &str,
  confirm: &str,
) -> Result<Hit> {
  let open = opened(root, space)?;
  super::change::stays(root, open.id)?;
  let log = open.log()?;
  let device = open.device()?;
  let entry = spaces.entry(root, open.id)?;
  // One lock from the check to the seal, as a publication.
  let mut entry = entry.lock().expect("space lock");
  let store = &mut entry.store;
  let record = record_of(store, record)?;
  let (preview, targets) = frozen(store, &open, act, &record)?;
  if preview.confirm != confirm {
    return refuse("what was approved is not what would be done now: look at it again");
  }
  let mut written = Vec::new();
  for t in targets {
    written.push(
      store
        .write_act(open.member, log, number(act), t)
        .map_err(failed)?,
    );
  }
  store.seal(open.member, log, &device).map_err(failed)?;
  for w in &written {
    if standing(store, w)?.1.act != Some(ActMark::Counts) {
      return refuse("written, but the space does not count it: nothing changed");
    }
  }
  hit(store, &record)
}

/// What its author hid and nobody erased or restored: what waits for
/// another member.
pub(super) fn hidden(spaces: &Spaces, root: &Path, space: &str) -> Result<Vec<Hit>> {
  let open = opened(root, space)?;
  let entry = spaces.entry(root, open.id)?;
  let entry = entry.lock().expect("space lock");
  let store = &entry.store;
  let mut out: Vec<RecordHash> = Vec::new();
  for w in store.by_kind(kind::WITHDRAW, 10_000).map_err(failed)? {
    let (header, _) = standing(store, &w)?;
    let Some(t) = header.target else { continue };
    if !out.contains(&t)
      && let Some((_, m)) = store.record(&t).map_err(failed)?
      && matches!(m.content, Content::Withdrawn { .. })
    {
      out.push(t);
      if out.len() == MAX_HITS {
        break;
      }
    }
  }
  out.iter().map(|r| hit(store, r)).collect()
}
