//! Placement advice, not a drain or a reachability check. Sync policy and power
//! transitions through home. Charge percentages stay in memory, queried on demand.
use crate::{
  Error, Result,
  api::Reply,
  node::{Question, Shared},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::HashMap, sync::Arc, time::Duration};
use stitch_net::NodeState;
use stitch_records::{Author, Draft};

const KIND: &str = "availability";
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Mode {
  Always,
  Portable,
  Auto,
}
impl Mode {
  fn portable(self, power: Source) -> bool {
    match self {
      Self::Always => false,
      Self::Portable => true,
      Self::Auto => power != Source::Ac,
    }
  }
  fn key(self) -> &'static str {
    match self {
      Self::Always => "always",
      Self::Portable => "portable",
      Self::Auto => "auto",
    }
  }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Change {
  node: String,
  mode: Mode,
}

impl Change {
  pub(crate) fn new(node: String, mode: String) -> Result<Self> {
    let mode = serde_json::from_value(Value::String(mode))
      .map_err(|_| Error::Config("expected availability mode always, portable or auto".into()))?;
    Ok(Self { node, mode })
  }
}

#[derive(Default, Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Source {
  Ac,
  Battery,
  #[default]
  Unknown,
}
#[derive(Default, Clone, Copy, Debug, Serialize, Deserialize)]
pub(crate) struct Sample {
  source: Source,
  percent: Option<u8>,
  has_battery: bool,
}

#[cfg(any(test, target_os = "macos"))]
fn pmset(text: &str) -> Sample {
  let first = text.lines().next().unwrap_or_default();
  let source = if first.contains("'Battery Power'") {
    Source::Battery
  } else if first.contains("'AC Power'") {
    Source::Ac
  } else {
    Source::Unknown
  };
  let percent = text
    .split_whitespace()
    .find_map(|s| s.split_once('%')?.0.parse::<u8>().ok())
    .filter(|v| *v <= 100);
  Sample {
    source,
    percent,
    has_battery: source == Source::Battery || text.contains("InternalBattery") || percent.is_some(),
  }
}
#[cfg(target_os = "macos")]
fn sample() -> Sample {
  std::process::Command::new("/usr/bin/pmset")
    .args(["-g", "batt"])
    .output()
    .ok()
    .filter(|o| o.status.success())
    .map(|o| pmset(&String::from_utf8_lossy(&o.stdout)))
    .unwrap_or_default()
}
#[cfg(target_os = "linux")]
fn sample() -> Sample {
  let mut result = Sample::default();
  let mut online = None;
  for entry in std::fs::read_dir("/sys/class/power_supply")
    .into_iter()
    .flatten()
    .flatten()
  {
    let read = |field: &str| {
      std::fs::read_to_string(entry.path().join(field))
        .unwrap_or_default()
        .trim()
        .to_owned()
    };
    if read("scope") == "Device" {
      continue;
    }
    match read("type").as_str() {
      "Battery" if read("present") != "0" => {
        result.has_battery = true;
        result.percent = read("capacity").parse().ok().filter(|v| *v <= 100);
        result.source = match read("status").as_str() {
          "Discharging" => Source::Battery,
          "Charging" | "Full" => Source::Ac,
          _ => Source::Unknown,
        };
      }
      "Mains" | "USB" | "USB_C" | "USB_PD" => match read("online").as_str() {
        "1" => online = Some(true),
        "0" if online.is_none() => online = Some(false),
        _ => {}
      },
      _ => {}
    }
  }
  if let Some(ac) = online
    && result.has_battery
  {
    result.source = if ac { Source::Ac } else { Source::Battery };
  }
  result
}
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn sample() -> Sample {
  Sample {
    has_battery: cfg!(mobile),
    ..Default::default()
  }
}

#[derive(Default)]
struct Status {
  policy: Option<Mode>,
  last: Option<(Source, bool)>,
}
impl Status {
  fn mode(&self) -> Mode {
    self
      .policy
      .unwrap_or(if self.last.is_some_and(|(_, battery)| battery) {
        Mode::Auto
      } else {
        Mode::Always
      })
  }
  fn portable(&self) -> bool {
    self.mode().portable(self.last.unwrap_or_default().0)
  }
}
fn read(state: &NodeState) -> Result<HashMap<String, Status>> {
  let mut map = HashMap::<String, Status>::new();
  let Some(home) = state.home() else {
    return Ok(map);
  };
  let rows = state
    .index
    .lock()
    .expect("index lock")
    .records_shared(KIND)?;
  for row in rows
    .iter()
    .filter(|r| &r.repo == home.repo() && r.run.is_none())
  {
    if row.by_user {
      if let Some(name) = row.fields["machine"].as_str()
        && let Ok(mode) = serde_json::from_value(row.fields["mode"].clone())
      {
        map.entry(name.into()).or_default().policy = Some(mode);
      }
    } else if let Ok(source) = serde_json::from_value(row.fields["source"].clone())
      && let Some(battery) = row.fields["battery"].as_bool()
    {
      map.entry(row.node.clone()).or_default().last = Some((source, battery));
    }
  }
  Ok(map)
}
fn publish(state: &NodeState, draft: Draft) -> Result<()> {
  let home = state
    .home()
    .ok_or_else(|| Error::Config("no home workspace".into()))?;
  home.publish(&state.node, draft)?;
  state.index.lock().expect("index lock").refresh(&home)?;
  Ok(())
}
fn observe(state: &NodeState, p: Sample) -> Result<bool> {
  let last = read(state)?.get(state.node.as_str()).and_then(|v| v.last);
  let battery = p.has_battery || last.is_some_and(|(_, b)| b);
  if !battery || last == Some((p.source, battery)) {
    return Ok(false);
  }
  publish(
    state,
    Draft::new(KIND, Author::node(state.node.clone()))?
      .field(
        "source",
        match p.source {
          Source::Ac => "ac",
          Source::Battery => "battery",
          Source::Unknown => "unknown",
        },
      )?
      .field("battery", battery)?,
  )?;
  Ok(true)
}
pub(crate) async fn monitor(s: &Arc<Shared>) {
  loop {
    let state = s.state().clone();
    match tokio::task::spawn_blocking(move || {
      let p = sample();
      (p, observe(&state, p))
    })
    .await
    {
      Ok((p, changed)) => {
        *s.apps.live.power.lock().expect("power lock") = p;
        match changed {
          Ok(true) => crate::apps::sync_home(s),
          Err(e) => eprintln!("availability: {e}"),
          _ => {}
        }
      }
      Err(e) => eprintln!("availability: {e}"),
    }
    tokio::time::sleep(Duration::from_secs(30)).await;
  }
}
fn local(s: &Shared) -> Sample {
  *s.apps.live.power.lock().expect("power lock")
}
pub(crate) fn answer(s: &Shared) -> Reply {
  Reply::Lines(vec![json!(local(s)).to_string()])
}

pub(crate) async fn dashboard(s: &Arc<Shared>, change: Option<Change>) -> Result<Value> {
  let shared = s.clone();
  let write = change.is_some();
  let mut statuses = tokio::task::spawn_blocking(move || {
    let state = shared.state();
    if let Some(c) = change {
      crate::weave::known(&shared, &c.node)?;
      publish(
        state,
        Draft::new(KIND, Author::user(state.node.clone()))?
          .field("machine", c.node)?
          .field("mode", c.mode.key())?,
      )?;
    }
    read(state)
  })
  .await
  .map_err(|e| Error::Config(e.to_string()))??;
  if write {
    crate::apps::sync_home(s);
  }
  let peers = crate::node::known_peers(s).await;
  let asks = peers.into_iter().map(|p| async move {
    let ask = crate::elsewhere::ask_peer(s, &p.name, &Question::Power);
    let sample = match tokio::time::timeout(Duration::from_secs(2), ask).await {
      Ok(Ok(Reply::Lines(v))) => v
        .first()
        .and_then(|line| serde_json::from_str::<Sample>(line).ok()),
      _ => None,
    };
    (p.name, sample)
  });
  let me = s.state().node.as_str();
  let nodes = std::iter::once((me.to_owned(), Some(local(s))))
    .chain(futures_util::future::join_all(asks).await);
  let rows = nodes
    .map(|(node, p)| {
      let mut status = statuses.remove(&node).unwrap_or_default();
      if let Some(p) = p {
        status.last = Some((
          p.source,
          p.has_battery || status.last.is_some_and(|(_, b)| b),
        ));
      }
      json!({
        "node":node, "local":node==me, "mode":status.mode(), "portable":status.portable(),
        "power":p.unwrap_or_default().source, "percent":p.and_then(|p|p.percent)
      })
    })
    .collect();
  Ok(Value::Array(rows))
}

pub(crate) fn advice(state: &NodeState, peers: &[String]) -> String {
  let statuses = read(state).unwrap_or_default();
  let portable = std::iter::once(state.node.as_str())
    .chain(peers.iter().map(String::as_str))
    .filter(|n| statuses.get(*n).is_some_and(Status::portable))
    .collect::<Vec<_>>();
  if portable.is_empty() {
    String::new()
  } else {
    format!(
      " Portable (may sleep): {}. Prefer other suitable nodes for unattended work, long jobs and schedules unless explicitly requested or required.",
      portable.join(", ")
    )
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  #[test]
  fn policy_is_independent_of_power() {
    assert!(Mode::Auto.portable(Source::Battery));
    assert!(!Mode::Auto.portable(Source::Ac));
    assert!(Mode::Auto.portable(Source::Unknown));
    assert!(!Mode::Always.portable(Source::Battery));
    assert!(Mode::Portable.portable(Source::Ac));
  }
  #[test]
  fn synced_transitions_and_user_overrides_drive_placement() {
    use stitch_net::{BlobPolicy, Peers, Policy};
    use stitch_store::{BlobStore, Index, RecordRoot, Role};
    let dir = tempfile::tempdir().unwrap();
    let home = RecordRoot::init(
      &dir.path().join("home"),
      "home".parse().unwrap(),
      Role::Home,
    )
    .unwrap();
    let open = |name: &str| {
      let mut index = Index::open_in_memory().unwrap();
      index.refresh(&home).unwrap();
      NodeState::new(
        name.parse().unwrap(),
        [(home.repo().clone(), home.clone())].into(),
        index,
        BlobStore::open(&dir.path().join("blobs")).unwrap(),
        Peers::default(),
        None,
        Policy {
          blobs: BlobPolicy::Lazy,
        },
      )
    };
    let laptop = open("laptop");
    let remote = || advice(&open("desktop"), &["laptop".into()]);
    let on = |source| {
      observe(
        &laptop,
        Sample {
          source,
          has_battery: true,
          percent: None,
        },
      )
      .unwrap()
    };
    assert!(on(Source::Battery));
    assert!(!on(Source::Battery));
    assert!(remote().contains("laptop"));
    assert!(on(Source::Ac));
    assert!(remote().is_empty());
    let desktop = open("desktop");
    for mode in [Mode::Portable, Mode::Auto] {
      publish(
        &desktop,
        Draft::new(KIND, Author::user(desktop.node.clone()))
          .unwrap()
          .field("machine", "laptop")
          .unwrap()
          .field("mode", mode.key())
          .unwrap(),
      )
      .unwrap();
      assert_eq!(remote().contains("laptop"), mode == Mode::Portable);
    }
  }
  #[test]
  fn reads_power_not_charging_status() {
    let p = pmset("Now drawing from 'AC Power'\n -InternalBattery-0 (id=123)\t81%; not charging;");
    assert_eq!(
      (p.source, p.percent, p.has_battery),
      (Source::Ac, Some(81), true)
    );
    assert_eq!(
      pmset("Now drawing from 'Battery Power'").source,
      Source::Battery
    );
    assert!(!pmset("Now drawing from 'AC Power'").has_battery);
  }
}
