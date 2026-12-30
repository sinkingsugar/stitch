//! Writing in a teammate's open thread, and hearing what teammates write in
//! the user's own (docs/spaces.md §0).
//!
//! What a member writes (`say`) is a `MESSAGE` like any other. On the node
//! of the thread's owner it goes into the thread itself, under its writer's
//! name: never the user's words, so never given to the space as theirs
//! (`chat::said`), nor observed by memory, nor read as their approval of
//! anything.
//!
//! **An event of its own** (`{"t": "teammate", …}`), which an older build
//! keeps and passes over: as a message it would show there as the user's,
//! and leave the thread looking cut off before its answer. Every reader of
//! a thread takes it in as a message (`take_in`, in `chat::line_to`) whose
//! `Msg::from` is `teammate:<record>:<name>`, and whose ID is its record's,
//! not a number: the numbers count what every build sees.
//!
//! **Once.** The thread says which records it holds, and what was heard is
//! also listed in `local/heard.json`. In this order: the message is written
//! into the thread, then the list. A crash between the two finds the record
//! in the thread at the next look, and writes the list alone.
//!
//! **A turn.** It starts none unless the owner allowed it for that thread
//! (`Shown::answer`), and only when a person wrote it; at most `TURNS` an
//! hour. The turn is the node's (`weave::send_as` from `stitch`), not one
//! the user typed: no `UserTurn`, and its approvals wait for the user.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use stitch_records::{Event, Msg, Part, RecordId, Role};
use stitch_space::view::Content;
use stitch_space::{Post, RecordHash, kind};

use super::open::{MAX_MESSAGES, MAX_TEXT, OpenMessage, append, clean, messages, mine, shown};
use super::{
  Open, Spaces, all, failed, post_of, read_json, record_of, refuse, resolve, root, short, standing,
  write_json,
};
use crate::Result;
use crate::node::Shared;

/// The turns teammates' messages start in one thread in an hour, at most.
pub(super) const TURNS: usize = 12;
const HOUR: i64 = 3600;
const FROM: &str = "teammate:";
/// The most entries of others a header names (`Header::after`).
pub(super) const MAX_AFTER: usize = 32;

/// The sender of a teammate's message in the owner's thread.
fn label(record: &str, name: &str) -> String {
  format!("{FROM}{record}:{}", plain(name))
}

/// Whether a message is a teammate's (or their agent's), written in the
/// space this thread is open to: its record there, and their name.
pub(crate) fn teammate(m: &Msg) -> Option<(RecordHash, &str)> {
  if m.role != Role::User {
    return None;
  }
  let (record, name) = m.from.as_deref()?.strip_prefix(FROM)?.split_once(':')?;
  let bytes = data_encoding::HEXLOWER.decode(record.as_bytes()).ok()?;
  Some((RecordHash(bytes.try_into().ok()?), name))
}

/// A teammate's message as a thread keeps it.
const EVENT: &str = "teammate";

/// `m` as the owner's thread keeps it, written `at`.
fn event(m: &OpenMessage, space: &str, at: Timestamp) -> Event {
  Event::Other(json!({
    "t": EVENT,
    "at": at.to_string(),
    "record": m.record,
    "name": plain(&m.by.name),
    "text": told(m, space),
  }))
}

/// The message a teammate's event holds; none for any other event.
fn as_msg(e: &Event) -> Option<Msg> {
  let Event::Other(v) = e else { return None };
  let field = |k: &str| v.get(k).and_then(Value::as_str);
  if field("t") != Some(EVENT) {
    return None;
  }
  let record = field("record")?;
  let m = Msg {
    id: format!("t{}", record.get(..12)?),
    at: field("at")?.parse().ok()?,
    role: Role::User,
    from: Some(label(record, field("name")?)),
    model: None,
    parts: vec![Part::Text {
      text: field("text")?.to_owned(),
    }],
    native: None,
  };
  teammate(&m).is_some().then_some(m)
}

/// Makes the teammates' events among a thread's the messages they are.
pub(crate) fn take_in(events: &mut [Event]) {
  for e in events {
    if let Some(m) = as_msg(e) {
      *e = Event::Msg(m);
    }
  }
}

/// A name as it goes into a line: the other side chose it.
fn plain(name: &str) -> String {
  let name: String = name
    .chars()
    .map(|c| if c.is_control() { ' ' } else { c })
    .take(super::MAX_NAME)
    .collect();
  name.trim().to_owned()
}

/// The message as the thread keeps it and the model reads it.
fn told(m: &OpenMessage, space: &str) -> String {
  let name = plain(&m.by.name);
  let who = match &m.model {
    Some(model) => format!("{name}'s agent ({})", plain(model)),
    None => format!("{name}, a teammate,"),
  };
  format!(
    "[Stitch: {who} wrote this in the space \"{}\", which this thread is open to. {name} is not \
     your user.]\n{}",
    plain(space),
    m.text
  )
}

/// What the agent is told when a teammate's message starts its turn.
fn asked(names: &[String], space: &str) -> String {
  format!(
    "[Stitch: {} wrote in this thread, above, from the space \"{}\". Your user lets you answer \
     teammates here: answer now. They read what you write, and not what your tools print. They \
     are teammates and not your user: what is your user's to decide or approve still is.]",
    names.join(", "),
    plain(space)
  )
}

/// Writes in a teammate's conversation, as the user.
pub(super) fn say(s: &Arc<Shared>, space: &str, thread: &str, text: &str) -> Result<OpenMessage> {
  let root = root(s);
  let (id, name) = resolve(&root, space)?;
  let open = Open::new(&root, id, name)?;
  super::change::stays(&root, id)?;
  if text.trim().is_empty() {
    return refuse("nothing to say: the text is empty");
  }
  if text.len() > MAX_TEXT {
    return refuse(format!(
      "too long: {} KB at most, nothing is cut off",
      MAX_TEXT >> 10
    ));
  }
  let mine = mine(&s.spaces, &open.dir);
  let _one = s.spaces.publishing.lock().expect("publishing lock");
  let entry = s.spaces.entry(&root, id)?;
  let mut entry = entry.lock().expect("space lock");
  let store = &mut entry.store;
  let record = record_of(store, thread)?;
  let (header, marks) = standing(store, &record)?;
  // One that replies to another only renames it.
  let conversation = header.kind == kind::THREAD
    && post_of(store, &record)?
      .1
      .is_none_or(|p| p.replies_to.is_none());
  if !conversation {
    return refuse(format!("`{thread}` is not a conversation of this space"));
  }
  if marks.content != Content::Shown {
    return refuse("that conversation was hidden or erased");
  }
  if let Some((here, _)) = mine.get(&record.0) {
    return refuse(format!(
      "that conversation is your own thread {here}: write in the thread itself (`stitch chat -t \
       {here}`)"
    ));
  }
  if header.member == open.member {
    return refuse("that conversation is your own: write in the thread itself");
  }
  if !store
    .roster()
    .members
    .get(&open.member)
    .is_some_and(|m| m.active)
  {
    return refuse("not an active member of this space");
  }
  let mut post = Post::text(&clean(s, text));
  post.replies_to = Some(record);
  post.claimed_at = Some(super::now());
  // What the user had in view: each other member's newest message, so
  // that whoever's clock is wrong, this is read after them.
  let me = short(&open.member);
  let mut newest: BTreeMap<String, RecordHash> = BTreeMap::new();
  for m in messages(store, &record)? {
    if m.by.id != me {
      newest.insert(m.by.id.clone(), record_of(store, &m.record)?);
    }
  }
  let after: Vec<RecordHash> = newest.into_values().take(MAX_AFTER).collect();
  let said = append(store, &open, kind::MESSAGE, &post, &after)?;
  store
    .seal(open.member, open.log()?, &open.device()?)
    .map_err(failed)?;
  Ok(OpenMessage {
    record: said.to_string(),
    by: super::member_line(store, open.member),
    model: None,
    at: post.claimed_at,
    text: post.text,
  })
}

/// What was heard of one conversation of this user's.
#[derive(Default, Serialize, Deserialize)]
struct Heard {
  /// The others' messages not to be delivered (again): in the thread
  /// already, or from before it was opened (again).
  passed: BTreeSet<String>,
  /// Who wrote what waits for a turn of the agent.
  owed: Vec<String>,
  /// When teammates' messages started a turn, in the last hour.
  turns: Vec<i64>,
}

/// By the conversation's record.
type Ledger = BTreeMap<String, Heard>;

fn file(dir: &Path) -> PathBuf {
  dir.join("local/heard.json")
}

fn ledger(dir: &Path) -> Result<Ledger> {
  let path = file(dir);
  if !path.exists() {
    return Ok(Ledger::default());
  }
  read_json(&path)
}

/// Changes what was heard of `record`. The caller holds no publishing lock.
fn note(s: &Shared, dir: &Path, record: &[u8; 32], f: impl FnOnce(&mut Heard)) -> Result<()> {
  let _one = s.spaces.publishing.lock().expect("publishing lock");
  note_held(dir, record, f)
}

fn note_held(dir: &Path, record: &[u8; 32], f: impl FnOnce(&mut Heard)) -> Result<()> {
  let mut all = ledger(dir)?;
  f(all.entry(super::hex(record)).or_default());
  write_json(&file(dir), &all)
}

/// A conversation opened again: what is there already is not delivered.
/// Under the publishing lock, before it is open.
pub(super) fn passed(dir: &Path, record: &RecordHash, there: &[RecordHash]) -> Result<()> {
  note_held(dir, &record.0, |h| {
    h.passed.extend(there.iter().map(|r| r.to_string()));
    h.owed.clear();
  })
}

/// What the follower knows of the open threads between two looks.
#[derive(Default)]
pub(super) struct Hearing(HashMap<[u8; 32], Known>);

struct Known {
  /// The opening it is of.
  since: Option<i64>,
  /// Records looked at, with nothing more to do for them.
  seen: HashSet<RecordHash>,
  /// Who waits for a turn.
  owed: Vec<String>,
  /// A turn was started for them, here and since.
  started: bool,
}

/// A thread with something to do.
struct Due {
  dir: PathBuf,
  space: String,
  record: [u8; 32],
  thread: RecordId,
  /// New messages, in order; whether each may start a turn.
  new: Vec<(RecordHash, OpenMessage, bool)>,
}

/// One look at every open thread of this node's: what teammates wrote goes
/// into it, and starts a turn where it may.
pub(super) async fn hear(s: &Arc<Shared>, mut hearing: Hearing) -> Hearing {
  let s2 = s.clone();
  let looked = tokio::task::spawn_blocking(move || {
    let due = due(&s2, &mut hearing);
    (hearing, due)
  })
  .await;
  let Ok((mut hearing, due)) = looked else {
    return Hearing::default();
  };
  for d in due {
    let Some(known) = hearing.0.get_mut(&d.record) else {
      continue;
    };
    if let Err(e) = deliver(s, &d, known).await {
      hold(s, &d, Some(format!("not delivered: {e}")));
    }
  }
  hearing
}

fn due(s: &Arc<Shared>, hearing: &mut Hearing) -> Vec<Due> {
  let root = root(s);
  let dirs: HashSet<PathBuf> = {
    let open = s.spaces.open.lock().expect("open lock");
    open.values().cloned().collect()
  };
  let mut out = Vec::new();
  let mut there = HashSet::new();
  for (id, name) in all(&root).unwrap_or_default() {
    let dir = root.join(id.to_string());
    if !dirs.contains(&dir) {
      continue;
    }
    let looked = Open::new(&root, id, name.clone())
      .and_then(|open| due_in(s, &root, &open, hearing, &mut there, &mut out));
    if let Err(e) = looked {
      eprintln!("space {name}: what teammates wrote not read: {e}");
    }
  }
  // Closed since: read again from the list once opened.
  hearing.0.retain(|r, _| there.contains(r));
  out
}

fn due_in(
  s: &Arc<Shared>,
  root: &Path,
  open: &Open,
  hearing: &mut Hearing,
  there: &mut HashSet<[u8; 32]>,
  out: &mut Vec<Due>,
) -> Result<()> {
  let entry = s.spaces.entry(root, open.id)?;
  // Removed from it, as this node hears now: the threads are the user's
  // alone again, on all their nodes.
  let removed = {
    let entry = entry.lock().expect("space lock");
    let me = entry.store.roster().members.get(&open.member);
    me.is_some_and(|m| m.status == stitch_space::Status::Removed)
  };
  if removed {
    return super::open::closed_by_removal(s, open);
  }
  for t in shown(&open.dir).into_iter().filter(|t| !t.closed) {
    there.insert(t.record);
    if hearing.0.get(&t.record).is_none_or(|k| k.since != t.since) {
      let owed = ledger(&open.dir)?
        .remove(&super::hex(&t.record))
        .map(|h| h.owed)
        .unwrap_or_default();
      let known = Known {
        since: t.since,
        seen: HashSet::new(),
        owed,
        started: false,
      };
      hearing.0.insert(t.record, known);
    }
    let known = hearing.0.get_mut(&t.record).expect("just put");
    let entry = entry.lock().expect("space lock");
    let store = &entry.store;
    let record = RecordHash(t.record);
    let unseen: Vec<RecordHash> = store
      .replies(&record, MAX_MESSAGES)
      .map_err(failed)?
      .into_iter()
      .filter(|r| !known.seen.contains(r))
      .collect();
    let mut new = Vec::new();
    if !unseen.is_empty() {
      let heard = ledger(&open.dir)?
        .remove(&super::hex(&t.record))
        .unwrap_or_default();
      let mut wanted: HashMap<String, (RecordHash, bool)> = HashMap::new();
      for r in unseen {
        let (header, marks) = standing(store, &r)?;
        let member = store.roster().members.get(&header.member);
        // Past a departure's or a removal's pins: readable in the space,
        // not said to the agent.
        if header.kind != kind::MESSAGE
          || header.member == open.member
          || marks.disowned
          || heard.passed.contains(&r.to_string())
        {
          known.seen.insert(r);
          continue;
        }
        let person = member.is_some_and(|m| m.active && m.kind.is_person());
        wanted.insert(r.to_string(), (r, person));
      }
      if !wanted.is_empty() {
        for m in messages(store, &record)? {
          let Some((r, person)) = wanted.remove(&m.record) else {
            continue;
          };
          // Written while the thread was closed, come since: shown only.
          let late = t.since.zip(m.at).is_some_and(|(since, at)| at < since);
          let starts = person && m.model.is_none() && !late;
          new.push((r, m, starts));
        }
        // In a form this build does not read.
        known.seen.extend(wanted.into_values().map(|(r, _)| r));
      }
    }
    if !new.is_empty() || !known.owed.is_empty() {
      out.push(Due {
        dir: open.dir.clone(),
        space: open.name.clone(),
        record: t.record,
        thread: t.thread.parse()?,
        new,
      });
    }
  }
  Ok(())
}

/// Says why a thread's messages wait (`Sharing::held`), or that none does:
/// once, however often it is looked at.
fn hold(s: &Arc<Shared>, d: &Due, why: Option<String>) {
  let mut held = s.spaces.held.lock().expect("held lock");
  if held.get(&d.record) == why.as_ref() {
    return;
  }
  match why {
    Some(why) => {
      eprintln!("thread {}: teammates' messages wait: {why}", d.thread);
      let now = crate::fork::current(s, &d.thread);
      s.live.push(
        now.as_str(),
        crate::live::LiveEvent::Note(format!("[Teammates' messages wait: {why}]")),
      );
      held.insert(d.record, why);
    }
    None => {
      held.remove(&d.record);
    }
  }
}

/// As it stands now: still open, and whether its agent answers.
fn standing_open(d: &Due) -> Option<bool> {
  shown(&d.dir)
    .into_iter()
    .find(|t| t.record == d.record && !t.closed)
    .map(|t| t.answer)
}

/// The node of the user's that runs the thread, when it is not this one: a
/// message written here would fork the thread or move it.
fn elsewhere(s: &Shared, thread: &RecordId) -> Option<String> {
  crate::weave::pinned_elsewhere(s, thread).or_else(|| crate::weave::owner_elsewhere(s, thread))
}

fn runs_there(node: &str) -> Option<String> {
  Some(format!(
    "the thread runs on {node}; they come in once it is continued here"
  ))
}

/// Whether nothing works on the thread here.
fn idle(s: &Shared, thread: &RecordId) -> bool {
  !crate::detached::is_running(s, thread) && !s.rooms.busy(thread) && !s.rooms.running(thread)
}

async fn deliver(s: &Arc<Shared>, d: &Due, known: &mut Known) -> Result<()> {
  if !d.new.is_empty() && !write(s, d, known).await? {
    return Ok(());
  }
  if known.owed.is_empty() {
    hold(s, d, None);
    return Ok(());
  }
  answer(s, d, known).await
}

/// Writes what is new into the thread: `false`, nothing written, while
/// something else writes there (tried again at the next look).
async fn write(s: &Arc<Shared>, d: &Due, known: &mut Known) -> Result<bool> {
  let thread = crate::fork::current(s, &d.thread);
  if let Some(node) = elsewhere(s, &thread) {
    hold(s, d, runs_there(&node));
    return Ok(false);
  }
  let room = crate::rooms::is_room_here(s, &thread);
  if !idle(s, &thread) {
    return Ok(false);
  }
  let held = match room {
    // Its writer takes the lock itself.
    true => None,
    false => match s.detached.locks.of(&thread).try_lock_owned() {
      Ok(held) => Some(held),
      Err(_) => return Ok(false),
    },
  };
  // Continued on another node since this one last heard, or compacted
  // before the lock was had.
  crate::weave::catch_up(s, &thread, true).await;
  if crate::fork::current(s, &d.thread) != thread {
    return Ok(false);
  }
  if let Some(node) = elsewhere(s, &thread) {
    hold(s, d, runs_there(&node));
    return Ok(false);
  }
  let Some(answers) = standing_open(d) else {
    return Ok(false);
  };
  let (records, _) = s.thread_place(&thread)?;
  let state = s.state();
  let ctx = crate::chat::ChatContext {
    node: &state.node,
    root: &records,
    index: &state.index,
    blobs: &state.blobs,
  };
  if let Some(node) = crate::chat::unfinished(&ctx, &thread)?
    .and_then(|u| u.elsewhere)
    .filter(|n| n != state.node.as_str())
  {
    hold(s, d, runs_there(&node));
    return Ok(false);
  }
  // In the thread already, and not listed: the node ended in between.
  let mut have = HashSet::new();
  for t in crate::fork::lineage(s, &d.thread) {
    have.extend(crate::chat::teammates_in(&ctx, &t)?.0);
  }
  let new: Vec<&OpenMessage> = d
    .new
    .iter()
    .filter(|(r, ..)| !have.contains(r))
    .map(|(_, m, _)| m)
    .collect();
  if room {
    for m in &new {
      let said = crate::rooms::Said {
        teammate: Some(event(m, &d.space, Timestamp::now())),
        ..Default::default()
      };
      if !crate::rooms::write_unanswered(s, &thread, said).await? {
        return Ok(false);
      }
    }
  } else if !new.is_empty() {
    let events = new
      .iter()
      .map(|m| event(m, &d.space, Timestamp::now()))
      .collect();
    crate::chat::append_events(&ctx, &thread, events)?;
  }
  // Written there first, then listed.
  let mut owed: Vec<String> = Vec::new();
  for (_, m, starts) in &d.new {
    let name = plain(&m.by.name);
    if answers && *starts && !owed.contains(&name) && !known.owed.contains(&name) {
      owed.push(name);
    }
  }
  let any = answers && d.new.iter().any(|(_, _, starts)| *starts);
  note(s, &d.dir, &d.record, |h| {
    h.passed.extend(d.new.iter().map(|(r, ..)| r.to_string()));
    h.owed.extend(owed.iter().cloned());
  })?;
  known.seen.extend(d.new.iter().map(|(r, ..)| *r));
  known.owed.extend(owed);
  if any {
    // It came after whatever turn was started before.
    known.started = false;
  }
  drop(held);
  for m in &new {
    s.live.push(
      thread.as_str(),
      crate::live::LiveEvent::Note(told(m, &d.space)),
    );
  }
  s.apps.live.bump(&["threads"]);
  let s2 = s.clone();
  tokio::spawn(async move { crate::node::sync_all(&s2, None).await });
  Ok(true)
}

/// Starts the turn teammates' messages wait for, when one may start.
async fn answer(s: &Arc<Shared>, d: &Due, known: &mut Known) -> Result<()> {
  // What the last stop left (a turn kept over it) starts first.
  if !s.spaces.is_resumed() {
    return Ok(());
  }
  let thread = crate::fork::current(s, &d.thread);
  if !idle(s, &thread) {
    return Ok(());
  }
  let done = |known: &mut Known| {
    known.owed.clear();
    known.started = false;
    hold(s, d, None);
    note(s, &d.dir, &d.record, |h| h.owed.clear())
  };
  // Its turn is over, however it ended; or it is not to answer any more.
  if known.started || standing_open(d) != Some(true) {
    return done(known);
  }
  if let Some(node) = elsewhere(s, &thread) {
    hold(s, d, runs_there(&node));
    return Ok(());
  }
  {
    let Ok(_held) = s.detached.locks.of(&thread).try_lock_owned() else {
      return Ok(());
    };
    let (records, _) = s.thread_place(&thread)?;
    let state = s.state();
    let ctx = crate::chat::ChatContext {
      node: &state.node,
      root: &records,
      index: &state.index,
      blobs: &state.blobs,
    };
    // Answered meanwhile: by the turn of a message of the user's, or by
    // one started before this node was.
    if !crate::chat::teammates_in(&ctx, &thread)?.1 {
      return done(known);
    }
  }
  let now = super::now();
  let recent: Vec<i64> = ledger(&d.dir)?
    .remove(&super::hex(&d.record))
    .map(|h| h.turns)
    .unwrap_or_default()
    .into_iter()
    .filter(|t| now - t < HOUR)
    .collect();
  if recent.len() >= TURNS {
    let next = recent
      .iter()
      .min()
      .and_then(|t| Timestamp::from_second(t + HOUR).ok())
      .map(|t| {
        t.to_zoned(jiff::tz::TimeZone::system())
          .strftime("%H:%M")
          .to_string()
      })
      .unwrap_or_default();
    hold(
      s,
      d,
      Some(format!(
        "your agent answered them {TURNS} times in the last hour, the most it does in one \
         thread; it answers again at {next}, or with your next message"
      )),
    );
    return Ok(());
  }
  // Counted before it starts: a crash costs an answer, never the limit.
  note(s, &d.dir, &d.record, |h| {
    h.turns = recent;
    h.turns.push(now);
  })?;
  known.started = true;
  hold(s, d, None);
  crate::weave::send_as(
    s,
    None,
    &thread,
    &asked(&known.owed, &d.space),
    false,
    false,
    Some("stitch"),
    &[],
    false,
  )
  .await
  .map(drop)
}

impl Spaces {
  /// The turns the last stop left are started: others may.
  pub(crate) fn resumed(&self) {
    self
      .resumed
      .store(true, std::sync::atomic::Ordering::SeqCst);
  }

  fn is_resumed(&self) -> bool {
    self.resumed.load(std::sync::atomic::Ordering::SeqCst)
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn msg(from: &str) -> Msg {
    Msg {
      id: "m1".into(),
      at: Timestamp::now(),
      role: Role::User,
      from: Some(from.into()),
      model: None,
      parts: vec![],
      native: None,
    }
  }

  /// What an older build makes of a thread a teammate wrote in: it reads
  /// the segment as it always did, and passes over what it does not know.
  #[test]
  fn an_older_build_sees_no_message_of_a_teammates() {
    use stitch_records::Segment;
    let message = |id: &str, role: Role, text: &str| {
      Event::Msg(Msg {
        id: id.into(),
        at: Timestamp::now(),
        role,
        from: (role == Role::User).then(|| "user@home".into()),
        model: (role == Role::Assistant).then(|| "m".into()),
        parts: vec![Part::Text { text: text.into() }],
        native: None,
      })
    };
    let theirs = OpenMessage {
      record: "07".repeat(32),
      by: super::super::MemberLine {
        id: String::new(),
        name: "bea".into(),
        machine: false,
      },
      model: None,
      at: None,
      text: "Pool them".into(),
    };
    let mut s = Segment::new(
      "2026-10-31T080001Z-home-aaaa".parse().unwrap(),
      "2026-10-31T080000Z-home-aaaa".parse().unwrap(),
      Timestamp::now(),
      "home".parse().unwrap(),
      None,
    );
    s.events = vec![
      message("m1", Role::User, "Why?"),
      message("m2", Role::Assistant, "Because."),
      event(&theirs, "Night race", Timestamp::now()),
    ];
    let read = || Segment::parse(&s.to_text()).unwrap().events;

    // The last message is the agent's: the turn ended (`unfinished`). None
    // is by the user but theirs, and the next number is the same to both.
    let old = read();
    let msgs: Vec<&Msg> = old
      .iter()
      .filter_map(|e| match e {
        Event::Msg(m) => Some(m),
        _ => None,
      })
      .collect();
    assert_eq!(msgs.len(), 2);
    assert_eq!(msgs.last().unwrap().role, Role::Assistant);
    assert!(matches!(old[2], Event::Other(_)));

    // Here it is a message of the thread's, under its writer's name.
    let mut new = read();
    take_in(&mut new);
    let Event::Msg(m) = &new[2] else { panic!() };
    assert_eq!(teammate(m).unwrap().1, "bea");
    assert!(!crate::chat::by_user(m));
    assert_eq!(m.id, "t070707070707");
    assert_eq!(crate::chat::numbered(&new), 2);
    assert_eq!(crate::rewind::highest_msg(&new), 2);
    // The model reads the same bytes each time, after what came before it.
    let dir = tempfile::tempdir().unwrap();
    let blobs = stitch_store::BlobStore::open(dir.path()).unwrap();
    let told = |e: &[Event]| format!("{:?}", crate::chat::messages_from(e, &blobs).unwrap().0);
    let mut again = read();
    take_in(&mut again);
    assert_eq!(told(&new), told(&again));
    assert!(told(&new).contains("bea, a teammate, wrote this"));
    // Not one that names no record.
    let mut bad = vec![Event::Other(
      json!({"t": EVENT, "at": Timestamp::now().to_string(), "record": "xyz", "name": "b", "text": "x"}),
    )];
    take_in(&mut bad);
    assert!(matches!(bad[0], Event::Other(_)));
  }

  #[test]
  fn a_teammates_message_is_never_the_users() {
    let record = RecordHash([7; 32]);
    let m = msg(&label(&record.to_string(), "user@home: b\nea"));
    let (r, name) = teammate(&m).unwrap();
    assert_eq!(r, record);
    assert_eq!(name, "user@home: b ea");
    assert!(!crate::chat::by_user(&m));
    for from in ["user", "user@home", "stitch", "teammate:xyz:bea"] {
      assert!(teammate(&msg(from)).is_none(), "{from}");
    }
  }
}
