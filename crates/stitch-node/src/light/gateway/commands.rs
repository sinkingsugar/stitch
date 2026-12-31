//! Command IDs outlive individual transport attempts. A claim without a
//! terminal record is never run again, even if the node died before dispatch.
use super::*;
use std::collections::HashMap;

const CLAIM: u8 = 1;
const ACCEPT: u8 = 2;
const REJECT: u8 = 3;

pub(super) struct Commands {
  owner: Weak<Shared>,
  states: Mutex<HashMap<Uuid, &'static str>>,
}

impl Commands {
  pub(super) fn restore(log: &[u8], owner: Weak<Shared>, seen: &mut HashSet<Uuid>) -> Option<Self> {
    let mut states = HashMap::new();
    for row in log.chunks(17) {
      let id = Uuid::from_slice(&row[1..]).ok()?;
      match row[0] {
        0 if seen.insert(id) => (),
        CLAIM if states.len() < seen.len() && states.insert(id, "unknown").is_none() => (),
        tag @ (ACCEPT | REJECT) if states.get(&id) == Some(&"unknown") => {
          states.insert(
            id,
            if tag == ACCEPT {
              "accepted"
            } else {
              "rejected"
            },
          );
        }
        _ => return None,
      }
    }
    Some(Self {
      owner,
      states: Mutex::new(states),
    })
  }
}

impl Trial {
  pub(in crate::light) async fn command(
    self: &Arc<Self>,
    at: i64,
    start: Option<Start>,
    status: Option<String>,
  ) -> Option<(String, &'static str)> {
    let cmds = self.journal.as_ref()?.commands.as_ref()?;
    let name = match (&start, status) {
      (Some(s), None) => s.command.clone(),
      (None, Some(id)) => id,
      _ => return None,
    };
    let id = Uuid::parse_str(&name).ok()?;
    if !name.eq_ignore_ascii_case(&id.to_string()) || id.is_nil() {
      return None;
    }
    let Some(start) = start else {
      let state = cmds
        .states
        .lock()
        .ok()?
        .get(&id)
        .copied()
        .unwrap_or("unknown");
      return Some((name, state));
    };
    // The socket timeout must not cancel the journal commit after dispatch.
    let trial = self.clone();
    let state = tokio::spawn(async move { trial.dispatch(at, id, start).await })
      .await
      .ok()??;
    Some((name, state))
  }

  async fn dispatch(self: Arc<Self>, at: i64, id: Uuid, start: Start) -> Option<&'static str> {
    let trial = self.clone();
    let prior = tokio::task::spawn_blocking(move || {
      let journal = trial.journal.as_ref()?;
      let mut states = journal.commands.as_ref()?.states.lock().ok()?;
      if let Some(state) = states.get(&id) {
        return Some(Some(*state));
      }
      journal.append(CLAIM, id)?;
      states.insert(id, "pending");
      Some(None)
    })
    .await
    .ok()??;
    if let Some(state) = prior {
      return Some(state);
    }
    let journal = self.journal.as_ref()?;
    let owner = journal.commands.as_ref()?.owner.upgrade()?;
    let time = now();
    let (tag, state) = if start.text.trim().is_empty()
      || start.text.len() > 600
      || start.expires <= time
      || start.expires <= at
      || start.expires > at.saturating_add(60)
      || time >= self.expires
      || !journal.current()
    {
      (REJECT, "rejected")
    } else if crate::detached::start(&owner, spec(start.text))
      .await
      .is_ok()
    {
      (ACCEPT, "accepted")
    } else {
      // Creation may have crossed the publish boundary. Leave the claim.
      (CLAIM, "unknown")
    };
    tokio::task::spawn_blocking(move || {
      let journal = self.journal.as_ref()?;
      if tag != CLAIM {
        journal.append(tag, id)?;
      }
      journal
        .commands
        .as_ref()?
        .states
        .lock()
        .ok()?
        .insert(id, state);
      Some(state)
    })
    .await
    .ok()?
  }
}

fn spec(goal: String) -> crate::detached::Spec {
  crate::detached::Spec {
    goal,
    global: true,
    no_tools: true,
    keep: true,
    remember: false,
    recall: false,
    budget: crate::chat::Limits {
      usd: Some(1.0),
      steps: Some(1),
      ..Default::default()
    },
    model: None,
    chosen: None,
    repo: None,
    cwd: None,
    parent: None,
    at: None,
    assignment: None,
    continues: None,
    id: None,
    system: None,
    tools: vec![],
    skills: vec![],
    ceilings: Default::default(),
    read_only: true,
    guest: false,
    fixer: false,
    scheduled: None,
    app: None,
    attachments: vec![],
    scope: None,
    profile: None,
    ttl_secs: None,
  }
}
