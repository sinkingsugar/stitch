//! Who is in a space, changed: a member removed, the admins, leaving
//! (docs/spaces.md §0; what is signed: `stitch_space::change`).
//!
//! As a publication, a change is shown first and made as shown: `confirm`
//! is over the exact plan, so that a member, a record or a head come in
//! between ask again.
//!
//! **Removing** asks everyone reachable for the member's log tips before it
//! is shown, and says who could not be asked: what only they have of the
//! member's is lost with the removal. Then the member's connections are
//! closed and the others are synced with at once. Until one of them has
//! heard, the removed one is still a member to them.
//!
//! **Leaving** signs a departure only once someone can be given it, over
//! everything this node had to give; and nothing here is deleted before
//! one of them took it. Nobody reachable: the space is marked
//! (`local/leaving.json`), nothing more is written in it, and the rounds
//! (`net`) try again, over restarts, until one has. Then all of the space
//! goes from this node.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use stitch_space::{MemberId, RosterChange, SpaceId, Status, Store};
use stitch_space_net::{SpaceEntry, SpacesEndpoint};

use super::{
  MIN_PREFIX, MemberLine, Open, Spaces, all, failed, hex, io, member_line, net, open, read_json,
  refuse, resolve, short, write_json,
};
use crate::api::SpaceChange;
use crate::{Error, Result};

/// A change, as it would be made.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ChangePreview {
  pub change: SpaceChange,
  pub space: String,
  pub destination: String,
  /// Whom it is about.
  pub who: MemberLine,
  /// Of what they published and this node knows of: what stays, and what
  /// is cut off.
  pub stays: u64,
  pub cut: u64,
  /// The members who could not be asked for what they have of theirs.
  pub unasked: Vec<MemberLine>,
  /// The admins after it.
  pub admins: Vec<MemberLine>,
  /// Members whose admission is signed anew, so that they stay.
  pub carried: Vec<MemberLine>,
  /// What it does, said to the person, a line each.
  pub notice: Vec<String>,
  pub confirm: String,
}

/// What became of a change.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Changed {
  /// Who has heard of it.
  pub told: Vec<MemberLine>,
  /// Who has not, and why.
  pub untold: Vec<Untold>,
  /// The space is off this node.
  pub gone: bool,
  /// Leaving waits for a member to be reached.
  pub waits: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Untold {
  pub member: MemberLine,
  pub why: String,
}

/// `local/leaving.json`: this node is leaving the space.
#[derive(Default, Serialize, Deserialize)]
struct Leaving {
  /// The members' devices the departure was sent to. One that refuses this
  /// node afterwards has it.
  sent: Vec<[u8; 32]>,
  /// Someone has it: what is left is to delete.
  told: bool,
}

fn mark(root: &Path, id: SpaceId) -> std::path::PathBuf {
  root.join(id.to_string()).join("local/leaving.json")
}

/// Whether this node is leaving the space.
pub(super) fn leaving(root: &Path, id: SpaceId) -> bool {
  mark(root, id).exists()
}

/// Refuses to write in a space this node is leaving.
pub(super) fn stays(root: &Path, id: SpaceId) -> Result<()> {
  if leaving(root, id) {
    return refuse("you are leaving that space: nothing more is written in it from here");
  }
  Ok(())
}

/// The people and the machines of a space, others than `me`.
fn others(store: &Store, me: &MemberId) -> (Vec<MemberId>, Vec<MemberId>) {
  let members = &store.roster().members;
  members
    .iter()
    .filter(|(id, m)| *id != me && m.status == Status::Member)
    .map(|(id, _)| *id)
    .partition(|id| members[id].kind.is_person())
}

/// The member `what` names: their name, or the start of their ID.
fn member(store: &Store, what: &str) -> Result<MemberId> {
  let known = || {
    store
      .roster()
      .members
      .iter()
      .filter(|(_, m)| m.status != Status::Removed)
  };
  let mut hits: Vec<MemberId> = known()
    .filter(|(_, m)| m.name == what)
    .map(|(id, _)| *id)
    .collect();
  if hits.is_empty() && what.len() >= MIN_PREFIX {
    let start = what.to_ascii_lowercase();
    hits = known()
      .filter(|(id, _)| id.to_string().starts_with(&start))
      .map(|(id, _)| *id)
      .collect();
  }
  match hits.as_slice() {
    [one] => Ok(*one),
    [] => refuse(format!("no member `{what}` in this space")),
    many => {
      let ids: Vec<String> = many.iter().map(short).collect();
      refuse(format!(
        "`{what}` names several members: use the ID ({})",
        ids.join(", ")
      ))
    }
  }
}

/// A change worked out: what would be signed (nothing, when the space is
/// only deleted here), and as it is shown.
struct Planned {
  signed: Option<RosterChange>,
  preview: ChangePreview,
}

const KEEPS: &str = "They keep what they already have, and whatever they copied: a removal takes \
                     nothing back.";
const KEY: &str = "A member has one key, on one device. So this is also what to do when a device \
                   is lost: they join again, as someone new.";
const STAYS: &str = "What you published stays with the space: hide it first if it should not.";
const GOES: &str = "The space goes from this node: its records, your key in it, its memory and \
                    your drafts. Your own threads stay. To come back you are invited again, as \
                    someone new.";

/// Works out `change` by the store as it stands.
fn plan(
  root: &Path,
  open: &Open,
  store: &Store,
  change: &SpaceChange,
  unasked: Vec<MemberLine>,
) -> Result<Planned> {
  let me = open.member;
  let roster = store.roster();
  let admins: BTreeSet<MemberId> = roster.admins.keys().copied().collect();
  let (people, machines) = others(store, &me);
  let names = |ids: &[MemberId]| -> String {
    let names: Vec<String> = ids.iter().map(|m| member_line(store, *m).name).collect();
    names.join(", ")
  };
  let mut notice: Vec<String> = Vec::new();
  if !matches!(change, SpaceChange::Leave | SpaceChange::Forget) {
    stays(root, open.id)?;
  }
  let (who, signed) = match change {
    SpaceChange::Remove { member: what } => {
      let who = member(store, what)?;
      let c = store.plan_removal(me, who).map_err(failed)?;
      let name = member_line(store, who).name;
      notice.push(format!(
        "{name} is out for good: nothing new goes to them or is taken from them. {KEEPS}"
      ));
      notice.push(KEY.into());
      if people.len() == 1 && people[0] == who {
        notice.push("Only you are left: it is a parting, each keeps a copy.".into());
      }
      (who, Some(c))
    }
    SpaceChange::AdminAdd { member: what } => {
      let who = member(store, what)?;
      let mut after = admins.clone();
      let new = after.insert(who);
      let c = store.plan_admins(me, &after).map_err(failed)?;
      let name = member_line(store, who).name;
      let settles = roster.forked() || c.entry.as_ref().is_some_and(|e| !e.carried.is_empty());
      if !new && !settles {
        return refuse(format!("{name} is an admin already"));
      }
      if new {
        notice.push(format!(
          "{name} can invite and let people in, remove members (you too), make and drop admins, \
           and erase what others wrote."
        ));
        if after.len() == 2 && people.len() > 1 {
          notice.push(
            "With two admins, both removing each other locks the space for good. A third avoids \
             it."
              .into(),
          );
        }
      } else {
        notice.push("The admins stay the same. It settles what changed apart.".into());
      }
      (who, Some(c))
    }
    SpaceChange::AdminDrop { member: what } => {
      let who = member(store, what)?;
      if !roster.listed_admins().contains(&who) {
        return refuse(format!("{} is not an admin", member_line(store, who).name));
      }
      let mut after = admins.clone();
      after.remove(&who);
      if after.is_empty() {
        return refuse("a space needs an admin: make another one first (`stitch space admin add`)");
      }
      let c = store.plan_admins(me, &after).map_err(|e| {
        let e = failed(e);
        if who == me && e.to_string().contains("hang on") {
          let other = names(&after.iter().copied().take(1).collect::<Vec<_>>());
          return Error::Config(format!(
            "members are here by your admission, and would lose access: have another admin do it \
             ({other} runs `stitch space admin drop \"{}\" {}`)",
            open.name,
            member_line(store, me).name
          ));
        }
        e
      })?;
      notice.push(format!(
        "{} stays a member. What they did as an admin and is known here goes on counting.",
        member_line(store, who).name
      ));
      (who, Some(c))
    }
    SpaceChange::Leave => {
      if people.is_empty() {
        notice.push("Nobody else is in it: it is deleted, and nobody has a copy.".into());
        if !machines.is_empty() {
          notice = vec![format!(
            "No other person is in it: it is deleted here. A machine of the space keeps its copy \
             ({}).",
            names(&machines)
          )];
        }
        notice.push(GOES.into());
        (me, None)
      } else {
        notice.push(STAYS.into());
        notice.push(GOES.into());
        (me, Some(departure(open, store)?))
      }
    }
    SpaceChange::Forget => {
      let last = |m: &&MemberId| **m != me && roster.members.get(m).is_some_and(|x| x.active);
      if !people.is_empty() && admins.contains(&me) && !admins.iter().any(|m| last(&m)) {
        return refuse(format!(
          "you are its only admin, and nobody could let people in or out after you: make another \
           one first (`stitch space admin add \"{}\" <member>`), or remove the others",
          open.name
        ));
      }
      if !people.is_empty() {
        notice.push(format!(
          "Nobody is told: to the others ({}) you go on being a member until an admin removes \
           you.",
          names(&people)
        ));
      }
      notice.push(GOES.into());
      (me, None)
    }
  };
  let entry = signed.as_ref().and_then(|c| c.entry.as_ref());
  let carried: Vec<MemberLine> = entry
    .map(|e| e.carried.iter().map(|r| member_line(store, r.member)))
    .into_iter()
    .flatten()
    .collect();
  let after: Vec<MemberId> = match entry {
    Some(e) => e.admins.iter().map(|a| a.member).collect(),
    None => admins.into_iter().collect(),
  };
  let (stays, cut) = store.kept_and_cut(&who).map_err(failed)?;
  let mut preview = ChangePreview {
    change: change.clone(),
    space: open.id.to_string(),
    destination: open.name.clone(),
    who: member_line(store, who),
    stays,
    cut,
    unasked,
    admins: after.iter().map(|m| member_line(store, *m)).collect(),
    carried,
    notice,
    confirm: String::new(),
  };
  let bound = serde_json::to_vec(&(
    &preview,
    &signed,
    me.to_string(),
    roster.heads.iter().map(|h| hex(&h.0)).collect::<Vec<_>>(),
  ))
  .map_err(|e| Error::Config(e.to_string()))?;
  preview.confirm = hex(&blake3::derive_key(
    "stitch space change approval 1",
    &bound,
  ));
  Ok(Planned { signed, preview })
}

/// The departure this node would sign now, or what has to come first.
fn departure(open: &Open, store: &Store) -> Result<RosterChange> {
  let me = open.member;
  let roster = store.roster();
  let name = member_line(store, me).name;
  if roster.admins.contains_key(&me) {
    let other = roster
      .admins
      .keys()
      .find(|m| **m != me && roster.members.get(m).is_some_and(|x| x.active));
    let Some(other) = other else {
      return refuse(format!(
        "you are its only admin, and nobody could let people in or out after you: make another \
         one first (`stitch space admin add \"{}\" <member>`)",
        open.name
      ));
    };
    return store.plan_departure(me).map_err(|e| {
      if !e.to_string().contains("hang on") {
        return failed(e);
      }
      let other = member_line(store, *other).name;
      Error::Config(format!(
        "members are here by your admission, and would lose access with you. First {other}, an \
         admin too, takes them over: `stitch space admin drop \"{}\" {name}`, on their node. Then \
         leave",
        open.name
      ))
    });
  }
  store.plan_departure(me).map_err(failed)
}

/// Everything a change needs of the space, opened.
fn opened(
  spaces: &Spaces,
  root: &Path,
  id: SpaceId,
  name: String,
) -> Result<(Open, Arc<Mutex<SpaceEntry>>)> {
  Ok((Open::new(root, id, name)?, spaces.entry(root, id)?))
}

/// What `change` would do. A removal, and an admin dropped, first ask the
/// others for what they have of that member's.
pub(super) async fn preview(
  spaces: &Arc<Spaces>,
  place: &net::Place,
  space: &str,
  change: SpaceChange,
) -> Result<ChangePreview> {
  let (id, name) = resolve(&place.root, space)?;
  if let SpaceChange::Remove { member: what } | SpaceChange::AdminDrop { member: what } = &change {
    let (s, root, n, what) = (
      spaces.clone(),
      place.root.clone(),
      name.clone(),
      what.clone(),
    );
    let c = change.clone();
    let subject = net::blocking(move || {
      let (open, entry) = opened(&s, &root, id, n)?;
      let entry = entry.lock().expect("space lock");
      // Refused now, before anybody is asked.
      plan(&root, &open, &entry.store, &c, vec![])?;
      member(&entry.store, &what)
    })
    .await?;
    let asks_them = matches!(change, SpaceChange::AdminDrop { .. });
    let unasked = net::sweep(spaces, place, id, subject, asks_them).await?;
    let mut swept = spaces.swept.lock().expect("swept lock");
    swept.insert((id, subject), unasked);
  }
  let (s, root) = (spaces.clone(), place.root.clone());
  net::blocking(move || {
    let (open, entry) = opened(&s, &root, id, name)?;
    let entry = entry.lock().expect("space lock");
    Ok(as_shown(&s, &root, &open, &entry.store, &change)?.preview)
  })
  .await
}

/// `plan`, with who could not be asked when it was shown.
fn as_shown(
  spaces: &Spaces,
  root: &Path,
  open: &Open,
  store: &Store,
  change: &SpaceChange,
) -> Result<Planned> {
  let unasked = match change {
    SpaceChange::Remove { member: what } | SpaceChange::AdminDrop { member: what } => {
      let key = (open.id, member(store, what)?);
      let swept = spaces.swept.lock().expect("swept lock");
      match swept.get(&key) {
        Some(u) => u.clone(),
        None => return refuse("the others were not asked yet: look at it first"),
      }
    }
    _ => vec![],
  };
  plan(root, open, store, change, unasked)
}

/// Makes `change` as a preview showed it.
pub(super) async fn apply(
  spaces: &Arc<Spaces>,
  place: &net::Place,
  space: &str,
  change: SpaceChange,
  confirm: &str,
) -> Result<Changed> {
  let (id, name) = resolve(&place.root, space)?;
  let (s, root, confirm) = (spaces.clone(), place.root.clone(), confirm.to_owned());
  let made = net::blocking(move || {
    let (open, entry) = opened(&s, &root, id, name)?;
    // One lock from the check to the statements taken.
    let mut entry = entry.lock().expect("space lock");
    let planned = as_shown(&s, &root, &open, &entry.store, &change)?;
    if planned.preview.confirm != confirm {
      return refuse("what was approved is not what would be done now: look at it again");
    }
    let made = match (&change, planned.signed) {
      (SpaceChange::Leave, Some(_)) => {
        // Signed when there is someone to give it to (`depart`).
        if !leaving(&root, id) {
          write_json(&mark(&root, id), &Leaving::default())?;
        }
        Made::Leaving
      }
      (_, None) => Made::Delete,
      (_, Some(c)) => {
        let key = open.key("member.key")?;
        let statements = c.sign(&key, super::now()).map_err(failed)?;
        let took = entry.store.ingest_statements(&statements).map_err(failed)?;
        if let Some(why) = took.rejected.values().next() {
          return refuse(format!("signed, but the space does not take it: {why}"));
        }
        let roster = entry.store.roster();
        let out = c
          .going
          .as_ref()
          .is_none_or(|g| roster.members[&g.member].status == Status::Removed);
        let listed = c.entry.as_ref().is_none_or(|e| {
          let now: Vec<MemberId> = roster.admins.keys().copied().collect();
          now == e.admins.iter().map(|a| a.member).collect::<Vec<_>>()
        });
        if !out || !listed {
          return refuse("signed, but the space does not count it: nothing changed");
        }
        Made::Signed
      }
    };
    drop(entry);
    if !matches!(made, Made::Signed) {
      // Nothing more of the user's threads is given to it.
      open::close_all(&s, &open.dir)?;
    }
    s.swept.lock().expect("swept lock").clear();
    Ok(made)
  })
  .await?;
  match made {
    Made::Signed => {
      spaces.manager.enforce_cutoffs(&id);
      net::changed(spaces);
      let (mut told, mut untold) = (vec![], vec![]);
      for s in net::sync(spaces, place, &id.to_string()).await? {
        match s.error {
          None => told.push(s.member),
          Some(why) => untold.push(Untold {
            member: s.member,
            why,
          }),
        }
      }
      Ok(Changed {
        told,
        untold,
        gone: false,
        waits: false,
      })
    }
    Made::Delete => {
      delete(spaces, place, id).await?;
      Ok(Changed {
        told: vec![],
        untold: vec![],
        gone: true,
        waits: false,
      })
    }
    Made::Leaving => {
      let ep = net::up(spaces, place).await?;
      let left = depart(spaces, ep, place, id).await?;
      Ok(left)
    }
  }
}

enum Made {
  Signed,
  Delete,
  Leaving,
}

/// Tries to leave a space marked so: gives everyone reachable what this
/// node has, then its departure; once one of them has it, the space goes
/// from here. One at a time: another call meanwhile says that it waits.
pub(super) async fn depart(
  spaces: &Arc<Spaces>,
  ep: Arc<SpacesEndpoint>,
  place: &net::Place,
  id: SpaceId,
) -> Result<Changed> {
  struct Going(Arc<Spaces>, SpaceId);
  impl Drop for Going {
    fn drop(&mut self) {
      self
        .0
        .departing
        .lock()
        .expect("departing lock")
        .remove(&self.1);
    }
  }
  let mut out = Changed {
    told: vec![],
    untold: vec![],
    gone: false,
    waits: true,
  };
  if !spaces.departing.lock().expect("departing lock").insert(id) {
    return Ok(out);
  }
  let _one = Going(spaces.clone(), id);
  let was: Leaving = read_json(&mark(&place.root, id))?;
  let everyone = net::everyone(spaces, &ep, place, id).await?;
  // What only this node has goes first: a record past the departure's
  // pins would be disowned, and one never given is lost.
  let synced = futures_util::future::join_all(everyone.into_iter().map(|(who, to)| {
    let ep = &ep;
    async move { (who, to, net::sync_with(spaces, ep, id, to).await) }
  }))
  .await;
  let mut reached = Vec::new();
  for (who, to, done) in synced {
    match done {
      Ok(_) => reached.push((who, to)),
      // Refused by one it was sent to: they have it, and this node did
      // not hear.
      Err(e) if e.contains("refused") && was.sent.contains(&to) => out.told.push(who),
      Err(e) if e.contains("refused") => out.untold.push(Untold {
        member: who,
        why: "refuses this node: an admin may have removed you".into(),
      }),
      Err(why) => out.untold.push(Untold { member: who, why }),
    }
  }
  if !reached.is_empty() {
    let (s, root) = (spaces.clone(), place.root.clone());
    let sent: Vec<[u8; 32]> = reached.iter().map(|(_, to)| *to).collect();
    let statements = net::blocking(move || {
      let (open, entry) = opened(&s, &root, id, String::new())?;
      let entry = entry.lock().expect("space lock");
      let c = departure(&open, &entry.store)?;
      let signed = c
        .sign(&open.key("member.key")?, super::now())
        .map_err(failed)?;
      let mut all = was.sent;
      all.extend(sent);
      all.sort();
      all.dedup();
      write_json(
        &mark(&root, id),
        &Leaving {
          sent: all,
          told: false,
        },
      )?;
      Ok(signed)
    })
    .await?;
    let gave = futures_util::future::join_all(reached.into_iter().map(|(who, to)| {
      let (ep, statements) = (&ep, statements.clone());
      async move { (who, net::tell(spaces, ep, id, to, statements).await) }
    }))
    .await;
    for (who, took) in gave {
      match took {
        Ok(true) => out.told.push(who),
        Ok(false) => out.untold.push(Untold {
          member: who,
          why: "their node did not take it".into(),
        }),
        // Told by another of them in between.
        Err(e) if e.contains("refused") => out.told.push(who),
        Err(why) => out.untold.push(Untold { member: who, why }),
      }
    }
  }
  if out.told.is_empty() {
    return Ok(out);
  }
  let path = mark(&place.root, id);
  let told = Leaving {
    sent: vec![],
    told: true,
  };
  net::blocking(move || write_json(&path, &told)).await?;
  drop(ep);
  delete(spaces, place, id).await?;
  out.gone = true;
  out.waits = false;
  Ok(out)
}

/// Takes a space off this node: served no more, then its files. The last
/// one takes the spaces' endpoint with it.
async fn delete(spaces: &Arc<Spaces>, place: &net::Place, id: SpaceId) -> Result<()> {
  let (s, root) = (spaces.clone(), place.root.clone());
  net::blocking(move || {
    let dir = root.join(id.to_string());
    open::close_all(&s, &dir)?;
    // Nobody opens it again in between.
    let _opening = s.opening.lock().expect("opening lock");
    s.manager.unregister(&id);
    // Out of sight at once, whatever stops the rest.
    let gone = root.join(format!(".gone-{id}"));
    std::fs::rename(&dir, &gone).map_err(io(&dir))?;
    s.open.lock().expect("open lock").retain(|_, d| *d != dir);
    clear(&root, &gone);
    Ok(())
  })
  .await?;
  let (s, place) = (spaces.clone(), place.clone());
  tokio::spawn(async move { net::rest(&s, &place).await });
  Ok(())
}

/// Removes what is left of a space taken off.
fn clear(root: &Path, gone: &Path) {
  let id = gone
    .file_name()
    .and_then(|n| n.to_str())
    .and_then(|n| n.strip_prefix(".gone-"));
  if let Some(id) = id {
    let _ = std::fs::remove_dir_all(root.with_file_name("spaces-index").join(id));
  }
  if let Err(e) = std::fs::remove_dir_all(gone) {
    eprintln!("{}: not removed: {e}", gone.display());
  }
}

/// At the node's start: what a stop left of spaces that are gone.
pub(super) fn finish(root: &Path) {
  for (id, _) in all(root).unwrap_or_default() {
    let told = read_json::<Leaving>(&mark(root, id)).is_ok_and(|l| l.told);
    if told {
      let _ = std::fs::rename(root.join(id.to_string()), root.join(format!(".gone-{id}")));
    }
  }
  for e in std::fs::read_dir(root).into_iter().flatten().flatten() {
    if e.file_name().to_string_lossy().starts_with(".gone-") {
      clear(root, &e.path());
    }
  }
}
