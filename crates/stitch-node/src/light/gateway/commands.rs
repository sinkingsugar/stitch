//! A claim without a terminal record is never run again, even if the node died before dispatch.
use super::*;
use crate::detached;
use std::collections::{HashMap, VecDeque};
mod questions;
const CLAIM: u8 = 1;
const ACCEPT: u8 = 2;
const REJECT: u8 = 3;

pub(super) struct Commands {
  owner: Weak<Shared>,
  writes: Writes,
  observe: bool,
  states: Mutex<HashMap<Uuid, &'static str>>,
  turns: Mutex<VecDeque<Turn>>,
  reviews: Mutex<Vec<questions::Review>>,
}
struct Turn {
  id: Uuid,
  thread: RecordId,
  at: Instant,
  response: Arc<Mutex<Option<(RecordId, String)>>>,
}
enum Action {
  Start(Start),
  Reply(Reply),
  Answer(Answer),
}
fn valid(text: &str) -> bool {
  !text.trim().is_empty() && text.len() <= 600
}
impl Commands {
  pub(super) fn restore(
    log: &[u8],
    owner: Weak<Shared>,
    seen: &mut HashSet<Uuid>,
    observe: bool,
    writes: Writes,
  ) -> Option<Self> {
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
      observe,
      writes,
      states: Mutex::new(states),
      turns: Mutex::default(),
      reviews: Mutex::default(),
    })
  }
}
impl Trial {
  fn commands(&self) -> Option<&Commands> {
    self.journal.as_ref()?.commands.as_ref()
  }
  pub(in crate::light) async fn command(
    self: &Arc<Self>,
    at: i64,
    start: Option<Start>,
    reply: Option<Reply>,
    answer: Option<Answer>,
    status: Option<String>,
  ) -> Option<Value> {
    let cmds = self.commands()?;
    let (name, write) = match (start, reply, answer, status) {
      (Some(s), None, None, None) if cmds.writes.start => {
        (s.command.clone(), Some((s.expires, Action::Start(s))))
      }
      (None, Some(r), None, None) if cmds.writes.reply => {
        (r.command.clone(), Some((r.expires, Action::Reply(r))))
      }
      (None, None, Some(a), None) if cmds.writes.answer => {
        (a.command.clone(), Some((a.expires, Action::Answer(a))))
      }
      (None, None, None, Some(id)) => (id, None),
      _ => return None,
    };
    let id = Uuid::parse_str(&name).ok()?;
    if !name.eq_ignore_ascii_case(&id.to_string()) || id.is_nil() {
      return None;
    }
    // The socket timeout must not cancel the journal commit after dispatch.
    let state = if let Some((expires, action)) = write {
      tokio::spawn(self.clone().dispatch(at, id, expires, action))
        .await
        .ok()??
    } else {
      cmds
        .states
        .lock()
        .ok()?
        .get(&id)
        .copied()
        .unwrap_or("unknown")
    };
    let mut result = json!({"command":name,"state":state});
    if state == "accepted" && self.threads.is_some() {
      let trial = self.clone();
      result = tokio::task::spawn_blocking(move || {
        trial.describe(id, &mut result);
        result
      })
      .await
      .ok()?;
    }
    Some(result)
  }
  fn describe(&self, id: Uuid, result: &mut Value) -> Option<()> {
    let turns = self.commands()?.turns.lock().ok()?;
    let turn = turns
      .iter()
      .find(|t| t.id == id && t.at.elapsed() < Duration::from_secs(600))?;
    let thread = turn.thread.clone();
    let response = turn.response.clone();
    drop(turns);
    tail::visible(&Index::snapshot(&self.index).ok()?, &thread)?;
    result["thread"] = json!(
      self
        .threads
        .as_ref()?
        .offers
        .lock()
        .ok()?
        .offer(thread.clone())?
    );
    if let Some((source, text)) = &*response.lock().ok()?
      && source == &thread
    {
      result["response"] = json!(text);
    }
    Some(())
  }
  fn fresh(&self, expires: i64) -> bool {
    now() < expires.min(self.expires) && self.journal.as_ref().is_some_and(Journal::current)
  }
  async fn dispatch(
    self: Arc<Self>,
    at: i64,
    id: Uuid,
    expires: i64,
    action: Action,
  ) -> Option<&'static str> {
    let trial = self.clone();
    let prior = tokio::task::spawn_blocking(move || {
      let journal = trial.journal.as_ref()?;
      let mut states = trial.commands()?.states.lock().ok()?;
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
    let tag = if expires <= at || expires > at.saturating_add(60) || !self.fresh(expires) {
      REJECT
    } else {
      self.perform(id, expires, action).await.unwrap_or(REJECT)
    };
    tokio::task::spawn_blocking(move || {
      let state = match tag {
        ACCEPT => "accepted",
        REJECT => "rejected",
        _ => "unknown",
      };
      if tag != CLAIM {
        self.journal.as_ref()?.append(tag, id)?;
      }
      self.commands()?.states.lock().ok()?.insert(id, state);
      Some(state)
    })
    .await
    .ok()?
  }
  async fn perform(self: &Arc<Self>, id: Uuid, expires: i64, action: Action) -> Option<u8> {
    let cmds = self.commands()?;
    let owner = cmds.owner.upgrade()?;
    let response = Arc::new(Mutex::new(None));
    let slot = response.clone();
    let observe: detached::Observer = Box::new(move |out| {
      if out.end == crate::chat::End::Answered && !out.forked {
        let text: String = stitch_memory::without_markers(&out.text)
          .trim()
          .chars()
          .take(1200)
          .collect();
        if !text.is_empty()
          && let Ok(mut result) = slot.lock()
        {
          *result = Some((out.thread.clone(), text));
        }
      }
    });
    let trial = self.clone();
    let thread = match action {
      Action::Start(s) if valid(&s.text) => {
        match detached::start_observed(&owner, spec(s.text), cmds.observe.then_some(observe)).await
        {
          Ok(t) => t,
          Err(_) => return Some(CLAIM),
        }
      }
      Action::Reply(r) if valid(&r.text) => {
        let t = tokio::task::spawn_blocking(move || trial.target(&owner, &r.thread, true))
          .await
          .ok()??;
        if !self.fresh(expires) {
          return None;
        }
        let admitted = detached::observed_turn(
          cmds.owner.upgrade()?,
          t.clone(),
          r.text,
          "user".into(),
          None,
          vec![],
          true,
          detached::TurnOpts {
            typed: true,
            ..Default::default()
          },
          Some(observe),
        );
        if admitted != detached::TurnAdmit::Queued {
          return None;
        }
        t
      }
      Action::Answer(a) => {
        return tokio::task::spawn_blocking(move || trial.decide(&owner, a))
          .await
          .unwrap_or(Some(CLAIM));
      }
      _ => return None,
    };
    if cmds.observe
      && let Ok(mut turns) = cmds.turns.lock()
    {
      if turns.len() >= 128 {
        turns.pop_front();
      }
      turns.push_back(Turn {
        id,
        thread,
        at: Instant::now(),
        response,
      });
    }
    Some(ACCEPT)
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
