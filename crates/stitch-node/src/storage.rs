//! Local advisory ledger, not part of the synced store. See docs/storage.md.
mod managed;
pub(crate) use managed::{Session, cargo::prepare_shell};
#[cfg(test)]
mod tests;
use crate::api::{EventAsk, EventState};
use crate::{events, node::Shared, peer::Caller};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use stitch_records::{RecordId, kinds};
use stitch_store::Index;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "lowercase", deny_unknown_fields)]
enum Action {
  Register {
    id: String,
    owner: String,
    bytes: u64,
  },
  Lease {
    id: String,
  },
  Idle {
    id: String,
    token: Option<u64>,
    bytes: Option<u64>,
  },
  Plan {
    pressure_bytes: u64,
  },
  Ask {
    id: String,
    pressure_bytes: u64,
  },
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Allocation {
  owner: String,
  bytes: u64,
  revision: u64,
  activity: Activity,
  decision: Decision,
  #[serde(default)]
  review: Option<Review>,
  #[serde(default)]
  managed: Option<managed::Directory>,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Review {
  nonce: String,
  deadline: u64,
  revision: u64,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
enum Activity {
  Unknown,
  Leased,
  Idle(u64),
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
enum Decision {
  Pending,
  Release,
  RetainUntil(u64),
  ArchiveRequested,
}
type Ledger = BTreeMap<String, Allocation>;
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
  version: u32,
  allocations: Ledger,
}
fn now() -> Result<u64> {
  Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())
}

// Atomic rename means a reader needs no writable lock, even on first run.
fn read(dir: &Path) -> Result<Ledger> {
  match fs::read(dir.join("storage-v1.json")) {
    Ok(data) => {
      let envelope: Envelope = serde_json::from_slice(&data)?;
      if envelope.version != 2 {
        return Err("unsupported storage ledger version".into());
      }
      Ok(envelope.allocations)
    }
    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Ledger::new()),
    Err(e) => Err(e.into()),
  }
}
fn replace(dir: &Path, write: impl FnOnce(&mut File) -> Result<()>) -> Result<()> {
  let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
  write(tmp.as_file_mut())?;
  tmp.as_file().sync_all()?;
  tmp.persist(dir.join("storage-v1.json"))?;
  #[cfg(unix)]
  if let Err(e) = File::open(dir).and_then(|d| d.sync_all()) {
    eprintln!("storage ledger committed, directory sync failed: {e}");
  }
  Ok(())
}
fn transaction<T>(dir: &Path, f: impl FnOnce(&mut Ledger) -> Result<T>) -> Result<T> {
  let lock = File::options()
    .create(true)
    .append(true)
    .open(dir.join("storage-v1.lock"))?;
  lock.lock()?;
  let mut entries = read(dir)?;
  let result = f(&mut entries)?;
  replace(dir, |file| {
    Ok(serde_json::to_writer(
      file,
      &Envelope {
        version: 2,
        allocations: entries,
      },
    )?)
  })?;
  Ok(result)
}

// Unlike fork::current, never fall back to the original ID on a lookup error.
fn resolve(index: &Index, id: &RecordId) -> Result<RecordId> {
  let newest = index.try_compaction_newest(id)?;
  for t in [id, &newest] {
    if !index.record(t)?.is_some_and(|r| r.kind == kinds::THREAD) {
      return Err("unknown thread".into());
    }
  }
  if index.try_compaction_newest(&newest)? != newest {
    return Err("unresolved compaction".into());
  }
  Ok(newest)
}
pub(crate) fn same_owner(s: &Shared, owner: &RecordId, other: &RecordId) -> Result<()> {
  let index = s.state().index.lock().expect("index lock");
  if resolve(&index, owner)? != resolve(&index, other)? {
    return Err("not the registered owner".into());
  }
  Ok(())
}
fn authorize(s: &Shared, caller: &Caller, owner: &str) -> Result<()> {
  let owner = owner.parse()?;
  match caller {
    Caller::User => {
      resolve(&s.state().index.lock().expect("index lock"), &owner)?;
    }
    Caller::Thread(t) => {
      same_owner(s, &owner, t)?;
      let current = resolve(&s.state().index.lock().expect("index lock"), t)?;
      if !s.ceilings_of(t)?.is_empty() || !s.ceilings_of(&current)?.is_empty() {
        return Err("restricted thread".into());
      }
      let index = s.state().index.lock().expect("index lock");
      if crate::meta::successor_read_only(&index, t)
        || crate::meta::successor_read_only(&index, &resolve(&index, t)?)
      {
        return Err("read-only thread".into());
      }
    }
    Caller::Node => return Err("unidentified caller".into()),
  }
  Ok(())
}
impl Allocation {
  fn bump(&mut self) -> Result<()> {
    self.revision = self.revision.checked_add(1).ok_or("revision overflow")?;
    Ok(())
  }
  fn status(&self, known: bool, at: u64, pressure: u64) -> &'static str {
    if !known {
      return "unknown-owner";
    }
    if let Some(d) = &self.managed {
      if d.reclaimed {
        return "reclaimed";
      }
      if d.operation.is_some() || d.deletion.is_some() {
        return "operation-held";
      }
      if d.measured.is_none() && matches!(self.activity, Activity::Idle(_)) {
        return "unknown-size";
      }
    }
    let since = match self.activity {
      Activity::Leased => return "leased",
      Activity::Idle(t) if t <= at => t,
      _ => return "unknown-activity",
    };
    match self.decision {
      Decision::ArchiveRequested => "preserve-unverified-archive",
      Decision::RetainUntil(t) if t > at => "retained",
      _ if self.review.as_ref().is_some_and(|r| r.deadline > at) => "review-pending",
      _ if pressure == 0 && at - since < 86400 => "recent",
      Decision::Release => "would-release",
      _ => "ask-owner",
    }
  }
  fn set_activity(&mut self, next: Activity, token: Option<u64>) -> Result<()> {
    match (&self.activity, &next) {
      (Activity::Leased, Activity::Idle(_)) if token == Some(self.revision) => (),
      (Activity::Leased, _) => return Err("leased: idle needs the current token".into()),
      (_, Activity::Leased) | (Activity::Unknown, Activity::Idle(_)) if token.is_none() => (),
      _ => return Err("unexpected token or activity transition".into()),
    }
    self.bump()?;
    self.activity = next;
    self.review = None;
    if self.decision == Decision::Release {
      self.decision = Decision::Pending;
    }
    Ok(())
  }
  fn begin(&mut self, at: u64, pressure: u64) -> Result<Review> {
    let status = self.status(true, at, pressure);
    if status != "ask-owner" {
      return Err(format!("not eligible: {status}").into());
    }
    let review = Review {
      nonce: format!("{:032x}", rand::random::<u128>()),
      deadline: at.checked_add(96).ok_or("deadline overflow")?,
      revision: self.revision,
    };
    self.review = Some(review.clone());
    Ok(review)
  }
  fn finish(&mut self, r: &Review, answer: &Value, at: u64) -> Result<()> {
    if self.review.as_ref() != Some(r) || r.deadline <= at {
      return Err("expired or superseded review".into());
    }
    // Only an archive hold can cross a new lease; never change its token.
    let decision = if answer == &json!({"action":"archive"}) {
      Decision::ArchiveRequested
    } else {
      if self.revision != r.revision
        || !matches!(self.activity,Activity::Idle(t) if t<=at)
        || self.decision == Decision::ArchiveRequested
      {
        return Err("allocation changed; preserving".into());
      }
      if answer == &json!({"action":"release"}) {
        Decision::Release
      } else if let Some(hours) = answer["hours"].as_u64().filter(|h| (1..=168).contains(h))
        && answer == &json!({"action":"retain","hours":hours})
      {
        Decision::RetainUntil(at.checked_add(hours * 3600).ok_or("time overflow")?)
      } else {
        return Err("invalid reply".into());
      }
    };
    self.decision = decision;
    self.review = None;
    Ok(())
  }
}
fn plan(
  entries: &Ledger,
  at: u64,
  pressure: u64,
  resolve_owner: impl Fn(&str) -> Option<String>,
) -> Value {
  let mut rows: Vec<_> = entries
    .iter()
    .map(|(id, a)| {
      let owner = resolve_owner(&a.owner);
      let status = a.status(owner.is_some(), at, pressure);
      let age = match a.activity {
        Activity::Idle(t) => at.checked_sub(t),
        _ => None,
      };
      let priority = if pressure > 0 {
        (a.bytes.min(pressure), age.unwrap_or(0))
      } else {
        (age.unwrap_or(0), a.bytes)
      };
      let key = (
        !matches!(status, "ask-owner" | "would-release"),
        std::cmp::Reverse(priority),
      );
      (
        key,
        json!({"id":id,"allocation":{"owner":a.owner,"revision":a.revision,"bytes":a.bytes,"activity":a.activity,"decision":a.decision,"managed":a.managed.is_some()},"current_owner":owner,"idle_seconds":age,"status":status}),
      )
    })
    .collect();
  rows.sort_by_key(|r| r.0);
  json!({"dry_run":true,"pressure_bytes":pressure,"allocations":rows.into_iter().map(|r|r.1).collect::<Vec<_>>()})
}
fn schema() -> Value {
  json!({"anyOf":[{"const":{"action":"release"}},{"const":{"action":"archive"}},
 {"type":"object","required":["action","hours"],"additionalProperties":false,"properties":{"action":{"const":"retain"},"hours":{"type":"integer","minimum":1,"maximum":168}}}]})
}
async fn ask(s: &Arc<Shared>, id: &str, pressure: u64, automatic: Option<u64>) -> Result<Value> {
  let (a, r) = transaction(&s.data, |db| {
    if let Some(revision) = automatic {
      managed::reserve(db, id, revision, now()?)?;
    }
    let a = db.get_mut(id).ok_or("not registered")?;
    authorize(s, &Caller::User, &a.owner)?;
    if let Some(dir) = &a.managed {
      dir.open(&s.data)?;
    }
    let r = a.begin(now()?, pressure)?;
    Ok((a.clone(), r))
  })?;
  let owner = a.owner.parse()?;
  let payload = json!({"dry_run":true,"id":id,"bytes":a.bytes,"activity":a.activity,"pressure_bytes":pressure,
 "question":"Storage review only. Do not modify files. Reply via event_reply with {\"action\":\"release\"}, {\"action\":\"retain\",\"hours\":1..168} or {\"action\":\"archive\"} (preserve pending verification)."});
  let answer: Result<EventState> = async {
    let event = events::publish_to(
      s,
      &format!("storage/review/{owner}"),
      &payload.to_string(),
      Some(EventAsk {
        deadline_ms: 90000,
        schema: Some(schema().to_string()),
      }),
      Some(&owner),
    )?;
    if event.state != "pending" {
      return Ok(event);
    }
    Ok(events::status(s, &event.id, Duration::from_secs(91)).await?)
  }
  .await;
  // A failed or invalid response also closes its own reservation. If the node
  // crashes or persistence fails, the on-disk deadline allows a fresh review.
  transaction(&s.data, |db| {
    let a = db.get_mut(id).ok_or("not registered")?;
    if a.review.as_ref() != Some(&r) {
      return Err("superseded review".into());
    }
    let result = (|| -> Result<Value> {
      let e = answer?;
      if e.state != "answered" || e.matched != 1 {
        return Err(format!("{}; preserving", e.state).into());
      }
      same_owner(s, &owner, &e.by.ok_or("unknown responder")?.parse()?)?;
      if let Some(dir) = &a.managed {
        dir.open(&s.data)?;
      }
      a.finish(
        &r,
        &serde_json::from_str(&e.answer.ok_or("missing answer")?)?,
        now()?,
      )?;
      Ok(json!({"dry_run":true,"id":id,"event":e.id,"decision":a.decision}))
    })();
    a.review = None;
    Ok(result)
  })?
}

pub(crate) async fn run(s: &Arc<Shared>, caller: &Caller, input: &str) -> Result<Value> {
  let action: Action = serde_json::from_str(input)?;
  match action {
    Action::Plan { pressure_bytes } => {
      if !caller.is_user() {
        return Err("plan requires a local user".into());
      }
      let mut db = read(&s.data)?;
      for a in db.values_mut() {
        if a.managed.as_ref().is_some_and(|d| d.open(&s.data).is_err()) {
          a.activity = Activity::Unknown;
        }
      }
      let index = s.state().index.lock().expect("index lock");
      Ok(plan(&db, now()?, pressure_bytes, |id| {
        Some(resolve(&index, &id.parse().ok()?).ok()?.to_string())
      }))
    }
    Action::Ask { id, pressure_bytes } => {
      if !caller.is_user() {
        return Err("only the user can ask an owner".into());
      }
      ask(s, &id, pressure_bytes, None).await
    }
    Action::Register { id, owner, bytes } => transaction(&s.data, |db| {
      if id.is_empty()
        || id.len() > 128
        || !id
          .bytes()
          .all(|c| c.is_ascii_alphanumeric() || b"-_".contains(&c))
        || bytes == 0
      {
        return Err("use 1–128 ASCII letters, digits, - or _ and positive bytes".into());
      }
      authorize(s, caller, &owner)?;
      if db.contains_key(&id) {
        return Err("already registered".into());
      }
      let a = Allocation {
        owner,
        bytes,
        revision: 1,
        activity: Activity::Unknown,
        decision: Decision::Pending,
        review: None,
        managed: None,
      };
      let out = json!(a);
      db.insert(id, a);
      Ok(out)
    }),
    Action::Lease { id } => transaction(&s.data, |db| {
      let a = db.get_mut(&id).ok_or("not registered")?;
      if a.managed.is_some() {
        return Err("managed lease requires the original run session".into());
      }
      authorize(s, caller, &a.owner)?;
      a.set_activity(Activity::Leased, None)?;
      Ok(json!({"id":id,"token":a.revision}))
    }),
    Action::Idle { id, token, bytes } => transaction(&s.data, |db| {
      let a = db.get_mut(&id).ok_or("not registered")?;
      if a.managed.is_some() {
        return Err("managed lease requires the original run session".into());
      }
      authorize(s, caller, &a.owner)?;
      a.set_activity(Activity::Idle(now()?), token)?;
      if let Some(n) = bytes {
        if n == 0 {
          return Err("positive bytes required".into());
        }
        a.bytes = n;
      }
      Ok(json!(a))
    }),
  }
}
