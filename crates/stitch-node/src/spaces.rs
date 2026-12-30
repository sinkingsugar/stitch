//! Spaces on this node (design §2.38, docs/spaces.md): the user's side of
//! `stitch-space`; their network is `net`, hiding and erasing `acts`,
//! threads the members work on in the open `open`.
//!
//! ```text
//! <data>/spaces/<space>/
//!   store/    what the space's members may be given (`stitch_space::Store`)
//!   local/    this node's alone, never synced or served
//!     space.json   the name it is called by here
//!     member.key   the member's key in this space, and no other
//!     device.key   this device's, in this space
//!     log          the log this device publishes
//!     hints.json   where the invitation said the inviter is
//!     open.json    this user's threads open to it (`open`)
//!     heard.json   what teammates wrote in them, delivered (`say`)
//!     drafts/      what was frozen for review
//! <data>/spaces-index/<space>/   the store's index: derived, and believed
//! <data>/identity/spaces-store.secret   what its remembered checks are keyed with
//! ```
//!
//! The last two are outside the store's directory, where no sandboxed
//! shell writes (`stitch_space::store::Local`): so nothing in that
//! directory is believed without its signature.
//!
//! **The publication gate** (docs/spaces/product.md §4). A draft freezes
//! the payload's exact bytes; a preview shows them and names a token over
//! them, the destination, the member, the roster as known, the leak scan's
//! findings and the ID of the entry that would be written
//! (`Store::draft`); publishing takes that token and writes that entry
//! (`Store::publish`) only while it still is the one. So one publication
//! makes the approval of every other draft of the space stale.
//!
//! The header names the payload's salted hash, which no other draft has:
//! it is what consumes the approval, so a retry finds it and appends
//! nothing (`Store::own_entry`). Nothing is signed for a draft before it is
//! published.
//!
//! **The user's alone.** Every operation, reading included, is refused to
//! a thread's commands (`peer::the_user_alone`, `node.rs`): a thread that
//! reads a peer's text must be sealed (spaces §4), which is not built.

mod acts;
mod change;
pub(crate) mod memory;
pub(crate) mod net;
pub(crate) mod open;
pub(crate) mod say;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use stitch_space::store::{Local as Kept, Reading};
use stitch_space::view::{Content, Marks};
use stitch_space::{
  Caps, Header, LogId, MemberId, Payload, Post, RecordHash, SecretBundle, Signer, SpaceId, Status,
  Store, Written, found, kind,
};
use stitch_space_net::{SpaceEntry, SpaceManager};

use crate::api::SpaceOp;
use crate::node::Shared;
use crate::share::{Finding, ScanContext};
use crate::{Error, Result};

/// The most hits or replies one answer holds.
const MAX_HITS: usize = 50;
/// The least characters of an ID that name it.
const MIN_PREFIX: usize = 4;
/// A name (of a space, of a member in it), at most, in bytes.
const MAX_NAME: usize = 64;
/// A search hit's excerpt, at most (characters).
const EXCERPT: usize = 160;

const HISTORY: &str = "All members, current and future, can read it: the space keeps its whole \
                       history.";

pub use acts::ActPreview;
pub use change::{ChangePreview, Changed, Untold};
pub use net::{Invited, JoinRequest, JoinState, Joining, Synced};
/// The turns teammates' messages start in one thread in an hour, at most.
pub const TURNS_PER_HOUR: usize = say::TURNS;

pub use open::{OpenMessage, OpenRead, OpenThread, Sharing};

/// The spaces this node keeps open: one store per space, opened once, and
/// used by one caller at a time, the network's among them (the manager is
/// what it serves from). It holds nothing of the personal node.
#[derive(Default)]
pub(crate) struct Spaces {
  manager: Arc<SpaceManager>,
  opening: Mutex<()>,
  /// The node, for what is said on a thread (`open::tell`).
  node: std::sync::OnceLock<std::sync::Weak<Shared>>,
  /// This node's threads open to a space, and that space's directory.
  open: Mutex<HashMap<String, PathBuf>>,
  /// The turns that run here, by their thread, and the space each is in the
  /// open to (`open::turn`).
  turns: Mutex<HashMap<String, Option<SpaceId>>>,
  /// The same of the turns that go on in a compacted thread, until they do.
  carried: Mutex<HashMap<String, Option<SpaceId>>>,
  /// The follower runs (`open::start`).
  following: std::sync::atomic::AtomicBool,
  net: net::Net,
  /// Why teammates' messages wait, by the conversation (`say`).
  held: Mutex<HashMap<[u8; 32], String>>,
  /// The turns the last stop left were started (`say`).
  resumed: std::sync::atomic::AtomicBool,
  /// A thread was opened, or the node goes: the follower looks again
  /// (`open::follow`), which otherwise waits here with none open.
  opened: Arc<tokio::sync::Notify>,
  /// The looks it took.
  #[cfg(test)]
  looks: std::sync::atomic::AtomicUsize,
  /// Who could not be asked for a member's records, when their removal was
  /// shown (`change`).
  swept: Mutex<HashMap<(SpaceId, MemberId), Vec<MemberLine>>>,
  /// The spaces being left now.
  departing: Mutex<std::collections::HashSet<SpaceId>>,
  /// Held over a publication (and a draft's removal).
  publishing: Mutex<()>,
}

impl Drop for Spaces {
  fn drop(&mut self) {
    self.opened.notify_one();
  }
}

impl Spaces {
  /// `space` under `root`, open: the one handle every user of it in this
  /// process shares.
  pub(crate) fn entry(&self, root: &Path, space: SpaceId) -> Result<Arc<Mutex<SpaceEntry>>> {
    if let Ok(e) = self.manager.space_entry(&space) {
      return Ok(e);
    }
    let _one = self.opening.lock().expect("opening lock");
    if let Ok(e) = self.manager.space_entry(&space) {
      return Ok(e);
    }
    let open = Open::new(root, space, String::new())?;
    let dir = open.dir.join("store");
    let store = Store::open_with(&dir, Caps::default(), kept(root, space)?).map_err(failed)?;
    // Its index is kept elsewhere: one an earlier build made here is not
    // read any more.
    for f in ["index.sqlite", "index.sqlite-wal", "index.sqlite-shm"] {
      let _ = std::fs::remove_file(dir.join(f));
    }
    Ok(self.manager.register(SpaceEntry {
      store,
      member: open.member,
      log: open.log()?,
      device_key: open.device()?,
      member_key: Some(open.key("member.key")?),
    }))
  }
}

/// Who a member is, as shown.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MemberLine {
  pub id: String,
  pub name: String,
  /// A machine of the space, not a person.
  pub machine: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SpaceLine {
  pub id: String,
  pub name: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SpaceInfo {
  pub id: String,
  pub name: String,
  pub you: MemberLine,
  pub members: Vec<MemberLine>,
  /// The IDs of those who are admins.
  pub admins: Vec<String>,
  /// Who left, and who was removed.
  pub gone: Vec<Gone>,
  /// This node is leaving it, and waits for a member to be told.
  pub leaving: bool,
  pub notes: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Gone {
  pub member: MemberLine,
  /// By an admin; else by their own word.
  pub removed: bool,
}

/// Said where a space is made or joined.
pub const EXPERIMENTAL: &str = "Spaces are experimental: for people you trust. If their format \
                                changes, a space may have to be made again.";

/// What would be published, exactly, or was.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Preview {
  pub draft: String,
  pub space: String,
  pub destination: String,
  pub member: MemberLine,
  /// `post` or `attempt`.
  pub kind: String,
  pub title: Option<String>,
  pub text: String,
  pub commit: Option<String>,
  pub reply_to: Option<String>,
  pub claimed_at: Option<i64>,
  pub roster: Vec<MemberLine>,
  pub notice: String,
  pub findings: Vec<Finding>,
  /// Secret values replaced when it was frozen.
  pub redactions: usize,
  /// What `publish` takes to publish this, as shown.
  pub confirm: String,
  /// The record it became.
  pub published: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Published {
  pub record: String,
  pub space: String,
  pub destination: String,
  /// It was published by an earlier call.
  pub already: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Hit {
  pub record: String,
  pub author: MemberLine,
  pub title: Option<String>,
  pub excerpt: String,
  pub marks: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Record {
  pub record: String,
  pub author: MemberLine,
  pub kind: String,
  /// `here`, or why it cannot be read.
  pub state: String,
  pub title: Option<String>,
  pub text: Option<String>,
  pub commit: Option<String>,
  pub reply_to: Option<String>,
  pub claimed_at: Option<i64>,
  pub marks: Vec<String>,
  pub replies: Vec<Hit>,
}

#[derive(Serialize, Deserialize)]
struct Local {
  name: String,
}

#[derive(Serialize, Deserialize)]
struct Draft {
  space: String,
  kind: u16,
  /// The frozen bytes: what was reviewed is what is published.
  payload: Payload,
  redactions: usize,
  published: Option<String>,
}

fn failed(e: stitch_space::store::Error) -> Error {
  Error::Config(format!("space: {e}"))
}

fn refuse<T>(why: impl Into<String>) -> Result<T> {
  Err(Error::Config(why.into()))
}

/// What is this node's alone about a space's store, where nothing but the
/// node writes: the secret its remembered signature checks are keyed with
/// (one for all, made once), and its index's directory.
fn kept(root: &Path, space: SpaceId) -> Result<Kept> {
  static ONE: Mutex<()> = Mutex::new(());
  let _one = ONE.lock().expect("secret lock");
  let path = root.with_file_name("identity").join("spaces-store.secret");
  let read = || {
    std::fs::read(&path)
      .ok()
      .and_then(|b| <[u8; 32]>::try_from(b).ok())
  };
  let secret = match read() {
    Some(s) => s,
    None => {
      // None yet, or cut short: checks keyed with another are made again.
      let made: [u8; 32] = random();
      let tmp = path.with_extension("tmp");
      let _ = std::fs::remove_file(&tmp);
      stitch_sig::create_private(&tmp, &made).map_err(|e| Error::Config(e.to_string()))?;
      std::fs::rename(&tmp, &path).map_err(io(&path))?;
      made
    }
  };
  let index = root.with_file_name("spaces-index").join(space.to_string());
  private_dir(&index)?;
  Ok(Kept {
    secret: Some(secret),
    index: Some(index),
  })
}

fn root(s: &Shared) -> PathBuf {
  s.data.join("spaces")
}

fn io(path: &Path) -> impl FnOnce(std::io::Error) -> Error + '_ {
  move |e| Error::Config(format!("{}: {e}", path.display()))
}

fn private_dir(path: &Path) -> Result<()> {
  let mut b = std::fs::DirBuilder::new();
  b.recursive(true);
  #[cfg(unix)]
  std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
  b.create(path).map_err(io(path))
}

fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
  let tmp = path.with_extension("tmp");
  let _ = std::fs::remove_file(&tmp);
  let bytes = serde_json::to_vec(value).map_err(|e| Error::Config(e.to_string()))?;
  stitch_sig::create_private(&tmp, &bytes).map_err(|e| Error::Config(e.to_string()))?;
  std::fs::rename(&tmp, path).map_err(io(path))
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
  let bytes = std::fs::read(path).map_err(io(path))?;
  serde_json::from_slice(&bytes).map_err(|e| Error::Config(format!("{}: {e}", path.display())))
}

fn random<const N: usize>() -> [u8; N] {
  let mut out = [0; N];
  rand::fill(&mut out[..]);
  out
}

fn hex(bytes: &[u8]) -> String {
  data_encoding::HEXLOWER.encode(bytes)
}

fn now() -> i64 {
  jiff::Timestamp::now().as_second()
}

fn short(id: &MemberId) -> String {
  id.to_string()[..12].to_owned()
}

/// Every space kept here: its ID and the name it has here.
fn all(root: &Path) -> Result<Vec<(SpaceId, String)>> {
  let entries = match std::fs::read_dir(root) {
    Ok(e) => e,
    Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
    Err(e) => return Err(io(root)(e)),
  };
  let mut out = Vec::new();
  for e in entries {
    let e = e.map_err(io(root))?;
    let name = e.file_name();
    let Some(id) = name
      .to_str()
      .and_then(|n| data_encoding::HEXLOWER.decode(n.as_bytes()).ok())
      .and_then(|b| b.try_into().ok())
      .map(SpaceId)
    else {
      continue;
    };
    let named = e.path().join("local/space.json");
    // What is left of one taken off.
    if !named.exists() {
      continue;
    }
    let local: Local = read_json(&named)?;
    out.push((id, local.name));
  }
  out.sort_by(|a, b| (&a.1, a.0).cmp(&(&b.1, b.0)));
  Ok(out)
}

/// The space `what` names: its name here, or the start of its ID.
fn resolve(root: &Path, what: &str) -> Result<(SpaceId, String)> {
  let spaces = all(root)?;
  let mut hits: Vec<_> = spaces.iter().filter(|(_, n)| n == what).collect();
  if hits.is_empty() && what.len() >= MIN_PREFIX {
    hits = spaces
      .iter()
      .filter(|(id, _)| id.to_string().starts_with(what))
      .collect();
  }
  match hits.as_slice() {
    [one] => Ok((one.0, one.1.clone())),
    [] => refuse(format!("no space `{what}` here (`stitch space ls`)")),
    _ => refuse(format!(
      "`{what}` names several spaces: use more of the ID (`stitch space ls`)"
    )),
  }
}

/// One space, open: what an operation on it needs.
struct Open {
  id: SpaceId,
  name: String,
  dir: PathBuf,
  member: MemberId,
}

impl Open {
  fn new(root: &Path, id: SpaceId, name: String) -> Result<Open> {
    let dir = root.join(id.to_string());
    let mut open = Open {
      id,
      name,
      dir,
      member: MemberId([0; 16]),
    };
    open.member = Signer::new(id, &open.key("member.key")?, 0).member;
    Ok(open)
  }

  fn log(&self) -> Result<LogId> {
    read_json::<[u8; 16]>(&self.dir.join("local/log")).map(LogId)
  }

  fn key(&self, name: &str) -> Result<SecretBundle> {
    SecretBundle::load_or_create(&existing(&self.dir.join("local").join(name))?)
      .map_err(|e| Error::Config(e.to_string()))
  }

  fn device(&self) -> Result<SecretBundle> {
    self.key("device.key")
  }
}

/// A key that is gone is never made again here: it would be another's.
fn existing(path: &Path) -> Result<PathBuf> {
  if path.is_file() {
    Ok(path.to_owned())
  } else {
    refuse(format!("{}: the key is not there", path.display()))
  }
}

fn member_line(store: &Store, id: MemberId) -> MemberLine {
  let member = store.roster().members.get(&id);
  MemberLine {
    id: short(&id),
    name: member.map(|m| m.name.clone()).unwrap_or_default(),
    machine: member.is_some_and(|m| !m.kind.is_person()),
  }
}

fn members(store: &Store) -> Vec<MemberLine> {
  store
    .roster()
    .members
    .iter()
    .filter(|(_, m)| m.status == Status::Member)
    .map(|(id, _)| member_line(store, *id))
    .collect()
}

fn check_name(what: &str, name: &str) -> Result<()> {
  if name.is_empty()
    || name.len() > MAX_NAME
    || name.trim() != name
    || name.chars().any(char::is_control)
  {
    return refuse(format!(
      "{what}: 1 to {MAX_NAME} bytes, no control characters, no space at either end"
    ));
  }
  Ok(())
}

fn create(s: &Shared, name: &str, as_name: &str) -> Result<SpaceInfo> {
  check_name("the space's name", name)?;
  check_name("your name in it", as_name)?;
  if s.vault.redact(name) != name || s.vault.redact(as_name) != as_name {
    return refuse("a name holds a secret's value");
  }
  let root = root(s);
  if all(&root)?.iter().any(|(_, n)| n == name) {
    return refuse(format!("there is a space `{name}` here already"));
  }
  private_dir(&root)?;
  // Made beside, then renamed: what is under an ID is whole.
  let tmp = root.join(format!(".new-{}", hex(&random::<8>())));
  let local = tmp.join("local");
  private_dir(&local.join("drafts"))?;
  let made = (|| {
    let keys = |f: &str| {
      SecretBundle::load_or_create(&local.join(f)).map_err(|e| Error::Config(e.to_string()))
    };
    let key = keys("member.key")?;
    let device = keys("device.key")?;
    let log = LogId(random());
    write_json(&local.join("log"), &log.0)?;
    write_json(&local.join("space.json"), &Local { name: name.into() })?;
    let genesis = found(&key, as_name, random(), now());
    let id = SpaceId::of_genesis(genesis.hash());
    let mut store = Store::create_with(
      &tmp.join("store"),
      &genesis,
      Caps::default(),
      kept(&root, id)?,
    )
    .map_err(failed)?;
    let id = store.space();
    let signer = Signer::new(id, &key, now());
    let delegation = signer.sign(&signer.delegation(log, device.public()));
    store.ingest_statements(&[delegation]).map_err(failed)?;
    Ok::<_, Error>(id)
  })();
  let id = match made {
    Ok(id) => id,
    Err(e) => {
      let _ = std::fs::remove_dir_all(&tmp);
      return Err(e);
    }
  };
  let dir = root.join(id.to_string());
  std::fs::rename(&tmp, &dir).map_err(io(&dir))?;
  show(s, &id.to_string())
}

fn show(s: &Shared, space: &str) -> Result<SpaceInfo> {
  let root = root(s);
  let (id, name) = resolve(&root, space)?;
  let open = Open::new(&root, id, name)?;
  let entry = s.spaces.entry(&root, id)?;
  let entry = entry.lock().expect("space lock");
  let store = &entry.store;
  let roster = store.roster();
  let members = members(store);
  let mut notes = Vec::new();
  if members.len() == 1 {
    notes.push("Only you. Nothing shared.".to_owned());
  }
  let leaving = change::leaving(&root, id);
  let admin = roster.admins.contains_key(&open.member);
  let me = member_line(store, open.member).name;
  if leaving {
    notes.push(format!(
      "You are leaving it: it goes from here once another member is told (`stitch space leave \
       \"{}\"` tries now; with `--forget`, it goes now and nobody is told).",
      open.name
    ));
  }
  if roster.frozen() {
    notes.push(
      "Its admins removed each other, so nobody is one: nobody can change who is in it, and it \
       syncs no more. What is here stays readable. Go on in a new space (`stitch space create`)."
        .to_owned(),
    );
  } else {
    let lapsed: Vec<String> = roster
      .members
      .values()
      .filter(|m| m.status == Status::Member && !m.active)
      .map(|m| m.name.clone())
      .collect();
    let settle = if admin {
      format!("`stitch space admin add \"{}\" {me}` settles it", open.name)
    } else {
      "an admin settles it, with any change of the admins".to_owned()
    };
    if roster.forked() {
      notes.push(format!(
        "Admins changed it apart from each other, and only those both list are one now: {settle}."
      ));
    }
    if !lapsed.is_empty() {
      notes.push(format!(
        "Cut off, since who let them in is no admin any more: {}. For now {settle}.",
        lapsed.join(", ")
      ));
    }
    let people =
      |m: &&stitch_space::trust::Member| m.status == Status::Member && m.kind.is_person();
    if roster.admins.len() == 1 && roster.members.values().filter(people).count() > 1 {
      let only = roster
        .admins
        .keys()
        .next()
        .map(|m| member_line(store, *m).name);
      notes.push(if admin {
        format!(
          "You are its only admin: if your key is lost, nobody can let people in or out. Make a \
           second one: stitch space admin add \"{}\" <member>",
          open.name
        )
      } else {
        format!(
          "{} is its only admin: if their key is lost, nobody can let people in or out. Ask them \
           to make a second one.",
          only.unwrap_or_default()
        )
      });
    }
  }
  if !roster.newer.is_empty() {
    notes.push("A newer version of Stitch is in use here: some of it is not shown.".to_owned());
  }
  Ok(SpaceInfo {
    id: id.to_string(),
    name: open.name,
    you: member_line(store, open.member),
    members,
    admins: roster.admins.keys().map(short).collect(),
    gone: roster
      .members
      .iter()
      .filter(|(_, m)| m.status != Status::Member)
      .map(|(id, m)| Gone {
        member: member_line(store, *id),
        removed: m.status == Status::Removed,
      })
      .collect(),
    leaving,
    notes,
  })
}

/// The record of a standing contribution `what` starts.
fn record_of(store: &Store, what: &str) -> Result<RecordHash> {
  let what = what.to_ascii_lowercase();
  if what.len() < MIN_PREFIX || what.len() > 64 || !what.bytes().all(|b| b.is_ascii_hexdigit()) {
    return refuse(format!(
      "`{what}`: a record is named by {MIN_PREFIX} to 64 hex digits of its ID"
    ));
  }
  // The IDs are ordered: those with a prefix are one range.
  let bound = |fill: char| {
    let full: String = what
      .chars()
      .chain(std::iter::repeat(fill))
      .take(64)
      .collect();
    let bytes = data_encoding::HEXLOWER
      .decode(full.as_bytes())
      .expect("hex");
    RecordHash(bytes.try_into().expect("32 bytes"))
  };
  let hits = store
    .contributions_between(&bound('0'), &bound('f'), 2)
    .map_err(failed)?;
  match hits.as_slice() {
    [one] => Ok(*one),
    [] => refuse(format!("no record `{what}` in this space")),
    _ => refuse(format!(
      "`{what}` names several records: use more of the ID"
    )),
  }
}

/// A standing record's header and marks.
fn standing(store: &Store, record: &RecordHash) -> Result<(Header, Marks)> {
  store
    .record(record)
    .map_err(failed)?
    .ok_or_else(|| Error::Config(format!("{record} is not in this space")))
}

fn kind_name(k: u16) -> String {
  match k {
    kind::POST => "post".into(),
    kind::ATTEMPT => "attempt".into(),
    kind::THREAD => "conversation".into(),
    kind::MESSAGE => "message".into(),
    k => format!("kind {k}"),
  }
}

#[allow(clippy::too_many_arguments)]
fn draft(
  s: &Shared,
  space: &str,
  text: &str,
  title: Option<&str>,
  reply_to: Option<&str>,
  attempt: bool,
  commit: Option<&str>,
) -> Result<Preview> {
  let root = root(s);
  let (id, name) = resolve(&root, space)?;
  let open = Open::new(&root, id, name)?;
  change::stays(&root, id)?;
  if text.trim().is_empty() {
    return refuse("nothing to publish: the text is empty");
  }
  let mut redactions = 0;
  let mut redact = |t: &str| {
    let out = s.vault.redact(t);
    redactions += usize::from(out != t);
    out
  };
  let mut post = Post::text(&redact(text));
  post.title = title.filter(|t| !t.is_empty()).map(&mut redact);
  post.commit = commit.filter(|t| !t.is_empty()).map(&mut redact);
  post.claimed_at = Some(now());
  if let Some(to) = reply_to {
    let entry = s.spaces.entry(&root, id)?;
    let entry = entry.lock().expect("space lock");
    let store = &entry.store;
    let to = record_of(store, to)?;
    if standing(store, &to)?.1.content != Content::Shown {
      return refuse("what it replies to was withdrawn or erased");
    }
    post.replies_to = Some(to);
  }
  let payload = Payload {
    salt: random(),
    bytes: post.encode(),
  };
  if !payload.is(&payload.reference()) {
    return refuse(format!(
      "too long: {} KB at most, nothing is cut off",
      stitch_space::envelope::MAX_PAYLOAD >> 10
    ));
  }
  let draft = Draft {
    space: id.to_string(),
    kind: if attempt { kind::ATTEMPT } else { kind::POST },
    payload,
    redactions,
    published: None,
  };
  let draft_id = hex(&random::<8>());
  let entry = s.spaces.entry(&root, id)?;
  let (preview, _) = frozen(
    s,
    &entry.lock().expect("space lock").store,
    &open,
    &draft_id,
    &draft,
  )?;
  write_json(&open.dir.join("local/drafts").join(&draft_id), &draft)?;
  Ok(preview)
}

/// The draft `id` of whatever space has it.
fn load(root: &Path, id: &str) -> Result<(Open, PathBuf, Draft)> {
  if id.len() != 16 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
    return refuse(format!("`{id}` is not a draft's ID"));
  }
  for (space, name) in all(root)? {
    let path = root.join(space.to_string()).join("local/drafts").join(id);
    if path.is_file() {
      let draft: Draft = read_json(&path)?;
      if draft.space != space.to_string() {
        return refuse("that draft is another space's");
      }
      return Ok((Open::new(root, space, name)?, path, draft));
    }
  }
  refuse(format!("no draft `{id}` here"))
}

/// The draft as it would go out now, by `store` as it stands: refused
/// when it cannot, and with a token that changes with anything a person
/// was shown.
fn frozen(
  s: &Shared,
  store: &Store,
  open: &Open,
  draft_id: &str,
  draft: &Draft,
) -> Result<(Preview, Written)> {
  let post = Post::decode(&draft.payload.bytes)
    .ok_or_else(|| Error::Config("the draft cannot be read: make a new one".into()))?;
  let fields = [
    ("title", post.title.as_deref()),
    ("text", Some(post.text.as_str())),
    ("commit", post.commit.as_deref()),
  ];
  let fields: Vec<(&str, &str)> = fields
    .into_iter()
    .filter_map(|(at, t)| Some((at, t?)))
    .collect();
  if fields.iter().any(|(_, t)| s.vault.redact(t) != *t) {
    return refuse("a secret's value is in this draft now: make a new one");
  }
  let findings = crate::share::scan_fields(&fields, &ScanContext::of(s));
  let roster = store.roster();
  if !roster.members.get(&open.member).is_some_and(|m| m.active) {
    return refuse("you cannot publish in this space now: not an active member");
  }
  // The roster as this node knows it: an admission or a removal moves no
  // head, so the members are named one by one.
  let known: BTreeMap<String, (String, bool, bool)> = roster
    .members
    .iter()
    .map(|(id, m)| {
      (
        id.to_string(),
        (m.name.clone(), m.status == Status::Member, m.active),
      )
    })
    .collect();
  let heads: Vec<String> = roster.heads.iter().map(|h| hex(&h.0)).collect();
  // The entry as it would be written: its ID covers the kind, the
  // payload's reference, the roster head and the log's place.
  let entry = store
    .draft(open.member, open.log()?, draft.kind, &draft.payload)
    .map_err(failed)?;
  let bound = serde_json::to_vec(&(
    open.id.to_string(),
    &open.name,
    open.member.to_string(),
    draft_id,
    draft.kind,
    "full history",
    &draft.payload,
    entry.hash.to_string(),
    heads,
    known,
    &findings,
  ))
  .map_err(|e| Error::Config(e.to_string()))?;
  let confirm = hex(&blake3::derive_key("stitch space approval 1", &bound));
  let preview = Preview {
    draft: draft_id.to_owned(),
    space: open.id.to_string(),
    destination: open.name.clone(),
    member: member_line(store, open.member),
    kind: kind_name(draft.kind),
    title: post.title,
    text: post.text,
    commit: post.commit,
    reply_to: post.replies_to.map(|h| h.to_string()),
    claimed_at: post.claimed_at,
    roster: members(store),
    notice: HISTORY.to_owned(),
    findings,
    redactions: draft.redactions,
    confirm,
    published: draft.published.clone(),
  };
  Ok((preview, entry))
}

fn publish(s: &Shared, draft_id: &str, confirm: &str) -> Result<Published> {
  let root = root(s);
  // One publication at a time: two calls for one draft must not both see
  // it unpublished.
  let _one = s.spaces.publishing.lock().expect("publishing lock");
  let (open, path, mut draft) = load(&root, draft_id)?;
  change::stays(&root, open.id)?;
  let done = |record: String, already| Published {
    record,
    space: open.id.to_string(),
    destination: open.name.clone(),
    already,
  };
  if let Some(record) = &draft.published {
    return Ok(done(record.clone(), true));
  }
  let log = open.log()?;
  let device = open.device()?;
  let entry = s.spaces.entry(&root, open.id)?;
  // One lock from the check to the append: nothing comes in between.
  let mut entry = entry.lock().expect("space lock");
  let store = &mut entry.store;
  let appended = store
    .own_entry(open.member, log, &draft.payload.reference())
    .map_err(failed)?;
  let record = match appended {
    // Appended by a call that did not finish: the approval is spent.
    Some(record) => record,
    None => {
      let (preview, entry) = frozen(s, store, &open, draft_id, &draft)?;
      if preview.confirm != confirm {
        return refuse(
          "what was approved is not what would be published now (the draft, the space, its \
           members or your log changed): preview it again",
        );
      }
      store
        .publish(&entry, Some(&draft.payload), &[])
        .map_err(failed)?
    }
  };
  if store.record(&record).map_err(failed)?.is_none() {
    store.seal(open.member, log, &device).map_err(failed)?;
  }
  if store.record(&record).map_err(failed)?.is_none() {
    return refuse("written, but the space does not take it: it is not published");
  }
  draft.published = Some(record.to_string());
  write_json(&path, &draft)?;
  Ok(done(record.to_string(), appended.is_some()))
}

fn marks(m: &Marks) -> Vec<String> {
  [
    (m.forked, "forked"),
    (m.disowned, "disowned"),
    (m.newer, "newer"),
  ]
  .into_iter()
  .filter(|(on, _)| *on)
  .map(|(_, w)| w.to_owned())
  .collect()
}

fn post_of(store: &Store, record: &RecordHash) -> Result<(String, Option<Post>)> {
  let reading = store.read(record).map_err(failed)?;
  Ok(match reading {
    Some(Reading::Here(p)) => match Post::decode(&p.bytes) {
      Some(post) => ("here".into(), Some(post)),
      None => ("in a form this build cannot read".into(), None),
    },
    Some(Reading::NotFetched) | None => ("not fetched".into(), None),
    Some(Reading::Unavailable) => ("unavailable".into(), None),
    Some(Reading::Withdrawn { .. }) => ("hidden by its author".into(), None),
    Some(Reading::Erased { .. }) => ("erased".into(), None),
  })
}

fn hit(store: &Store, record: &RecordHash) -> Result<Hit> {
  let (state, post) = post_of(store, record)?;
  let (header, m) = standing(store, record)?;
  let author = member_line(store, header.member);
  let excerpt = post.as_ref().map_or(state, |p| {
    let mut e: String = p.text.chars().take(EXCERPT).collect();
    if e.len() < p.text.len() {
      e.push('…');
    }
    e
  });
  Ok(Hit {
    record: record.to_string(),
    author,
    title: post.and_then(|p| p.title),
    excerpt,
    marks: marks(&m),
  })
}

fn search(s: &Shared, space: &str, query: &str, limit: usize) -> Result<Vec<Hit>> {
  let root = root(s);
  let (id, _) = resolve(&root, space)?;
  let entry = s.spaces.entry(&root, id)?;
  let entry = entry.lock().expect("space lock");
  let store = &entry.store;
  let found = store
    .search(query, limit.clamp(1, MAX_HITS))
    .map_err(failed)?;
  found.iter().map(|r| hit(store, r)).collect()
}

fn read(s: &Shared, space: &str, record: &str) -> Result<Record> {
  let root = root(s);
  let (id, _) = resolve(&root, space)?;
  let entry = s.spaces.entry(&root, id)?;
  let entry = entry.lock().expect("space lock");
  let store = &entry.store;
  let record = record_of(store, record)?;
  let (header, m) = standing(store, &record)?;
  let (state, post) = post_of(store, &record)?;
  let replies = store
    .replies(&record, MAX_HITS)
    .map_err(failed)?
    .iter()
    .map(|r| hit(store, r))
    .collect::<Result<_>>()?;
  let post = post.unwrap_or_default();
  let here = state == "here";
  Ok(Record {
    record: record.to_string(),
    author: member_line(store, header.member),
    kind: kind_name(header.kind),
    state,
    title: post.title,
    text: here.then_some(post.text),
    commit: post.commit,
    reply_to: post.replies_to.map(|h| h.to_string()),
    claimed_at: post.claimed_at,
    marks: marks(&m),
    replies,
  })
}

fn discard(s: &Shared, draft_id: &str) -> Result<String> {
  let _one = s.spaces.publishing.lock().expect("publishing lock");
  let (_, path, _) = load(&root(s), draft_id)?;
  std::fs::remove_file(&path).map_err(io(&path))?;
  Ok(draft_id.to_owned())
}

fn line<T: Serialize>(v: T) -> Result<String> {
  serde_json::to_string(&v).map_err(|e| Error::Config(e.to_string()))
}

/// At the node's start: the spaces' endpoint and the follower of the
/// threads open to them. On a phone nothing, not even a look, with no
/// space; what makes one, or opens a thread, starts them.
pub(crate) fn start(s: &Arc<Shared>) {
  let _ = s.spaces.node.set(Arc::downgrade(s));
  let place = place(s);
  let any = || std::fs::read_dir(&place.root).is_ok_and(|mut d| d.next().is_some());
  if cfg!(mobile) && !any() {
    return;
  }
  open::load(s);
  tokio::spawn(net::start(s.spaces.clone(), place));
  open::start(s);
}

/// Where the spaces and their endpoint's key are on this node.
pub(crate) fn place(s: &Shared) -> net::Place {
  net::Place {
    root: root(s),
    key: s.data.join("identity/spaces-endpoint.key"),
    local: s.config.discovery.as_deref() == Some("local"),
  }
}

/// `Request::Space`, for the user (the caller checked that it is them):
/// one JSON line.
pub(crate) async fn request(s: &Arc<Shared>, op: SpaceOp) -> Result<String> {
  // An embedded node binds nothing, and has no spaces.
  s.need_net()?;
  let place = place(s);
  match op {
    SpaceOp::Invite { space, machine } => {
      line(net::invite(&s.spaces, &place, &space, machine).await?)
    }
    SpaceOp::Requests { space } => line(net::requests(&s.spaces, &place, space.as_deref())?),
    SpaceOp::Admit {
      request,
      yes,
      can_act,
    } => line(net::admit(&s.spaces, &request, yes, can_act)?),
    SpaceOp::Join {
      ticket,
      name,
      as_name,
    } => line(net::join(&s.spaces, &place, &ticket, name.as_deref(), &as_name).await?),
    SpaceOp::Joined { join } => line(net::joined(&s.spaces, &join).await?),
    SpaceOp::Sync { space } => line(net::sync(&s.spaces, &place, &space).await?),
    SpaceOp::Change { space, change } => {
      line(change::preview(&s.spaces, &place, &space, change).await?)
    }
    SpaceOp::Make {
      space,
      change,
      confirm,
    } => line(change::apply(&s.spaces, &place, &space, change, &confirm).await?),
    op => {
      let created = matches!(op, SpaceOp::Create { .. });
      let changes = matches!(
        op,
        SpaceOp::Publish { .. }
          | SpaceOp::Apply { .. }
          | SpaceOp::Open { .. }
          | SpaceOp::Say { .. }
      );
      let s2 = s.clone();
      let out = tokio::task::spawn_blocking(move || serve(&s2, op))
        .await
        .map_err(|e| Error::Config(e.to_string()))??;
      if created {
        // The space is made whether or not others can reach it yet.
        net::start(s.spaces.clone(), place).await;
      }
      if changes {
        net::changed(&s.spaces);
      }
      Ok(out)
    }
  }
}

/// The operations that are this node's alone.
fn serve(s: &Arc<Shared>, op: SpaceOp) -> Result<String> {
  match op {
    SpaceOp::Create { name, as_name } => line(create(s, &name, &as_name)?),
    SpaceOp::List => line(
      all(&root(s))?
        .into_iter()
        .map(|(id, name)| SpaceLine {
          id: id.to_string(),
          name,
        })
        .collect::<Vec<_>>(),
    ),
    SpaceOp::Show { space } => line(show(s, &space)?),
    SpaceOp::Draft {
      space,
      text,
      title,
      reply_to,
      attempt,
      commit,
    } => line(draft(
      s,
      &space,
      &text,
      title.as_deref(),
      reply_to.as_deref(),
      attempt,
      commit.as_deref(),
    )?),
    SpaceOp::Preview { draft } => {
      let root = root(s);
      let (open, _, d) = load(&root, &draft)?;
      let entry = s.spaces.entry(&root, open.id)?;
      let entry = entry.lock().expect("space lock");
      let store = &entry.store;
      line(frozen(s, store, &open, &draft, &d)?.0)
    }
    SpaceOp::Publish { draft, confirm } => line(publish(s, &draft, &confirm)?),
    SpaceOp::Discard { draft } => line(discard(s, &draft)?),
    SpaceOp::Search {
      space,
      query,
      limit,
    } => line(search(s, &space, &query, limit)?),
    SpaceOp::Read { space, record } => line(read(s, &space, &record)?),
    SpaceOp::Act { space, act, record } => {
      line(acts::preview(&s.spaces, &root(s), &space, act, &record)?)
    }
    SpaceOp::Apply {
      space,
      act,
      record,
      confirm,
    } => line(acts::apply(
      &s.spaces,
      &root(s),
      &space,
      act,
      &record,
      &confirm,
    )?),
    SpaceOp::Open {
      space,
      thread,
      history,
      answer,
    } => line(open::share(s, &space, &thread, history, answer)?),
    SpaceOp::Answer { thread, on } => line(open::answers(s, &thread, on)?),
    SpaceOp::Say {
      space,
      thread,
      text,
    } => line(say::say(s, &space, &thread, &text)?),
    SpaceOp::Close { thread } => line(open::close(s, &thread)?),
    SpaceOp::Threads { space } => line(open::threads(&s.spaces, &root(s), &space)?),
    SpaceOp::Thread {
      space,
      thread,
      from,
      limit,
    } => line(open::read(
      &s.spaces,
      &root(s),
      &space,
      &thread,
      from,
      limit.clamp(1, 500),
    )?),
    SpaceOp::Hidden { space } => line(acts::hidden(&s.spaces, &root(s), &space)?),
    SpaceOp::Invite { .. }
    | SpaceOp::Requests { .. }
    | SpaceOp::Admit { .. }
    | SpaceOp::Join { .. }
    | SpaceOp::Joined { .. }
    | SpaceOp::Sync { .. }
    | SpaceOp::Change { .. }
    | SpaceOp::Make { .. } => unreachable!("answered by `request`"),
  }
}
