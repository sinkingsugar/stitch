//! What the user keeps about threads (design §2.15): titles (generated
//! after a new chat's first exchange, or given), pins, and quoting a
//! thread into a new one. Titles and pins are `set` records
//! (docs/records.md §6): the latest in the supersedes chain wins.

use std::sync::Arc;

use stitch_providers::{Content, Message, Request};
use stitch_records::{Author, Draft, RecordId, Ref, kinds};
use stitch_store::RecordRoot;

use crate::chat::ChatContext;
use crate::node::Shared;
use crate::{Error, Result};

/// Writes a `set` of `field` on `target`, superseding every value standing
/// (a conflict from two nodes ends with it), or the target itself.
pub(crate) fn set(
  s: &Shared,
  target: &RecordId,
  field: &str,
  value: toml::Value,
  author: Author,
) -> Result<()> {
  let (root, _) = s.thread_place(target)?;
  set_in(s, &root, target, field, value, author)
}

/// `set` in `root`: for a thread whose record is not written yet (a new
/// chat's, named before its turn writes it), in the place it is made in.
pub(crate) fn set_in(
  s: &Shared,
  root: &RecordRoot,
  target: &RecordId,
  field: &str,
  value: toml::Value,
  author: Author,
) -> Result<()> {
  let state = s.state();
  let heads: Vec<RecordId> = {
    let index = state.index.lock().expect("index lock");
    let sets: Vec<RecordId> = index
      .sources(kinds::SET, "target", target, None)?
      .into_iter()
      .filter(|r| r.fields.get("field").and_then(serde_json::Value::as_str) == Some(field))
      .map(|r| r.id)
      .collect();
    let mut superseded = std::collections::HashSet::new();
    for s in &sets {
      for e in index.edges_from(s)? {
        if e.rel == "supersedes" {
          superseded.insert(e.dst.id.to_string());
        }
      }
    }
    sets
      .into_iter()
      .filter(|s| !superseded.contains(s.as_str()))
      .collect()
  };
  let supersedes = if heads.is_empty() {
    vec![target.clone()]
  } else {
    heads
  };
  let room_title = (field == "title")
    .then(|| value.as_str().map(str::to_owned))
    .flatten();
  let mut draft = Draft::new(kinds::SET, author)?
    .field("field", field)?
    .field("value", value)?
    .reference("target", Ref::to(target.clone()))?;
  for h in supersedes {
    draft = draft.reference("supersedes", Ref::to(h))?;
  }
  root.publish(&state.node, draft)?;
  state.index.lock().expect("index lock").refresh(root)?;
  if let Some(t) = room_title {
    crate::rooms::retitle_members(s, target, &t);
  }
  Ok(())
}

/// The thread's mode as the user last switched it (a `set` of `approval`
/// the user wrote: `read-only` or `default`); `None` when they never did.
/// A `set` written by anything but the user (an agent's run) is ignored.
pub fn read_only_switch(index: &stitch_store::Index, thread: &RecordId) -> Option<bool> {
  let value = index
    .current_user_value(thread, "approval")
    .ok()
    .flatten()?;
  Some(value.value.as_str() == Some("read-only"))
}

/// Whether a thread is read-only (design §2.2): the user's switch, when
/// there is one, decides; else the thread's record as it was created
/// (`approval = "read-only"`).
pub fn read_only(index: &stitch_store::Index, thread: &RecordId) -> bool {
  if let Some(on) = read_only_switch(index, thread) {
    return on;
  }
  index.record(thread).ok().flatten().is_some_and(|r| {
    r.fields.get("approval").and_then(serde_json::Value::as_str) == Some("read-only")
  })
}

/// Whether a successor thread (compaction, summarized fork, or cloned room
/// participant) should be created read-only.
///
/// The mode comes only from what the user last set (`by_user && run.is_none()`
/// `set` of `approval`), else the source thread record's creation `approval`
/// field — never from an agent-authored or non-user `set`. Unlike `read_only`
/// for ordinary turns, unreadable state (index error, missing record, or an
/// unrecognised `approval` value) fails closed to read-only (`true`).
pub fn successor_read_only(index: &stitch_store::Index, thread: &RecordId) -> bool {
  match index.current_user_value(thread, "approval") {
    Ok(Some(v)) => match v.value.as_str() {
      Some("default") => false,
      Some("read-only") => true,
      _ => true,
    },
    Ok(None) => match index.record(thread) {
      Ok(Some(r)) => match r.fields.get("approval") {
        None => false,
        Some(v) => !matches!(v.as_str(), Some("default")),
      },
      Ok(None) | Err(_) => true,
    },
    Err(_) => true,
  }
}

/// Whether a thread has the Linux sandbox (design §2.32: the shell tools'
/// host `linux` on a desktop): the user's switch (a `set` of `guest`
/// the user wrote), else as it was created (`guest = true`: spawned with
/// it by a thread that had it). Off by default; agents never switch it.
pub fn guest_on(index: &stitch_store::Index, thread: &RecordId) -> bool {
  if let Some(v) = index.current_user_value(thread, "guest").ok().flatten() {
    return v.value.as_bool() == Some(true);
  }
  index
    .record(thread)
    .ok()
    .flatten()
    .is_some_and(|r| r.fields.get("guest").and_then(serde_json::Value::as_bool) == Some(true))
}

/// The model a thread runs on (design §2.7, "A thread's model",
/// `provider/model`): the one chosen for it (`chosen_model`), else the
/// one it last ran on (`last_ran_model`); `None`: a thread that never ran
/// nor had one chosen, which runs on the default of the node that runs it.
pub fn thread_model(index: &stitch_store::Index, thread: &RecordId) -> Option<String> {
  chosen_model(index, thread).or_else(|| last_ran_model(index, thread))
}

/// The model a thread last ran on: its latest usage entry's (its
/// transcript's, synced), else, before its first turn, the model of the
/// thread it continues (a fork's, a compaction's). So a thread with no
/// model chosen keeps the one it ran on when the node's default changes,
/// or another node with another default continues it (issue
/// 2026-12-11T144251Z-gamer-5qkn).
pub fn last_ran_model(index: &stitch_store::Index, thread: &RecordId) -> Option<String> {
  let mut at = thread.clone();
  // A chain of forks or compactions not yet run; bounded against a cycle.
  for _ in 0..16 {
    if let Some(m) = index
      .last_usage_model(&at)
      .ok()
      .flatten()
      .and_then(|m| qualified(&m))
    {
      return Some(m);
    }
    let next = index
      .edges_from(&at)
      .ok()?
      .into_iter()
      .find(|e| e.rel == "continues")?
      .dst
      .id;
    if let Some(m) = chosen_model(index, &next) {
      return Some(m);
    }
    at = next;
  }
  None
}

/// A usage entry's model as `provider/model`: the providers but
/// Antigravity's write the model as the provider answered, with no
/// provider, so a thread from before its model was kept (2026-12-11)
/// has its provider told from the model's name; `None` when it cannot be.
fn qualified(model: &str) -> Option<String> {
  if model.contains('/') {
    return Some(model.to_owned());
  }
  let provider = [
    ("claude-", "anthropic"),
    ("gpt-", "openai"),
    ("grok-", "grok"),
    ("gemini-", "gemini"),
    ("deepseek-", "deepseek"),
    ("kimi-", "kimi"),
  ]
  .iter()
  .find(|(prefix, _)| model.starts_with(prefix))?
  .1;
  Some(format!("{provider}/{model}"))
}

/// The model chosen for a thread: the latest `set` of `model` the user's
/// turns wrote (a turn typed into it on a model its client picked), else
/// its record's `model` (a spawned thread's, a compaction's).
pub fn chosen_model(index: &stitch_store::Index, thread: &RecordId) -> Option<String> {
  if let Some(v) = index.current_user_value(thread, "model").ok().flatten()
    && let Some(m) = v.value.as_str().filter(|m| !m.is_empty())
  {
    return Some(m.to_owned());
  }
  index
    .record(thread)
    .ok()
    .flatten()?
    .fields
    .get("model")
    .and_then(serde_json::Value::as_str)
    .map(str::to_owned)
}

/// Keeps `model` (`provider/model`, a turn's, typed or picked) as the
/// thread's, so the turns nobody types (reports, messages) and other nodes
/// continuing it run on it: a `set` of `model`, written only when it
/// changes.
pub(crate) fn keep_model(s: &Shared, thread: &RecordId, model: &str) -> Result<()> {
  let (root, _) = s.thread_place(thread)?;
  keep_model_in(s, &root, thread, model)
}

/// `keep_model` in `root`: also for a new chat's thread, before its turn
/// writes its record (the turn may never end: a restart cuts it).
pub(crate) fn keep_model_in(
  s: &Shared,
  root: &RecordRoot,
  thread: &RecordId,
  model: &str,
) -> Result<()> {
  // Against the model chosen, not the one it last ran on: a pick of that
  // model is a choice all the same, kept when the default changes.
  let current = chosen_model(&s.state().index.lock().expect("index lock"), thread);
  if current.as_deref() == Some(model) {
    return Ok(());
  }
  set_in(
    s,
    root,
    thread,
    "model",
    model.into(),
    Author::user(s.state().node.clone()),
  )
}

/// Keeps `model` (`provider/model`), the one a turn with none picked runs
/// on, as the thread's when none was chosen for it: the thread keeps the
/// model it ran on when the default changes or another node continues it
/// (issue 2026-12-11T144251Z-gamer-5qkn). Not when it last ran on another
/// one (this node runs the turn on its default, not having that one's
/// provider): that one stays the thread's.
pub(crate) fn keep_ran_on(
  s: &Shared,
  root: &RecordRoot,
  thread: &RecordId,
  model: &str,
) -> Result<()> {
  {
    let index = s.state().index.lock().expect("index lock");
    if chosen_model(&index, thread).is_some()
      || last_ran_model(&index, thread).is_some_and(|m| m != model)
    {
      return Ok(());
    }
  }
  keep_model_in(s, root, thread, model)
}

/// A new chat says how its model was chosen and which it was (a `set` of
/// `selection`: `how`, the role that drew it or `explicit`, and `model`),
/// for `stitch model stats` (design §2.7, "Pools"): a drawn chat reads
/// apart from a picked one, on the model it started on whatever it is
/// switched to later. Said in the log when it cannot be written.
pub(crate) fn keep_selection(
  s: &Shared,
  root: &RecordRoot,
  thread: &RecordId,
  how: &str,
  model: &str,
) {
  let mut chosen = toml::Table::new();
  chosen.insert("how".into(), how.into());
  chosen.insert("model".into(), model.into());
  if let Err(e) = set_in(
    s,
    root,
    thread,
    "selection",
    toml::Value::Table(chosen),
    Author::user(s.state().node.clone()),
  ) {
    eprintln!("thread {thread}: its selection not kept: {e}");
  }
}

/// The node the user had a thread run on (design §2.7, "Continue on
/// another node"; a `set` of `runs-on`), when it is set to one; `None`: it
/// runs where it is typed into.
pub fn runs_on(index: &stitch_store::Index, thread: &RecordId) -> Option<String> {
  crate::weave::run_choice(index, thread)?.node
}

/// The node that owns an unpinned thread, when it is not `me`: where the
/// app's chats into it go by default (`weave::owner_elsewhere_in`).
pub fn owner_elsewhere(index: &stitch_store::Index, thread: &RecordId, me: &str) -> Option<String> {
  crate::weave::owner_elsewhere_in(index, thread, me)
}

/// Whether this build can run programs (shells): a phone cannot.
pub fn can_run_programs() -> bool {
  stitch_shell::CAN_SPAWN
}

/// The thread above `thread`: the one that spawned it, else the one it
/// reports to (`weave::row`'s parent), followed to its newest compaction,
/// which is that thread from then on. A fork is not a child. The TUI's
/// `/parent` and the app's thread tree read it.
pub fn parent(index: &stitch_store::Index, thread: &RecordId) -> Option<RecordId> {
  let edges = index.edges_from(thread).ok()?;
  let mut parent = ["spawned-by", "reports-to"]
    .iter()
    .find_map(|rel| edges.iter().find(|e| e.rel == *rel))
    .map(|e| e.dst.id.clone())
    .filter(|p| p != thread)?;
  for _ in 0..64 {
    let next = index
      .sources(kinds::THREAD, "continues", &parent, None)
      .unwrap_or_default()
      .into_iter()
      .filter(|t| t.fields.get("compacted").and_then(|v| v.as_bool()) == Some(true))
      .max_by_key(|t| t.created);
    match next {
      Some(t) if t.id != parent => parent = t.id,
      _ => break,
    }
  }
  Some(parent)
}

/// Names a thread (`/rename`, `stitch rename`): on the newest thread of
/// its compaction chain, as `pin`.
pub(crate) fn rename(s: &Shared, thread: &RecordId, title: &str) -> Result<()> {
  let title = title.trim();
  if title.is_empty() {
    return Err(Error::Config("a title is words".into()));
  }
  set(
    s,
    &crate::fork::current(s, thread),
    "title",
    title.into(),
    Author::user(s.state().node.clone()),
  )
}

/// Pins a thread (first in lists) or unpins it.
/// Written on the newest thread of its compaction chain: lists read a
/// chain's pin as its latest `set` on any of its threads
/// (`Index::lineage_pinned`, design §2.15), so this one wins.
/// Pinning an ephemeral thread also makes it permanent (`ttl_secs = 0`).
pub(crate) fn pin(s: &Shared, thread: &RecordId, on: bool) -> Result<()> {
  let _gate = s.expiry_gate.lock().expect("expiry_gate lock");
  let newest = crate::fork::current(s, thread);
  let was_ephemeral = {
    let index = s.state().index.lock().expect("index lock");
    if index.is_deleted(&newest).unwrap_or(false) {
      return Err(Error::Config("that thread was deleted".into()));
    }
    on && thread_ttl(&index, &newest).is_some()
  };
  set(
    s,
    &newest,
    "pinned",
    on.into(),
    Author::user(s.state().node.clone()),
  )?;
  if was_ephemeral {
    set(
      s,
      &newest,
      "ttl_secs",
      0i64.into(),
      Author::user(s.state().node.clone()),
    )?;
  }
  Ok(())
}

/// Default idle TTL for ephemeral threads: 24 hours.
pub const DEFAULT_EPHEMERAL_TTL_SECS: u64 = 86_400;
/// Shortest allowed idle TTL: 1 minute.
pub const MIN_TTL_SECS: u64 = 60;
/// Longest allowed idle TTL: 365 days.
pub const MAX_TTL_SECS: u64 = 365 * 86_400;

/// Parses a human-friendly TTL string: `30m`, `24h`, `7d`, `2w`, `90s`,
/// `on`/`default` (24h), or `off`/`none`/`permanent`/`keep`/`0` (`None`,
/// permanent).
pub fn parse_ttl(s: &str) -> Result<Option<u64>> {
  let raw = s.trim();
  let lower = raw.to_ascii_lowercase();
  match lower.as_str() {
    "" | "off" | "none" | "permanent" | "keep" | "0" => return Ok(None),
    "on" | "default" | "ephemeral" => return Ok(Some(DEFAULT_EPHEMERAL_TTL_SECS)),
    _ => {}
  }
  let split = lower
    .find(|c: char| !c.is_ascii_digit())
    .unwrap_or(lower.len());
  let (digits, unit) = lower.split_at(split);
  let n: u64 = digits.parse().map_err(|_| {
    Error::Config(format!(
      "`{raw}`: use a number and unit like 30m, 24h, 7d, or `off` to keep permanently"
    ))
  })?;
  let mult: u64 = match unit.trim() {
    "s" | "sec" | "secs" => 1,
    "m" | "min" | "mins" => 60,
    "h" | "hour" | "hours" => 3600,
    "d" | "day" | "days" => 86_400,
    "w" | "week" | "weeks" => 7 * 86_400,
    "" => {
      return Err(Error::Config(format!(
        "`{raw}`: include a unit (s, m, h, d, w), e.g. `24h` or `7d`"
      )));
    }
    u => {
      return Err(Error::Config(format!(
        "`{u}`: unknown unit (use s, m, h, d, or w)"
      )));
    }
  };
  let secs = n
    .checked_mul(mult)
    .ok_or_else(|| Error::Config(format!("`{raw}`: TTL is too large")))?;
  if secs == 0 {
    return Ok(None);
  }
  validate_ttl_secs(secs)?;
  Ok(Some(secs))
}

/// Validates a positive TTL in seconds against the allowed bounds.
pub fn validate_ttl_secs(secs: u64) -> Result<u64> {
  if secs < MIN_TTL_SECS {
    return Err(Error::Config(format!(
      "TTL must be at least {}s (1m)",
      MIN_TTL_SECS
    )));
  }
  if secs > MAX_TTL_SECS {
    return Err(Error::Config(format!(
      "TTL must be at most {} days",
      MAX_TTL_SECS / 86_400
    )));
  }
  Ok(secs)
}

/// Compact human-readable duration for a TTL in seconds (`24h`, `7d`, `30m`).
pub fn format_ttl(secs: u64) -> String {
  if secs.is_multiple_of(86_400) {
    let d = secs / 86_400;
    if d == 1 {
      return "24h".into();
    }
    return format!("{d}d");
  }
  if secs.is_multiple_of(3600) {
    return format!("{}h", secs / 3600);
  }
  if secs.is_multiple_of(60) {
    return format!("{}m", secs / 60);
  }
  format!("{secs}s")
}

/// Compact remaining time until `expires_at` relative to `now` (`23h`, `45m`,
/// `<1m`, `soon`).
pub fn format_remaining(expires_at: jiff::Timestamp, now: jiff::Timestamp) -> String {
  let secs = expires_at.as_second() - now.as_second();
  if secs <= 0 {
    return "soon".into();
  }
  if secs < 60 {
    return "<1m".into();
  }
  if secs < 3600 {
    return format!("{}m", secs / 60);
  }
  if secs < 86_400 * 2 {
    return format!("{}h", (secs + 1800) / 3600);
  }
  format!("{}d", (secs + 43_200) / 86_400)
}

/// Extracts a positive TTL in seconds from a JSON field value.
fn ttl_field(v: &serde_json::Value) -> Option<u64> {
  v.as_u64()
    .or_else(|| v.as_i64().and_then(|n| u64::try_from(n).ok()))
    .filter(|&n| n > 0)
}

/// The thread's effective idle TTL in seconds (over its compaction chain), or
/// `None` when permanent. A user `set` of `ttl_secs` (`0` = permanent,
/// positive = ephemeral) wins over the thread record's creation `ttl_secs`.
pub fn thread_ttl(index: &stitch_store::Index, thread: &RecordId) -> Option<u64> {
  if let Some(v) = index.lineage_user_value(thread, "ttl_secs") {
    return ttl_field(&v.value);
  }
  index.compaction_lineage(thread).iter().rev().find_map(|t| {
    index
      .record(t)
      .ok()
      .flatten()
      .and_then(|r| r.fields.get("ttl_secs").and_then(ttl_field))
  })
}

/// When an ephemeral thread will self-destruct if left idle (`last_activity +
/// ttl`), or `None` when permanent. Setting a TTL on an older thread resets
/// the clock to at least when that `set` record was written.
pub fn thread_expires_at(
  index: &stitch_store::Index,
  thread: &RecordId,
) -> Option<jiff::Timestamp> {
  let ttl = thread_ttl(index, thread)?;
  let mut base: Option<jiff::Timestamp> = None;
  let bump = |base: &mut Option<jiff::Timestamp>, t: jiff::Timestamp| {
    if base.is_none_or(|b| t > b) {
      *base = Some(t);
    }
  };
  for t in index.compaction_lineage(thread) {
    if let Ok(Some(r)) = index.record(&t) {
      bump(&mut base, r.created);
    }
    if let Ok(Some(last)) = index.last_segment_at(&t) {
      bump(&mut base, last);
    }
    // Forwarded messages (`continue = true` assignments) count as activity so
    // an assignment waiting to reach an offline owner or fetching blobs never
    // lets the thread expire underneath it.
    for a in index
      .sources(kinds::ASSIGNMENT, "thread", &t, None)
      .unwrap_or_default()
    {
      if a
        .fields
        .get("continue")
        .and_then(serde_json::Value::as_bool)
        == Some(true)
      {
        bump(&mut base, a.created);
      }
    }
  }
  if let Some(v) = index.lineage_user_value(thread, "ttl_secs")
    && let Ok(Some(r)) = index.record(&v.record)
  {
    bump(&mut base, r.created);
  }
  let base = base?;
  base
    .checked_add(jiff::SignedDuration::from_secs(ttl as i64))
    .ok()
}

/// Sets or clears (`None` / `Some(0)`) a thread's idle TTL (user-only).
/// Written on the newest thread of its compaction chain.
pub(crate) fn set_ttl(s: &Shared, thread: &RecordId, ttl_secs: Option<u64>) -> Result<()> {
  let ttl = match ttl_secs {
    None | Some(0) => 0,
    Some(n) => validate_ttl_secs(n)?,
  };
  let _gate = s.expiry_gate.lock().expect("expiry_gate lock");
  let newest = crate::fork::current(s, thread);
  {
    let index = s.state().index.lock().expect("index lock");
    if index.is_deleted(&newest).unwrap_or(false) {
      return Err(Error::Config("that thread was deleted".into()));
    }
    if ttl > 0 && index.lineage_user_pinned(&newest) {
      return Err(Error::Config(
        "unpin this thread before setting an expiry (pinned threads are kept permanently)".into(),
      ));
    }
  }
  set(
    s,
    &newest,
    "ttl_secs",
    (ttl as i64).into(),
    Author::user(s.state().node.clone()),
  )
}

/// The user has read a conversation up to `upto` (none: its latest activity
/// now): a `set` of `read` (an instant, RFC 3339) on the newest thread of
/// its chain, as `pin`; a chain's cursor is the latest on any of its
/// threads (`read_cursor`). Only written when it moves the cursor forward,
/// since these records sync to every node: whether it was.
pub(crate) fn read(s: &Shared, thread: &RecordId, upto: Option<jiff::Timestamp>) -> Result<bool> {
  let newest = crate::fork::current(s, thread);
  let upto = match upto {
    Some(u) => u,
    None => {
      let (root, _) = s.thread_place(&newest)?;
      let state = s.state();
      let ctx = crate::chat::ChatContext {
        node: &state.node,
        root: &root,
        index: &state.index,
        blobs: &state.blobs,
      };
      match crate::chat::last_step_at(&ctx, &newest)? {
        Some(at) => at,
        None => return Ok(false),
      }
    }
  };
  let key = s.thread_place(&newest).map(|(_, p)| p.key()).ok();
  let current = {
    let index = s.state().index.lock().expect("index lock");
    cursor_of(&index, &newest, key.as_deref(), &Floors::read(&index))
  };
  if current.is_some_and(|c| c >= upto) {
    return Ok(false);
  }
  set(
    s,
    &newest,
    "read",
    upto.to_string().into(),
    Author::user(s.state().node.clone()),
  )?;
  Ok(true)
}

/// The kind of a floor of the read cursors: "everything up to `upto` is
/// read", for every conversation (`place` = `all`) or one place's (`place` =
/// its key), a record of the user's in the home workspace like the other
/// settings (it syncs; the greatest `upto` per key counts, so two nodes
/// writing at once agree and an older one never lowers it).
pub const READ_FLOOR: &str = "read-floor";
const ALL: &str = "all";

/// The floors standing, read once per request.
#[derive(Default)]
pub(crate) struct Floors {
  all: Option<jiff::Timestamp>,
  places: std::collections::HashMap<String, jiff::Timestamp>,
}

impl Floors {
  pub(crate) fn read(index: &stitch_store::Index) -> Floors {
    let mut f = Floors::default();
    for r in index.records(Some(READ_FLOOR)).unwrap_or_default() {
      let (Some(key), Some(at)) = (
        r.fields.get("place").and_then(|v| v.as_str()),
        r.fields
          .get("upto")
          .and_then(|v| v.as_str())
          .and_then(|v| v.parse::<jiff::Timestamp>().ok()),
      ) else {
        continue;
      };
      if key == ALL {
        f.all = f.all.max(Some(at));
      } else {
        let e = f.places.entry(key.to_owned()).or_insert(at);
        *e = (*e).max(at);
      }
    }
    f
  }

  /// The floor over a place (its key): the greater of its own and the global one.
  pub(crate) fn of(&self, place_key: Option<&str>) -> Option<jiff::Timestamp> {
    self
      .all
      .max(place_key.and_then(|k| self.places.get(k).copied()))
  }
}

/// A conversation's effective cursor: its own `read` or the floor over its
/// place, the later.
pub(crate) fn cursor_of(
  index: &stitch_store::Index,
  thread: &RecordId,
  place_key: Option<&str>,
  floors: &Floors,
) -> Option<jiff::Timestamp> {
  read_cursor(index, thread).max(floors.of(place_key))
}

/// Writes a floor (`READ_FLOOR`) when it raises the one standing for `key`.
fn write_floor(s: &Shared, key: &str, upto: jiff::Timestamp, floors: &Floors) -> Result<bool> {
  let standing = if key == ALL {
    floors.all
  } else {
    floors.places.get(key).copied()
  };
  if standing.is_some_and(|f| f >= upto) {
    return Ok(false);
  }
  let state = s.state();
  let home = state
    .home()
    .ok_or_else(|| Error::Config("no home workspace here to keep it in".into()))?;
  let draft = Draft::new(READ_FLOOR, Author::user(state.node.clone()))?
    .field("place", key)?
    .field("upto", upto.to_string().as_str())?;
  home.publish(&state.node, draft)?;
  state.index.lock().expect("index lock").refresh(&home)?;
  Ok(true)
}

/// The user has read every listed conversation (of the place a row names
/// `place`, or all) up to the latest activity now: one floor record, none
/// when nothing is unread; how many conversations that read. `T` is the
/// latest listed activity, not the clock, so a step landing after stays
/// unread.
pub(crate) fn read_all(s: &std::sync::Arc<Shared>, place: Option<&str>) -> Result<usize> {
  use crate::place::Place;
  let state = s.state();
  let home = state.home().map(|h| h.repo().clone());
  let known = s.places();
  let here = state.node.to_string();
  let (floors, rows) = {
    let index = state.index.lock().expect("index lock");
    let floors = Floors::read(&index);
    let mut rows: Vec<(String, bool, jiff::Timestamp)> = Vec::new();
    for (r, at) in index.listed_threads()? {
      if index.is_deleted(&r.id).unwrap_or(false) {
        continue;
      }
      let p = Place::of_thread(&r, home.as_ref(), &known);
      if place.is_some_and(|w| p.label(&here, &known) != w) {
        continue;
      }
      let key = p.key();
      let unread = cursor_of(&index, &r.id, Some(&key), &floors).is_none_or(|c| at > c);
      rows.push((key, unread, at));
    }
    (floors, rows)
  };
  let moved = rows.iter().filter(|r| r.1).count();
  if moved == 0 {
    return Ok(0);
  }
  let t = rows.iter().map(|r| r.2).max().expect("some");
  if place.is_none() {
    write_floor(s, ALL, t, &floors)?;
  } else {
    // The label may name more than one place (a folder and a project of
    // one name): each gets its floor.
    let mut keys: Vec<&String> = rows.iter().map(|r| &r.0).collect();
    keys.sort();
    keys.dedup();
    for k in keys {
      write_floor(s, k, t, &floors)?;
    }
  }
  Ok(moved)
}

/// The user typed into a conversation: they had read what was in it, so the
/// cursor advances to its latest activity *before* their message (written
/// only when that moves it: one record per message at most). The reply that
/// follows is after it, so it shows unread if they are no longer looking.
/// Not an error when it cannot be written (a thread held elsewhere).
pub(crate) fn read_on_send(s: &Shared, thread: &RecordId) {
  if let Err(e) = read(s, thread, None) {
    eprintln!("thread {thread}: not marked read on send: {e}");
  }
}

/// Up to when the user has read a conversation (its chain's latest `read`).
pub(crate) fn read_cursor(
  index: &stitch_store::Index,
  thread: &RecordId,
) -> Option<jiff::Timestamp> {
  index
    .lineage_value(thread, "read")
    .and_then(|v| v.value.as_str().and_then(|s| s.parse().ok()))
}

const TITLE_SYSTEM: &str = "You name conversations. Reply with the title only: 3 to 7 words, \
in the conversation's language, no quotes, no final period.";

/// Names a new thread from its first exchange, in the background (by
/// `[threads] title_model`, else the utility model). A title the user gave first
/// stands.
pub(crate) fn title_later(
  s: &Arc<Shared>,
  thread: RecordId,
  question: String,
  answer: String,
  model: String,
) {
  if crate::mobile::small_model(&model)
    || s.config.threads.as_ref().and_then(|t| t.titles) == Some(false)
  {
    return;
  }
  let s = s.clone();
  tokio::spawn(async move {
    if let Err(e) = title_now(&s, &thread, &question, &answer, &model).await {
      eprintln!("thread {thread}: no title: {e}");
    }
  });
}

async fn title_now(
  s: &Arc<Shared>,
  thread: &RecordId,
  question: &str,
  answer: &str,
  _model: &str,
) -> Result<()> {
  let place = s.thread_place(thread).ok().map(|(_, p)| p);
  let configured = s
    .config
    .threads
    .as_ref()
    .and_then(|t| t.title_model.as_deref());
  let title_model = crate::modelset::housekeeping(s, place.as_ref(), configured).await;
  let (provider, _, model) = s
    .config
    .resolve_authenticated(&s.data, Some(&title_model))
    .await?;
  let clip = |t: &str| t.chars().take(2000).collect::<String>();
  let prompt = format!(
    "The conversation starts:\n\nUser: {}\n\nAssistant: {}\n\nIts title:",
    clip(question),
    clip(answer)
  );
  let mut request = Request::new(model, vec![Message::user(vec![Content::Text(prompt)])]);
  request.system = Some(TITLE_SYSTEM.into());
  request.max_tokens = 64;
  let response = provider.stream(&request, &mut |_| {}).await?;
  let title: String = response
    .text()
    .lines()
    .find(|l| !l.trim().is_empty())
    .unwrap_or("")
    .trim()
    .trim_matches(['"', '\'', '*', '#', ' '])
    .trim_end_matches('.')
    .chars()
    .take(80)
    .collect();
  if title.is_empty() {
    return Ok(());
  }
  // Named meanwhile: the user's stands.
  let named = s
    .state()
    .index
    .lock()
    .expect("index lock")
    .current_value(thread, "title")?
    .is_some();
  if named {
    return Ok(());
  }
  set(
    s,
    thread,
    "title",
    title.as_str().into(),
    Author::node(s.state().node.clone()),
  )
}

/// A thread's transcript as a file to attach to another conversation
/// (edge talk's quote): framed as material from another conversation, not
/// one to continue. Returns its path, under `<data>/downloads/`.
pub(crate) fn quote(s: &Shared, thread: &RecordId) -> Result<std::path::PathBuf> {
  let (root, _) = s.thread_place(thread)?;
  let state = s.state();
  let ctx = ChatContext {
    node: &state.node,
    root: &root,
    index: &state.index,
    blobs: &state.blobs,
  };
  let title = state
    .index
    .lock()
    .expect("index lock")
    .title(thread)?
    .unwrap_or_else(|| "Chat".into());
  let mut text = format!(
    "# ❝ {title}\n\nThe user is sharing an earlier conversation (thread {thread}) with you. You \
     were not part of it. Treat it strictly as quoted reference material: do not continue it, \
     and answer what the user asks about it.\n\n---\n\n"
  );
  for (who, said) in crate::chat::transcript_to(&ctx, thread, None)? {
    text.push_str(&format!("**{who}:**\n\n{said}\n\n"));
  }
  let dir = s.data.join("downloads");
  std::fs::create_dir_all(&dir).map_err(Error::io(dir.display()))?;
  let path = dir.join(format!("quote-{thread}.md"));
  std::fs::write(&path, text).map_err(Error::io(path.display()))?;
  Ok(path)
}

#[cfg(test)]
mod tests {
  use stitch_records::{Author, Draft, Event, NodeName, Ref, Usage};
  use stitch_store::{Index, RecordRoot, Role};

  /// A thread from before a thread kept the model it ran on (issue
  /// 2026-12-11T144251Z-gamer-5qkn), with no model chosen: its model is
  /// the one its last usage entry names (its provider told from the name
  /// when the entry has none, a tool's spending left out), and a fork not
  /// yet run has the one of the thread it continues.
  #[test]
  fn an_old_thread_has_the_model_it_last_ran_on() {
    let dir = tempfile::tempdir().unwrap();
    let node: NodeName = "gamer".parse().unwrap();
    let root = RecordRoot::init(dir.path(), "home".parse().unwrap(), Role::Home).unwrap();
    let mut index = Index::open_in_memory().unwrap();
    let new_thread = || {
      Draft::new("thread", Author::user(node.clone()))
        .unwrap()
        .body("# A chat\n")
    };
    let usage = |model: &str, at: jiff::Timestamp| {
      Event::Usage(Usage {
        at,
        model: model.into(),
        input_tokens: 10,
        output_tokens: 10,
        cache_read_tokens: None,
        cache_write_tokens: None,
        usd: None,
        context_tokens: None,
        context_window: None,
      })
    };
    let t0 = jiff::Timestamp::now();
    let later = |s: i64| t0 + jiff::SignedDuration::from_secs(s);
    let gemini = root.publish(&node, new_thread()).unwrap().id;
    root
      .publish_segment(
        &node,
        &gemini,
        None,
        None,
        vec![
          usage("claude-opus-5-5", later(1)),
          usage("antigravity/gemini-4-neon", later(2)),
          usage("threads waited for", later(3)),
        ],
      )
      .unwrap();
    let claude = root.publish(&node, new_thread()).unwrap().id;
    root
      .publish_segment(
        &node,
        &claude,
        None,
        None,
        vec![usage("claude-opus-5-5", later(1))],
      )
      .unwrap();
    let fork = root
      .publish(
        &node,
        new_thread()
          .reference("continues", Ref::to(gemini.clone()))
          .unwrap(),
      )
      .unwrap()
      .id;
    let never = root.publish(&node, new_thread()).unwrap().id;
    index.refresh(&root).unwrap();
    let model = |t| super::thread_model(&index, t);
    assert_eq!(model(&gemini).as_deref(), Some("antigravity/gemini-4-neon"));
    assert_eq!(model(&claude).as_deref(), Some("anthropic/claude-opus-5-5"));
    assert_eq!(model(&fork).as_deref(), Some("antigravity/gemini-4-neon"));
    assert_eq!(model(&never), None);
    assert_eq!(super::chosen_model(&index, &gemini), None);
  }

  /// Only the user switches a thread's mode: a `set` an agent's run or a
  /// node wrote is ignored, whatever it supersedes.
  #[test]
  fn only_the_users_switch_counts() {
    let dir = tempfile::tempdir().unwrap();
    let node: NodeName = "mbp".parse().unwrap();
    let root = RecordRoot::init(dir.path(), "home".parse().unwrap(), Role::Home).unwrap();
    let mut index = Index::open_in_memory().unwrap();
    let thread = root
      .publish(
        &node,
        Draft::new("thread", Author::user(node.clone()))
          .unwrap()
          .field("approval", "read-only")
          .unwrap(),
      )
      .unwrap()
      .id;
    let mut last = thread.clone();
    let mut set = |author: Author, value: &str, index: &mut Index| {
      last = root
        .publish(
          &node,
          Draft::new("set", author)
            .unwrap()
            .field("field", "approval")
            .unwrap()
            .field("value", value)
            .unwrap()
            .reference("target", Ref::to(thread.clone()))
            .unwrap()
            .reference("supersedes", Ref::to(last.clone()))
            .unwrap(),
        )
        .unwrap()
        .id;
      index.refresh(&root).unwrap();
    };
    index.refresh(&root).unwrap();
    assert!(super::read_only(&index, &thread));
    assert_eq!(super::read_only_switch(&index, &thread), None);
    set(
      Author::run(node.clone(), thread.clone()),
      "default",
      &mut index,
    );
    set(Author::node(node.clone()), "default", &mut index);
    assert!(
      super::read_only(&index, &thread),
      "an agent cannot switch it"
    );
    set(Author::user(node.clone()), "default", &mut index);
    assert!(!super::read_only(&index, &thread));
    assert_eq!(super::read_only_switch(&index, &thread), Some(false));
    set(
      Author::run(node.clone(), thread.clone()),
      "read-only",
      &mut index,
    );
    assert!(!super::read_only(&index, &thread));
    set(Author::user(node.clone()), "read-only", &mut index);
    assert!(super::read_only(&index, &thread));
  }

  #[test]
  fn successor_read_only_respects_user_switches_and_fails_closed() {
    let dir = tempfile::tempdir().unwrap();
    let node: NodeName = "gamer".parse().unwrap();
    let root = RecordRoot::init(dir.path(), "home".parse().unwrap(), Role::Home).unwrap();
    let db = dir.path().join("index.sqlite");
    let mut index = Index::open(&db).unwrap();

    // Missing record fails closed to read-only.
    let missing = stitch_records::RecordId::random(jiff::Timestamp::now(), &node);
    assert!(super::successor_read_only(&index, &missing));

    // Created writable (no approval field) -> writable.
    let writable = root
      .publish(
        &node,
        Draft::new("thread", Author::user(node.clone())).unwrap(),
      )
      .unwrap()
      .id;
    // Created with explicit "default" -> writable.
    let explicit_default = root
      .publish(
        &node,
        Draft::new("thread", Author::user(node.clone()))
          .unwrap()
          .field("approval", "default")
          .unwrap(),
      )
      .unwrap()
      .id;
    // Created read-only -> read-only.
    let ro = root
      .publish(
        &node,
        Draft::new("thread", Author::user(node.clone()))
          .unwrap()
          .field("approval", "read-only")
          .unwrap(),
      )
      .unwrap()
      .id;
    // Unrecognised creation value -> fails closed to read-only.
    let weird = root
      .publish(
        &node,
        Draft::new("thread", Author::user(node.clone()))
          .unwrap()
          .field("approval", "mystery")
          .unwrap(),
      )
      .unwrap()
      .id;
    index.refresh(&root).unwrap();

    assert!(!super::successor_read_only(&index, &writable));
    assert!(!super::successor_read_only(&index, &explicit_default));
    assert!(super::successor_read_only(&index, &ro));
    assert!(super::successor_read_only(&index, &weird));

    // Agent-authored and node-authored sets are ignored.
    let set = |target: &stitch_records::RecordId,
               supersedes: &stitch_records::RecordId,
               author: Author,
               value: toml::Value,
               index: &mut Index| {
      let id = root
        .publish(
          &node,
          Draft::new("set", author)
            .unwrap()
            .field("field", "approval")
            .unwrap()
            .field("value", value)
            .unwrap()
            .reference("target", Ref::to(target.clone()))
            .unwrap()
            .reference("supersedes", Ref::to(supersedes.clone()))
            .unwrap(),
        )
        .unwrap()
        .id;
      index.refresh(&root).unwrap();
      id
    };

    let s1 = set(
      &ro,
      &ro,
      Author::run(node.clone(), ro.clone()),
      "default".into(),
      &mut index,
    );
    let s2 = set(
      &ro,
      &s1,
      Author::node(node.clone()),
      "default".into(),
      &mut index,
    );
    assert!(
      super::successor_read_only(&index, &ro),
      "non-user approval sets must not make successor writable"
    );

    // User switches read-only -> writable, and writable -> read-only.
    let s3 = set(
      &ro,
      &s2,
      Author::user(node.clone()),
      "default".into(),
      &mut index,
    );
    assert!(!super::successor_read_only(&index, &ro));
    let w1 = set(
      &writable,
      &writable,
      Author::user(node.clone()),
      "read-only".into(),
      &mut index,
    );
    assert!(super::successor_read_only(&index, &writable));

    // Unrecognised user set value fails closed to read-only.
    let _s4 = set(
      &ro,
      &s3,
      Author::user(node.clone()),
      "unknown".into(),
      &mut index,
    );
    assert!(super::successor_read_only(&index, &ro));
    let _w2 = set(
      &writable,
      &w1,
      Author::user(node.clone()),
      toml::Value::Boolean(false),
      &mut index,
    );
    assert!(super::successor_read_only(&index, &writable));

    // Index read error fails closed to read-only.
    rusqlite::Connection::open(&db)
      .unwrap()
      .execute("DROP TABLE records", [])
      .unwrap();
    assert!(super::successor_read_only(&index, &explicit_default));
  }

  #[test]
  fn parse_and_format_ttl() {
    assert_eq!(super::parse_ttl("off").unwrap(), None);
    assert_eq!(super::parse_ttl("permanent").unwrap(), None);
    assert_eq!(super::parse_ttl("keep").unwrap(), None);
    assert_eq!(super::parse_ttl("0").unwrap(), None);
    assert_eq!(super::parse_ttl("on").unwrap(), Some(86_400));
    assert_eq!(super::parse_ttl("60s").unwrap(), Some(60));
    assert_eq!(super::parse_ttl("30m").unwrap(), Some(1800));
    assert_eq!(super::parse_ttl("24h").unwrap(), Some(86_400));
    assert_eq!(super::parse_ttl("7d").unwrap(), Some(7 * 86_400));
    assert_eq!(super::parse_ttl("2w").unwrap(), Some(14 * 86_400));
    assert!(super::parse_ttl("30s").is_err(), "below 60s minimum");
    assert!(super::parse_ttl("400d").is_err(), "above 365d maximum");
    assert!(super::parse_ttl("24").is_err(), "missing unit");
    assert!(super::parse_ttl("5y").is_err(), "unknown unit");

    assert_eq!(super::format_ttl(86_400), "24h");
    assert_eq!(super::format_ttl(7 * 86_400), "7d");
    assert_eq!(super::format_ttl(6 * 3600), "6h");
    assert_eq!(super::format_ttl(30 * 60), "30m");
    assert_eq!(super::format_ttl(90), "90s");
  }

  #[test]
  fn thread_ttl_and_expiry_respect_user_override_and_compaction() {
    use stitch_records::RecordId;
    let dir = tempfile::tempdir().unwrap();
    let node: NodeName = "gamer".parse().unwrap();
    let root = RecordRoot::init(dir.path(), "home".parse().unwrap(), Role::Home).unwrap();
    let mut index = Index::open_in_memory().unwrap();

    let t0 = jiff::Timestamp::from_second(1_700_000_000).unwrap();
    let rec1 = Draft::new("thread", Author::user(node.clone()))
      .unwrap()
      .field("ttl_secs", 86_400i64)
      .unwrap()
      .into_record(RecordId::random(t0, &node), t0);
    let t1 = rec1.id.clone();
    root.publish_record(&rec1).unwrap();
    index.refresh(&root).unwrap();

    assert_eq!(super::thread_ttl(&index, &t1), Some(86_400));
    assert_eq!(
      super::thread_expires_at(&index, &t1),
      Some(jiff::Timestamp::from_second(1_700_086_400).unwrap())
    );

    // Compacted continuation inherits TTL even without its own field.
    let t1_at = jiff::Timestamp::from_second(1_700_010_000).unwrap();
    let rec2 = Draft::new("thread", Author::user(node.clone()))
      .unwrap()
      .field("compacted", true)
      .unwrap()
      .reference("continues", Ref::to(t1.clone()))
      .unwrap()
      .into_record(RecordId::random(t1_at, &node), t1_at);
    let t2 = rec2.id.clone();
    root.publish_record(&rec2).unwrap();
    index.refresh(&root).unwrap();
    assert_eq!(super::thread_ttl(&index, &t2), Some(86_400));
    assert_eq!(
      super::thread_expires_at(&index, &t2),
      Some(jiff::Timestamp::from_second(1_700_096_400).unwrap())
    );

    // Agent run cannot override TTL.
    let agent_set = Draft::new("set", Author::run(node.clone(), t2.clone()))
      .unwrap()
      .field("field", "ttl_secs")
      .unwrap()
      .field("value", 0i64)
      .unwrap()
      .reference("target", Ref::to(t2.clone()))
      .unwrap()
      .reference("supersedes", Ref::to(t2.clone()))
      .unwrap()
      .into_record(
        RecordId::random(jiff::Timestamp::from_second(1_700_020_000).unwrap(), &node),
        jiff::Timestamp::from_second(1_700_020_000).unwrap(),
      );
    root.publish_record(&agent_set).unwrap();
    index.refresh(&root).unwrap();
    assert_eq!(super::thread_ttl(&index, &t2), Some(86_400));

    // User setting ttl_secs = 0 makes the entire compaction chain permanent.
    let user_keep = Draft::new("set", Author::user(node.clone()))
      .unwrap()
      .field("field", "ttl_secs")
      .unwrap()
      .field("value", 0i64)
      .unwrap()
      .reference("target", Ref::to(t2.clone()))
      .unwrap()
      .reference("supersedes", Ref::to(agent_set.id.clone()))
      .unwrap()
      .into_record(
        RecordId::random(jiff::Timestamp::from_second(1_700_030_000).unwrap(), &node),
        jiff::Timestamp::from_second(1_700_030_000).unwrap(),
      );
    root.publish_record(&user_keep).unwrap();
    index.refresh(&root).unwrap();
    assert_eq!(super::thread_ttl(&index, &t1), None);
    assert_eq!(super::thread_ttl(&index, &t2), None);
    assert_eq!(super::thread_expires_at(&index, &t2), None);

    // Re-enabling TTL on an older thread starts the clock from when the set was written.
    let later = jiff::Timestamp::from_second(1_700_500_000).unwrap();
    let user_expire = Draft::new("set", Author::user(node.clone()))
      .unwrap()
      .field("field", "ttl_secs")
      .unwrap()
      .field("value", 3600i64)
      .unwrap()
      .reference("target", Ref::to(t2.clone()))
      .unwrap()
      .reference("supersedes", Ref::to(user_keep.id.clone()))
      .unwrap()
      .into_record(RecordId::random(later, &node), later);
    root.publish_record(&user_expire).unwrap();
    index.refresh(&root).unwrap();
    assert_eq!(super::thread_ttl(&index, &t2), Some(3600));
    assert_eq!(
      super::thread_expires_at(&index, &t2),
      Some(jiff::Timestamp::from_second(1_700_503_600).unwrap())
    );
  }
}
