//! Local advisory ledger, not part of the synced store. See docs/storage.md.
#[cfg(test)]
mod tests;
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use stitch_node::api::{EventAsk, EventState, Reply, Request};

use super::{Cli, Client, Result};

#[derive(clap::Subcommand)]
pub(super) enum Action {
  /// Declare an opaque allocation, initially protected (unknown activity).
  Register {
    id: String,
    #[arg(long)]
    owner: String,
    #[arg(long)]
    bytes: u64,
  },
  /// Acquire an exclusive, non-expiring lease. Prints the token needed by idle.
  Lease { id: String },
  /// Attest all use has stopped. Supply the lease token except after registration.
  Idle {
    id: String,
    #[arg(long)]
    token: Option<u64>,
    #[arg(long)]
    bytes: Option<u64>,
  },
  /// Rank declared allocations; never publishes events. Simulate a byte shortfall.
  Plan {
    #[arg(long, default_value_t = 0)]
    pressure_bytes: u64,
  },
  /// Explicitly publish one event ask (can wake a subscribed owner and spend its budget).
  Ask {
    id: String,
    #[arg(long, default_value_t = 0)]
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

fn now() -> Result<u64> {
  Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())
}

// A stable lock across atomic replacement. Never hold it waiting for the node.
fn transaction<T>(dir: &Path, f: impl FnOnce(&mut Ledger) -> Result<T>) -> Result<T> {
  let lock = File::options()
    .create(true)
    .append(true)
    .open(dir.join("storage-v1.lock"))?;
  lock.lock()?;
  let path = dir.join("storage-v1.json");
  let mut entries: Ledger = match fs::read(&path) {
    Ok(data) => serde_json::from_slice(&data)?,
    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ledger::new(),
    Err(e) => return Err(e.into()),
  };
  let before = entries.clone();
  let result = f(&mut entries)?;
  if entries != before {
    let tmp = dir.join("storage-v1.next");
    let file = File::create_new(&tmp)?;
    serde_json::to_writer(&file, &entries)?;
    file.sync_all()?;
    fs::rename(tmp, path)?;
    #[cfg(unix)]
    File::open(dir)?.sync_all()?;
  }
  Ok(result)
}

fn owners(cli: &Cli) -> Result<HashSet<String>> {
  Ok(
    super::open_index(cli)?
      .listed_threads()?
      .into_iter()
      .map(|(r, _)| r.id.to_string())
      .collect(),
  )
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
    let since = match self.activity {
      Activity::Leased => return "leased",
      Activity::Idle(t) if t <= at => t,
      _ => return "unknown-activity",
    };
    match self.decision {
      Decision::ArchiveRequested => "preserve-unverified-archive",
      Decision::RetainUntil(t) if t > at => "retained",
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
    if self.decision == Decision::Release {
      self.decision = Decision::Pending;
    }
    Ok(())
  }
}

fn plan(entries: &Ledger, known: &HashSet<String>, at: u64, pressure: u64) -> Value {
  let mut rows: Vec<_> = entries
    .iter()
    .map(|(id, a)| {
      let status = a.status(known.contains(&a.owner), at, pressure);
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
        json!({"id":id,"allocation":a,"idle_seconds":age,"status":status}),
      )
    })
    .collect();
  rows.sort_by_key(|r| r.0);
  json!({"dry_run":true,"pressure_bytes":pressure,"allocations":rows.into_iter().map(|r|r.1).collect::<Vec<_>>()})
}

// Events fan out. Refuse ambiguous routes BEFORE publishing, including broad
// subscriptions. Mirrors events::matches for this fixed three-segment topic.
fn route(live: &Value, owner: &str, topic: &str) -> Result<()> {
  let mut count = 0;
  for sub in live["subscriptions"]
    .as_array()
    .ok_or("missing subscriptions")?
  {
    if sub["node"] != live["node"] {
      continue;
    }
    let pattern = sub["on"].as_str().ok_or("missing pattern")?;
    let mut parts = topic.split('/');
    let mut matched = true;
    for p in pattern.trim_matches('/').split('/') {
      if p == "**" {
        parts.by_ref().for_each(drop);
        break;
      }
      if !parts.next().is_some_and(|t| p == "*" || p == t) {
        matched = false;
        break;
      }
    }
    if matched && parts.next().is_none() {
      if pattern != topic
        || sub["thread"] != owner
        || sub["subscription"] != true
        || sub["answers"] != true
        || sub["state"] != "active"
      {
        return Err("not an exclusive answering owner subscription".into());
      }
      count += 1;
    }
  }
  if count != 1 {
    return Err(format!("need one owner subscription to {topic} with --answers").into());
  }
  Ok(())
}

async fn ask(dir: &Path, id: &str, a: &Allocation, pressure: u64) -> Result<EventState> {
  let mut client = Client::connect(dir).await?;
  let topic = format!("storage/review/{}", a.owner);
  let Reply::Lines(lines) = client
    .request(&Request::Live {
      what: "events".into(),
      query: Some("limit=1".into()),
    })
    .await?
  else {
    return Err("cannot check subscriptions".into());
  };
  route(
    &serde_json::from_str(lines.first().ok_or("no event snapshot")?)?,
    &a.owner,
    &topic,
  )?;
  let payload = json!({"dry_run":true,"id":id,"bytes":a.bytes,"activity":a.activity,"pressure_bytes":pressure,
    "question":"Storage review only. Do not modify files. Reply via event_reply with {\"action\":\"release\"}, {\"action\":\"retain\",\"hours\":1..168} or {\"action\":\"archive\"} (preserve pending verification)."});
  match client
    .request(&Request::Event {
      topic,
      payload: payload.to_string(),
      ask: Some(EventAsk {
        deadline_ms: 90000,
        schema: None,
      }),
      wait: true,
    })
    .await?
  {
    Reply::Event(e) => Ok(e),
    Reply::Error(e) => Err(e.into()),
    _ => Err("unexpected event reply".into()),
  }
}

fn apply(
  current: &mut Allocation,
  snapshot: &Allocation,
  event: &EventState,
  at: u64,
) -> Result<()> {
  if event.matched != 1 || event.state != "answered" || event.by.as_ref() != Some(&current.owner) {
    return Err("no exclusive, current owner answer; preserving".into());
  }
  let answer: Value = serde_json::from_str(event.answer.as_deref().ok_or("missing answer")?)?;
  let decision = if answer == json!({"action":"release"}) {
    Decision::Release
  } else if answer == json!({"action":"archive"}) {
    Decision::ArchiveRequested
  } else if let Some(hours) = answer["hours"].as_u64().filter(|h| (1..=168).contains(h))
    && answer == json!({"action":"retain","hours":hours})
  {
    Decision::RetainUntil(at.checked_add(hours * 3600).ok_or("time overflow")?)
  } else {
    return Err("invalid answer; preserving".into());
  };
  // An archive hold can only add protection, even across a racing lease.
  // Don't change that lease's token. Other decisions require the exact snapshot.
  if decision != Decision::ArchiveRequested {
    if current != snapshot || current.decision == Decision::ArchiveRequested {
      return Err("allocation changed; preserving".into());
    }
    current.bump()?;
  }
  current.decision = decision;
  Ok(())
}

pub(super) fn run(cli: &Cli, action: &Action) -> Result<()> {
  let dir = super::data_dir(cli)?;
  let known = owners(cli)?;
  let output = match action {
    Action::Plan { pressure_bytes } => transaction(&dir, |entries| {
      Ok(plan(entries, &known, now()?, *pressure_bytes))
    })?,
    Action::Ask { id, pressure_bytes } => {
      let snapshot = transaction(&dir, |entries| {
        let a = entries.get(id).ok_or("not registered")?;
        let status = a.status(known.contains(&a.owner), now()?, *pressure_bytes);
        if status != "ask-owner" {
          return Err(format!("not eligible: {status}").into());
        }
        Ok(a.clone())
      })?;
      let event = super::runtime()?.block_on(ask(&dir, id, &snapshot, *pressure_bytes))?;
      if !owners(cli)?.contains(&snapshot.owner) {
        return Err("lost owner".into());
      }
      transaction(&dir, |entries| {
        let a = entries.get_mut(id).ok_or("not registered")?;
        apply(a, &snapshot, &event, now()?)?;
        Ok(json!({"dry_run":true,"id":id,"event":event.id,"decision":a.decision}))
      })?
    }
    Action::Register { id, owner, bytes } => transaction(&dir, |entries| {
      if id.is_empty()
        || id.len() > 128
        || !id
          .bytes()
          .all(|c| c.is_ascii_alphanumeric() || b"-_".contains(&c))
        || *bytes == 0
      {
        return Err("use 1–128 ASCII letters, digits, - or _ and positive bytes".into());
      }
      if !known.contains(owner) {
        return Err("unknown thread; use a full listed thread ID".into());
      }
      if entries.contains_key(id) {
        return Err("already registered".into());
      }
      let a = Allocation {
        owner: owner.clone(),
        bytes: *bytes,
        revision: 1,
        activity: Activity::Unknown,
        decision: Decision::Pending,
      };
      let out = json!(a);
      entries.insert(id.clone(), a);
      Ok(out)
    })?,
    Action::Lease { id } => transaction(&dir, |entries| {
      let a = entries.get_mut(id).ok_or("not registered")?;
      a.set_activity(Activity::Leased, None)?;
      Ok(json!({"id":id,"token":a.revision}))
    })?,
    Action::Idle { id, token, bytes } => transaction(&dir, |entries| {
      let a = entries.get_mut(id).ok_or("not registered")?;
      a.set_activity(Activity::Idle(now()?), *token)?;
      if let Some(n) = bytes {
        if *n == 0 {
          return Err("positive bytes required".into());
        }
        a.bytes = *n;
      }
      Ok(json!(a))
    })?,
  };
  println!("{}", serde_json::to_string_pretty(&output)?);
  Ok(())
}
