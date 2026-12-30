//! Weaving threads (design §2.3, §2.7): every piece of work is a thread,
//! and a thread can start another and talk to any.
//!
//! - **`spawn`** starts a thread toward a goal, on this node or another of
//!   the user's, on a model that node runs, with or without its tools,
//!   starting from no conversation, this one, or any other thread's. It
//!   returns the thread's ID at once.
//! - **`send`** continues any thread with a message, on the node that owns
//!   it (where its shells and checkouts are).
//! - A spawned or messaged thread reports back to whoever started or
//!   messaged it, when its turn ends. The report is delivered on the node
//!   that owns that thread, once: by **`wait`**, which returns reports as
//!   they come in, or by waking the thread with it.
//! - **`models`** lists what a node runs.
//!
//! Work for another node goes as an `assignment` record in the repository
//! of the thread it is about: a new thread (whose ID the assignment
//! names) or a message for an existing one. Naming the node is the
//! placement: only it claims, so no lease. A node is nudged (synced with)
//! right away, and claims what is its own after every sync.

use std::sync::{Arc, Weak};
use std::time::Duration;

use jiff::Timestamp;
use serde::Deserialize;
use serde_json::{Value, json};
use stitch_providers::{ToolDef, Usage};
use stitch_records::{Author, Draft, Event, NodeName, Part, RecordId, Ref, kinds};

use crate::chat::{self, ChatContext, Continues, Limits, Upto};
use crate::node::Shared;
use crate::place::Places;
use crate::tools::{Spent, ToolOutcome};
use crate::{Error, Result};

/// How long a step may take to be written before what waits for it goes
/// without it (the regular sync carries it later).
const STEP_WAIT: Duration = Duration::from_secs(120);
/// How long `wait` waits at most, and by default.
/// The longest a `wait` given minutes waits.
const WAIT_MAX: Duration = Duration::from_secs(24 * 60 * 60);

/// The conversation a spawned thread starts from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum From {
  /// The goal alone.
  None,
  /// The spawning thread's, so far.
  This,
  /// Another thread's, so far.
  Thread(RecordId),
}

/// What to spawn.
pub(crate) struct Spawn {
  pub goal: String,
  /// The node to run it; this one when `None`.
  pub node: Option<String>,
  /// `provider/model`; that node's default when `None`.
  pub model: Option<String>,
  pub tools: bool,
  pub from: From,
  pub budget: Limits,
  /// Where a thread nobody started lives (as for a chat): its repository,
  /// the client's directory, no folder.
  pub repo: Option<String>,
  pub cwd: Option<String>,
  pub global: bool,
  /// Where it works on the node that runs it: a checkout or folder there
  /// (`~/devel/otter`), placed as a chat started in it is; its sandbox,
  /// instructions and skills are that place's. `None`: with the
  /// conversation it continues, else whoever spawned it.
  pub place: Option<String>,
  /// Changes to its tool and skill sets (design §2.14).
  pub toolset: Vec<crate::toolset::Entry>,
  pub skills: Vec<crate::toolset::Entry>,
  /// Its report wakes the thread it goes to (merged with others that came
  /// while it was idle); `false`: kept for the user, waking nothing.
  pub wake: bool,
  /// Memory remembers it; by default it is out of memory from its start.
  pub remember: bool,
  /// It may search memory (`recall`) even when out of it: what the user
  /// and other threads left. Remembered, it recalls anyway.
  pub recall: bool,
  /// Read-only: what the rules do not allow is refused, never asked. A
  /// read-only thread's spawns are read-only too, whatever they ask, unless
  /// the user, asked in a room, let one be writable (`spawn_with`).
  pub read_only: bool,
  /// A fixer of Stitch (`selfimprove`): admitted on the node that runs it
  /// (its daily cap, one at a time), under its lock, before it starts.
  pub fix: Option<crate::selfimprove::Ticket>,
  /// Its budget as given, not bounded by what its parent has left (a
  /// fixer the triage starts reports to it, but spends its own).
  pub own_budget: bool,
}

/// `model`: the one this thread's loop runs on (`provider/model`), which
/// the model is told (not the node's default: design §2.7, "A thread's model").
pub(crate) fn definitions(peers: &[String], me: &str, model: &str) -> Vec<ToolDef> {
  let nodes = if peers.is_empty() {
    format!("this one, {me}")
  } else {
    format!("this one, {me}, or {}", peers.join(", "))
  };
  vec![
    ToolDef {
      name: "spawn".into(),
      description: format!(
        "Start a thread toward a goal: work that runs on its own (with tools), a question to \
         another model (tools false), work for another of the user's machines (node), with \
         that machine's shells and checkouts. It returns the thread's ID at once; when its \
         turn ends, its last reply comes back to this thread as a report, which wakes you, or \
         call `wait` to have it before going on. Spawn several and wait once to run them in \
         parallel. A thread can be continued later with `send`. Nodes: {nodes}. This thread \
         runs on {model}. Write the goal so it stands on its own. With `wake` false the \
         work is the user's: its report is kept for them on this thread and never wakes you \
         (`wait` for it still gets it)."
      ),
      input_schema: json!({
        "type": "object", "additionalProperties": false,
        "properties": {
          "goal": {"type": "string", "description": "What to do or answer, and how to tell it is done."},
          "node": {"type": "string", "description": "The machine to run it; this one when omitted."},
          "place": {"type": "string", "description": "Where it works on that machine: a checkout or folder there (`~/devel/otter`), or `project:<name-or-id>` (even when that machine does not have a checkout yet: it finds or asks to clone it), or `global`. Its sandbox (where it may write), instructions (AGENTS.md) and skills are that place's. When omitted: this thread's place, which may not cover the repository the goal is about; the result says the place it got."},
          "model": {"type": "string", "description": "`quick` for work that is well specified and whose result can be checked, however large (implementing an agreed design, a mechanical change, tests to run, a lookup, a summary): the user's quick model. Omitted, for work that needs design, investigation or judgement: the model this thread runs on (the result says when it could not be: a reserved model, a node that does not run it). `default`: the user's default model, to hand up what a quick thread could not settle. `different`: one of the user's default models of another family than this thread's, for an independent look (a review of your own work, a second opinion). Or a `provider/model` that node runs (`models` lists them; one it cannot run is refused with the list); one the user reserved only when they asked for it by name."},
          "tools": {"type": "boolean", "description": "Let it use that node's tools (shells, web, files); default true. false: it only answers."},
          "context": {"type": "string", "description": "The conversation it starts from: `none` (default: the goal alone), `this` (this conversation so far), or a thread's ID (that thread's conversation)."},
          "budget_usd": {"type": "number", "description": "Stop it after spending this much (it never gets more than this thread has left)."},
          "budget_minutes": {"type": "integer", "description": "Stop it after this long."},
          "max_steps": {"type": "integer", "description": "Model calls each of its turns may take before it stops and reports (default: the node's, 50 unless configured). Raise it for long work: builds, test runs, driving another agent."},
          "toolset": {"type": "array", "items": {"type": "string"}, "description": "Changes to its tools, on top of its place's defaults, the last entry matching a tool deciding: `+github` (an MCP server), `-web` (a built-in group: shell, web, viewer, files, weave, memory), `+notify` (one built-in tool; `spawn` names all of weave, so `-spawn` turns the whole group off: to leave out spawning alone, list the tools wanted after `-weave` or `-*`), `+github__get_*` (a pattern). `[\"-*\", \"+notify\"]`: only notify. A name nothing has is an error. It does not get this thread's changes otherwise, but never has a tool or skill turned off for this thread, whatever is asked here."},
          "skills": {"type": "array", "items": {"type": "string"}, "description": "Changes to its skills: `-release`, `+mail`."},
          "wake": {"type": "boolean", "description": "Its report wakes this thread (default true; reports that come while it is idle wake it once, together). false: the report is kept for the user, shown when they open this thread, and never wakes it."},
          "recall": {"type": "boolean", "description": "Let it search memory (`recall`): the user's earlier conversations and what remembered threads left (default true). false for work that must not lean on the past (a fresh, independent look) or that only runs given steps."},
          "remember": {"type": "boolean", "description": "Keep this thread's conversation in memory, for you and for later threads. Its report reaches the parent either way; this adds the path: approaches that failed, why a choice was made, gotchas found. True for investigation, debugging and design work whose lessons a later thread would otherwise rediscover; false (the default) for mechanical runs (builds, polling, scripted steps), quick lookups, and work handling secrets. A place whose settings say `memory = false` keeps it out all the same (the result says so)."},
          "guest": {"type": "boolean", "description": "Give it this thread's Linux sandbox (the shell tools' `linux` host, on a computer), which the user turned on for this thread: a thread without it cannot give it (default false)."},
          "read_only": {"type": "boolean", "description": "Read-only (default false): commands and calls the rules do not allow are refused at once instead of waiting for the user's approval. Use it for looking and reporting (surveys, inventories, reviews), so the thread never blocks on the user. Its shells write only temporary directories; in that sandbox anything runs but what acts beyond it (pushing, uploads, agents, git but its reading subcommands), and unsandboxed only the built-in read-only commands run. A read-only thread's own spawns are read-only (in a room, the user is asked whether one may be writable); only the user can switch a thread's mode."},
          "scopes": {"type": "array", "items": {"type": "string"}, "description": "Threads or efforts to brief it on with its goal: `effort:<id>` (a conversation and every thread spawned under it), `thread:<id>` or a thread's ID. It gets their digests, state and artefacts, and reads further with read_thread."},
          "ttl": {"type": "string", "description": "Self-destruct after being idle this long (e.g. `24h`, `6h`, `7d`; omit for permanent). Use e.g. `24h` for throwaway lookups, checks, or one-off tasks that do not need to clutter history; the user can override to keep it permanently (or pin it)."}
        },
        "required": ["goal"]
      }),
    },
    ToolDef {
      name: "send".into(),
      description: "Continue a thread with a message: one you spawned (a follow-up, with all \
        it did), or any other. It runs on the node that owns that thread, with that thread's \
        model and tools; its reply comes back as a report, as from `spawn`. A message to a \
        thread at work waits for its turn to end, unless `interject`: then it is woven into \
        the running turn between its steps, and the turn's last reply comes back to you."
        .into(),
      input_schema: json!({
        "type": "object", "additionalProperties": false,
        "properties": {
          "thread": {"type": "string", "description": "The thread's ID."},
          "message": {"type": "string", "description": "What to say to it."},
          "wake": {"type": "boolean", "description": "Its reply wakes this thread (default true). false: kept for the user, never waking it."},
          "interject": {"type": "boolean", "description": "When a turn runs on that thread, weave the message into it between its steps instead of waiting for it to end (default false): for news, a correction or a stop that cannot wait. Its reply is that turn's last reply. With no turn running it starts one, as without."}
        },
        "required": ["thread", "message"]
      }),
    },
    ToolDef {
      name: "wait".into(),
      description: "Wait for threads you spawned or sent to, and get their reports. Without \
        threads: all of them still out. Returns when they are all in, or as soon as \
        something else comes for this thread (the user writes, a background job ends, a \
        report from a thread not in this wait), or one of them is blocked on the user's \
        approval (once per approval: tell the user) or stops abnormally (step limit, failure, \
        budget, blocked), with what is in; the rest wake you when they report. No time to \
        guess: give minutes only when the work is due by then."
        .into(),
      input_schema: json!({
        "type": "object", "additionalProperties": false,
        "properties": {
          "threads": {"type": "array", "items": {"type": "string"}, "description": "The threads to wait for; all when omitted."},
          "minutes": {"type": "number", "description": "A deadline, when the work has one: return then with what is in. Without it, wait until the reports are in or something comes for this thread."}
        }
      }),
    },
    ToolDef {
      name: "threads".into(),
      description: "The threads this one spawned or sent to, newest first: each one's ID \
        (\"(you)\" marks this thread), the node it runs on now (an ID names the node it \
        started on, which may differ) and its place, its mode (read-only or writable), its state (working; \
        blocked: approval <question>: the exact command it waits on the user for; idle: \
        reported, with its outcome; ended), its goal, when it started and last stepped, its \
        model calls and cost so far, and the first lines of what it said last. Answering an \
        approval is the user's alone: tell them what it asks."
        .into(),
      input_schema: json!({
        "type": "object", "additionalProperties": false,
        "properties": {
          "all": {"type": "boolean", "description": "Every detached thread this node knows of, on any of the user's nodes, not only this thread's."},
          "status": {"type": "string", "enum": ["working", "blocked", "idle", "ended"], "description": "Only the threads in this state."}
        }
      }),
    },
    ToolDef {
      name: "cancel".into(),
      description: "Stop a thread's running turn now: its tool calls are cut, its jobs stopped \
        and its sessions closed with what runs in them, on whichever node runs it. Its report \
        says cancelled, with the reason and what it did so far (its last words and calls); \
        the result here says the same. A thread you did not spawn or send to: asks the user. \
        To change its course instead, `send` with interject."
        .into(),
      input_schema: json!({
        "type": "object", "additionalProperties": false,
        "properties": {
          "thread": {"type": "string", "description": "The thread's ID."},
          "reason": {"type": "string", "description": "Why, for its report (and the user)."}
        },
        "required": ["thread"]
      }),
    },
    ToolDef {
      name: "models".into(),
      description: "The models a node runs, `provider/model`, and its default: this node, or \
        another of the user's machines by name, with the user's quick model, prices per million \
        tokens where known, and those reserved for when the user asks. Providers without \
        credentials there say so."
        .into(),
      input_schema: json!({
        "type": "object", "additionalProperties": false,
        "properties": {
          "node": {"type": "string", "description": "Another machine; this one when omitted."}
        }
      }),
    },
  ]
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SpawnInput {
  goal: String,
  #[serde(default)]
  node: Option<String>,
  #[serde(default)]
  place: Option<String>,
  #[serde(default)]
  model: Option<String>,
  #[serde(default)]
  tools: Option<bool>,
  #[serde(default)]
  context: Option<String>,
  #[serde(default)]
  budget_usd: Option<f64>,
  #[serde(default)]
  budget_minutes: Option<u64>,
  #[serde(default)]
  max_steps: Option<u64>,
  #[serde(default)]
  toolset: Vec<String>,
  #[serde(default)]
  skills: Vec<String>,
  #[serde(default)]
  wake: Option<bool>,
  #[serde(default)]
  remember: Option<bool>,
  #[serde(default)]
  recall: Option<bool>,
  /// Before `remember` and `recall` (2026-10-29): `true` both, `false`
  /// neither. Still read, no longer offered; the new ones win.
  #[serde(default)]
  memory: Option<bool>,
  #[serde(default)]
  read_only: bool,
  #[serde(default)]
  scopes: Vec<String>,
  #[serde(default)]
  guest: bool,
  #[serde(default)]
  ttl: Option<String>,
}

impl SpawnInput {
  /// (remember, recall): as asked, else as the old `memory` said, else
  /// out of memory, recalling.
  fn memory(&self) -> (bool, bool) {
    let remember = self.remember.or(self.memory).unwrap_or(false);
    let recall = self.recall.or(self.memory).unwrap_or(true);
    (remember, remember || recall)
  }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SendInput {
  thread: String,
  message: String,
  #[serde(default)]
  wake: Option<bool>,
  #[serde(default)]
  interject: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WaitInput {
  #[serde(default)]
  threads: Vec<String>,
  #[serde(default)]
  minutes: Option<f64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelsInput {
  #[serde(default)]
  node: Option<String>,
}

/// How long `wait` waits at most, from the minutes the model gave (none:
/// until the reports are in or something comes for the thread), bounded
/// before it is a duration, so a huge number is no panic.
fn wait_max(minutes: Option<f64>) -> Option<Duration> {
  minutes
    .filter(|m| m.is_finite() && *m > 0.0)
    .map(|m| Duration::from_secs_f64((m * 60.0).min(WAIT_MAX.as_secs_f64())))
}

/// A context mode as written: `none`, `this`, or a thread's ID.
pub(crate) fn parse_from(context: Option<&str>) -> Result<From> {
  Ok(match context.map(str::trim) {
    None | Some("") | Some("none") => From::None,
    Some("this") => From::This,
    Some(id) => From::Thread(id.parse()?),
  })
}

pub(crate) fn outcome(r: Result<String>) -> ToolOutcome {
  match r {
    Ok(output) => ToolOutcome {
      ok: true,
      output,
      images: Vec::new(),
      spent: None,
      attachments: Vec::new(),
      blobs: Vec::new(),
      generated: Vec::new(),
    },
    Err(e) => ToolOutcome::err(e.to_string()),
  }
}

/// A tool of this module, called by tool call `call` of `thread`. `room`:
/// the thread is a read-only room participant in its room's turn, with the
/// user there to ask (design §2.27).
pub(crate) async fn tool(
  shared: Weak<Shared>,
  thread: RecordId,
  call: String,
  name: String,
  input: Value,
  // The model the calling loop runs on (`provider/model`).
  own_model: String,
  room: Option<(crate::rules::RoomAsk, crate::tools::Approver)>,
) -> ToolOutcome {
  let Some(s) = shared.upgrade() else {
    return ToolOutcome::err("the node is stopping");
  };
  match name.as_str() {
    "spawn" => {
      let r = async {
        let mut i: SpawnInput =
          serde_json::from_value(input).map_err(|e| Error::Config(e.to_string()))?;
        // Its sets, checked before anything is asked, started or written.
        let toolset = s.tool_entries(&i.toolset)?;
        if let Some(g) = crate::toolset::enables_guarded(&toolset) {
          return Err(crate::toolset::not_handed_on(g));
        }
        let skills = crate::toolset::parse_all(&i.skills)?;
        // How its model is chosen (design §2.7, "Spawn resolution"), kept
        // on the thread apart from the model. `default` and `quick` are
        // the user's own choices: never refused.
        let mut not_inherited = String::new();
        let mut chosen = Chosen {
          parent_model: own_model.contains('/').then(|| own_model.clone()),
          ..Chosen::default()
        };
        match i.model.as_deref() {
          Some(m) if crate::modelset::ALIASES.contains(&m) => chosen.selection = m.to_owned(),
          // An independent look: a model of the default pool of another
          // family than this thread's, that the node it is for runs.
          Some("different") => {
            chosen.selection = "different".into();
            let (model, less) = different_model(&s, &thread, &own_model, i.node.as_deref()).await;
            if let Some(why) = less {
              not_inherited = match (why, &model) {
                (_, Some(m)) => format!(
                  " No model of another family than this thread's was to be had: it runs on \
                   {m}, another model of the same."
                ),
                (_, None) => " No other model than this thread's was to be had: it runs on \
                              the default there."
                  .to_owned(),
              };
              chosen.fallback = Some(why.to_owned());
            }
            i.model = model;
          }
          Some(m) => {
            reserved_asked(&s, &thread, m, i.node.as_deref()).await?;
            chosen.selection = "explicit".into();
          }
          // None named: this thread's own model, where it may run. What
          // was asked stays `inherit` when it could not: the default
          // there, with why (so an escalation reads apart from it).
          None => {
            chosen.selection = "inherit".into();
            match inherited_model(&s, &thread, &own_model, i.node.as_deref()).await {
              Ok(m) => i.model = Some(m),
              Err((kind, why)) => {
                not_inherited =
                  format!(" Its model is the default there, not this thread's: {why}.");
                chosen.fallback = Some(kind.to_owned());
              }
            }
          }
        }
        let (remember, recall) = i.memory();
        let scopes = i
          .scopes
          .iter()
          .map(|t| crate::scopes::parse_target(t))
          .collect::<Result<Vec<_>>>()?;
        // The Linux sandbox is the user's switch: handed on only by a
        // thread that has it (design §2.32).
        let guest = i.guest;
        if guest && !s.guest_on(&thread) {
          return Err(Error::Config(
            "refused: `guest` hands on this thread's Linux sandbox, and this thread has none \
             (only the user turns it on for a thread)"
              .into(),
          ));
        }
        let ttl_secs = i
          .ttl
          .as_deref()
          .map(crate::meta::parse_ttl)
          .transpose()?
          .flatten();
        let spec = Spawn {
          goal: i.goal,
          node: i.node,
          model: i.model,
          tools: i.tools.unwrap_or(true),
          from: parse_from(i.context.as_deref())?,
          budget: Limits {
            usd: i.budget_usd,
            tokens: None,
            until: i
              .budget_minutes
              .map(|m| Timestamp::now() + jiff::SignedDuration::from_mins(m as i64)),
            steps: i.max_steps.filter(|n| *n > 0),
          },
          repo: None,
          cwd: None,
          global: false,
          place: i.place.filter(|p| !p.trim().is_empty()),
          toolset,
          skills,
          wake: i.wake != Some(false),
          remember,
          recall,
          read_only: i.read_only,
          fix: None,
          own_budget: false,
        };
        let wake = spec.wake;
        let node = spec
          .node
          .clone()
          .unwrap_or_else(|| s.state().node.to_string());
        // Its own goal handed straight back down is refused (2026-10-19:
        // a spawned thread spawned its goal again, and that one again).
        if spec.tools {
          redelegation(&s, &thread, &spec.goal, &node)?;
        }
        // A thread with nothing left spawns nothing: one that could never
        // run a turn is refused, not started (2026-10-19, `…xed6`: spawned
        // past its spawner's deadline, and over budget at once).
        if let Some(why) = spec.budget.spent() {
          return Err(Error::Config(format!(
            "refused: the budget asked for leaves it nothing ({why}): it could not run"
          )));
        }
        if let Some(why) = tighter(spec.budget, remaining(&s, &thread)).spent() {
          return Err(Error::Config(format!(
            "refused: this thread ({thread}) has nothing left of its budget as a spawned \
             thread ({why}), so a thread it spawns could not run. Do the work yourself, or \
             report to your spawner; a message from the user lifts the budget."
          )));
        }
        let capped = capped_said(spec.budget, remaining(&s, &thread));
        // A read-only room participant's spawn with tools asks the user,
        // who is in the room, rather than hand its mode on unasked
        // (design §2.27; issue 2026-12-15T205753Z-gamer-cje5): allowed (or
        // the participant made writable this turn), the thread is
        // writable; declined, read-only as anywhere else.
        let inherited = s.read_only(&thread) && !spec.read_only;
        let mut writable = false;
        let mut kept = None;
        if inherited
          && spec.tools
          && !crate::profile::is_untrusted(
            &s.state().index.lock().expect("index lock"),
            &thread,
            &[],
          )
          && let Some((ask, approver)) = &room
        {
          if ask.lifted() {
            writable = true;
          } else {
            let first = spec.goal.trim().lines().next().unwrap_or_default();
            let what = format!(
              "spawn a writable thread: {}",
              crate::scopes::clip(first, 100)
            );
            let d = approver(crate::tools::ApprovalRequest::room(
              thread.clone(),
              "spawn",
              ask,
              &what,
            ))
            .await;
            writable = ask.decided(&d, "a writable thread").is_ok();
            if !writable {
              kept = Some(d.reason.filter(|r| !r.trim().is_empty()));
            }
          }
        }
        // Said, so the agent knows it before the child's report does.
        let mode = match (inherited && !writable, &kept) {
          (true, Some(Some(why))) => format!(", read-only (the user kept it read-only: {why})"),
          (true, Some(None)) => ", read-only (the user kept it read-only)".to_owned(),
          (true, None) => {
            ", read-only (inherited from this thread: only the user can switch it)".to_owned()
          }
          _ if spec.read_only => ", read-only".to_owned(),
          _ => String::new(),
        };
        let same_place = spec.tools && !spec.read_only && (writable || !s.read_only(&thread));
        let remember = spec.remember;
        let here = node == s.state().node.as_str();
        let Spawned {
          id,
          place,
          busy,
          kept_out,
          unreached,
        } = Box::pin(spawn_with(
          &s,
          Some(&thread),
          Some(&call),
          spec,
          &scopes,
          guest,
          writable,
          Some(&chosen),
          ttl_secs,
          Default::default(),
        ))
        .await?;
        let ttl_said = ttl_secs
          .map(|secs| format!(", ephemeral ({} idle)", crate::meta::format_ttl(secs)))
          .unwrap_or_default();
        let mode = format!("{mode}{ttl_said}");
        let busy = format!("{not_inherited}{}", busy_said(&busy));
        let own = if same_place && here {
          own_place_said(&s, &thread, &id)
        } else {
          String::new()
        };
        // Said, so the agent does not count on it being remembered.
        let memory = if kept_out {
          format!(" {KEPT_OUT}")
        } else if remember && !here {
          format!(" {MAYBE_KEPT_OUT}")
        } else {
          String::new()
        };
        let busy = format!("{capped}{own}{busy}{memory}");
        // Said first and at once (2026-11-09): the spawner would otherwise
        // see "start unconfirmed" for an hour.
        if let Some(said) = unreached {
          let report = if wake {
            "its report comes back here then, which wakes you"
          } else {
            "its report is kept for the user on this thread"
          };
          return Ok(format!(
            "{said} (Spawned for {node}, in {place}{mode}; {report}.{busy})"
          ));
        }
        Ok(if wake {
          format!(
            "Spawned thread {id} to run on {node}, in {place}{mode}. Its report comes back here when \
             its turn ends, which wakes you; `wait` to have it now, `send` to continue it \
             later.{busy}"
          )
        } else {
          format!(
            "Spawned thread {id} to run on {node}, in {place}{mode}. Its report is kept for the user \
             on this thread and will not wake you; `wait` for it gets it, `send` continues \
             it.{busy}"
          )
        })
      }
      .await;
      outcome(r)
    }
    "send" => {
      let r = async {
        let i: SendInput =
          serde_json::from_value(input).map_err(|e| Error::Config(e.to_string()))?;
        let to: RecordId = i.thread.parse()?;
        let wake = i.wake != Some(false);
        let (node, sent) = send(&s, Some(&thread), &to, &i.message, wake, i.interject).await?;
        let how = match (i.interject, sent) {
          (false, Sent::Passed) => {
            return Ok(format!(
              "Queued for forwarding to thread {to} on {node}. Delivery and turn start are not confirmed."
            ));
          }
          (false, _) => String::new(),
          (true, sent) => format!(": {}", sent.said()),
        };
        Ok(if wake {
          format!(
            "Sent to thread {to}, which runs on {node}{how}. Its reply comes back here as a report; \
             `wait` to have it now."
          )
        } else {
          format!(
            "Sent to thread {to}, which runs on {node}{how}. Its reply is kept for the user on this \
             thread and will not wake you; `wait` for it gets it."
          )
        })
      }
      .await;
      outcome(r)
    }
    "wait" => {
      let i: WaitInput = match serde_json::from_value(input) {
        Ok(i) => i,
        Err(e) => return ToolOutcome::err(e.to_string()),
      };
      let mut threads = Vec::new();
      for t in &i.threads {
        match t.parse::<RecordId>() {
          Ok(id) => threads.push(id),
          Err(e) => return ToolOutcome::err(format!("{t}: {e}")),
        }
      }
      let max = wait_max(i.minutes);
      // A node stopping while it waits replays the call, as often as it
      // takes (`chat::waiting_on_user`).
      crate::chat::waiting_on_user(&s.state().index, &thread, true);
      let waited = wait(&s, &thread, threads, max).await;
      crate::chat::waiting_on_user(&s.state().index, &thread, false);
      ToolOutcome {
        ok: true,
        output: waited.text,
        images: Vec::new(),
        spent: waited.spent.map(|(usage, usd)| Spent {
          model: "threads waited for".into(),
          usage,
          usd,
        }),
        attachments: Vec::new(),
        blobs: Vec::new(),
        generated: Vec::new(),
      }
    }
    "models" => {
      let r = async {
        let i: ModelsInput =
          serde_json::from_value(input).map_err(|e| Error::Config(e.to_string()))?;
        let (models, problems, default) = crate::node::models_of(&s, i.node.as_deref()).await?;
        // This thread's place may set its own default and quick model.
        let place = s.thread_place(&thread).ok().map(|(_, p)| p);
        let here = i
          .node
          .as_deref()
          .is_none_or(|n| n == s.state().node.as_str());
        let default = if here {
          crate::modelset::shown(&crate::modelset::default_said(&s, place.as_ref()).await)
        } else {
          default
        };
        Ok(crate::modelset::render(
          &crate::modelset::settings(&s),
          &models,
          &problems,
          &default,
          &crate::modelset::shown(&crate::modelset::quick_said(&s, place.as_ref()).await),
          &crate::modelset::unmetered(&s),
        ))
      }
      .await;
      outcome(r)
    }
    other => ToolOutcome::err(format!("no tool {other}")),
  }
}

/// Whether `node` is this one or one of the user's others.
pub(crate) fn known(s: &Shared, node: &str) -> Result<()> {
  let state = s.state();
  let ok = node == state.node.as_str()
    || state
      .known_peers()
      .unwrap_or_default()
      .iter()
      .any(|p| p.name == node);
  if ok {
    Ok(())
  } else {
    Err(Error::Config(format!(
      "no node `{node}` among the user's nodes"
    )))
  }
}

/// The last written segment of a thread.
fn last_segment(s: &Shared, thread: &RecordId) -> Result<RecordId> {
  let (root, _) = s.thread_place(thread)?;
  let state = s.state();
  let ctx = ChatContext {
    node: &state.node,
    root: &root,
    index: &state.index,
    blobs: &state.blobs,
  };
  chat::history(&ctx, thread)
    .ok()
    .and_then(|h| h.last_segment)
    .ok_or_else(|| Error::Config(format!("thread {thread} has no conversation yet")))
}

/// What a thread has left of its budget: its limits less what it spent,
/// over all its turns (its own step limit as it is: that one is per turn).
pub(crate) fn remaining(s: &Arc<Shared>, thread: &RecordId) -> Limits {
  let record = s
    .state()
    .index
    .lock()
    .expect("index lock")
    .record(thread)
    .ok()
    .flatten();
  let limits = budget_of(
    &s.state().index.lock().expect("index lock"),
    thread,
    record.as_ref().and_then(|r| r.fields.get("budget")),
  );
  if limits == Limits::default() {
    return limits;
  }
  let (usage, usd) = crate::detached::spent_by_chain(s, thread, None).unwrap_or_default();
  Limits {
    usd: limits.usd.map(|u| (u - usd.unwrap_or(0.0)).max(0.0)),
    tokens: limits
      .tokens
      .map(|t| t.saturating_sub(usage.input_tokens + usage.output_tokens)),
    until: limits.until,
    steps: limits.steps,
  }
}

/// A thread's budget as it stands: the user's `set` of `budget` when there
/// is one (the user taking a spawned thread over by writing in it lifts its
/// spawn budget, design §2.7), else the one it was spawned with (`record`,
/// its record's `budget` field).
pub(crate) fn budget_of(
  index: &stitch_store::Index,
  thread: &RecordId,
  record: Option<&Value>,
) -> Limits {
  match index.current_user_value(thread, "budget").ok().flatten() {
    Some(set) => Limits::from_json(Some(&set.value)),
    None => Limits::from_json(record),
  }
}

/// Lifts a spawned thread's budget when the user writes in it (decided
/// 2026-10-19): the thread is the user's chat from then on, and chats have
/// no budget; reports and messages that wake it run, and what it spawns
/// gets what it asks for. A user's `set` of `budget` to no limits, written
/// once (nothing when the thread had none, or it was lifted already).
pub(crate) fn lift_budget(s: &Shared, thread: &RecordId) -> Result<bool> {
  let budgeted = {
    let state = s.state();
    let index = state.index.lock().expect("index lock");
    let Some(record) = index.record(thread)? else {
      return Ok(false);
    };
    record.fields.get("detached").and_then(Value::as_bool) == Some(true)
      && budget_of(&index, thread, record.fields.get("budget")) != Limits::default()
  };
  if !budgeted {
    return Ok(false);
  }
  crate::meta::set(
    s,
    thread,
    "budget",
    toml::Value::Table(toml::Table::new()),
    Author::user(s.state().node.clone()),
  )?;
  Ok(true)
}

/// The tighter of two limits, but for `a`'s step limit: steps are a turn's
/// own, nothing a parent spends from.
fn tighter(a: Limits, b: Limits) -> Limits {
  fn min<T: PartialOrd>(a: Option<T>, b: Option<T>) -> Option<T> {
    match (a, b) {
      (Some(x), Some(y)) => Some(if x < y { x } else { y }),
      (x, y) => x.or(y),
    }
  }
  Limits {
    usd: min(a.usd, b.usd),
    tokens: min(a.tokens, b.tokens),
    until: min(a.until, b.until),
    steps: a.steps,
  }
}

/// The spawn tool's result for a thread asked to be remembered that its
/// place keeps out of memory (design §2.9).
pub(crate) const KEPT_OUT: &str = "Not remembered: its place's settings say `memory = false`, \
  which wins over `remember: true` (only the user brings it back, `/memory on`); it may still \
  recall.";

/// The same, for one started on another node, whose place's settings
/// are read there.
pub(crate) const MAYBE_KEPT_OUT: &str = "It is remembered unless its place there says `memory = \
  false`, which wins over `remember: true`.";

/// What `spawn` started.
pub(crate) struct Spawned {
  pub id: RecordId,
  /// Its place's label.
  pub place: String,
  /// The writable threads already at work there.
  pub busy: Vec<(RecordId, String)>,
  /// Its place's `memory = false` keeps it out of memory though it was
  /// asked to be remembered (known when it starts here).
  pub kept_out: bool,
  /// The node named was not reached: what to say of it, and which nodes
  /// reached now could run it instead (`unreached_said`).
  pub unreached: Option<String>,
}

/// Starts a thread (see the module docs); its ID, at once, and the place
/// it works in (a label; `unchecked` when it is another node's to resolve
/// and that node did not answer). `parent` is who it reports to, `call`
/// the tool call that spawned it (the step that is written after it,
/// which `From::This` waits for). Third: the writable threads already at
/// work in that place on that node (`busy_in`), for its result to say.
pub(crate) async fn spawn(
  s: &Arc<Shared>,
  parent: Option<&RecordId>,
  call: Option<&str>,
  spec: Spawn,
) -> Result<Spawned> {
  spawn_scoped(s, parent, call, spec, &[]).await
}

/// `spawn`, with threads and efforts attached to its goal (design §2.27):
/// resolved here first (one that names no thread is refused), written with
/// the goal where the thread starts (`Part::Scope`).
pub(crate) async fn spawn_scoped(
  s: &Arc<Shared>,
  parent: Option<&RecordId>,
  call: Option<&str>,
  spec: Spawn,
  scopes: &[crate::api::ScopeTarget],
) -> Result<Spawned> {
  spawn_with(
    s,
    parent,
    call,
    spec,
    scopes,
    false,
    false,
    None,
    None,
    Default::default(),
  )
  .await
}

/// `spawn_scoped`, with an optional idle TTL in seconds (`ttl_secs`), and
/// what whoever asked on the socket is held to (`under`).
pub(crate) async fn spawn_scoped_ttl(
  s: &Arc<Shared>,
  parent: Option<&RecordId>,
  call: Option<&str>,
  spec: Spawn,
  scopes: &[crate::api::ScopeTarget],
  ttl_secs: Option<u64>,
  under: crate::toolset::Ceilings,
) -> Result<Spawned> {
  spawn_with(
    s, parent, call, spec, scopes, false, false, None, ttl_secs, under,
  )
  .await
}

/// `spawn_scoped`, given the spawner's Linux sandbox (`guest`: written as
/// the new thread's `guest = true`; checked by the caller). Apart from
/// `Spawn`, which the protected self-improvement code builds. `writable`:
/// the user let a read-only spawner's thread be writable (a room's
/// question, design §2.27); otherwise it inherits the spawner's read-only.
/// `chosen`: how an agent's spawn chose the model, kept on the thread;
/// none for the user's own. `under`: the ceilings of whoever asked for it,
/// told from its process (`Shared::held_to`), whoever `parent` is said to be.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn spawn_with(
  s: &Arc<Shared>,
  parent: Option<&RecordId>,
  call: Option<&str>,
  spec: Spawn,
  scopes: &[crate::api::ScopeTarget],
  guest: bool,
  writable: bool,
  chosen: Option<&Chosen>,
  ttl_secs: Option<u64>,
  under: crate::toolset::Ceilings,
) -> Result<Spawned> {
  if spec.goal.trim().is_empty() {
    return Err(Error::Config("goal must say what to do".into()));
  }
  let ttl_secs = ttl_secs
    .filter(|&n| n > 0)
    .map(crate::meta::validate_ttl_secs)
    .transpose()?;
  let scope = crate::scopes::scoped(s, scopes).await?;
  let me = s.state().node.to_string();
  let node = spec.node.clone().unwrap_or_else(|| me.clone());
  known(s, &node)?;
  // Never more than whoever starts it was allowed (design §2.14).
  let ceilings = match parent {
    Some(t) => s.ceilings_of(t)?.and(under),
    None => under,
  };
  // Another node is asked first whether it is reached at all: one that is
  // not is asked nothing more (each question would wait out its own
  // timeout), its assignment is queued all the same, and the result says
  // so at once, with the nodes that could run it now (2026-11-09).
  let unreached = if node != me
    && matches!(
      crate::elsewhere::reach(s, &node).await,
      crate::elsewhere::Reach::Unreached
    ) {
    let model = spec
      .model
      .as_deref()
      .filter(|m| !crate::modelset::ALIASES.contains(m));
    let want = crate::elsewhere::Wanted {
      tools: spec.tools,
      place: spec.place.as_deref(),
      model,
    };
    Some(crate::elsewhere::alternatives(s, &node, &want).await)
  } else {
    None
  };
  // An alias is resolved where the thread starts, for its place there.
  // An inherited model was checked as it was taken (`inherited_model`).
  if let Some(m) = spec.model.as_deref()
    && !crate::modelset::ALIASES.contains(&m)
    && unreached.is_none()
    && !chosen.is_some_and(|c| matches!(c.selection.as_str(), "inherit" | "different"))
  {
    crate::node::check_model(s, &node, m).await?;
  }
  let continues = match (&spec.from, parent) {
    (From::None, _) => None,
    (From::This, None) => {
      return Err(Error::Config(
        "context `this` needs a thread to start from (--parent)".into(),
      ));
    }
    (From::This, Some(p)) => Some(Continues {
      shape: Default::default(),
      thread: p.clone(),
      at: match call {
        Some(c) => Upto::Call(c.to_owned()),
        None => Upto::Segment(last_segment(s, p)?),
      },
    }),
    (From::Thread(t), _) => Some(Continues {
      shape: Default::default(),
      thread: t.clone(),
      at: Upto::Segment(last_segment(s, t)?),
    }),
  };
  // It lives with the conversation it continues (it reads it), else with
  // whoever started it, else where the client is (`Spec::at` empty).
  let near = continues
    .as_ref()
    .map(|c| c.thread.clone())
    .or_else(|| parent.cloned());
  let at = near.as_ref().map(|t| s.thread_place(t)).transpose()?;
  // The place asked for, resolved where it runs: here, or by asking that
  // node (one that cannot be asked resolves it when it starts the thread).
  let mut here = None;
  let asked = match &spec.place {
    Some(p) if node == me => {
      let r = resolve_place(s, p)?;
      let found = r.found();
      here = Some(r);
      Some(Some(found))
    }
    Some(_) if unreached.is_some() => Some(None),
    Some(p) => Some(crate::node::peer_place(s, &node, p).await?),
    None => None,
  };
  // It reads the conversation it continues from its own repository.
  if let (Some(c), Some(Some(found))) = (&continues, &asked) {
    same_root(s, c, &found.repo)?;
  }
  let label = match &asked {
    Some(Some(found)) => found.label.clone(),
    Some(None) => format!(
      "{} (unchecked: {node} {})",
      spec.place.as_deref().unwrap_or(""),
      if unreached.is_some() {
        "not reached"
      } else {
        "did not answer"
      }
    ),
    None => at
      .as_ref()
      .map_or_else(|| "global".to_owned(), |(_, p)| p.label(&node, &s.places())),
  };
  let budget = match parent {
    Some(p) if !spec.own_budget => tighter(spec.budget, remaining(s, p)),
    _ => spec.budget,
  };
  // Never looser than whoever spawns it, unless the user said so.
  let read_only = spec.read_only || (!writable && parent.is_some_and(|p| s.read_only(p)));
  let inherited_cwd = (node == me)
    .then(|| {
      spec.cwd.clone().or_else(|| {
        near
          .as_ref()
          .and_then(|t| s.thread_local_cwd(t))
          .map(|p| p.display().to_string())
      })
    })
    .flatten();
  // Writable threads already at work there, said (not refused): two
  // writers in one checkout trip over each other (2026-10-17).
  let busy = if read_only {
    Vec::new()
  } else {
    let (dir, repo) = match (&here, &asked, &at) {
      (Some(r), _, _) => (r.dir.clone(), r.repo.clone()),
      (None, Some(Some(found)), _) => (
        found.dir.as_ref().map(std::path::PathBuf::from),
        found.repo.clone(),
      ),
      (None, _, Some((root, place))) => {
        let dir = (node == me
          && (inherited_cwd.is_some() || *place != crate::place::Place::Global))
          .then(|| {
            let cwd_path = inherited_cwd.as_deref().map(std::path::Path::new);
            crate::place::start_dir(s.place_dir_at(place, cwd_path), cwd_path)
          })
          .flatten();
        (dir, root.repo().to_string())
      }
      _ => (None, String::new()),
    };
    if dir.is_none() && node == me {
      Vec::new()
    } else {
      let except: Vec<&RecordId> = parent.into_iter().collect();
      busy_in(s, &node, dir.as_deref(), &repo, &except)
    }
  };
  let runner: NodeName = node.parse()?;
  let id = RecordId::random(Timestamp::now(), &runner);
  let unreached = unreached.map(|alts| unreached_said(s, &node, &id, &alts));
  let waits_for_step = matches!(&continues, Some(c) if matches!(c.at, Upto::Call(_)));
  if let Some(p) = parent
    && spec.wake
  {
    expect(s, p, &id);
  }
  let fix = spec.fix.clone();
  // Started here and asked to be remembered, but kept out by its place.
  let mut kept_out = false;
  if node == me {
    // A fixer: admitted here, under the lock, before it starts.
    if let Some(t) = &fix {
      crate::selfimprove::admit(s, t, &id).await?;
    }
    let (at, cwd) = match here {
      Some(r) => (
        Some(s.placement(None, false, &r.here)?),
        r.dir.as_ref().map(|d| d.display().to_string()),
      ),
      None => (at, inherited_cwd),
    };
    let detached = crate::detached::Spec {
      goal: spec.goal,
      model: spec.model,
      repo: spec.repo,
      cwd,
      parent: parent.cloned(),
      budget,
      global: spec.global,
      at,
      assignment: None,
      continues,
      id: Some(id.clone()),
      system: None,
      no_tools: !spec.tools,
      tools: spec.toolset,
      skills: spec.skills,
      ceilings,
      keep: !spec.wake,
      remember: spec.remember,
      recall: spec.recall,
      read_only,
      guest,
      scheduled: None,
      // A fixer, or a thread a fixer spawns: the fixers' mode.
      fixer: fix.is_some() || parent.is_some_and(|p| crate::selfimprove::in_fixer_mode(s, p)),
      app: None,
      attachments: Vec::new(),
      scope,
      profile: None,
      chosen: chosen.cloned(),
      ttl_secs,
    };
    kept_out = crate::detached::place_keeps_out(s, &detached);
    if waits_for_step {
      // It reads the spawning step, written once the step's calls return.
      let (p, c) = (
        parent.expect("context this has a parent").clone(),
        call.expect("a call").to_owned(),
      );
      s.detached
        .starting
        .lock()
        .expect("starting lock")
        .insert(id.to_string(), p.to_string());
      let (s, child) = (s.clone(), id.clone());
      tokio::spawn(async move {
        wait_for_step(&s, &p, &c).await;
        let started = crate::detached::start(&s, detached).await;
        s.detached
          .starting
          .lock()
          .expect("starting lock")
          .remove(child.as_str());
        if let Err(e) = started {
          eprintln!("spawning {child}: {e}");
          s.detached.reported.notify_waiters();
        }
      });
    } else {
      let s2 = s.clone();
      let started = tokio::spawn(async move { crate::detached::start(&s2, detached).await })
        .await
        .map_err(|e| Error::Config(format!("spawn task panicked: {e}")))?;
      if let Err(e) = started {
        if let Some(t) = &fix {
          crate::selfimprove::release(s, t, &id, &e.to_string());
        }
        return Err(e);
      }
    }
  } else {
    // A fixer the user asks for from the command line has no thread to
    // report to: its assignment lives in the home workspace.
    let at = match (at, &fix) {
      (None, Some(_)) => s.state().home().map(|h| (h, crate::place::Place::Global)),
      (at, _) => at,
    };
    let Some((root, _)) = at else {
      return Err(Error::Config(
        "a thread for another node needs a thread to report to or start from".into(),
      ));
    };
    let mut draft = Draft::new(kinds::ASSIGNMENT, Author::user(s.state().node.clone()))?
      .body(format!("# {}\n", one_line(&spec.goal)))
      .field("node", node.as_str())?
      .field("goal", spec.goal.as_str())?
      .field("thread", id.as_str())?;
    if let Some(p) = parent {
      draft = draft.reference("reports-to", Ref::to(p.clone()))?;
    }
    if let Some(p) = &spec.place {
      draft = draft.field("place", p.as_str())?;
    }
    if let Some(m) = &spec.model {
      if matches!(m.as_str(), "quick" | "default") {
        // Resolved where it starts (`model_as`, the name), and here too, as
        // `model`: a node older than these names (2026-10-26) reads only
        // that, and refused "quick" at every pass, never starting it.
        let resolved = crate::modelset::named(s, None, Some(m)).await;
        draft = draft
          .field("model", resolved.as_str())?
          .field("model_as", m.as_str())?;
      } else {
        draft = draft.field("model", m.as_str())?;
      }
    }
    if let Some(c) = chosen {
      draft = c.write(draft)?;
    }
    if let Some(b) = budget.to_toml() {
      draft = draft.field("budget", b)?;
    }
    if !spec.tools {
      draft = draft.field("tools", false)?;
    }
    if !spec.wake {
      draft = draft.field("wake", false)?;
    }
    // `memory = true`: remembered (and so recalling), as every build
    // reads it; `recall = true` out of memory, which a build from before
    // 2026-10-29 ignores (out of memory, no recall: its old default).
    if spec.remember {
      draft = draft.field("memory", true)?;
    } else if spec.recall {
      draft = draft.field("recall", true)?;
    }
    if read_only {
      draft = draft.field("approval", "read-only")?;
    }
    if !scopes.is_empty() {
      draft = draft.field("scopes", crate::scopes::field(scopes))?;
    }
    if guest {
      draft = draft.field("guest", true)?;
    }
    if let Some(ttl) = ttl_secs {
      draft = draft.field("ttl_secs", ttl as i64)?;
    }
    if let Some(t) = &fix {
      draft = t.write(draft)?;
    }
    if let Some(c) = &continues {
      draft = c.write(draft)?;
    }
    // Its sets are written before the assignment, but a sync may bring them
    // after it: it says there are ceilings, and is not taken without them
    // (`claim`; an older build ignores this, as it does ceilings).
    if !ceilings.is_empty() {
      draft = draft.field("ceilings", true)?;
    }
    crate::toolset::write_changes(
      &root,
      &s.state().index,
      &s.state().node,
      &id,
      &crate::toolset::Changes {
        tools: spec.toolset.clone(),
        skills: spec.skills.clone(),
        ceilings,
      },
    )?;
    publish(s, &root, draft)?;
    let step = waits_for_step.then(|| {
      (
        parent.expect("a parent").clone(),
        call.expect("a call").to_owned(),
      )
    });
    let s = s.clone();
    tokio::spawn(async move { nudge(&s, &node, step).await });
  }
  Ok(Spawned {
    id,
    place: label,
    busy,
    kept_out,
    unreached,
  })
}

/// What a spawn's result says when the node named was not reached
/// (design §2.7, "A spawn to a node not reached"): that the work is
/// queued there all the same, when that node was last reached, how to
/// withdraw it, and `alts`, the nodes reached now that could run it.
/// Nothing is rerouted: the model decides.
fn unreached_said(s: &Shared, node: &str, id: &RecordId, alts: &[String]) -> String {
  let seen = s.state().seen();
  let last = match seen.peer.get(node).and_then(|p| p.reached) {
    Some(r) => {
      let now = Timestamp::now().as_second().max(0) as u64;
      format!(
        "last seen {} ago",
        crate::jobs::spoken(Duration::from_secs(now.saturating_sub(r)))
      )
    }
    None => "never reached from here".to_owned(),
  };
  let alts = if alts.is_empty() {
    "No other node is reached now that could run it.".to_owned()
  } else {
    format!(
      "Reached now and able to run it: {}. Leave it queued, or `cancel` it and spawn it on one \
       of those.",
      alts.join("; ")
    )
  };
  format!(
    "{node} not reached ({last}): thread {id} is queued there and starts when {node} is back; \
     nothing runs it until then. `cancel {id}` withdraws it. {alts}"
  )
}

/// How deep spawns go at most: a thread this many spawns below one nobody
/// spawned spawns nothing more (a backstop against delegation that
/// recurses; design §2.7, "Delegation does not recurse").
pub(crate) const MAX_SPAWN_DEPTH: usize = 6;

/// How alike two goals must be (Jaccard similarity of their words) to be
/// the same goal: the goals of the 2026-10-19 chain, reworded a little at
/// each step, were 0.94 to 0.99 alike; a goal and its spawner's distinct
/// part of it, 0.35.
const SAME_GOAL: f64 = 0.8;

/// How many times at most a goal is handed on, node to node (A, B, C).
const MAX_GOAL_HOPS: usize = 2;

/// A goal's words, lowercased, for `same_goal`.
fn goal_words(goal: &str) -> std::collections::BTreeSet<String> {
  goal
    .split(|c: char| !c.is_alphanumeric())
    .filter(|w| !w.is_empty())
    .map(str::to_lowercase)
    .collect()
}

/// Whether two goals are the same or nearly (`SAME_GOAL`).
pub(crate) fn same_goal(a: &str, b: &str) -> bool {
  let (a, b) = (goal_words(a), goal_words(b));
  if a.is_empty() || b.is_empty() {
    return false;
  }
  let common = a.intersection(&b).count();
  let all = a.union(&b).count();
  common as f64 / all as f64 >= SAME_GOAL
}

/// The thread and the threads that spawned it in turn (`spawned-by`), with
/// their goals (none for a chat), nearest first, as far as the records go.
fn lineage_goals(s: &Shared, thread: &RecordId) -> Vec<(RecordId, Option<String>)> {
  let index = s.state().index.lock().expect("index lock");
  let mut out: Vec<(RecordId, Option<String>)> = Vec::new();
  let mut at = Some(thread.clone());
  while let Some(t) = at.take() {
    if out.iter().any(|(o, _)| *o == t) || out.len() > MAX_SPAWN_DEPTH {
      break;
    }
    let goal = index.record(&t).ok().flatten().and_then(|r| {
      r.fields
        .get("goal")
        .and_then(Value::as_str)
        .map(str::to_owned)
    });
    at = index.edges_from(&t).ok().and_then(|edges| {
      edges
        .into_iter()
        .find(|e| e.rel == "spawned-by")
        .map(|e| e.dst.id)
    });
    out.push((t, goal));
  }
  out
}

/// A thread of a spawn's lineage, as `handed_on` judges it.
struct Ancestor {
  thread: RecordId,
  goal: Option<String>,
  /// Where it started and where it runs now.
  nodes: [String; 2],
  /// Its record is held here.
  here: bool,
}

/// Whether `goal` may be handed to a thread on `target` by the first thread
/// of `lineage`, which runs on `me` (wherever it started). A goal nobody in
/// the lineage has may go anywhere. The same goal, or nearly, goes only to
/// another node, never back to one of a thread above that had it (a chat's
/// or a distinct goal's node is not one), and `MAX_GOAL_HOPS` times at most.
fn handed_on(lineage: &[Ancestor], goal: &str, me: &str, target: &str) -> Result<()> {
  let same: Vec<(usize, &Ancestor)> = lineage
    .iter()
    .enumerate()
    .filter(|(_, a)| a.goal.as_deref().is_some_and(|g| same_goal(goal, g)))
    .collect();
  let (Some((n, first)), Some(caller)) = (same.first(), lineage.first()) else {
    return Ok(());
  };
  let thread = &caller.thread;
  let refused = |why: String| {
    Err(Error::Config(format!(
      "refused: {why} Do it yourself, here, with your own tools. Spawn only for a separate part \
       of it (a goal of its own). If you cannot do it here, end your turn with `Blocked:` and \
       say why."
    )))
  };
  if target == me {
    let whose = if *n == 0 {
      format!("your own goal (you are thread {thread})")
    } else {
      format!(
        "the goal of thread {}, which spawned you or your spawner",
        first.thread
      )
    };
    return refused(format!(
      "this goal is {whose}, nearly word for word. It was handed to you to do; only another \
       node may be handed it, for work this one cannot do."
    ));
  }
  if let Some((_, a)) = same
    .iter()
    .find(|(n, a)| *n > 0 && a.nodes.iter().any(|node| node == target))
  {
    return refused(format!(
      "this goal already ran on {target} (thread {}); handing it back would loop.",
      a.thread
    ));
  }
  if same.len() > MAX_GOAL_HOPS {
    return refused(format!(
      "this goal has been handed on {MAX_GOAL_HOPS} times already."
    ));
  }
  if let Some(a) = lineage.iter().skip(1).find(|a| !a.here) {
    return refused(format!(
      "thread {}, above you, is not held here (not synced yet, or deleted), so where this goal \
       has been is not known.",
      a.thread
    ));
  }
  Ok(())
}

/// How an agent's spawn chose its thread's model (design §2.7, "Spawn
/// resolution"), kept on the thread's record and carried by an assignment,
/// for `stitch model stats`: what was asked, apart from what it resolved to.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Chosen {
  /// `inherit` (none named), `default`, `quick`, or `explicit`.
  pub selection: String,
  /// Why an `inherit` took the default instead: `reserved`, `unreached`,
  /// `not-listed` or `unknown`.
  pub fallback: Option<String>,
  /// The model the spawner ran on as it spawned (`provider/model`).
  pub parent_model: Option<String>,
}

impl Chosen {
  /// Its fields (`selection`, `selection_fallback`, `parent_model`).
  pub(crate) fn write(&self, mut draft: Draft) -> Result<Draft> {
    draft = draft.field("selection", self.selection.as_str())?;
    if let Some(f) = &self.fallback {
      draft = draft.field("selection_fallback", f.as_str())?;
    }
    if let Some(m) = &self.parent_model {
      draft = draft.field("parent_model", m.as_str())?;
    }
    Ok(draft)
  }

  /// From a record's fields; none without a `selection`.
  pub(crate) fn read(fields: &Value) -> Option<Chosen> {
    let field = |k: &str| fields.get(k).and_then(Value::as_str).map(str::to_owned);
    Some(Chosen {
      selection: field("selection")?,
      fallback: field("selection_fallback"),
      parent_model: field("parent_model"),
    })
  }
}

/// The model a spawn naming none inherits: `own`, the one the spawning
/// loop runs on (design §2.7, "Spawn resolution"), so a job's threads stay
/// on one model. `Err` says why not (a kind for the record, and words for
/// the result), and the spawn takes the default where it starts: a
/// reserved model the user did not ask for by name (a chat the user put on
/// one does not put every thread under it there), or another node that is
/// not reached, or whose list does not confirm it runs the model (a list
/// that cannot be had is not a yes: unlike a model the agent names, which
/// the node refuses itself, nobody chose this one for that node).
async fn inherited_model(
  s: &Arc<Shared>,
  thread: &RecordId,
  own: &str,
  node: Option<&str>,
) -> std::result::Result<String, (&'static str, String)> {
  if !own.contains('/') {
    return Err(("unknown", "this thread's model is not known".into()));
  }
  let model = own.to_owned();
  if reserved_asked(s, thread, &model, node).await.is_err() {
    return Err((
      "reserved",
      format!("{model} is reserved (spawned only when the user asks for it by name)"),
    ));
  }
  let me = s.state().node.to_string();
  if let Some(n) = node.filter(|n| *n != me) {
    known(s, n).map_err(|e| ("unknown", e.to_string()))?;
    if matches!(
      crate::elsewhere::reach(s, n).await,
      crate::elsewhere::Reach::Unreached
    ) {
      return Err((
        "unreached",
        format!("{n} is not reached, so whether it runs {model} is not known"),
      ));
    }
    match crate::node::lists_model(s, n, &model).await {
      Some(true) => {}
      Some(false) => return Err(("not-listed", format!("{n} does not run {model}"))),
      None => {
        return Err((
          "unknown",
          format!("{n} could not say whether it runs {model}"),
        ));
      }
    }
  }
  Ok(model)
}

/// The model of a spawn asking for `different` (`modelset::different`):
/// among the default pool of this thread's place, those the user's
/// reservations let it have and, for another node, that node's list
/// holds (one not reached, or that cannot list, has none: the default
/// there).
async fn different_model(
  s: &Arc<Shared>,
  thread: &RecordId,
  own: &str,
  node: Option<&str>,
) -> (Option<String>, Option<&'static str>) {
  let place = s.thread_place(thread).ok().map(|(_, p)| p);
  let me = s.state().node.to_string();
  let other = node.filter(|n| *n != me);
  if let Some(n) = other
    && (known(s, n).is_err()
      || matches!(
        crate::elsewhere::reach(s, n).await,
        crate::elsewhere::Reach::Unreached
      ))
  {
    return (None, Some("none-other"));
  }
  let mut allowed = Vec::new();
  for m in crate::modelset::pool(s, place.as_ref(), "default").await {
    if reserved_asked(s, thread, &m, node).await.is_err() {
      continue;
    }
    if let Some(n) = other
      && crate::node::lists_model(s, n, &m).await != Some(true)
    {
      continue;
    }
    allowed.push(m);
  }
  crate::modelset::different(s, place.as_ref(), own, &allowed).await
}

/// Refuses an agent's spawn on a model the user's model settings reserve
/// (design §2.7) unless the user asked for it in a message they
/// wrote in `thread` or a thread above it: named it, and where `node` runs
/// a model of its name on another route, unreserved (an Antigravity plan's
/// beside an API key's), named its route too (`modelset::asks_for`).
async fn reserved_asked(
  s: &Arc<Shared>,
  thread: &RecordId,
  model: &str,
  node: Option<&str>,
) -> Result<()> {
  let settings = crate::modelset::settings(s);
  if !crate::modelset::reserved(&settings, model) {
    return Ok(());
  }
  // A node that cannot list its models leaves the name alone to say it.
  let others = match crate::node::models_of(s, node).await {
    Ok((models, _, _)) => crate::modelset::other_routes(&settings, &models, model),
    Err(_) => Vec::new(),
  };
  let unmetered = crate::modelset::unmetered(s);
  let asked = lineage_goals(s, thread).iter().any(|(t, _)| {
    let Ok((root, _)) = s.thread_place(t) else {
      return false;
    };
    let state = s.state();
    let ctx = ChatContext {
      node: &state.node,
      root: &root,
      index: &state.index,
      blobs: &state.blobs,
    };
    let mut texts = chat::user_texts(&chat::thread_events(&ctx, t).unwrap_or_default());
    // The step whose calls run now is written after them.
    texts.extend(chat::unwritten_user_texts(t));
    texts
      .iter()
      .any(|text| crate::modelset::asks_for(text, model, &others, &unmetered))
  });
  if asked {
    return Ok(());
  }
  let instead = if others.is_empty() {
    String::new()
  } else {
    format!(
      " The same model runs unreserved on {}: spawn on that route.",
      others
        .iter()
        .map(|p| format!("`{p}/`"))
        .collect::<Vec<_>>()
        .join(", ")
    )
  };
  Err(Error::Config(format!(
    "refused: {model} is reserved: spawned only when the user asks for it by name, and no \
     message of theirs here does.{instead} Pick another model (`models` ranks them), or leave \
     it out for the default."
  )))
}

/// Refuses a spawn (with tools) that hands `thread`'s own goal, or the
/// goal of a thread above it, straight back down or round in a loop
/// (`handed_on`), or that goes deeper than `MAX_SPAWN_DEPTH` (design §2.7,
/// "Delegation does not recurse").
fn redelegation(s: &Shared, thread: &RecordId, goal: &str, node: &str) -> Result<()> {
  let me = s.state().node.to_string();
  let lineage: Vec<Ancestor> = lineage_goals(s, thread)
    .into_iter()
    .map(|(t, goal)| {
      let started = t.node().to_owned();
      let current = runner(s, &t, &started);
      let here = s
        .state()
        .index
        .lock()
        .expect("index lock")
        .record(&t)
        .is_ok_and(|r| r.is_some());
      Ancestor {
        nodes: [started, current],
        thread: t,
        goal,
        here,
      }
    })
    .collect();
  handed_on(&lineage, goal, &me, node)?;
  // The thread itself and those above it: its depth is one less.
  if lineage.len() > MAX_SPAWN_DEPTH {
    return Err(Error::Config(format!(
      "refused: thread {thread} is {MAX_SPAWN_DEPTH} spawns below the thread that started \
       this work; it spawns nothing more. Do the work yourself, or report `Blocked:` to your \
       spawner."
    )));
  }
  Ok(())
}

/// What a spawn's result says when the budget given was cut to what the
/// spawning thread has left (a child never gets more than its parent has):
/// on 2026-10-19 a two-hour spawn got the six minutes its spawner had left,
/// unsaid, and every later turn of it was refused as past its deadline.
fn capped_said(asked: Limits, left: Limits) -> String {
  let mut said = Vec::new();
  if let Some(until) = left.until
    && asked.until.is_none_or(|a| until < a)
  {
    let now = Timestamp::now();
    let mins = (until.as_second() - now.as_second()).max(0) / 60;
    let at = until
      .to_zoned(jiff::tz::TimeZone::system())
      .strftime("%H:%M")
      .to_string();
    said.push(format!("it must end by {at} ({mins} minutes from now)"));
  }
  if let Some(usd) = left.usd
    && asked.usd.is_none_or(|a| usd < a)
  {
    said.push(format!("it may spend ${usd:.2} at most"));
  }
  if let Some(tokens) = left.tokens
    && asked.tokens.is_none_or(|a| tokens < a)
  {
    said.push(format!("it may use {tokens} tokens at most"));
  }
  if said.is_empty() {
    return String::new();
  }
  format!(
    " Its budget is this thread's remainder: {}. Turns past it do not run (the reports and \
     messages that come for it then are kept in its transcript).",
    said.join(", ")
  )
}

/// What a writable spawn says when a spawned thread starts another in its
/// own place on its own node: allowed (an orchestrator splits a big job),
/// but the usual reason it happens is a thread delegating what it was
/// handed (design §2.7, "Delegation does not recurse").
fn own_place_said(s: &Arc<Shared>, thread: &RecordId, child: &RecordId) -> String {
  let spawned = s
    .state()
    .index
    .lock()
    .expect("index lock")
    .edges_from(thread)
    .ok()
    .is_some_and(|edges| edges.iter().any(|e| e.rel == "spawned-by"));
  if !spawned {
    return String::new();
  }
  let (Ok((_, mine)), Ok((_, theirs))) = (s.thread_place(thread), s.thread_place(child)) else {
    return String::new();
  };
  if mine != theirs {
    return String::new();
  }
  format!(
    " Note: you were spawned to work in this place, and {child} writes in it too. Hand it only \
     a separate part of your goal, never the goal itself, and do your own part yourself."
  )
}

/// What a spawn's result says of the writable threads already at work
/// where it went (`busy_in`); empty when none.
pub(crate) fn busy_said(busy: &[(RecordId, String)]) -> String {
  if busy.is_empty() {
    return String::new();
  }
  let names: Vec<String> = busy
    .iter()
    .map(|(id, title)| match title.trim() {
      "" => format!("thread {id}"),
      t => format!("thread {id} \"{t}\""),
    })
    .collect();
  format!(
    " Note: another writable thread is working in that place on that node ({}): the two may \
     write over each other there. It was not refused; `cancel` one, or `send` to coordinate, if \
     that was not intended.",
    names.join(", ")
  )
}

/// A place a spawn asks for, found on the node that runs it.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub(crate) struct Found {
  /// The project's name, or the folder.
  pub label: String,
  /// The repository its threads are written in (a project's own; the
  /// home workspace's otherwise).
  pub repo: String,
  /// The directory, on that node (absent from an older node's answer).
  #[serde(default)]
  pub dir: Option<String>,
}

/// A directory or named place (`project:<name-or-id>`, `global`), as a chat
/// started in it is placed (`Shared::place_of_dir`), without listing a
/// project seen for the first time.
pub(crate) struct Resolved {
  pub here: (crate::place::Place, Option<crate::place::Checkout>),
  pub dir: Option<std::path::PathBuf>,
  label: String,
  repo: String,
}

impl Resolved {
  pub(crate) fn found(&self) -> Found {
    Found {
      label: self.label.clone(),
      repo: self.repo.clone(),
      dir: self
        .dir
        .as_deref()
        .map(|d| same_dir(d).display().to_string()),
    }
  }
}

/// A directory as compared with another: canonical where it exists.
fn same_dir(d: &std::path::Path) -> std::path::PathBuf {
  std::fs::canonicalize(d).unwrap_or_else(|_| d.to_owned())
}

/// Writable threads at work on `node` in `dir` (the directory their shells
/// start in), other than `except`: what a spawn there says (design §2.7,
/// "Spawning into a busy place"), never refused. From the records, as
/// `threads` reads them: a detached thread working or blocked, run by
/// `node`, not read-only. Their directory is computed here for this
/// node's own; for another node's it is their record's `cwd`, else (no
/// `cwd`: started in their place's directory there) the same repository.
pub(crate) fn busy_in(
  s: &Arc<Shared>,
  node: &str,
  dir: Option<&std::path::Path>,
  repo: &str,
  except: &[&RecordId],
) -> Vec<(RecordId, String)> {
  let me = s.state().node.to_string();
  // Canonical here; another node's as it said it (canonical there).
  let dir = dir.map(|d| {
    if node == me {
      same_dir(d)
    } else {
      d.to_owned()
    }
  });
  let mut out = Vec::new();
  for id in listed(s, None, true) {
    if except.contains(&&id) {
      continue;
    }
    let (_, word) = state_of(s, &id);
    if !matches!(word, "working" | "blocked") || s.read_only(&id) {
      continue;
    }
    let (record, title) = {
      let index = s.state().index.lock().expect("index lock");
      let Ok(Some(record)) = index.record(&id) else {
        continue;
      };
      let title = index.title(&id).ok().flatten();
      (record, title)
    };
    if runner(s, &id, record.node.as_str()) != node {
      continue;
    }
    let Ok((root, place)) = s.thread_place(&id) else {
      continue;
    };
    let cwd = record.fields.get("cwd").and_then(Value::as_str);
    let same = if node == me {
      if place == crate::place::Place::Global && cwd.is_none() {
        false
      } else {
        let cwd_node = record
          .fields
          .get("cwd_node")
          .and_then(Value::as_str)
          .unwrap_or(record.node.as_str());
        let local_cwd = (cwd_node == me)
          .then_some(cwd)
          .flatten()
          .map(std::path::Path::new);
        let theirs = crate::place::start_dir(s.place_dir_at(&place, local_cwd), local_cwd);
        matches!((&dir, theirs), (Some(a), Some(b)) if *a == same_dir(&b))
      }
    } else {
      match (cwd, &dir) {
        (Some(c), Some(d)) => std::path::Path::new(c) == d,
        (None, _) => root.repo().to_string() == repo && place != crate::place::Place::Global,
        (Some(_), None) => false,
      }
    };
    if same {
      let goal = record
        .fields
        .get("goal")
        .and_then(Value::as_str)
        .map(one_line);
      out.push((id, title.or(goal).unwrap_or_default()));
    }
  }
  out
}

/// `path` (`~` for the home directory, `project:<name-or-id>`, or `global`)
/// on this node as a place; an error when a directory path is not a
/// directory here or a named project is unknown.
pub(crate) fn resolve_place(s: &Shared, path: &str) -> Result<Resolved> {
  use crate::place::Place;
  let me = s.state().node.to_string();
  let trimmed = path.trim();
  if trimmed == "global" {
    let repo = s
      .state()
      .home()
      .map(|h| h.repo().to_string())
      .unwrap_or_default();
    return Ok(Resolved {
      here: (Place::Global, None),
      dir: None,
      label: "global".into(),
      repo,
    });
  }
  if let Some(spec) = trimmed.strip_prefix("project:") {
    let spec = spec.trim();
    let places = s.places();
    let found = places
      .projects
      .iter()
      .find(|p| p.repo.as_str() == spec)
      .cloned()
      .or_else(|| {
        let matches: Vec<_> = places
          .projects
          .iter()
          .filter(|p| p.name == spec || p.remote.as_deref() == Some(spec))
          .collect();
        (matches.len() == 1).then(|| matches[0].clone())
      });
    let Some(project) = found else {
      let dup: Vec<String> = places
        .projects
        .iter()
        .filter(|p| p.name == spec)
        .map(|p| format!("project:{}", p.repo))
        .collect();
      if dup.len() > 1 {
        return Err(Error::Config(format!(
          "`{trimmed}` matches more than one project: {}",
          dup.join(", ")
        )));
      }
      return Err(Error::Config(format!("no known project `{spec}` on {me}")));
    };
    let place = Place::Project(project.repo.clone());
    let dir = s.place_dir(&place);
    let label = place.label(&me, &places);
    return Ok(Resolved {
      here: (place, None),
      dir,
      label,
      repo: project.repo.to_string(),
    });
  }
  let dir = crate::place::expand_home(trimmed);
  if !dir.is_dir() {
    return Err(Error::Config(format!(
      "`{path}` is not a directory on {me}: name a checkout or folder there, or `project:<name-or-id>`"
    )));
  }
  let here = s.place_of_dir(Some(&dir.display().to_string()));
  let label = match &here {
    // A project seen for the first time is not listed yet: its checkout's name.
    (Place::Project(_), Some(co)) => co.name(),
    (p, _) => p.label(&me, &s.places()),
  };
  let repo = match &here.0 {
    Place::Project(repo) => repo.to_string(),
    _ => s
      .state()
      .home()
      .map(|h| h.repo().to_string())
      .unwrap_or_default(),
  };
  Ok(Resolved {
    here,
    dir: Some(dir),
    label,
    repo,
  })
}

/// A thread placed in `repo` that continues `c`'s conversation reads it
/// from its own repository: the two must be one.
fn same_root(s: &Arc<Shared>, c: &Continues, repo: &str) -> Result<()> {
  let (root, _) = s.thread_place(&c.thread)?;
  if root.repo().to_string() == repo {
    return Ok(());
  }
  Err(Error::Config(
    "a thread in another place cannot start from this conversation (it reads it from its own \
     place's records): leave context out and put what it needs in the goal"
      .into(),
  ))
}

/// What became of a message `send` sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Sent {
  /// It starts a turn here (after the one running, if any).
  Turn,
  /// Woven into the turn running here (`interject`).
  Woven,
  /// Passed to the node that runs the thread, which does either.
  Passed,
}

impl Sent {
  /// As the tool's result says it, for an `interject`.
  pub(crate) fn said(self) -> &'static str {
    match self {
      Sent::Woven => "woven into its running turn",
      Sent::Turn => "no turn runs on it, so it starts a turn",
      Sent::Passed => {
        "passed on to that node, which weaves it into its running turn, or starts a turn when \
         none runs"
      }
    }
  }
}

/// Continues `thread` with `message`, on the node that owns it; its reply
/// is reported to `from`. With `interject`, a loop running on it there
/// takes it between its steps, and reports its last reply to `from` when
/// it ends; with none running it starts a turn, as without. That node's
/// name, and what became of the message.
pub(crate) async fn send(
  s: &Arc<Shared>,
  from: Option<&RecordId>,
  thread: &RecordId,
  message: &str,
  wake: bool,
  interject: bool,
) -> Result<(String, Sent)> {
  send_as(s, from, thread, message, wake, interject, None, &[], false).await
}

/// `send`, the message written as from `label` (loose ends' auto-handling,
/// `crate::loose::FROM`) instead of the user or the sending thread, with
/// the threads and efforts `scopes` attached (design §2.27). `typed`: the
/// user's own message (a client's `Request::Send` with no `from`): a turn
/// it starts is a chat's, with `[chat] max_steps` and asking the user for
/// more at that limit, wherever it runs (`TurnOpts::typed`); its budget
/// stays the thread's. Not an app's message nor an action's press, which
/// come with no `from` either.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn send_as(
  s: &Arc<Shared>,
  from: Option<&RecordId>,
  thread: &RecordId,
  message: &str,
  wake: bool,
  interject: bool,
  label: Option<&str>,
  scopes: &[crate::api::ScopeTarget],
  typed: bool,
) -> Result<(String, Sent)> {
  let typed = typed && from.is_none() && label.is_none();
  if message.trim().is_empty() && scopes.is_empty() {
    return Err(Error::Config("message is empty".into()));
  }
  // A thread compacted into another goes on there.
  let thread = &crate::fork::current(s, thread);
  // A fixer gets no other thread to act for it (docs/self-improve.md §5).
  if let Some(f) = from {
    crate::selfimprove::may_send(s, f, thread)?;
  }
  // A room: its participants answer there (design §2.27); a round runs
  // on it here, or the one running takes it, or on the node that hosts it.
  if crate::rooms::is_room_here(s, thread) {
    let said = crate::rooms::Said {
      text: message.to_owned(),
      attachments: Vec::new(),
      scope: crate::scopes::scoped(s, scopes).await?,
      spoken: false,
      from: match (label, from) {
        (Some(l), _) => Some(l.to_owned()),
        (None, Some(f)) => Some(format!("thread {f}")),
        (None, None) => None,
      },
      ..Default::default()
    };
    // Decided again when the room is moved or compacted meanwhile.
    for _ in 0..3 {
      let thread = &crate::fork::current(s, thread);
      let (host, stand) = crate::rooms::host(s, thread).await;
      let Some(host) = host else {
        let said = crate::rooms::Said {
          stand: Some(stand),
          ..said.clone()
        };
        match crate::rooms::send(s, thread, said).await? {
          Some(how) if how.starts_with("taken") => {
            return Ok((s.state().node.to_string(), Sent::Woven));
          }
          Some(_) => return Ok((s.state().node.to_string(), Sent::Turn)),
          None => continue,
        }
      };
      if said.from.is_none() {
        crate::meta::read_on_send(s, thread);
      }
      if host.reached {
        crate::rooms::settle_with(s, thread, &host.node).await;
      }
      let (root, _) = s.thread_place(thread)?;
      let round = ForRound {
        from: said.from.as_deref(),
        scopes,
        ..Default::default()
      };
      let given = crate::rooms::give(s, thread, &host.node, &stand, || {
        forward_round(s, &root, &host.node, thread, message, round)
      })?;
      if given.is_some() {
        return Ok((host.node, Sent::Passed));
      }
    }
    return Err(crate::rooms::being_moved(thread));
  }
  // The user typing says they read what was there (design §2.25).
  if from.is_none() && label.is_none() {
    crate::meta::read_on_send(s, thread);
  }
  let (owner, root) = whereabouts(s, thread).await?;
  if let Some(f) = from
    && wake
  {
    expect(s, f, thread);
  }
  let as_label = label;
  let label = match label {
    Some(l) => l.to_owned(),
    None => from.map_or_else(|| "user".to_owned(), |f| format!("thread {f}")),
  };
  let asker = chat::Asker {
    thread: from.cloned(),
    keep: !wake,
    typed,
    chat: None,
  };
  // Resolved here first, so a scope that names no thread is refused now
  // (the node that writes the message resolves it again from its targets).
  let scope = crate::scopes::scoped(s, scopes).await?;
  if owner != s.state().node.as_str() {
    forward(
      s, &root, &owner, thread, message, from, !wake, interject, None, as_label, scopes, typed,
    )?;
    return Ok((owner, Sent::Passed));
  }
  if interject
    && crate::detached::interject_with(s, thread, message, &label, asker, Vec::new(), scope.clone())
  {
    return Ok((owner, Sent::Woven));
  }
  // The cut may have closed the queue while we were sending. Do not
  // turn a refused interjection into a new turn on the next start.
  if interject && s.detached.is_stopping() {
    return Err(Error::Config("the node is stopping".into()));
  }
  if crate::detached::try_turn_with(
    s.clone(),
    thread.clone(),
    message.to_owned(),
    label,
    from.cloned(),
    Vec::new(),
    !wake,
    crate::detached::TurnOpts {
      scope,
      typed,
      ..Default::default()
    },
  ) == crate::detached::TurnAdmit::Deleted
  {
    return Err(Error::Config("that thread was deleted".into()));
  }
  Ok((owner, Sent::Turn))
}

/// Whether a record here says what `thread` may not go past.
fn has_ceilings(s: &Shared, thread: &RecordId) -> Result<bool> {
  let index = s.state().index.lock().expect("index lock");
  Ok(!crate::toolset::changes(&index, thread)?.ceilings.is_empty())
}

/// Fails while an assignment says its thread has ceilings and their record
/// is not here: a sync brings each record on its own.
fn ceilings_here(s: &Shared, record: &stitch_records::Record, thread: &RecordId) -> Result<()> {
  if record.field_bool("ceilings") == Some(true) && !has_ceilings(s, thread)? {
    return Err(Error::Config(format!(
      "the tools {thread} may not have are not synced here yet"
    )));
  }
  Ok(())
}

/// A message for a thread that runs on another node (`owner`): an
/// assignment there, which it takes as its next turn, or weaves into the
/// turn running (`interject`); its reply is reported to `from`. `chat`:
/// the user typed it into the thread on this node (`elsewhere::chat`), so
/// its turn is a chat's there, followed live from here, with its files
/// and the model the client picked. `typed`: the user's own message sent
/// with no live follower (`send_as`), run there with a chat's step limit
/// (`typed` on the assignment). The assignment.
#[allow(clippy::too_many_arguments)]
pub(crate) fn forward(
  s: &Arc<Shared>,
  root: &stitch_store::RecordRoot,
  owner: &str,
  thread: &RecordId,
  message: &str,
  from: Option<&RecordId>,
  keep: bool,
  interject: bool,
  chat: Option<AsChat<'_>>,
  label: Option<&str>,
  scopes: &[crate::api::ScopeTarget],
  typed: bool,
) -> Result<RecordId> {
  let mut draft = Draft::new(kinds::ASSIGNMENT, Author::user(s.state().node.clone()))?
    .body(format!("# {}\n", one_line(message)))
    .field("node", owner)?
    .field("goal", message)?
    .field("thread", thread.as_str())?
    .field("continue", true)?
    // Every node reads the thread as working from it on (`turn_open`).
    .reference("thread", Ref::to(thread.clone()))?;
  // As a spawn's: a new chat's sets may arrive after its first message.
  if has_ceilings(s, thread)? {
    draft = draft.field("ceilings", true)?;
  }
  if let Some(f) = from {
    draft = draft.reference("reports-to", Ref::to(f.clone()))?;
  }
  if keep {
    draft = draft.field("wake", false)?;
  }
  if interject {
    draft = draft.field("interject", true)?;
  }
  // The user's own (a node that does not know the field runs it as a
  // message from the user, with a detached turn's limits).
  if typed && from.is_none() && label.is_none() {
    draft = draft.field("typed", true)?;
  }
  // Who it is from, when neither the user nor a thread (loose ends).
  if let Some(l) = label {
    draft = draft.field("from", l)?;
  }
  // Resolved where its message is written (`scopes_of`).
  if !scopes.is_empty() {
    draft = draft.field("scopes", crate::scopes::field(scopes))?;
  }
  if let Some(c) = chat {
    draft = draft.field("chat", true)?;
    if let Some(m) = c.model {
      draft = draft.field("model", m)?;
    }
    if c.spoken {
      draft = draft.field("spoken", true)?;
    }
    if c.not_user {
      draft = draft.field("not_user", true)?;
    }
    if let Some(p) = c.room_turn
      && let Some(t) = crate::rooms::turn_field(p)
    {
      draft = draft.field("room_turn", t)?;
    }
    for a in c.attachments {
      draft = draft.attach(a.clone());
    }
  }
  let id = publish(s, root, draft)?;
  let (s, o) = (s.clone(), owner.to_owned());
  tokio::spawn(async move { nudge(&s, &o, None).await });
  Ok(id)
}

/// What a message for a room carries beside its text (`forward_round`).
#[derive(Clone, Copy, Default)]
pub(crate) struct ForRound<'a> {
  /// Who it is from, when not the user (`thread <id>`, `end user <name>`).
  pub(crate) from: Option<&'a str>,
  pub(crate) attachments: &'a [stitch_records::Attachment],
  pub(crate) scopes: &'a [crate::api::ScopeTarget],
  /// Said in a voice call.
  pub(crate) spoken: bool,
  /// Not the user's own. A room lifts no taint for anyone, wherever its
  /// round runs, so nothing reads it today: it is kept as said, for a node
  /// that would.
  pub(crate) not_user: bool,
}

/// A message for a room whose round runs on another node (`host`, design
/// §2.27): an assignment of its own form (`room_round`), which that node
/// takes by running the round (`rooms::take_round`). It has no `node`,
/// `thread` nor `continue`, which a build from before it reads: a message
/// to continue a thread would run a model on the room itself, and one
/// without `continue` would start a thread under the room's ID where the
/// room is not synced yet. Such a build does not see it is for it.
pub(crate) fn forward_round(
  s: &Arc<Shared>,
  root: &stitch_store::RecordRoot,
  host: &str,
  room: &RecordId,
  message: &str,
  round: ForRound<'_>,
) -> Result<RecordId> {
  let state = s.state();
  let mut draft = Draft::new(kinds::ASSIGNMENT, Author::user(state.node.clone()))?
    .body(format!("# {}\n", one_line(message)))
    .field("room_round", true)?
    .field("host", host)?
    .field("room", room.as_str())?
    .field("goal", message)?
    // It goes with the room when that is deleted.
    .reference("thread", Ref::to(room.clone()))?;
  let ctx = ChatContext {
    node: &state.node,
    root,
    index: &state.index,
    blobs: &state.blobs,
  };
  // The room as it stands here, which the host has first.
  if let Some(head) = chat::line_head(&ctx, room)? {
    draft = draft.field("after", head.as_str())?;
  }
  if !crate::meta::can_run_programs() {
    draft = draft.field("by_owner", true)?;
  }
  if let Some(f) = round.from {
    draft = draft.field("from", f)?;
  }
  if round.spoken {
    draft = draft.field("spoken", true)?;
  }
  if round.not_user {
    draft = draft.field("not_user", true)?;
  }
  if !round.scopes.is_empty() {
    draft = draft.field("scopes", crate::scopes::field(round.scopes))?;
  }
  for a in round.attachments {
    draft = draft.attach(a.clone());
  }
  let id = publish(s, root, draft)?;
  let (s, o) = (s.clone(), host.to_owned());
  tokio::spawn(async move { nudge(&s, &o, None).await });
  Ok(id)
}

/// Writes that this node took `assignment`, a message.
pub(crate) fn taken(
  s: &Shared,
  root: &stitch_store::RecordRoot,
  assignment: &RecordId,
) -> Result<()> {
  let node = s.state().node.clone();
  let claim = Draft::new(kinds::CLAIM, Author::node(node.clone()))?
    .reference("claims", Ref::to(assignment.clone()))?
    .body(format!("# taken by {node}\n"));
  publish(s, root, claim)?;
  Ok(())
}

/// Writes that the round this node ran on `assignment`, a room's message,
/// is over: a second claim on it, `ended`. Written too for a node that is
/// gone, by the one the user moves the room on (`rooms::move_to`).
pub(crate) fn ended(
  s: &Shared,
  root: &stitch_store::RecordRoot,
  assignment: &RecordId,
) -> Result<()> {
  let node = s.state().node.clone();
  let claim = Draft::new(kinds::CLAIM, Author::node(node.clone()))?
    .field("ended", true)?
    .reference("claims", Ref::to(assignment.clone()))?
    .body(format!("# ended by {node}\n"));
  publish(s, root, claim)?;
  Ok(())
}

/// A message the user typed into a thread on one node, for the node it
/// runs on (`forward`): its files, and the model the client picked.
#[derive(Clone, Copy, Default)]
pub(crate) struct AsChat<'a> {
  pub(crate) attachments: &'a [stitch_records::Attachment],
  pub(crate) model: Option<&'a str>,
  /// Said in a voice call (`spoken` on the assignment).
  pub(crate) spoken: bool,
  /// A room's messages relayed to this participant (`room_turn` on the
  /// assignment, design §2.27): written with the message there.
  pub(crate) room_turn: Option<&'a stitch_records::Part>,
  /// Not the user's own (an end user's chat, a process the node does not
  /// tell is the user): `not_user` on the assignment, so the node that
  /// runs it leaves its turn held by the thread's taint (docs/events.md,
  /// "Taint"). A node that does not know the field holds every turn on a
  /// tainted thread anyway.
  pub(crate) not_user: bool,
}

/// Before a turn on a thread: its repository is synced with the peers, so
/// the turn continues from the latest step written anywhere instead of
/// forking the thread from an older one, and one continued elsewhere
/// since is run there. The turn waits on each peer a short while
/// (`catch_up_budget`: 1 second on the local network, 3 elsewhere, none
/// for one that failed in the last minute); a sync not done by then goes
/// on in the background, and what it brings is taken in when it ends. A
/// chat (`always` false) syncs only for a thread another node has written
/// to; a turn nobody typed always does, since this node cannot tell it
/// was continued elsewhere.
pub(crate) async fn catch_up(s: &Arc<Shared>, thread: &RecordId, always: bool) {
  catch_up_within(s, thread, always, Duration::ZERO).await
}

/// `catch_up` for a thread resuming as its node starts: while no peer is
/// reached (a machine just booted, its network not up yet), tried again
/// for `CATCH_UP_AT_START`, so what was written while the node was down
/// (an answer to the question the thread waited on) is here before the
/// thread goes on, and it does not ask again.
pub(crate) async fn catch_up_at_start(s: &Arc<Shared>, thread: &RecordId) {
  // Only a thread that waited on the user: others go on as before.
  let patience = if open_approvals(s, thread).is_empty() {
    Duration::ZERO
  } else {
    CATCH_UP_AT_START
  };
  catch_up_within(s, thread, true, patience).await
}

/// How long a thread resuming at start tries to reach a peer.
const CATCH_UP_AT_START: Duration = Duration::from_secs(30);

async fn catch_up_within(s: &Arc<Shared>, thread: &RecordId, always: bool, patience: Duration) {
  let me = s.state().node.to_string();
  let elsewhere = s
    .state()
    .index
    .lock()
    .expect("index lock")
    .thread_segments(thread)
    .unwrap_or_default()
    .iter()
    .any(|(id, _, _)| id.node() != me);
  if !elsewhere && !always {
    return;
  }
  let Ok((root, _)) = s.thread_place(thread) else {
    return;
  };
  let state = s.state().clone();
  let peers = tokio::task::spawn_blocking(move || state.known_peers())
    .await
    .ok()
    .and_then(|r| r.ok())
    .unwrap_or_default();
  let repo = root.repo().clone();
  if patience.is_zero() {
    let seen = s.state().seen();
    let waits = peers.iter().filter_map(|p| {
      let addr = p.addr().ok()?;
      let budget = catch_up_budget(p, seen.peer.get(&p.name), now_secs());
      let running = catching_up(s, p.name.clone(), addr, root.clone());
      Some(running.wait(budget))
    });
    futures_util::future::join_all(waits).await;
    let _ = s.state().index.lock().expect("index lock").refresh(&root);
    return;
  }
  // Waiting on the user's answer: peers are waited for as they always
  // were, and tried again until one is reached.
  let until = tokio::time::Instant::now() + patience;
  loop {
    let syncs = peers.iter().filter_map(|p| p.addr().ok()).map(|addr| {
      let (s, repo) = (s.clone(), repo.clone());
      async move {
        let Some(net) = s.net() else {
          return false;
        };
        match tokio::time::timeout(Duration::from_secs(5), net.sync_with(addr, &repo)).await {
          Ok(Ok(report)) => {
            s.brought(report.received.len());
            true
          }
          _ => false,
        }
      }
    });
    let reached = futures_util::future::join_all(syncs).await;
    if reached.is_empty()
      || reached.iter().any(|r| *r)
      || tokio::time::Instant::now() + Duration::from_secs(2) >= until
    {
      break;
    }
    tokio::time::sleep(Duration::from_secs(2)).await;
  }
  let _ = s.state().index.lock().expect("index lock").refresh(&root);
}

/// How long a turn's start waits on a peer on the local network.
const CATCH_UP_LAN: Duration = Duration::from_secs(1);
/// How long it waits on one reached through a relay, a tailnet or the
/// internet.
const CATCH_UP_REMOTE: Duration = Duration::from_secs(3);
/// A peer that failed to be reached this recently is not waited for: its
/// catch-up runs in the background only.
const CATCH_UP_FAILED_WITHIN: Duration = Duration::from_secs(60);
/// A catch-up left to the background: the peer reached within this…
const CATCH_UP_CONNECT: Duration = Duration::from_secs(10);
/// …and the whole of it over within this, else given up (the next sync
/// brings it).
const CATCH_UP_BACKGROUND: Duration = Duration::from_secs(120);

fn now_secs() -> u64 {
  std::time::SystemTime::now()
    .duration_since(std::time::UNIX_EPOCH)
    .map(|d| d.as_secs())
    .unwrap_or(0)
}

/// How long a turn's start waits on `peer` (what this node last knew of
/// it, `seen`): none when it failed in the last minute, 1 second when it
/// was last reached on the local network (or, never reached, lists a
/// local address), 3 otherwise.
fn catch_up_budget(peer: &stitch_net::Peer, seen: Option<&stitch_net::Seen>, now: u64) -> Duration {
  if let Some(failed) = seen.and_then(|s| s.failed)
    && now.saturating_sub(failed) < CATCH_UP_FAILED_WITHIN.as_secs()
  {
    return Duration::ZERO;
  }
  let lan = seen
    .and_then(|s| s.on_lan())
    .unwrap_or_else(|| peer.addrs.iter().any(|a| stitch_net::is_local_ip(a.ip())));
  if lan { CATCH_UP_LAN } else { CATCH_UP_REMOTE }
}

/// The catch-ups running, by peer and repository: a turn starting while
/// one runs waits on it rather than starting another.
pub(crate) type CatchUps =
  std::sync::Mutex<std::collections::HashMap<(String, String), CatchingUp>>;

/// A catch-up running in the background.
#[derive(Clone)]
pub(crate) struct CatchingUp {
  done: tokio::sync::watch::Receiver<bool>,
  /// A turn stopped waiting on it before it ended: what it brings is
  /// taken in when it does.
  late: Arc<std::sync::atomic::AtomicBool>,
}

impl CatchingUp {
  /// Waits for it to end, `budget` at most (it goes on regardless).
  async fn wait(self, budget: Duration) {
    let mut done = self.done;
    let ended = !budget.is_zero()
      && tokio::time::timeout(budget, done.wait_for(|d| *d))
        .await
        .is_ok_and(|r| r.is_ok());
    if !ended {
      self.late.store(true, std::sync::atomic::Ordering::SeqCst);
    }
  }
}

/// Starts `sync` in the background under `key` (unless one runs there
/// already: that one is returned), then `then` with its result and
/// whether a turn stopped waiting on it.
fn run_once<T, S, F, G>(
  running: &Arc<CatchUps>,
  key: (String, String),
  sync: S,
  then: F,
) -> CatchingUp
where
  T: Send + 'static,
  S: std::future::Future<Output = T> + Send + 'static,
  F: FnOnce(T, bool) -> G + Send + 'static,
  G: std::future::Future<Output = ()> + Send + 'static,
{
  let mut map = running.lock().expect("catch-ups lock");
  if let Some(c) = map.get(&key) {
    return c.clone();
  }
  let (tx, done) = tokio::sync::watch::channel(false);
  let c = CatchingUp {
    done,
    late: Default::default(),
  };
  map.insert(key.clone(), c.clone());
  drop(map);
  let (running, late) = (running.clone(), c.late.clone());
  tokio::spawn(async move {
    let out = sync.await;
    running.lock().expect("catch-ups lock").remove(&key);
    let _ = tx.send(true);
    then(out, late.load(std::sync::atomic::Ordering::SeqCst)).await;
  });
  c
}

/// `root`'s catch-up with peer `name`, at `addr`: what arrived is indexed
/// by the session itself; one a turn stopped waiting on is then taken in
/// as a peer's sync is (`after_sync`). One that could not reach the peer
/// says so (`stitch peer ls`), and the next turns do not wait on it.
fn catching_up(
  s: &Arc<Shared>,
  name: String,
  addr: iroh::EndpointAddr,
  root: stitch_store::RecordRoot,
) -> CatchingUp {
  let key = (name.clone(), root.repo().to_string());
  let s2 = s.clone();
  let repo = root.repo().clone();
  let sync = async move {
    let Some(net) = s2.net() else {
      return Ok(Err(stitch_net::AskError::Unreachable(
        crate::embedded::NO_NETWORK.into(),
      )));
    };
    tokio::time::timeout(
      CATCH_UP_BACKGROUND,
      net.sync_within(addr, &repo, CATCH_UP_CONNECT),
    )
    .await
  };
  let s = s.clone();
  run_once(
    &s.detached.catch_ups.clone(),
    key,
    sync,
    move |out, late| async move {
      match out {
        Ok(Ok(report)) if late && !report.received.is_empty() => {
          let st = s.state().clone();
          let _ = tokio::task::spawn_blocking(move || {
            st.index.lock().expect("index lock").refresh(&root)
          })
          .await;
          after_sync(&s).await;
        }
        Ok(Ok(report)) => s.brought(report.received.len()),
        Ok(Err(stitch_net::AskError::Unreachable(why))) => s.state().note_failed(&name, &why),
        _ => {}
      }
    },
  )
}

/// Where a message for a thread goes: the node that runs it (`runner`)
/// and its repository. A thread just spawned is reachable before its
/// record is here: one about to start here (once the spawning step is
/// written) is waited for a little; one assigned to another node is
/// reached through its assignment (that node takes the message once the
/// thread runs there).
async fn whereabouts(
  s: &Arc<Shared>,
  thread: &RecordId,
) -> Result<(String, stitch_store::RecordRoot)> {
  let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
  loop {
    let record = s
      .state()
      .index
      .lock()
      .expect("index lock")
      .record(thread)?
      .filter(|r| r.kind == kinds::THREAD);
    if let Some(r) = record {
      let (root, _) = s.thread_place(thread)?;
      return Ok((runner(s, thread, &r.node), root));
    }
    let starting = s
      .detached
      .starting
      .lock()
      .expect("starting lock")
      .contains_key(thread.as_str());
    if !starting {
      break;
    }
    if tokio::time::Instant::now() >= deadline {
      return Err(Error::Config(format!(
        "{thread} starts once the step that spawned it is written: send in your next step"
      )));
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
  }
  let assigned = spawn_assignment(s, thread)?;
  if let Some(a) = assigned
    && let Some(node) = a.fields.get("node").and_then(Value::as_str)
    && let Some(root) = s.state().root(&a.repo)
  {
    if assignment_cancelled(s, &a.id) {
      return Err(Error::Config(format!("{thread}: start cancelled")));
    }
    if assignment_failed(s, &a.id) {
      let why = start_failure(s, thread).unwrap_or_default();
      return Err(Error::Config(format!(
        "{thread}: failed to start on {node}: {why}"
      )));
    }
    return Ok((node.to_owned(), root));
  }
  Err(Error::Config(format!("no thread {thread} here")))
}

/// The original assignment, before its thread record has arrived as well as after.
pub(crate) fn spawn_assignment(
  s: &Shared,
  thread: &RecordId,
) -> Result<Option<stitch_store::IndexedRecord>> {
  let assignments = s
    .state()
    .index
    .lock()
    .expect("index lock")
    .records_shared(kinds::ASSIGNMENT)?;
  Ok(
    assignments
      .iter()
      .find(|a| {
        a.fields.get("thread").and_then(Value::as_str) == Some(thread.as_str())
          && a.fields.get("continue").and_then(Value::as_bool) != Some(true)
      })
      .cloned(),
  )
}

/// A cancellation of an unconfirmed start also names the assignment. It is
/// durable, so a late claim must not launch it, even after a node restarts.
pub(crate) fn assignment_cancelled(s: &Shared, assignment: &RecordId) -> bool {
  s.state()
    .index
    .lock()
    .expect("index lock")
    .sources(kinds::REPORT, "assignment", assignment, None)
    .is_ok_and(|reports| {
      reports
        .iter()
        .any(|r| r.fields.get("outcome").and_then(Value::as_str) == Some("cancelled"))
    })
}

/// How long a start may go unconfirmed (no thread record back from the node
/// it was given to) before lists stop counting it as working.
pub(crate) const UNCONFIRMED: std::time::Duration = std::time::Duration::from_secs(3600);

/// What became of a start not confirmed here (no thread record): its report
/// says `cancelled` (withdrawn) or `failed` (the node it went to could not
/// start it); `unconfirmed` once it has waited `UNCONFIRMED`; else none
/// (still starting, as far as anyone here knows).
pub(crate) fn start_outcome(s: &Shared, thread: &RecordId) -> Option<String> {
  let reports = s
    .state()
    .index
    .lock()
    .expect("index lock")
    .sources(kinds::REPORT, "thread", thread, None)
    .unwrap_or_default();
  for want in ["cancelled", "failed"] {
    if reports
      .iter()
      .any(|r| r.fields.get("outcome").and_then(Value::as_str) == Some(want))
    {
      return Some(want.into());
    }
  }
  let a = spawn_assignment(s, thread).ok().flatten()?;
  let waited = Timestamp::now().duration_since(a.created);
  (!waited.is_negative() && waited.unsigned_abs() >= UNCONFIRMED).then(|| "unconfirmed".into())
}

/// Why a start failed, as the node it went to said it (its `failed` report).
pub(crate) fn start_failure(s: &Shared, thread: &RecordId) -> Option<String> {
  s.state()
    .index
    .lock()
    .expect("index lock")
    .sources(kinds::REPORT, "thread", thread, None)
    .ok()?
    .into_iter()
    .filter(|r| r.fields.get("outcome").and_then(Value::as_str) == Some("failed"))
    .find_map(|r| {
      r.fields
        .get("error")
        .and_then(Value::as_str)
        .map(str::to_owned)
    })
}

/// The node a thread was given to, by its spawn assignment.
fn assigned_node(s: &Shared, thread: &RecordId) -> Option<String> {
  spawn_assignment(s, thread)
    .ok()
    .flatten()?
    .fields
    .get("node")
    .and_then(Value::as_str)
    .map(str::to_owned)
}

/// Whether the node an assignment went to gave up starting it (its `failed`
/// report): a later claim must not try again.
pub(crate) fn assignment_failed(s: &Shared, assignment: &RecordId) -> bool {
  s.state()
    .index
    .lock()
    .expect("index lock")
    .sources(kinds::REPORT, "assignment", assignment, None)
    .is_ok_and(|reports| {
      reports
        .iter()
        .any(|r| r.fields.get("outcome").and_then(Value::as_str) == Some("failed"))
    })
}

/// The node a new thread's assignment went to could not start it, again and
/// again for `START_GIVE_UP`: a `failed` report to whoever spawned it, with
/// the error, so the thread ends there instead of "starting" for ever.
pub(crate) fn fail_start(
  s: &Arc<Shared>,
  root: &stitch_store::RecordRoot,
  a: &stitch_store::IndexedRecord,
  thread: &RecordId,
  error: &str,
) -> Result<()> {
  if assignment_failed(s, &a.id) || assignment_cancelled(s, &a.id) {
    return Ok(());
  }
  let assignment = root.read_record(&a.id)?;
  let node = s.state().node.clone();
  let mut draft = Draft::new(kinds::REPORT, Author::node(node.clone()))?
    .field("final", true)?
    .field("outcome", "failed")?
    .field("error", error)?
    .reference("thread", Ref::to(thread.clone()))?
    .reference("assignment", Ref::to(a.id.clone()))?
    .body(format!(
      "# {}: failed\n\nNot started: {node} could not start this thread: {error}\n\nNothing ran. \
       Spawn it again once that is fixed.\n",
      assignment.title().unwrap_or("thread")
    ));
  if let Some(parent) = assignment.refs.first("reports-to") {
    draft = draft.reference("reports-to", parent.clone())?;
  }
  if assignment.field_bool("wake") == Some(false) {
    draft = draft.field("wake", false)?;
  }
  publish(s, root, draft)?;
  deliver(s);
  if let Some(parent) = assignment.refs.first("reports-to") {
    let owner = {
      let index = s.state().index.lock().expect("index lock");
      index
        .record(&parent.id)?
        .map(|r| runner_in(&index, &parent.id, &r.node))
        .unwrap_or_else(|| a.node.clone())
    };
    if owner != node.as_str() {
      let s = s.clone();
      tokio::spawn(async move { nudge(&s, &owner, None).await });
    }
  }
  Ok(())
}

pub(crate) fn cancel_pending(s: &Arc<Shared>, thread: &RecordId, text: &str) -> Result<String> {
  let a = spawn_assignment(s, thread)?
    .ok_or_else(|| Error::Config(format!("no thread {thread} here")))?;
  let node = a
    .fields
    .get("node")
    .and_then(Value::as_str)
    .ok_or_else(|| Error::Config("assignment has no node".into()))?
    .to_owned();
  let root = s
    .state()
    .root(&a.repo)
    .ok_or_else(|| Error::Config(format!("repository {} is not held here", a.repo)))?;
  if !assignment_cancelled(s, &a.id) {
    let assignment = root.read_record(&a.id)?;
    let mut draft = Draft::new(kinds::REPORT, Author::node(s.state().node.clone()))?
      .field("final", true)?.field("outcome", "cancelled")?
      .reference("thread", Ref::to(thread.clone()))?
      .reference("assignment", Ref::to(a.id.clone()))?
      .body(format!("# {}: cancelled\n\n{text}\n\nAssignment withdrawn before its start was confirmed. If it already started on {node}, it stops when this cancellation arrives.\n", assignment.title().unwrap_or("thread")));
    if let Some(parent) = assignment.refs.first("reports-to") {
      draft = draft.reference("reports-to", parent.clone())?;
    }
    if assignment.field_bool("wake") == Some(false) {
      draft = draft.field("wake", false)?;
    }
    publish(s, &root, draft)?;
    crate::detached::stop_reported(s);
    s.detached.reported.notify_waiters();
    deliver(s);
    if let Some(parent) = assignment.refs.first("reports-to") {
      let owner = {
        let index = s.state().index.lock().expect("index lock");
        index
          .record(&parent.id)?
          .map(|r| runner_in(&index, &parent.id, &r.node))
      };
      if let Some(owner) = owner
        && owner != s.state().node.as_str()
        && owner != node
      {
        let s = s.clone();
        tokio::spawn(async move { nudge(&s, &owner, None).await });
      }
    }
  }
  let (s, target) = (s.clone(), node.clone());
  tokio::spawn(async move { nudge(&s, &target, None).await });
  Ok(node)
}

/// The node that runs a thread's turns nobody typed (a message sent to it,
/// reports): the one that continued it last, as far as this node knows
/// (the writer of its latest segment), else the one that started it.
pub(crate) fn runner(s: &Shared, thread: &RecordId, started_on: &str) -> String {
  runner_in(
    &s.state().index.lock().expect("index lock"),
    thread,
    started_on,
  )
}

/// `runner`, with the index at hand.
pub(crate) fn runner_in(
  index: &stitch_store::Index,
  thread: &RecordId,
  started_on: &str,
) -> String {
  let line = crate::rewind::line_in(index, thread);
  // Rewound, nothing after it yet: the node it was rewound on goes on.
  if let Some(r) = &line.open
    && run_choice(index, thread).is_none()
  {
    return r.node.clone();
  }
  let head = line.head;
  match run_choice(index, thread) {
    // The user had it run there (design §2.7, "Continue on another node").
    Some(RunsOn { node: Some(n), .. }) => n,
    // Brought back to `by` ("Continue here"): it runs there until another
    // node continues it.
    Some(RunsOn { node: None, by, at }) => match head {
      Some(h) if h.timestamp() > at => h.node().to_owned(),
      _ => by,
    },
    None => head.map_or_else(|| started_on.to_owned(), |h| h.node().to_owned()),
  }
}

/// The user's choice of where a thread runs (design §2.7, "Continue on
/// another node"): the latest user's `set` of `runs-on`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RunsOn {
  /// The node its turns run on, whichever node they are typed into;
  /// `None`: brought back ("Continue here"), chats run where typed again.
  pub(crate) node: Option<String>,
  /// The node that wrote the choice.
  pub(crate) by: String,
  pub(crate) at: jiff::Timestamp,
}

/// The field of a thread's `set` records that says where it runs.
pub(crate) const RUNS_ON: &str = "runs-on";

pub(crate) fn run_choice(index: &stitch_store::Index, thread: &RecordId) -> Option<RunsOn> {
  let set = index.current_user_value(thread, RUNS_ON).ok().flatten()?;
  Some(RunsOn {
    node: set
      .value
      .as_str()
      .filter(|n| !n.is_empty())
      .map(str::to_owned),
    by: set.record.node().to_owned(),
    at: set.record.timestamp(),
  })
}

/// The node a thread was set to run on, when it is another than this one:
/// a chat typed into it here goes there (`elsewhere::chat`).
pub(crate) fn pinned_elsewhere(s: &Shared, thread: &RecordId) -> Option<String> {
  let state = s.state();
  let node = run_choice(&state.index.lock().expect("index lock"), thread)?.node?;
  (node != state.node.as_str()).then_some(node)
}

/// The node that owns a thread the user chose no node for, when it is
/// another than this one: where the user's chats go by default when typed
/// into the web client or the app (`Peer::owner_default`; the TUI's run
/// where typed). "Run here" is a choice (`runs-on` = ""), so it is not this.
pub(crate) fn owner_elsewhere(s: &Shared, thread: &RecordId) -> Option<String> {
  let state = s.state();
  let index = state.index.lock().expect("index lock");
  owner_elsewhere_in(&index, thread, state.node.as_str())
}

/// `owner_elsewhere` from an index, for the node named `me` (the app reads
/// it to say where an unpinned thread's turns run). For a room: the node
/// that runs a round typed here (`rooms::host_in`), whoever wrote it last.
pub fn owner_elsewhere_in(
  index: &stitch_store::Index,
  thread: &RecordId,
  me: &str,
) -> Option<String> {
  if run_choice(index, thread).is_some() {
    return None;
  }
  if crate::rooms::is_room(index, thread) {
    return crate::rooms::host_in(index, thread, me);
  }
  let started = index.record(thread).ok().flatten()?.node.to_string();
  let owner = runner_in(index, thread, &started);
  (owner != me).then_some(owner)
}

/// Has a thread run on `node` from now on, whichever node its messages
/// are typed into (`Some`), or brings it back (`None`, "Continue here"):
/// chats run where they are typed again, and what nobody types runs here
/// until another node continues it. The user's call (a `set` of
/// `runs-on`); what is said back.
pub(crate) async fn run_on(
  s: &Arc<Shared>,
  thread: &RecordId,
  node: Option<&str>,
) -> Result<String> {
  let thread = &crate::fork::current(s, thread);
  let me = s.state().node.to_string();
  let node = node.filter(|n| !n.is_empty() && *n != "here");
  // Only a node that runs programs (shells) runs a thread for the user: a
  // phone would run its turns with no shells. Asked of it, as `models`
  // and places are; one not reached is taken at its word later.
  let mut unasked = false;
  if let Some(n) = node {
    known(s, n)?;
    match crate::elsewhere::runs_programs(s, n).await {
      Ok(Some(())) => {}
      Ok(None) => unasked = true,
      Err(why) => {
        return Err(Error::Config(format!(
          "thread {thread} cannot run on {n}: {why}. Pick a node with shells (`stitch status` \
           lists your nodes)."
        )));
      }
    }
  }
  let (root, _) = s.thread_place(thread)?;
  let set = || {
    crate::meta::set(
      s,
      thread,
      RUNS_ON,
      toml::Value::String(node.unwrap_or("").to_owned()),
      Author::user(s.state().node.clone()),
    )
  };
  if crate::rooms::is_room_here(s, thread) {
    crate::rooms::move_to(s, thread, node, set).await?;
  } else {
    set()?;
  }
  // Every node knows at once, the one named first.
  let repo = root.repo().clone();
  {
    let (s, repo, node) = (s.clone(), repo.clone(), node.map(str::to_owned));
    tokio::spawn(async move {
      if let Some(n) = node.filter(|n| *n != s.state().node.as_str()) {
        reach(&s, &n, &repo).await;
      }
      crate::node::sync_one(&s, &repo).await;
    });
  }
  let unasked = match node {
    Some(n) if unasked => format!(
      " ({n} was not reached to ask whether it runs programs (shells); if it runs none, bring \
       the thread back)"
    ),
    _ => String::new(),
  };
  let room = crate::rooms::is_room_here(s, thread);
  let said = match node {
    Some(n) if room && n == me => format!(
      "Room {thread} runs on {n} (this node): messages typed into it on any node have their \
       round run here, and those nodes follow it live. Each participant still runs where it is \
       set to."
    ),
    Some(n) if room => format!(
      "Room {thread} now runs on {n}: what you type into it has its round run there, streamed \
       here, and goes on without this node. Each participant still runs where it is set to. \
       `/run-on here` (Continue here) brings it back."
    ),
    None if room => {
      format!("Room {thread} runs here again: a message's round runs on the node it is typed into.")
    }
    Some(n) if n == me => format!(
      "Thread {thread} runs on {n} (this node): messages typed into it on any node run here, and \
       those nodes follow its turns live. `/run-on here` there (Continue here) takes it back."
    ),
    Some(n) => format!(
      "Thread {thread} now runs on {n}: what you type into it here goes there, and its turns \
       stream here as they run (on {n}'s shells, files and tools). `/run-on here` (Continue \
       here) brings it back."
    ),
    None => format!(
      "Thread {thread} runs here again: messages run on the node they are typed into, and what \
       nobody types (reports, messages) runs on {me}."
    ),
  };
  Ok(format!("{said}{unasked}"))
}

fn publish(s: &Shared, root: &stitch_store::RecordRoot, draft: Draft) -> Result<RecordId> {
  let record = root.publish(&s.state().node, draft)?;
  s.state().index.lock().expect("index lock").refresh(root)?;
  Ok(record.id)
}

/// `parent` now waits on a report from `child`, asked for now.
fn expect(s: &Shared, parent: &RecordId, child: &RecordId) {
  s.detached
    .outstanding
    .lock()
    .expect("outstanding lock")
    .entry(parent.to_string())
    .or_default()
    .push((child.to_string(), Timestamp::now()));
}

fn one_line(s: &str) -> String {
  let line = s.lines().next().unwrap_or("").trim();
  let mut t: String = line.chars().take(80).collect();
  if line.chars().count() > 80 || s.lines().count() > 1 {
    t.push('…');
  }
  t
}

async fn wait_for_step(s: &Arc<Shared>, thread: &RecordId, call: &str) {
  let until = tokio::time::Instant::now() + STEP_WAIT;
  while !step_written(s, thread, call) && tokio::time::Instant::now() < until {
    tokio::time::sleep(Duration::from_millis(200)).await;
  }
}

/// Lets `node` know now: syncs with it (once `step`, a tool call of a
/// thread, is written), or claims here when it is this node.
pub(crate) async fn nudge(s: &Arc<Shared>, node: &str, step: Option<(RecordId, String)>) {
  if let Some((thread, call)) = step {
    wait_for_step(s, &thread, &call).await;
  }
  if node == s.state().node.as_str() {
    claim_all(s).await;
  } else {
    crate::node::sync_all(s, Some(node)).await;
  }
}

/// Syncs `repo` with peer `node` now (5 seconds at most): whether it was
/// reached. This node itself is always reached.
pub(crate) async fn reach(s: &Arc<Shared>, node: &str, repo: &stitch_records::RepoId) -> bool {
  if node == s.state().node.as_str() {
    return true;
  }
  let state = s.state().clone();
  let peer = tokio::task::spawn_blocking(move || state.known_peers())
    .await
    .ok()
    .and_then(|r| r.ok())
    .unwrap_or_default()
    .into_iter()
    .find(|p| p.name == node);
  let (Some(addr), Some(net)) = (peer.and_then(|p| p.addr().ok()), s.net()) else {
    return false;
  };
  match tokio::time::timeout(Duration::from_secs(5), net.sync_with(addr, repo)).await {
    Ok(Ok(report)) => {
      s.brought(report.received.len());
      true
    }
    _ => false,
  }
}

/// Whether tool call `call` of `thread` is written.
pub(crate) fn step_written(s: &Shared, thread: &RecordId, call: &str) -> bool {
  let Ok((root, _)) = s.thread_place(thread) else {
    return false;
  };
  let state = s.state();
  let ctx = ChatContext {
    node: &state.node,
    root: &root,
    index: &state.index,
    blobs: &state.blobs,
  };
  chat::thread_events(&ctx, thread)
    .map(|events| {
      events
        .iter()
        .any(|e| matches!(e, Event::ToolCall(c) if c.id == call))
    })
    .unwrap_or(false)
}

/// Takes the assignments for this node it has not taken: new threads,
/// once the conversation they continue is here, and messages.
pub(crate) async fn claim_all(s: &Arc<Shared>) {
  let state = s.state();
  let me = state.node.to_string();
  let mine: Vec<stitch_store::IndexedRecord> = {
    let index = state.index.lock().expect("index lock");
    let deleted = index.deleted_threads_shared().unwrap_or_default();
    index
      .unclaimed_assignments(&me)
      .unwrap_or_default()
      .into_iter()
      .filter(|a| {
        // An assignment whose thread was already deleted (e.g. an expired
        // ephemeral thread whose assignment outlived the purge) can never be
        // started or reported on.
        a.fields
          .get("thread")
          .and_then(Value::as_str)
          .and_then(|t| t.parse::<RecordId>().ok())
          .is_none_or(|t| !deleted.contains(&t))
      })
      .collect()
  };
  // New threads first: a message sent to one before it was here (in the
  // same sync) is taken once it runs.
  let mut mine = mine;
  mine.sort_by_key(|a| a.fields.get("continue").and_then(Value::as_bool) == Some(true));
  for a in mine {
    if s
      .detached
      .claimed
      .lock()
      .expect("claimed lock")
      .contains(a.id.as_str())
    {
      continue;
    }
    if let Err(e) = claim(s, &a).await {
      eprintln!("assignment {}: {e}", a.id);
    }
  }
}

/// Takes one assignment, unless what it needs is not here yet.
async fn claim(s: &Arc<Shared>, a: &stitch_store::IndexedRecord) -> Result<()> {
  let state = s.state();
  let Some(root) = state.root(&a.repo) else {
    return Ok(());
  };
  let record = root.read_record(&a.id)?;
  if record.field_bool("room_round") == Some(true) {
    return crate::rooms::take_round(s, &root, &a.id, &record);
  }
  let to = record.refs.first("reports-to").map(|r| r.id.clone());
  let goal = record.field_str("goal").unwrap_or("").to_owned();
  let Some(thread) = record
    .field_str("thread")
    .and_then(|t| t.parse::<RecordId>().ok())
  else {
    return Err(Error::Config("an assignment without its thread".into()));
  };
  if state
    .index
    .lock()
    .expect("index lock")
    .is_deleted(&thread)?
  {
    return Ok(());
  }
  if record.field_bool("continue") == Some(true) {
    // A message for a thread here.
    if state
      .index
      .lock()
      .expect("index lock")
      .record(&thread)?
      .is_none()
    {
      return Ok(());
    }
    ceilings_here(s, &record, &thread)?;
    let Some(_claim_guard) = crate::detached::begin_claim(s, &thread) else {
      return Ok(());
    };
    // Typed into the thread on another node, which follows it live
    // (design §2.7, "Continue on another node").
    let chat = record.field_bool("chat") == Some(true);
    if !s
      .detached
      .claimed
      .lock()
      .expect("claimed lock")
      .insert(a.id.to_string())
    {
      return Ok(());
    }
    if chat {
      // Before its claim is written: a stop finds it, or came before it.
      s.detached.passed.waits(a.id.as_str());
    }
    taken(s, &root, &a.id)?;
    let label = match record.field_str("from") {
      Some(f) if f == crate::loose::FROM => f.to_owned(),
      _ => to
        .as_ref()
        .map_or_else(|| format!("user@{}", a.node), |t| format!("thread {t}")),
    };
    let keep = record.field_bool("wake") == Some(false);
    // A chat that is not the user's own (an end user's, a process the
    // sending node did not tell is the user): its turn stays held by the
    // thread's taint (docs/events.md, "Taint").
    let not_user = chat && record.field_bool("not_user") == Some(true);
    // The user's own message, sent there with nobody following it
    // (`send_as`): a chat's step limit all the same.
    let typed = !chat
      && to.is_none()
      && record.field_str("from").is_none()
      && record.field_bool("typed") == Some(true);
    // Into the loop running on it, when sent to interject.
    let asker = chat::Asker {
      thread: to.clone(),
      keep,
      // A chat's left untaken is the user's too (not one that is not).
      typed: typed || (chat && to.is_none() && !not_user),
      chat: chat.then(|| a.id.clone()),
    };
    // Its files, here before its turn reads them (they sync lazily).
    let attachments = record.attachments.clone();
    let missing = chat::missing_blobs(&state.blobs, &attachments);
    if !missing.is_empty() {
      crate::node::fetch_blobs(s, &missing).await;
    }
    let picked = record
      .field_str("model")
      .filter(|_| chat)
      .map(str::to_owned);
    let scope = crate::scopes::of_record(s, &record).await;
    // A room's relay never (an older node asks for it): woven, the thread
    // would not say which relay it answers, and the room would never have
    // the reply (design §2.27).
    if record.field_bool("interject") == Some(true)
      && !record.fields.contains_key("room_turn")
      && crate::detached::interject_with(
        s,
        &thread,
        &goal,
        &label,
        asker,
        attachments.clone(),
        scope.clone(),
      )
    {
      if let Some(m) = picked.as_deref() {
        // Keep the model the client picked for the thread's next turns when
        // this node runs it (the running turn keeps its own model).
        let place = s.thread_place(&thread).ok().map(|(_, p)| p);
        let resolved = crate::modelset::picked(s, place.as_ref(), m).await;
        match s
          .config
          .resolve_authenticated(&s.data, Some(&resolved))
          .await
        {
          Ok((_, provider, model)) => {
            let full = format!("{provider}/{model}");
            if let Err(e) = crate::meta::keep_model_in(s, &root, &thread, &full) {
              eprintln!("thread {thread}: its model not kept: {e}");
            }
          }
          Err(e) => {
            let note = format!(
              "[{} does not run {m} ({e}): keeping the thread's current model.]",
              s.state().node
            );
            eprintln!("thread {thread}: {note}");
            s.live
              .push(thread.as_str(), crate::live::LiveEvent::Note(note));
          }
        }
      }
      return Ok(());
    }
    crate::detached::turn_with(
      s.clone(),
      thread,
      goal,
      label,
      to,
      Vec::new(),
      keep,
      crate::detached::TurnOpts {
        chat: chat.then(|| a.id.clone()),
        attachments,
        // The model its client picked, when this node runs it.
        model: picked,
        // Said in a voice call there: its reply is read aloud.
        spoken: chat && record.field_bool("spoken") == Some(true),
        scope,
        // Relayed from a room by the node that runs it (design §2.27).
        room_turn: record
          .fields
          .get("room_turn")
          .filter(|_| chat)
          .and_then(crate::rooms::turn_of_field),
        typed,
        not_user,
        ..Default::default()
      },
    );
    return Ok(());
  }
  if assignment_cancelled(s, &a.id) || assignment_failed(s, &a.id) {
    return Ok(());
  }
  let continues = Continues::of(&record);
  let ctx = ChatContext {
    node: &state.node,
    root: &root,
    index: &state.index,
    blobs: &state.blobs,
  };
  if state
    .index
    .lock()
    .expect("index lock")
    .record(&thread)?
    .is_some()
  {
    return Ok(());
  }
  let near = continues
    .as_ref()
    .map(|c| c.thread.clone())
    .or_else(|| to.clone());
  if !s
    .detached
    .claimed
    .lock()
    .expect("claimed lock")
    .insert(a.id.to_string())
  {
    return Ok(());
  }
  let failed = |e: Error, permanent: bool| {
    let (first, tries) = {
      let mut failures = s.detached.start_failures.lock().expect("failures lock");
      let entry = failures
        .entry(a.id.to_string())
        .or_insert((Timestamp::now(), 0));
      entry.1 += 1;
      *entry
    };
    let error = if permanent || give_up_start(first, tries, Timestamp::now()) {
      match fail_start(s, &root, a, &thread, &e.to_string()) {
        Ok(()) => {
          s.detached
            .start_failures
            .lock()
            .expect("failures lock")
            .remove(a.id.as_str());
          return Err(Error::Config(format!(
            "{e}; given up after {tries} tries, its spawner told"
          )));
        }
        Err(write) => write,
      }
    } else {
      e
    };
    // Retry on a later pass, including if the report could not be written.
    s.detached
      .claimed
      .lock()
      .expect("claimed lock")
      .remove(a.id.as_str());
    Err(error)
  };
  if let Some(c) = &continues
    && let Err(e) = chat::inherited_from_ready(&ctx, c)
  {
    return failed(e, false);
  }
  if let Err(e) = ceilings_here(s, &record, &thread) {
    return failed(e, false);
  }
  let at = match near.as_ref().map(|t| s.thread_place(t)).transpose() {
    Ok(at) => at,
    Err(e) => return failed(e, false),
  };
  // The place it was spawned for, as it is here now; gone since it was
  // asked (or never asked: its spawner could not reach this node), it
  // works where it would have without, and is told so.
  let mut goal = goal;
  let (at, cwd) = match record.field_str("place") {
    Some(p) => {
      let placed = resolve_place(s, p).and_then(|r| {
        if let Some(c) = &continues {
          same_root(s, c, &r.repo)?;
        }
        let dir = r.dir.as_ref().map(|d| d.display().to_string());
        Ok((s.placement(None, false, &r.here)?, dir))
      });
      match placed {
        Ok((at, dir)) => (Some(at), dir),
        Err(e) => {
          goal = format!(
            "[Stitch: this thread was spawned to work in `{p}`, but {e}. It works in its \
             spawner's place instead: say so in your report if the goal needs that one.]\n\n{goal}"
          );
          (at, None)
        }
      }
    }
    None => (at, None),
  };
  let fixer = crate::selfimprove::Ticket::read(&record).is_some()
    || to
      .as_ref()
      .is_some_and(|p| crate::selfimprove::in_fixer_mode(s, p));
  let mut spec = crate::detached::Spec {
    goal,
    // As named (`quick`, `default`), resolved here; else the model itself.
    model: record
      .field_str("model_as")
      .or_else(|| record.field_str("model"))
      .map(str::to_owned),
    chosen: Chosen::read(&a.fields),
    repo: None,
    cwd,
    parent: to,
    budget: Limits::from_json(a.fields.get("budget")),
    global: false,
    at,
    assignment: Some(a.id.clone()),
    continues,
    id: Some(thread.clone()),
    system: None,
    no_tools: record.field_bool("tools") == Some(false),
    tools: Vec::new(),
    skills: Vec::new(),
    keep: record.field_bool("wake") == Some(false),
    remember: record.field_bool("memory") == Some(true),
    // An assignment from before `recall` (no field): out of memory
    // altogether, as it was written.
    recall: record.field_bool("memory") == Some(true) || record.field_bool("recall") == Some(true),
    // The mode it was spawned with (the assignment's): the thread is not
    // written yet, so no switch of the user's applies to it.
    read_only: record.field_str("approval") == Some("read-only"),
    guest: record.field_bool("guest") == Some(true),
    scheduled: None,
    fixer,
    app: None,
    attachments: Vec::new(),
    scope: crate::scopes::of_record(s, &record).await,
    profile: None,
    // Written with its sets before the assignment (copied below, for a
    // thread in another repository).
    ceilings: Default::default(),
    ttl_secs: record
      .fields
      .get("ttl_secs")
      .and_then(|v| v.as_integer())
      .and_then(|n| u64::try_from(n).ok())
      .filter(|&n| n > 0),
  };
  // Its sets are in the assignment's repository. A thread that starts in
  // another gets them there too: a node may hold only that one.
  let placed = match crate::detached::placed(s, &spec) {
    Ok((at, _)) => at,
    Err(e) => return failed(e, false),
  };
  if placed.repo() != root.repo() {
    let sets = crate::toolset::changes(&state.index.lock().expect("index lock"), &thread);
    match sets {
      Ok(c) => (spec.tools, spec.skills, spec.ceilings) = (c.tools, c.skills, c.ceilings),
      Err(e) => return failed(e, false),
    }
  }
  // A fixer of Stitch: admitted here, the node that runs it (its daily
  // cap, one at a time, the issue's attempts), or not started at all.
  let fix = crate::selfimprove::Ticket::read(&record);
  if let Some(t) = &fix {
    if let Err(e) = crate::issues::find(s, t.issue.as_str()) {
      return failed(e, false);
    }
    if let Err(e) = crate::selfimprove::admit(s, t, &thread).await {
      return failed(e, true);
    }
  }
  if let Err(e) = crate::detached::start(s, spec).await {
    if let Some(t) = &fix {
      crate::selfimprove::release(s, t, &thread, &e.to_string());
    }
    let permanent = matches!(e, Error::NoCheckoutOrOrigin(_));
    return failed(e, permanent);
  }
  s.detached
    .start_failures
    .lock()
    .expect("failures lock")
    .remove(a.id.as_str());
  Ok(())
}

/// How long a new thread's start may keep failing here, and in how many
/// tries at least, before it is given up (`fail_start`).
pub(crate) const START_GIVE_UP: std::time::Duration = std::time::Duration::from_secs(600);
const START_GIVE_UP_TRIES: u32 = 3;

/// Whether a start failing since `first`, `tries` times, is given up.
fn give_up_start(first: Timestamp, tries: u32, now: Timestamp) -> bool {
  let failing = now.duration_since(first);
  tries >= START_GIVE_UP_TRIES && !failing.is_negative() && failing.unsigned_abs() >= START_GIVE_UP
}

/// Serialises and coalesces concurrent [`after_sync`] calls: at most one pass
/// runs at a time, and callers that arrive while a pass is already running
/// trigger at most one follow-up pass once it finishes. Re-entrant calls on
/// the same task (e.g. `claim` -> `scopes::of_record` -> `sync_all` ->
/// `after_sync`) record a follow-up request and return immediately instead of
/// self-deadlocking on `gate`.
#[derive(Default)]
pub(crate) struct AfterSync {
  gate: tokio::sync::Mutex<()>,
  wanted: std::sync::atomic::AtomicU64,
  done: std::sync::atomic::AtomicU64,
}

tokio::task_local! {
  static IN_AFTER_SYNC: Arc<std::sync::atomic::AtomicBool>;
}

/// After records arrived by sync: memory folds them, approvals waiting
/// here look again, detached threads cancelled elsewhere stop,
/// assignments for this node are taken, and reports for threads here are
/// delivered.
pub(crate) async fn after_sync(s: &Arc<Shared>) {
  use std::sync::atomic::{AtomicBool, Ordering};
  let my = s.after_sync.wanted.fetch_add(1, Ordering::AcqRel) + 1;
  if IN_AFTER_SYNC
    .try_with(|reentered| {
      reentered.store(true, Ordering::Release);
    })
    .is_ok()
  {
    return;
  }
  let _guard = s.after_sync.gate.lock().await;
  if s.after_sync.done.load(Ordering::Acquire) >= my {
    return;
  }
  let reentered = Arc::new(AtomicBool::new(false));
  for _ in 0..3 {
    reentered.store(false, Ordering::Release);
    let target = s.after_sync.wanted.load(Ordering::Acquire);
    IN_AFTER_SYNC
      .scope(reentered.clone(), after_sync_once(s))
      .await;
    s.after_sync.done.store(target, Ordering::Release);
    if !reentered.load(Ordering::Acquire) {
      break;
    }
  }
}

async fn after_sync_once(s: &Arc<Shared>) {
  // Threads the user deleted elsewhere go first: nothing below sees them.
  crate::delete::honour(s).await;
  // Turns here on threads the user rewound elsewhere since they started.
  crate::rewind::stop_overtaken(s);
  // Apps' state another node wrote: open pages look again.
  s.apps.bump();
  // Secrets sealed for this node opened, removed ones dropped, held ones
  // sealed for nodes paired since; variables read again.
  crate::secrets::after_sync(s).await;
  let (m, st) = (s.memory.clone(), s.state().clone());
  let _ = tokio::task::spawn_blocking(move || m.refresh(&st)).await;
  s.detached.answered.notify_waiters();
  s.detached.asked.notify_waiters();
  crate::detached::stop_reported(s);
  // Threads the user switched to read-only on another node.
  s.close_switched().await;
  claim_all(s).await;
  crate::remote::claim_calls(s);
  deliver(s);
  // Replies rooms here are owed by participants elsewhere, come now.
  crate::rooms::after_sync(s);
  // Refresh peer working snapshots once new records arrive (e.g. a turn's end).
  s.remote_working.after_sync(s);
  // Schedules made or changed elsewhere, pinned here.
  s.schedules.changed();
  // A phone's clones of projects, fetched (in the background).
  crate::clones::after_sync(s);
  // Keys asked to be authorized on hosts this node reaches (in the
  // background: a host may be slow to answer).
  {
    let s = s.clone();
    tokio::spawn(async move { crate::ssh::after_sync(&s).await });
  }
  // Folders' changes from other nodes, merged in where no turn runs.
  for (key, p) in crate::folders::pass_all(s).await {
    if p.applied > 0 || !p.conflicts.is_empty() {
      eprintln!(
        "folder {key}: {} file(s) from other nodes{}",
        p.applied,
        if p.conflicts.is_empty() {
          String::new()
        } else {
          format!(", kept both of {}", p.conflicts.join(", "))
        }
      );
    }
  }
}

/// A report delivered this long after it was written says so.
const LATE: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// A report as its thread (`to`) reads it: the report's ID first (how it is
/// known as delivered, `has_report`), then the node and the thread it is
/// from, with that thread's title, so it can be sent to (`send`), and who
/// started that thread. A report delivered long after it was written says
/// when it was written and that it was held.
fn report_message(
  s: &Shared,
  report: &stitch_store::IndexedRecord,
  to: Option<&RecordId>,
) -> String {
  let record = s
    .state()
    .root(&report.repo)
    .and_then(|root| root.read_record(&report.id).ok());
  let body = record
    .as_ref()
    .map(|r| r.body.trim().to_owned())
    .unwrap_or_default();
  let late = late_note(report.created, Timestamp::now());
  // A queued call's result names the call.
  if let Some(call) = record.as_ref().and_then(|r| r.refs.first("call")) {
    let what = s
      .state()
      .index
      .lock()
      .expect("index lock")
      .record(&call.id)
      .ok()
      .flatten()
      .map(|c| {
        let f = |k: &str| {
          c.fields
            .get(k)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
        };
        format!("{}__{}", f("server"), f("tool"))
      })
      .unwrap_or_default();
    return format!(
      "[Report {} from {}: queued call {what} ({})]{late}\n{body}",
      report.id, report.node, call.id
    );
  }
  let from = match record.as_ref().and_then(|r| r.refs.first("thread")) {
    Some(t) => {
      let (title, starter) = {
        let index = s.state().index.lock().expect("index lock");
        let thread = index.record(&t.id).ok().flatten();
        let starter = index
          .edges_from(&t.id)
          .ok()
          .and_then(|edges| edges.into_iter().find(|e| e.rel == "spawned-by"))
          .map(|e| {
            let title = index.record(&e.dst.id).ok().flatten().and_then(|r| r.title);
            (e.dst.id, title)
          });
        (thread.and_then(|r| r.title), starter)
      };
      let started = match starter {
        Some((p, _)) if Some(&p) == to => ", started by this thread".to_owned(),
        Some((p, Some(title))) => format!(", started by thread {p} \"{title}\""),
        Some((p, None)) => format!(", started by thread {p}"),
        None => ", started by the user".to_owned(),
      };
      match title {
        Some(title) => format!(": thread {} \"{title}\"{started}", t.id),
        None => format!(": thread {}{started}", t.id),
      }
    }
    None => String::new(),
  };
  format!(
    "[Report {} from {}{from}]{late}\n{body}",
    report.id, report.node
  )
}

/// Reports as `deliver` tells them to `to`, together: what a wake says when
/// it carries only some of the reports it gathered.
pub(crate) fn reports_message(s: &Shared, to: &RecordId, reports: &[RecordId]) -> String {
  reports
    .iter()
    .filter_map(|r| {
      let report = s
        .state()
        .index
        .lock()
        .expect("index lock")
        .record(r)
        .ok()??;
      Some(report_message(s, &report, Some(to)))
    })
    .collect::<Vec<_>>()
    .join("\n\n")
}

/// What a report delivered `LATE` or later says of it: when it was written,
/// how long ago, and that it was held until now.
fn late_note(written: Timestamp, now: Timestamp) -> String {
  let held = now.duration_since(written);
  if held.is_negative() || held.unsigned_abs() < LATE {
    return String::new();
  }
  let at = written
    .to_zoned(jiff::tz::TimeZone::system())
    .strftime("%Y-%m-%d %H:%M %Z");
  format!(
    "\n[Late: written {at}, {} ago, and held until now: what it says may be out of date.]",
    crate::jobs::spoken(held.unsigned_abs())
  )
}

/// Whether `thread` already has `report` (or, from before reports carried
/// their ID, a report from `child`).
fn has_report(s: &Shared, thread: &RecordId, report: &RecordId, child: Option<&RecordId>) -> bool {
  let Ok((root, _)) = s.thread_place(thread) else {
    return false;
  };
  let state = s.state();
  let ctx = ChatContext {
    node: &state.node,
    root: &root,
    index: &state.index,
    blobs: &state.blobs,
  };
  let Ok(events) = chat::thread_events(&ctx, thread) else {
    return false;
  };
  let texts = events.iter().filter_map(|e| match e {
    Event::Msg(m) => Some(
      m.parts
        .iter()
        .filter_map(|p| match p {
          Part::Text { text } => Some(text.as_str()),
          _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n"),
    ),
    Event::ToolResult(r) => r
      .output
      .get("text")
      .and_then(Value::as_str)
      .map(str::to_owned),
    _ => None,
  });
  let mut texts = texts;
  texts.any(|t| {
    t.contains(&format!("[Report {report}"))
      || child.is_some_and(|c| {
        t.contains("[Report from the detached thread") && t.contains(&format!("({c})"))
      })
  })
}

/// The reports for threads this node owns that they have not had: a
/// thread waiting is told, the others are woken with them.
pub(crate) fn deliver(s: &Arc<Shared>) {
  let me = s.state().node.to_string();
  let due: Vec<(RecordId, stitch_store::IndexedRecord)> = {
    let index = s.state().index.lock().expect("index lock");
    let delivered = s.detached.delivered.lock().expect("delivered lock");
    index
      .records(Some(kinds::THREAD))
      .unwrap_or_default()
      .into_iter()
      .filter(|t| runner_in(&index, &t.id, &t.node) == me)
      .flat_map(|t| {
        index
          .sources(kinds::REPORT, "reports-to", &t.id, None)
          .unwrap_or_default()
          .into_iter()
          .filter(|r| !delivered.contains(r.id.as_str()))
          .map(move |r| (t.id.clone(), r))
          .collect::<Vec<_>>()
      })
      .collect()
  };
  let mut woke = false;
  // By the thread they go to, in order: what came together wakes it once.
  let mut to_tell: Vec<(RecordId, Vec<String>, Vec<RecordId>)> = Vec::new();
  for (thread, report) in due {
    let child: Option<RecordId> = s
      .state()
      .index
      .lock()
      .expect("index lock")
      .edges_from(&report.id)
      .ok()
      .and_then(|edges| {
        edges
          .into_iter()
          .find(|e| e.rel == "thread")
          .map(|e| e.dst.id)
      });
    // Had already, nothing new in it (its thread said so), or kept for the
    // user (`wake = false`): not told.
    let quiet = report.fields.get("news").and_then(Value::as_bool) == Some(false)
      || report.fields.get("wake").and_then(Value::as_bool) == Some(false);
    // Had by the thread or anywhere in its compaction chain: not delivered
    // again.
    let already_had = parent_has_report(s, &thread, &report.id, child.as_ref());
    if quiet || already_had {
      s.detached
        .delivered
        .lock()
        .expect("delivered lock")
        .insert(report.id.to_string());
      if (already_had || report.fields.get("news").and_then(Value::as_bool) == Some(false))
        && let Some(c) = child.as_ref()
      {
        prune_outstanding(s, &thread, c, report.created);
      }
      continue;
    }
    if is_waiting_for(s, &thread, child.as_ref()) {
      woke = true;
      continue;
    }
    let message = report_message(s, &report, Some(&thread));
    match to_tell.iter_mut().find(|(t, ..)| *t == thread) {
      Some((_, texts, ids)) => {
        texts.push(message);
        ids.push(report.id.clone());
      }
      None => to_tell.push((thread, vec![message], vec![report.id.clone()])),
    }
  }
  // Into its loop when one runs, else it wakes it.
  for (thread, texts, ids) in to_tell {
    crate::detached::notify(s, &thread, texts.join("\n\n"), ids);
  }
  if woke {
    s.detached.reported.notify_waiters();
  }
}

/// Open approval questions of a thread: (question, what it asks and
/// where).
fn blocked_on_user(s: &Shared, thread: &RecordId) -> Vec<(String, String)> {
  open_approvals(s, thread)
    .into_iter()
    .map(|q| {
      (
        q.id.to_string(),
        format!(
          "waiting for the user's approval to run {}",
          approval_said(s, thread, &q)
        ),
      )
    })
    .collect()
}

/// A thread's approval questions nobody answered yet.
fn open_approvals(s: &Shared, thread: &RecordId) -> Vec<stitch_store::IndexedRecord> {
  let index = s.state().index.lock().expect("index lock");
  index
    .sources(kinds::QUESTION, "thread", thread, None)
    .unwrap_or_default()
    .into_iter()
    .filter(|q| q.fields.get("approval").and_then(Value::as_bool) == Some(true))
    .filter(|q| {
      index
        .sources(kinds::ANSWER, "answers", &q.id, Some(""))
        .is_ok_and(|a| a.is_empty())
    })
    .collect()
}

/// What an approval question asks, exactly, and where: the command or
/// call (its first 600 characters), the session, the question, the node
/// that asks and the thread's place.
fn approval_said(s: &Shared, thread: &RecordId, q: &stitch_store::IndexedRecord) -> String {
  let field = |k: &str| q.fields.get(k).and_then(Value::as_str).unwrap_or("");
  let command = field("command");
  let short: String = command.chars().take(600).collect();
  let more = if command.chars().count() > 600 {
    "…"
  } else {
    ""
  };
  let session = match field("session") {
    "" => String::new(),
    s if s.starts_with("mcp:") || s.starts_with("otter") => format!("; {s}"),
    s => format!("; in session \"{s}\""),
  };
  let place = s
    .thread_place(thread)
    .map(|(_, p)| format!(", in {}", p.label(s.state().node.as_str(), &s.places())))
    .unwrap_or_default();
  format!(
    "`{short}{more}` (question {}, asked on {}{place}{session})",
    q.id, q.node
  )
}

/// Tells the thread that started `thread` (its `reports-to`) that it is
/// blocked on approval `question`, woven into the loop running on it here
/// (never waking it: the question is on the user's attention list and
/// pushed to their phone already). A thread in `wait` is told by its
/// result instead; one told here is not told again there.
pub(crate) fn tell_blocked(s: &Arc<Shared>, thread: &RecordId, question: &RecordId) {
  let (parent, q, title) = {
    let index = s.state().index.lock().expect("index lock");
    let parent = index.edges_from(thread).ok().and_then(|edges| {
      edges
        .into_iter()
        .find(|e| e.rel == "reports-to")
        .map(|e| e.dst.id)
    });
    let q = index.record(question).ok().flatten();
    let title = index.title(thread).ok().flatten().unwrap_or_default();
    (parent, q, title)
  };
  let (Some(parent), Some(q)) = (parent, q) else {
    return;
  };
  if is_waiting_for(s, &parent, Some(thread)) {
    return;
  }
  let key = format!("{parent} {question}");
  if !s
    .detached
    .told_blocked
    .lock()
    .expect("told lock")
    .insert(key.clone())
  {
    return;
  }
  let text = format!(
    "[Thread {thread} \"{title}\", which this thread started, is blocked: it waits for the \
     user's approval to run {}. Only the user can answer it (their attention list: Ctrl+T in \
     the TUI, `stitch attention`, the app; or `stitch answer {question} y` / `n`): tell them \
     exactly what it asks. Its report still wakes you; `threads` shows it, `cancel` stops it.]",
    approval_said(s, thread, &q)
  );
  let back = s.clone();
  let undo = key.clone();
  let untold = chat::Untold(Arc::new(move || {
    back
      .detached
      .told_blocked
      .lock()
      .expect("told lock")
      .remove(&undo);
  }));
  if !crate::detached::weave(s, &parent, text, untold) {
    // No loop runs on it: `wait` (or `threads`) tells it later.
    s.detached
      .told_blocked
      .lock()
      .expect("told lock")
      .remove(&key);
  }
}

/// The threads `me` spawned or sent to (reports came, or are due): newest
/// first.
fn mine(s: &Arc<Shared>, me: &RecordId) -> Vec<RecordId> {
  let mut out: Vec<(Timestamp, RecordId)> = Vec::new();
  let mut add = |at: Timestamp, t: RecordId| {
    if !out.iter().any(|(_, o)| *o == t) {
      out.push((at, t));
    }
  };
  {
    let index = s.state().index.lock().expect("index lock");
    for t in index
      .sources(kinds::THREAD, "spawned-by", me, None)
      .unwrap_or_default()
    {
      add(t.created, t.id);
    }
    for r in index
      .sources(kinds::REPORT, "reports-to", me, None)
      .unwrap_or_default()
    {
      if let Some(t) = index
        .edges_from(&r.id)
        .ok()
        .and_then(|e| e.into_iter().find(|e| e.rel == "thread"))
      {
        add(r.created, t.dst.id);
      }
    }
    for a in index
      .sources(kinds::ASSIGNMENT, "reports-to", me, None)
      .unwrap_or_default()
    {
      if let Some(t) = a
        .fields
        .get("thread")
        .and_then(Value::as_str)
        .and_then(|t| t.parse::<RecordId>().ok())
      {
        add(a.created, t);
      }
    }
  }
  for (t, at) in s
    .detached
    .outstanding
    .lock()
    .expect("outstanding lock")
    .get(me.as_str())
    .cloned()
    .unwrap_or_default()
  {
    if let Ok(t) = t.parse() {
      add(at, t);
    }
  }
  out.sort_by_key(|o| std::cmp::Reverse(o.0));
  out.into_iter().map(|(_, t)| t).collect()
}

/// A thread's latest approval answered here (or on another node than the
/// one that asked) after that node was last reached: the answer has not
/// reached it yet, so the thread still waits there, whatever its record
/// says. What `threads` says of it then.
fn answer_undelivered(s: &Arc<Shared>, thread: &RecordId) -> Option<String> {
  let (q, a) = {
    let index = s.state().index.lock().expect("index lock");
    let q = index
      .sources(kinds::QUESTION, "thread", thread, None)
      .ok()?
      .into_iter()
      .filter(|q| q.fields.get("approval").and_then(Value::as_bool) == Some(true))
      .max_by_key(|q| q.created)?;
    let a = index
      .sources(kinds::ANSWER, "answers", &q.id, Some(""))
      .ok()?
      .into_iter()
      .last()?;
    // Reported since (by way of another node): it went on.
    let reported = index
      .sources(kinds::REPORT, "thread", thread, None)
      .ok()?
      .iter()
      .any(|r| r.created > q.created);
    if reported {
      return None;
    }
    (q, a)
  };
  if a.node == q.node
    || q.node == s.state().node.as_str()
    || a.fields.get("withdrawn").and_then(Value::as_bool) == Some(true)
  {
    return None;
  }
  // Stepped since the answer (its steps synced here): it had the answer.
  if let Ok((root, _)) = s.thread_place(thread) {
    let state = s.state();
    let ctx = ChatContext {
      node: &state.node,
      root: &root,
      index: &state.index,
      blobs: &state.blobs,
    };
    if chat::last_step_at(&ctx, thread)
      .ok()
      .flatten()
      .is_some_and(|at| at > a.created)
    {
      return None;
    }
  }
  let seen = s.state().seen();
  let peer = seen.peer.get(&q.node)?;
  let answered = a.created.as_second().max(0) as u64;
  // Reached since the answer was written: it may well have it.
  if peer.reached.is_some_and(|r| r >= answered) {
    return None;
  }
  let ago = |secs: u64| {
    let now = Timestamp::now().as_second().max(0) as u64;
    crate::jobs::spoken(Duration::from_secs(now.saturating_sub(secs)))
  };
  let reached = match (peer.reached, peer.failed) {
    (Some(r), Some(f)) => format!(
      "{} not reached since {} ago (tried {} ago)",
      q.node,
      ago(r),
      ago(f)
    ),
    (Some(r), None) => format!("{} last reached {} ago", q.node, ago(r)),
    (None, _) => format!("{} not reached yet", q.node),
  };
  let choice = a
    .fields
    .get("choice")
    .and_then(Value::as_str)
    .unwrap_or("answered");
  Some(format!(
    "blocked: approval {} answered ({choice}, on {}, {} ago), not delivered to {} yet: {reached}; \
     it goes there as soon as {} is reached",
    q.id,
    a.node,
    ago(answered),
    q.node,
    q.node
  ))
}

/// A thread's state as `threads` says it, and the word its filter takes.
pub(crate) fn state_of(s: &Arc<Shared>, thread: &RecordId) -> (String, &'static str) {
  if s
    .detached
    .starting
    .lock()
    .expect("starting lock")
    .contains_key(thread.as_str())
  {
    return (
      "starting once the spawning step is written".into(),
      "working",
    );
  }
  let blocked = open_approvals(s, thread);
  if let Some(q) = blocked.first() {
    let more = match blocked.len() {
      1 => String::new(),
      n => format!(" (and {} more)", n - 1),
    };
    return (
      format!(
        "blocked: approval {}: {}{more}",
        q.id,
        approval_said(s, thread, q)
      ),
      "blocked",
    );
  }
  let runs_here = s
    .detached
    .steers
    .lock()
    .expect("steers lock")
    .contains_key(thread.as_str());
  if runs_here {
    return ("working".into(), "working");
  }
  // A turn accepted here whose loop has not begun (`Live::queue`).
  if s.live.status(thread.as_str()).queued > 0 {
    return ("working: a turn is starting".into(), "working");
  }
  if let Some(said) = answer_undelivered(s, thread) {
    return (said, "blocked");
  }
  let index = s.state().index.lock().expect("index lock");
  let Ok(Some(record)) = index.record(thread) else {
    drop(index);
    // No start acknowledgement yet: the target may be offline, or its
    // first record may simply not have synced back. Do not infer liveness.
    return match start_outcome(s, thread).as_deref() {
      Some("cancelled") => (
        "ended: cancelled (assignment withdrawn; remote stop unconfirmed)".into(),
        "ended",
      ),
      Some("failed") => {
        let node = assigned_node(s, thread).unwrap_or_else(|| "another node".into());
        let why = start_failure(s, thread).unwrap_or_default();
        (format!("ended: failed to start on {node}: {why}"), "ended")
      }
      Some(_) => {
        let node = assigned_node(s, thread).unwrap_or_else(|| "another node".into());
        let since = spawn_assignment(s, thread)
          .ok()
          .flatten()
          .map(|a| crate::jobs::spoken(Timestamp::now().duration_since(a.created).unsigned_abs()))
          .unwrap_or_default();
        (
          format!(
            "not started: {node} has not confirmed it in {since} (offline, on an older \
             version, or its start failed there); `cancel` withdraws it"
          ),
          "idle",
        )
      }
      None => (
        "starting on another node (start unconfirmed)".into(),
        "working",
      ),
    };
  };
  match chat::detached_state(&index, &record)
    .ok()
    .flatten()
    .as_deref()
  {
    None => {
      drop(index);
      if let Some((peer, entry)) = s.remote_working.get(thread.as_str()) {
        let said = if entry.starting {
          format!("working: starting on {peer}")
        } else if entry.queued > 0 && !entry.running && !entry.room {
          "working: a turn is starting".into()
        } else {
          "working".into()
        };
        return (said, "working");
      }
      ("idle (not a detached thread)".into(), "idle")
    }
    Some("running") => ("working".into(), "working"),
    Some("waiting") => ("waiting on the user".into(), "blocked"),
    Some("compacted") => ("compacted into a newer thread".into(), "ended"),
    Some("cancelled") => ("ended: cancelled".into(), "ended"),
    Some(outcome) => {
      drop(index);
      // An existing detached thread pulled into a room writes no CLAIM/REPORT
      // for its room turns; peer liveness still shows it while it speaks.
      if let Some((_, entry)) = s.remote_working.get(thread.as_str())
        && entry.room_turn
      {
        return ("working".into(), "working");
      }
      (
        format!("idle: reported {outcome} (send continues it)"),
        "idle",
      )
    }
  }
}

/// The first lines of the last thing a thread's model said.
fn last_said(s: &Arc<Shared>, thread: &RecordId) -> Option<String> {
  last_words(s, thread).map(|w| first_lines(&w, 3))
}

/// The last thing a thread's model said.
fn last_words(s: &Arc<Shared>, thread: &RecordId) -> Option<String> {
  let (root, _) = s.thread_place(thread).ok()?;
  let state = s.state();
  let ctx = ChatContext {
    node: &state.node,
    root: &root,
    index: &state.index,
    blobs: &state.blobs,
  };
  let shown = chat::transcript_shown(&ctx, thread, None).ok()?;
  let not_model = [
    "you", "output", "error", "memory", "tool", "fork", "refusal", "system", "failed",
  ];
  let last = shown
    .iter()
    .rev()
    .find(|e| !not_model.contains(&e.who.as_str()) && !e.text.trim().is_empty())?;
  Some(last.text.trim().to_owned())
}

pub(crate) fn first_lines(text: &str, n: usize) -> String {
  let lines: Vec<&str> = text.trim().lines().collect();
  let more = if lines.len() > n { " …" } else { "" };
  format!("{}{more}", lines[..lines.len().min(n)].join(" / "))
}

/// The threads `threads` lists: those `me` spawned or sent to, newest
/// first, or with `all` every detached thread this node knows of, on any
/// node, the latest started first.
pub(crate) fn listed(s: &Arc<Shared>, me: Option<&RecordId>, all: bool) -> Vec<RecordId> {
  if all {
    let index = s.state().index.lock().expect("index lock");
    let threads = index.records_shared(kinds::THREAD).unwrap_or_default();
    let mut rows: Vec<_> = threads
      .iter()
      .filter(|t| t.fields.get("detached").and_then(Value::as_bool) == Some(true))
      .map(|t| (t.created, t.id.clone()))
      .collect();
    let mut seen: std::collections::HashSet<RecordId> =
      rows.iter().map(|(_, id)| id.clone()).collect();
    for a in index
      .records_shared(kinds::ASSIGNMENT)
      .unwrap_or_default()
      .iter()
    {
      if a.fields.get("continue").and_then(Value::as_bool) == Some(true) {
        continue;
      }
      if let Some(id) = a
        .fields
        .get("thread")
        .and_then(Value::as_str)
        .and_then(|id| id.parse::<RecordId>().ok())
        && seen.insert(id.clone())
      {
        rows.push((a.created, id));
      }
    }
    rows.sort_by_key(|(created, _)| std::cmp::Reverse(*created));
    // A compaction chain is one row, its newest thread (design §2.15).
    let compacted_away = index.compacted_away().unwrap_or_default();
    rows
      .into_iter()
      .map(|(_, id)| id)
      .filter(|id| !compacted_away.contains(id))
      .collect()
  } else {
    me.map(|me| mine(s, me)).unwrap_or_default()
  }
}

/// A thread as `threads` lists it, and apps' live data gives it.
pub(crate) struct Row {
  pub(crate) id: RecordId,
  /// Its state as said, and the word `status` filters on (`working`,
  /// `blocked`, `idle`, `ended`).
  pub(crate) state: String,
  pub(crate) word: &'static str,
  /// What its latest report says of it (`done`, `blocked`, `not-done`,
  /// `failed`, `stopped`, `over-budget`, `cancelled`), or `compacted`.
  pub(crate) outcome: Option<String>,
  /// The approval it waits on: the question and its exact command.
  pub(crate) question: Option<(RecordId, String)>,
  /// Its record is here (else it is starting on another node).
  pub(crate) known: bool,
  pub(crate) title: Option<String>,
  pub(crate) goal: String,
  /// The node that runs it, and the one it started on.
  pub(crate) node: String,
  pub(crate) started_on: String,
  pub(crate) place: String,
  /// Who spawned it (`spawned-by`), else whom it reports to.
  pub(crate) parent: Option<RecordId>,
  pub(crate) detached: bool,
  pub(crate) started: Option<Timestamp>,
  pub(crate) last_step: Option<Timestamp>,
  pub(crate) steps: usize,
  pub(crate) usd: Option<f64>,
  /// The last thing its model said, whole.
  pub(crate) last_words: Option<String>,
  /// The size of its conversation now, in tokens (an estimate:
  /// `detached::steps_of`), and its model's window where known.
  pub(crate) context: Option<u64>,
  pub(crate) window: Option<u64>,
  /// Idle TTL in seconds (`None` when permanent) and effective expiry time.
  pub(crate) ttl_secs: Option<u64>,
  pub(crate) expires_at: Option<Timestamp>,
}

/// What reading a thread's transcript gives a `Row` (its model calls,
/// their cost, its last words), kept by its last step: a page left open
/// reads each transcript once per step, not once per look.
pub(crate) type Read = (usize, Option<f64>, Option<String>, Option<u64>);
pub(crate) type RowCache =
  std::sync::Mutex<std::collections::HashMap<RecordId, (Option<Timestamp>, Read)>>;

/// A thread's row; `cache` keeps what its transcript gave.
pub(crate) fn row(s: &Arc<Shared>, id: &RecordId, cache: Option<&RowCache>) -> Row {
  row_in(s, id, cache, &s.places())
}

/// Reads, for each of `ids` the cache has not got at its last step, what a
/// row takes from the transcript (model calls, cost, last words), on a few
/// threads at once: a list of a thousand threads after a restart read as
/// many transcripts one after another (3 s on gamer's data). What a row
/// then finds is the same as if it had read them itself.
pub(crate) fn warm_rows(s: &Arc<Shared>, ids: &[RecordId], cache: &RowCache, places: &Places) {
  let todo: Vec<(&RecordId, Option<Timestamp>)> = ids
    .iter()
    .filter_map(|id| {
      let at = last_step_in(s, id, places)?;
      let hit = cache
        .lock()
        .expect("rows lock")
        .get(id)
        .is_some_and(|(c, _)| *c == at);
      (!hit).then_some((id, at))
    })
    .collect();
  if todo.len() < 8 {
    return;
  }
  let workers = std::thread::available_parallelism().map_or(4, |n| n.get().min(8));
  let next = std::sync::atomic::AtomicUsize::new(0);
  std::thread::scope(|scope| {
    for _ in 0..workers {
      scope.spawn(|| {
        loop {
          let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
          let Some((id, at)) = todo.get(i) else { break };
          let (steps, usd, context) = crate::detached::steps_of(s, id).unwrap_or((0, None, None));
          let read = (steps, usd, last_words(s, id), context);
          cache
            .lock()
            .expect("rows lock")
            .insert((*id).clone(), (*at, read));
        }
      });
    }
  });
}

/// When a thread's latest step was written here; `None` for a thread with
/// no record or place here.
fn last_step_in(s: &Arc<Shared>, id: &RecordId, places: &Places) -> Option<Option<Timestamp>> {
  let (root, _) = s.thread_place_in(id, places).ok()?;
  let state = s.state();
  let ctx = ChatContext {
    node: &state.node,
    root: &root,
    index: &state.index,
    blobs: &state.blobs,
  };
  Some(chat::last_step_at(&ctx, id).ok().flatten())
}

/// `row` with the places read once by the caller.
pub(crate) fn row_in(
  s: &Arc<Shared>,
  id: &RecordId,
  cache: Option<&RowCache>,
  places: &Places,
) -> Row {
  let (state, word) = state_of(s, id);
  let (record, title, parent, outcome) = {
    let index = s.state().index.lock().expect("index lock");
    let record = index.record(id).ok().flatten();
    let parent = index.edges_from(id).ok().and_then(|edges| {
      edges
        .iter()
        .find(|e| e.rel == "spawned-by")
        .or_else(|| edges.iter().find(|e| e.rel == "reports-to"))
        // As it goes on now: lists show a compaction chain as its newest
        // (design §2.15, "One conversation"), so a child of an earlier one
        // nests there, not as an orphan.
        .map(|e| index.compaction_newest(&e.dst.id))
    });
    let outcome = record
      .as_ref()
      .and_then(|r| chat::detached_state(&index, r).ok().flatten())
      .filter(|o| !matches!(o.as_str(), "running" | "waiting"));
    (record, index.title(id).ok().flatten(), parent, outcome)
  };
  let question = (word == "blocked")
    .then(|| open_approvals(s, id).into_iter().next())
    .flatten()
    .map(|q| {
      let command = q
        .fields
        .get("command")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or(q.title.clone())
        .unwrap_or_default();
      (q.id, command)
    });
  let mut row = Row {
    id: id.clone(),
    state,
    word,
    outcome,
    question,
    known: record.is_some(),
    title,
    goal: String::new(),
    node: String::new(),
    started_on: String::new(),
    place: "?".into(),
    parent,
    detached: false,
    started: None,
    last_step: None,
    steps: 0,
    usd: None,
    last_words: None,
    context: None,
    window: None,
    ttl_secs: None,
    expires_at: None,
  };
  let Some(record) = record else {
    // Not here yet (starting on another node, or never started there): what
    // its assignment says, so a list shows what it is, where and since when.
    if let Ok(Some(a)) = spawn_assignment(s, id) {
      let goal = a.fields.get("goal").and_then(Value::as_str).unwrap_or("");
      row.goal = first_lines(goal, 1);
      row.title = row.title.or_else(|| a.title.clone());
      row.node = a
        .fields
        .get("node")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
      row.started_on = a.node.clone();
      row.started = Some(a.created);
      row.detached = true;
      if let Some(p) = a.fields.get("place").and_then(Value::as_str) {
        row.place = p.to_owned();
      }
      if row.parent.is_none() {
        let index = s.state().index.lock().expect("index lock");
        row.parent = index.edges_from(&a.id).ok().and_then(|edges| {
          edges
            .into_iter()
            .find(|e| e.rel == "reports-to")
            .map(|e| e.dst.id)
        });
      }
      row.outcome = start_outcome(s, id);
      row.last_words = start_failure(s, id);
    }
    return row;
  };
  let here = s.state().node.to_string();
  row.goal = record
    .fields
    .get("goal")
    .and_then(Value::as_str)
    .map(|g| first_lines(g, 1))
    .or(row.title.clone())
    .unwrap_or_default();
  row.detached = record.fields.get("detached").and_then(Value::as_bool) == Some(true);
  // A room's rounds: where one typed here runs.
  row.node = if record.fields.get("room") == Some(&Value::Bool(true)) {
    crate::rooms::host_elsewhere(s, id).unwrap_or_else(|| here.clone())
  } else {
    runner(s, id, &record.node)
  };
  row.started_on = record.node.to_string();
  row.started = Some(record.created);
  if let Ok((root, place)) = s.thread_place_in(id, places) {
    row.place = place.label(&here, places);
    let state = s.state();
    let ctx = ChatContext {
      node: &state.node,
      root: &root,
      index: &state.index,
      blobs: &state.blobs,
    };
    row.last_step = chat::last_step_at(&ctx, id).ok().flatten();
  }
  let cached = cache.and_then(|c| {
    c.lock()
      .expect("rows lock")
      .get(id)
      .filter(|(at, _)| *at == row.last_step)
      .map(|(_, r)| r.clone())
  });
  let read = cached.unwrap_or_else(|| {
    let (steps, usd, context) = crate::detached::steps_of(s, id).unwrap_or((0, None, None));
    let read = (steps, usd, last_words(s, id), context);
    if let Some(c) = cache {
      c.lock()
        .expect("rows lock")
        .insert(id.clone(), (row.last_step, read.clone()));
    }
    read
  });
  (row.steps, row.usd, row.last_words, row.context) = read;
  if row.context.is_some() {
    // As the node running it wrote it with its latest step (what it
    // compacts at), else as this node knows the model's.
    let (model, written) = {
      let index = s.state().index.lock().expect("index lock");
      (
        crate::meta::thread_model(&index, id),
        index.context_window(id).ok().flatten(),
      )
    };
    row.window = written.or_else(|| model.and_then(|m| crate::window::known(s, &m)));
  }
  {
    let index = s.state().index.lock().expect("index lock");
    row.ttl_secs = crate::meta::thread_ttl(&index, id);
    row.expires_at = crate::meta::thread_expires_at(&index, id);
  }
  row
}

/// `threads`: the threads `me` spawned or sent to (with `all`, every
/// detached thread this node knows of, on any node), with `status` one of
/// `working`, `blocked`, `idle`, `ended` (none: all).
pub(crate) fn threads_text(
  s: &Arc<Shared>,
  me: &RecordId,
  all: bool,
  status: Option<&str>,
) -> String {
  let ids = listed(s, Some(me), all);
  let mut rows = Vec::new();
  let mut skipped = 0;
  for id in &ids {
    let (state, word) = state_of(s, id);
    if status.is_some_and(|w| w != word) {
      continue;
    }
    if rows.len() == THREADS_LISTED {
      skipped += 1;
      continue;
    }
    // The pages' cache: a transcript read once per step, not per look.
    let r = row(s, id, Some(&s.apps.live.rows));
    if !r.known {
      let you = if id == me { " (you)" } else { "" };
      rows.push(format!("{id}{you}: {state}"));
      continue;
    }
    let local = |t: Timestamp| {
      t.to_zoned(jiff::tz::TimeZone::system())
        .strftime("%Y-%m-%d %H:%M")
        .to_string()
    };
    let you = if id == me { " (you)" } else { "" };
    let mut line = format!(
      "{id}{you}: {}, in {}, {}: {}\n  goal: {}\n  started {}{}; {} model calls{}",
      runs_on(&r.node, &r.started_on),
      r.place,
      crate::node::mode_word(s.read_only(id)),
      r.state,
      r.goal,
      r.started.map(local).unwrap_or_default(),
      r.last_step
        .map(|t| format!(", last step {}", local(t)))
        .unwrap_or_default(),
      r.steps,
      r.usd.map(|d| format!(", ${d:.2}")).unwrap_or_default(),
    );
    if let Some(t) = r.context {
      line.push_str(&format!(
        "; context {}",
        crate::window::context_said(t, r.window)
      ));
    }
    if let (Some(ttl), Some(exp)) = (r.ttl_secs, r.expires_at) {
      line.push_str(&format!(
        "; ephemeral ({} idle, expires {})",
        crate::meta::format_ttl(ttl),
        crate::meta::format_remaining(exp, Timestamp::now())
      ));
    }
    if let Some(said) = &r.last_words {
      line.push_str(&format!("\n  last said: {}", first_lines(said, 3)));
    }
    rows.push(line);
  }
  if rows.is_empty() {
    return match (all, status) {
      (false, None) => "No threads: this thread spawned or sent to none.".into(),
      (true, None) => "No detached threads on this node or its peers' synced records.".into(),
      (_, Some(w)) => format!("No threads {w}."),
    };
  }
  if skipped > 0 {
    rows.push(format!(
      "[… {skipped} more, older; `status` narrows the list]"
    ));
  }
  rows.join("\n")
}

/// Where a thread runs, said apart from its ID: the node in an ID is the
/// one it started on, and a thread runs where it was continued last
/// (design §2.7, "Thread IDs and nodes").
pub(crate) fn runs_on(runner: &str, started_on: &str) -> String {
  if runner == started_on || started_on.is_empty() {
    format!("runs on {runner}")
  } else {
    format!("runs on {runner} (started on {started_on})")
  }
}

/// Threads `threads` lists at most.
const THREADS_LISTED: usize = 30;

/// What a thread did so far, from its records: its last words and the
/// calls it made (the last 12).
fn did_so_far(s: &Arc<Shared>, thread: &RecordId) -> String {
  let Ok((root, _)) = s.thread_place(thread) else {
    return String::new();
  };
  let state = s.state();
  let ctx = ChatContext {
    node: &state.node,
    root: &root,
    index: &state.index,
    blobs: &state.blobs,
  };
  let Ok(shown) = chat::transcript_shown(&ctx, thread, None) else {
    return String::new();
  };
  let calls: Vec<&str> = shown
    .iter()
    .filter(|e| e.who == "tool")
    .map(|e| e.text.as_str())
    .collect();
  let mut out = String::new();
  if let Some(said) = last_said(s, thread) {
    out.push_str(&format!("Its last words: {said}\n"));
  }
  match calls.len() {
    0 => out.push_str("It made no tool calls."),
    n => {
      out.push_str(&format!(
        "Its calls ({}):\n",
        if n > 12 {
          format!("the last 12 of {n}")
        } else {
          n.to_string()
        }
      ));
      for c in &calls[n.saturating_sub(12)..] {
        out.push_str(&format!("- {}\n", first_lines(c, 1)));
      }
    }
  }
  out.trim_end().to_owned()
}

/// `threads` and `cancel`.
pub(crate) async fn thread_tool(
  s: &Arc<Shared>,
  me: &RecordId,
  name: &str,
  input: Value,
  ask: &crate::tools::Asker,
) -> ToolOutcome {
  match name {
    "threads" => {
      let i: ThreadsInput = match serde_json::from_value(input) {
        Ok(i) => i,
        Err(e) => return ToolOutcome::err(e.to_string()),
      };
      let status = i.status.as_deref().map(str::trim).filter(|w| !w.is_empty());
      if let Some(w) = status
        && !["working", "blocked", "idle", "ended"].contains(&w)
      {
        return ToolOutcome::err(format!("status `{w}`: working, blocked, idle or ended"));
      }
      // What `wait` would say of a blocked thread is said here now.
      let out = threads_text(s, me, i.all, status);
      for t in mine(s, me) {
        for q in open_approvals(s, &t) {
          s.detached
            .told_blocked
            .lock()
            .expect("told lock")
            .insert(format!("{me} {}", q.id));
        }
      }
      ToolOutcome::ok(out)
    }
    "cancel" => outcome(cancel_tool(s, me, input, ask).await),
    other => ToolOutcome::err(format!("no tool {other}")),
  }
}

/// `cancel`: stops a thread's running turn. One this thread spawned or
/// sent to stops at once; another asks the user first (`ask`).
pub(crate) async fn cancel_tool(
  s: &Arc<Shared>,
  me: &RecordId,
  input: Value,
  ask: &crate::tools::Asker,
) -> Result<String> {
  let i: CancelInput = serde_json::from_value(input).map_err(|e| Error::Config(e.to_string()))?;
  let to: RecordId = i.thread.trim().parse()?;
  if &to == me {
    return Err(Error::Config(
      "a thread does not cancel itself: end the turn with your last message".into(),
    ));
  }
  let title = s
    .state()
    .index
    .lock()
    .expect("index lock")
    .title(&to)
    .ok()
    .flatten()
    .unwrap_or_default();
  let reason = i.reason.as_deref().map(str::trim).filter(|r| !r.is_empty());
  if !mine(s, me).contains(&to) {
    let what = format!(
      "cancel thread {to} \"{title}\"{}",
      reason.map(|r| format!(": {r}")).unwrap_or_default()
    );
    ask.ask(me, "threads", &what).await.map_err(Error::Config)?;
  }
  let mut did = did_so_far(s, &to);
  // A call waiting on the user is in no written step yet.
  for q in open_approvals(s, &to) {
    let command = q
      .fields
      .get("command")
      .and_then(Value::as_str)
      .unwrap_or("");
    did.push_str(&format!(
      "\nIt was waiting for the user's approval to run `{}` (question {}, withdrawn now).",
      first_lines(command, 1),
      q.id
    ));
  }
  let text = format!(
    "Cancelled by thread {me}{}.\n\n{did}",
    reason.map(|r| format!(": {r}")).unwrap_or_default()
  );
  let at = crate::detached::cancel_with(s, &to, &text)?;
  // Its report goes to whoever started it: when that is this thread, it
  // has it here already.
  let report = {
    let index = s.state().index.lock().expect("index lock");
    index
      .sources(kinds::REPORT, "thread", &to, None)
      .unwrap_or_default()
      .into_iter()
      .filter(|r| r.fields.get("outcome").and_then(Value::as_str) == Some("cancelled"))
      .max_by_key(|r| r.created)
      .filter(|r| {
        index
          .edges_from(&r.id)
          .is_ok_and(|e| e.iter().any(|e| e.rel == "reports-to" && &e.dst.id == me))
      })
  };
  if let Some(r) = report {
    s.detached
      .delivered
      .lock()
      .expect("delivered lock")
      .insert(r.id.to_string());
    if let Some(list) = s
      .detached
      .outstanding
      .lock()
      .expect("outstanding lock")
      .get_mut(me.as_str())
    {
      list.retain(|(t, _)| *t != to.as_str());
    }
  }
  let how = match at {
    crate::detached::CancelledAt::Here => {
      "its running turn is stopped, its tool calls cut, its jobs ended and its sessions closed \
       with what ran in them"
        .to_owned()
    }
    crate::detached::CancelledAt::There(node) => format!(
      "it runs on {node}, which stops it (turn, jobs and sessions) when the cancellation \
       reaches it"
    ),
    crate::detached::CancelledAt::Pending(node) => format!(
      "assignment withdrawn; its start on {node} was not confirmed here. It will not start \
       once the withdrawal arrives; if already running there, it stops then. Remote stop \
       is not yet confirmed"
    ),
  };
  Ok(format!(
    "Cancelled thread {to} \"{title}\": {how}. Its report says cancelled{}. What it did so far:\n{did}",
    reason.map(|r| format!(" ({r})")).unwrap_or_default()
  ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CancelInput {
  thread: String,
  #[serde(default)]
  reason: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ThreadsInput {
  #[serde(default)]
  all: bool,
  #[serde(default)]
  status: Option<String>,
}

/// What `wait` returns: the reports, and what their threads spent.
pub(crate) struct Waited {
  pub text: String,
  pub spent: Option<(Usage, Option<f64>)>,
}

/// The threads a `wait` is for, each with when it was asked for: the ones
/// given, else all still out.
fn wait_targets(
  asked: &[(String, Timestamp)],
  threads: Vec<RecordId>,
) -> Vec<(RecordId, Timestamp)> {
  // A thread sent to or spawned several times is asked several times, but
  // reports once each time it is waited for: listed once, from its latest
  // ask (earlier asks may be answered already, by a report that woke the
  // parent without pruning them).
  let mut seen = std::collections::HashSet::new();
  let threads: Vec<RecordId> = if threads.is_empty() {
    asked.iter().filter_map(|(c, _)| c.parse().ok()).collect()
  } else {
    threads
  };
  threads
    .into_iter()
    .filter(|t| seen.insert(t.to_string()))
    .map(|t| {
      let at = asked
        .iter()
        .rev()
        .find(|(c, _)| *c == t.as_str())
        .map_or(Timestamp::UNIX_EPOCH, |(_, at)| *at);
      (t, at)
    })
    .collect()
}

/// When `parent` last asked a thread (`lineage`: it and what it was
/// compacted into) for a report, by the records, which outlive the node:
/// a message sent to it from another node (an assignment reporting to
/// `parent`), or a turn of it started for `parent` (a claim reporting to
/// it). A report older than that answers an earlier ask (issue
/// 2026-12-09T125819Z-gamer-2xby: the node restarted between a `send` and
/// the `wait`, its asks in memory lost, and the wait took the report of
/// the turn before).
fn asked_in_records(
  index: &stitch_store::Index,
  parent: &RecordId,
  lineage: &[RecordId],
) -> Option<Timestamp> {
  let to_parent = |r: &stitch_store::IndexedRecord| {
    index.edges_from(&r.id).is_ok_and(|e| {
      e.iter()
        .any(|e| e.rel == "reports-to" && &e.dst.id == parent)
    })
  };
  // Not a message sent to keep its reply (`wake = false`): no report is
  // asked of it.
  let asks =
    |r: &stitch_store::IndexedRecord| r.fields.get("wake").and_then(Value::as_bool) != Some(false);
  lineage
    .iter()
    .flat_map(|t| {
      let sent = index
        .sources(kinds::ASSIGNMENT, "thread", t, None)
        .unwrap_or_default();
      let turns = index
        .sources(kinds::CLAIM, "thread", t, None)
        .unwrap_or_default();
      sent.into_iter().chain(turns)
    })
    .filter(|r| to_parent(r) && asks(r))
    .map(|r| r.created)
    .max()
}

/// Since when a report from a thread (`lineage`) answers `parent`'s wait:
/// its latest ask, in memory (`asked`, the epoch when none: the node
/// restarted since) or in the records, whichever is later.
fn asked_since(
  index: &stitch_store::Index,
  parent: &RecordId,
  lineage: &[RecordId],
  asked: Timestamp,
) -> Timestamp {
  asked_in_records(index, parent, lineage).map_or(asked, |r| r.max(asked))
}

/// The latest report to `parent` from a thread (`lineage`) since `since`.
fn report_since(
  index: &stitch_store::Index,
  parent: &RecordId,
  lineage: &[RecordId],
  since: Timestamp,
) -> Option<stitch_store::IndexedRecord> {
  let to_me: Vec<RecordId> = index
    .sources(kinds::REPORT, "reports-to", parent, None)
    .unwrap_or_default()
    .into_iter()
    .map(|r| r.id)
    .collect();
  lineage
    .iter()
    .flat_map(|t| {
      index
        .sources(kinds::REPORT, "thread", t, None)
        .unwrap_or_default()
    })
    .filter(|r| to_me.contains(&r.id) && r.created >= since)
    .max_by_key(|r| r.created)
}

/// Full compaction chain `thread` belongs to (oldest first, following only
/// `compacted = true` continuations, never user forks).
fn compaction_chain(s: &Shared, thread: &RecordId) -> Vec<RecordId> {
  s.state()
    .index
    .lock()
    .expect("index lock")
    .compaction_lineage(thread)
}

/// Canonical root of `thread`'s compaction chain (the oldest thread in the
/// chain). Invariant as the thread compacts further.
fn chain_root(index: &stitch_store::Index, thread: &RecordId) -> RecordId {
  index
    .compaction_lineage(thread)
    .into_iter()
    .next()
    .unwrap_or_else(|| thread.clone())
}

/// Whether `parent` (or its compaction chain) is currently in `wait` for
/// `child`'s compaction chain.
fn is_waiting_for(s: &Shared, parent: &RecordId, child: Option<&RecordId>) -> bool {
  let Some(child) = child else {
    return false;
  };
  let (parent_key, child_root) = {
    let index = s.state().index.lock().expect("index lock");
    (
      chain_root(&index, parent).to_string(),
      chain_root(&index, child),
    )
  };
  s.detached
    .waiting
    .lock()
    .expect("waiting lock")
    .get(&parent_key)
    .is_some_and(|waits| waits.iter().any(|(_, set)| set.contains(&child_root)))
}

/// Prunes asks on `parent` (and its compaction chain) for `child` (and its
/// compaction chain) at or before `up_to`, keeping any newer ask.
pub(crate) fn prune_outstanding(s: &Shared, parent: &RecordId, child: &RecordId, up_to: Timestamp) {
  let (parent_chain, child_chain) = {
    let index = s.state().index.lock().expect("index lock");
    (
      index.compaction_lineage(parent),
      index.compaction_lineage(child),
    )
  };
  let mut out = s.detached.outstanding.lock().expect("outstanding lock");
  for p in &parent_chain {
    if let Some(list) = out.get_mut(p.as_str()) {
      list.retain(|(c, ask_at)| {
        !(child_chain.iter().any(|m| m.as_str() == c.as_str()) && *ask_at <= up_to)
      });
    }
  }
}

/// Prunes asks on `parent` answered by `reports` (each report's source thread
/// compaction chain, only asks at or before that report's timestamp).
pub(crate) fn prune_outstanding_for_reports(s: &Shared, parent: &RecordId, reports: &[RecordId]) {
  if reports.is_empty() {
    return;
  }
  let pairs: Vec<(RecordId, Timestamp)> = {
    let index = s.state().index.lock().expect("index lock");
    reports
      .iter()
      .filter_map(|id| {
        let rec = index.record(id).ok().flatten()?;
        let child = index
          .edges_from(id)
          .ok()?
          .into_iter()
          .find(|e| e.rel == "thread")?
          .dst
          .id;
        Some((child, rec.created))
      })
      .collect()
  };
  for (child, created) in pairs {
    prune_outstanding(s, parent, &child, created);
  }
}

/// The thread a report record is from (its `thread` edge), if any.
fn report_thread(s: &Shared, report: &RecordId) -> Option<RecordId> {
  s.state()
    .index
    .lock()
    .expect("index lock")
    .edges_from(report)
    .ok()?
    .into_iter()
    .find(|e| e.rel == "thread")
    .map(|e| e.dst.id)
}

/// Whether `report` has already been delivered to `parent` (either recorded in
/// this node's in-memory set or written into `parent`'s compaction chain).
pub(crate) fn report_delivered(
  s: &Shared,
  parent: &RecordId,
  report: &RecordId,
  child: Option<&RecordId>,
) -> bool {
  s.detached
    .delivered
    .lock()
    .expect("delivered lock")
    .contains(report.as_str())
    || parent_has_report(s, parent, report, child)
}

/// Whether any thread in `chain` has spawned children still working, blocked,
/// or awaiting a report (excluding cancelled, failed, or deleted children).
pub(crate) fn has_outstanding_children(s: &Arc<Shared>, chain: &[RecordId]) -> bool {
  let (direct_children, asked_records) = {
    let index = s.state().index.lock().expect("index lock");
    let mut direct = Vec::new();
    let mut asked = Vec::new();
    for parent in chain {
      for child in index
        .sources(kinds::THREAD, "spawned-by", parent, None)
        .unwrap_or_default()
      {
        if !index.is_deleted(&child.id).unwrap_or(false) {
          direct.push(index.compaction_newest(&child.id));
        }
      }
      for (t, at) in asked_threads_in_records(&index, parent) {
        if index.is_deleted(&t).unwrap_or(false) {
          continue;
        }
        let lineage = index.compaction_lineage(&t);
        if !lineage.iter().any(|m| index.is_deleted(m).unwrap_or(false)) {
          asked.push((parent.clone(), t, lineage, at));
        }
      }
    }
    (direct, asked)
  };
  for child in direct_children {
    let members = compaction_chain(s, &child);
    if members
      .iter()
      .any(|m| matches!(state_of(s, m).1, "working" | "blocked"))
    {
      return true;
    }
  }
  for (parent, t, lineage, at) in asked_records {
    let still_out = {
      let index = s.state().index.lock().expect("index lock");
      !still_out_in_records(&index, &parent, vec![(t.clone(), lineage, at)]).is_empty()
    };
    if !still_out {
      continue;
    }
    if matches!(
      start_outcome(s, &t).as_deref(),
      Some("cancelled" | "failed")
    ) {
      continue;
    }
    if idle_outcome(s, &t).is_some() {
      continue;
    }
    return true;
  }
  false
}

/// Whether `report` is already in `parent`'s transcript (checked across
/// `parent`'s full compaction chain: predecessors and successors).
fn parent_has_report(
  s: &Shared,
  parent: &RecordId,
  report: &RecordId,
  child: Option<&RecordId>,
) -> bool {
  compaction_chain(s, parent)
    .iter()
    .any(|t| has_report(s, t, report, child))
}

/// Deduplicates `wait` targets by compaction chain, taking the latest ask
/// timestamp across all in-memory asks for that chain.
fn dedup_targets_by_chain(
  s: &Shared,
  asked: &[(String, Timestamp)],
  targets: Vec<(RecordId, Timestamp)>,
) -> Vec<(RecordId, Timestamp)> {
  let index = s.state().index.lock().expect("index lock");
  let mut out: Vec<(RecordId, RecordId, Timestamp)> = Vec::new();
  for (t, at) in targets {
    let chain = index.compaction_lineage(&t);
    let root = chain[0].clone();
    let best_at = asked
      .iter()
      .filter(|(c, _)| chain.iter().any(|m| m.as_str() == c.as_str()))
      .map(|(_, a)| *a)
      .fold(at, Timestamp::max);
    match out.iter_mut().find(|(r, _, _)| *r == root) {
      Some((_, _, cur_at)) => *cur_at = (*cur_at).max(best_at),
      None => out.push((root, t, best_at)),
    }
  }
  out.into_iter().map(|(_, t, at)| (t, at)).collect()
}

/// If `target`'s compaction chain is idle with a final `detached_state`
/// outcome (not running locally, nothing queued, no open approval, no
/// undelivered answer, its `THREAD` record present, and `detached_state`
/// not `running`/`waiting`/`compacted`), returns `(latest, outcome)`.
fn idle_outcome(s: &Arc<Shared>, target: &RecordId) -> Option<(RecordId, String)> {
  let chain = compaction_chain(s, target);
  let latest = chain.last().cloned().unwrap_or_else(|| target.clone());
  {
    let steers = s.detached.steers.lock().expect("steers lock");
    if chain.iter().any(|t| steers.contains_key(t.as_str())) {
      return None;
    }
  }
  if chain.iter().any(|t| s.live.status(t.as_str()).queued > 0) {
    return None;
  }
  if chain.iter().any(|t| !open_approvals(s, t).is_empty()) {
    return None;
  }
  if answer_undelivered(s, &latest).is_some() {
    return None;
  }
  let index = s.state().index.lock().expect("index lock");
  let record = index.record(&latest).ok().flatten()?;
  let outcome = chat::detached_state(&index, &record).ok().flatten()?;
  if matches!(outcome.as_str(), "running" | "waiting" | "compacted") {
    return None;
  }
  Some((latest, outcome))
}

/// The threads `parent` asked for a report, by its own records, each with
/// its latest ask there: the threads it spawned (here: the thread's record,
/// excluding `compacted = true` continuations which copy `spawned-by`; on
/// another node: the assignment), sent to on another node (an assignment), or
/// sent to here after they reported (a turn's claim). Never a message sent to
/// keep its reply (`wake = false`). Read from what points at `parent`, not
/// from every thread of the node.
fn asked_threads_in_records(
  index: &stitch_store::Index,
  parent: &RecordId,
) -> Vec<(RecordId, Timestamp)> {
  let asks =
    |r: &stitch_store::IndexedRecord| r.fields.get("wake").and_then(Value::as_bool) != Some(false);
  let mut out: Vec<(RecordId, Timestamp)> = Vec::new();
  let mut add = |t: RecordId, at: Timestamp| match out.iter_mut().find(|(o, _)| *o == t) {
    Some((_, a)) => *a = (*a).max(at),
    None => out.push((t, at)),
  };
  for t in index
    .sources(kinds::THREAD, "spawned-by", parent, None)
    .unwrap_or_default()
  {
    // A compaction copies `spawned-by` from its predecessor; it is not a new
    // ask by `parent` (an explicit send to it is covered by ASSIGNMENT/CLAIM).
    if t.fields.get("compacted").and_then(Value::as_bool) == Some(true) {
      continue;
    }
    if asks(&t) {
      add(t.id, t.created);
    }
  }
  for a in index
    .sources(kinds::ASSIGNMENT, "reports-to", parent, None)
    .unwrap_or_default()
  {
    if let Some(t) = a
      .fields
      .get("thread")
      .and_then(Value::as_str)
      .and_then(|t| t.parse::<RecordId>().ok())
      && asks(&a)
    {
      add(t, a.created);
    }
  }
  for c in index
    .sources(kinds::CLAIM, "reports-to", parent, None)
    .unwrap_or_default()
  {
    if let Some(t) = index
      .edges_from(&c.id)
      .ok()
      .and_then(|e| e.into_iter().find(|e| e.rel == "thread"))
      && asks(&c)
    {
      add(t.dst.id, c.created);
    }
  }
  out
}

/// Of the threads `parent` asked (`asked`, each with its lineage and its
/// latest ask), those still out by the records: no report to `parent`
/// since their latest ask (issue 2026-12-09T235645Z-beast-8xu4: after a
/// restart, the asks in memory lost, a `wait` with no threads found none
/// out).
fn still_out_in_records(
  index: &stitch_store::Index,
  parent: &RecordId,
  asked: Vec<(RecordId, Vec<RecordId>, Timestamp)>,
) -> Vec<(RecordId, Timestamp)> {
  asked
    .into_iter()
    .filter_map(|(t, lineage, at)| {
      let at = asked_since(index, parent, &lineage, at);
      report_since(index, parent, &lineage, at)
        .is_none()
        .then_some((t, at))
    })
    .collect()
}

/// The asks in memory (`asked`), and after them the threads still out by
/// the records that are not among them: the asks a restart lost. Compaction
/// chains are merged across both in-memory and record asks (keeping the
/// latest ask timestamp per chain). A thread that ended without a report (its
/// start failed or was withdrawn) is not waited for.
fn with_out_in_records(
  s: &Arc<Shared>,
  parent: &RecordId,
  asked: Vec<(String, Timestamp)>,
) -> Vec<(String, Timestamp)> {
  // Collapse in-memory asks by compaction chain, keeping the latest ask per
  // chain.
  let mut merged: Vec<(RecordId, RecordId, Timestamp)> = Vec::new();
  let mut record_chains: Vec<(RecordId, RecordId, Vec<RecordId>, Timestamp)> = Vec::new();
  {
    let index = s.state().index.lock().expect("index lock");
    for (a, at) in asked {
      let Ok(id) = a.parse::<RecordId>() else {
        continue;
      };
      let root = chain_root(&index, &id);
      match merged.iter_mut().find(|(r, _, _)| *r == root) {
        Some((_, cur_id, cur_at)) => {
          if at >= *cur_at {
            *cur_id = id;
            *cur_at = at;
          }
        }
        None => merged.push((root, id, at)),
      }
    }
    for (t, at) in asked_threads_in_records(&index, parent) {
      let chain = index.compaction_lineage(&t);
      let root = chain[0].clone();
      match record_chains.iter_mut().find(|(r, ..)| *r == root) {
        Some((_, cur_id, _, cur_at)) => {
          if at >= *cur_at {
            *cur_id = t;
            *cur_at = at;
          }
        }
        None => record_chains.push((root, t, chain, at)),
      }
    }
  }
  let mut missing: Vec<(RecordId, Vec<RecordId>, Timestamp)> = Vec::new();
  for (root, t, chain, at) in record_chains {
    if let Some((_, _, cur_at)) = merged.iter_mut().find(|(r, _, _)| *r == root) {
      *cur_at = (*cur_at).max(at);
    } else {
      missing.push((t, chain, at));
    }
  }
  let mut out_asked: Vec<(String, Timestamp)> = merged
    .into_iter()
    .map(|(_, id, at)| (id.to_string(), at))
    .collect();
  if missing.is_empty() {
    return out_asked;
  }
  let out = {
    let index = s.state().index.lock().expect("index lock");
    still_out_in_records(&index, parent, missing)
  };
  for (t, at) in out {
    let latest = {
      let index = s.state().index.lock().expect("index lock");
      index.compaction_newest(&t)
    };
    if state_of(s, &latest).1 != "ended" {
      out_asked.push((t.to_string(), at));
    }
  }
  out_asked
}

/// Waits for reports to `parent` from `threads` (all the threads it
/// spawned or sent to that have not reported, when empty): until they are
/// in, something else comes for `parent` (woven into its loop next: the
/// user's message, a job's note), or `max` passes when given. Never a
/// guessed timeout: a wait ends on an event (design §2.7).
pub(crate) async fn wait(
  s: &Arc<Shared>,
  parent: &RecordId,
  threads: Vec<RecordId>,
  max: Option<Duration>,
) -> Waited {
  let explicit = !threads.is_empty();
  let asked: Vec<(String, Timestamp)> = s
    .detached
    .outstanding
    .lock()
    .expect("outstanding lock")
    .get(parent.as_str())
    .cloned()
    .unwrap_or_default();
  let asked = with_out_in_records(s, parent, asked);
  let targets = dedup_targets_by_chain(s, &asked, wait_targets(&asked, threads));
  // Only threads this one spawned or sent to report to it: any other (an
  // ID the model made up, issue 2026-11-30T133603Z-gamer-4w2e) would be
  // waited for with no end, holding the reports that do come.
  let known = mine(s, parent);
  let (targets, strangers): (Vec<_>, Vec<_>) = targets
    .into_iter()
    .partition(|(t, _)| known.contains(t) || known.contains(&crate::fork::origin(s, t)));
  // Asked since then: what is in memory, or the records' when later (the
  // node restarted since the ask, or it was asked from another node).
  let targets: Vec<(RecordId, Timestamp)> = targets
    .into_iter()
    .map(|(t, at)| {
      let index = s.state().index.lock().expect("index lock");
      let lineage = index.compaction_lineage(&t);
      let at = asked_since(&index, parent, &lineage, at);
      (t, at)
    })
    .collect();
  let report_of = |t: &RecordId, since: Timestamp| {
    // A thread compacted into another reports from anywhere in its compaction
    // chain.
    let index = s.state().index.lock().expect("index lock");
    let lineage = index.compaction_lineage(t);
    report_since(&index, parent, &lineage, since)
  };
  // For `wait {}` (no explicit threads), drop targets whose report since `at`
  // is already in `parent`'s transcript (before or after a restart) and prune
  // them from `outstanding`.
  let targets: Vec<(RecordId, Timestamp)> = if explicit {
    targets
  } else {
    targets
      .into_iter()
      .filter(|(t, at)| {
        if let Some(r) = report_of(t, *at)
          && parent_has_report(s, parent, &r.id, report_thread(s, &r.id).as_ref())
        {
          s.detached
            .delivered
            .lock()
            .expect("delivered lock")
            .insert(r.id.to_string());
          prune_outstanding(s, parent, t, (*at).max(r.created));
          return false;
        }
        true
      })
      .collect()
  };
  let strangers = if strangers.is_empty() {
    String::new()
  } else {
    let out: Vec<String> = dedup_targets_by_chain(s, &asked, wait_targets(&asked, Vec::new()))
      .into_iter()
      .filter(|(t, at)| {
        let index = s.state().index.lock().expect("index lock");
        let lineage = index.compaction_lineage(t);
        let since = asked_since(&index, parent, &lineage, *at);
        drop(index);
        report_of(t, since)
          .is_none_or(|r| !parent_has_report(s, parent, &r.id, report_thread(s, &r.id).as_ref()))
      })
      .map(|(t, _)| t.to_string())
      .collect();
    format!(
      "Not waited for: {}: not a thread this one spawned or sent to (nothing of it would \
       report here). {}",
      strangers
        .iter()
        .map(|(t, _)| t.to_string())
        .collect::<Vec<_>>()
        .join(", "),
      if out.is_empty() {
        "No thread this one spawned or sent to is still out.".to_owned()
      } else {
        format!(
          "Still out (`wait` for them by these IDs, or with no threads): {}.",
          out.join(", ")
        )
      }
    )
  };
  if targets.is_empty() {
    return Waited {
      text: if strangers.is_empty() {
        "Nothing to wait for: no thread this one spawned or sent to is still out.".into()
      } else {
        strangers
      },
      spent: None,
    };
  }
  /// Listed while it waits, however the wait ends: the call interrupted
  /// or its loop aborted included. Then what came meanwhile and was not
  /// taken here wakes it.
  struct Waiting<'a>(&'a Arc<Shared>, String, u64);
  impl Drop for Waiting<'_> {
    fn drop(&mut self) {
      {
        let mut waiting = self.0.detached.waiting.lock().expect("waiting lock");
        if let Some(list) = waiting.get_mut(&self.1) {
          list.retain(|(id, _)| *id != self.2);
          if list.is_empty() {
            waiting.remove(&self.1);
          }
        }
      }
      deliver(self.0);
    }
  }
  let (parent_key, target_roots): (String, std::collections::HashSet<RecordId>) = {
    let index = s.state().index.lock().expect("index lock");
    let parent_key = chain_root(&index, parent).to_string();
    let roots = targets.iter().map(|(t, _)| chain_root(&index, t)).collect();
    (parent_key, roots)
  };
  let wait_id = s
    .detached
    .next_wait
    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
  s.detached
    .waiting
    .lock()
    .expect("waiting lock")
    .entry(parent_key.clone())
    .or_default()
    .push((wait_id, target_roots));
  let waiting = Waiting(s, parent_key, wait_id);
  let starting = |t: &RecordId| {
    s.detached
      .starting
      .lock()
      .expect("starting lock")
      .contains_key(t.as_str())
  };
  let deadline = max.map(|m| tokio::time::Instant::now() + m);
  // What comes for this thread meanwhile cuts the wait short.
  let steer = s
    .detached
    .steers
    .lock()
    .expect("steers lock")
    .get(parent.as_str())
    .cloned();
  let mut cut = false;
  // Threads waited for that wait on the user in turn: (thread, what).
  let mut blocked: Vec<(RecordId, String)> = Vec::new();
  // Targets whose node we caught up with once after seeing them idle with no
  // report to `parent` since the ask.
  let mut caught_up: std::collections::HashSet<RecordId> = std::collections::HashSet::new();
  // Targets confirmed idle with a final outcome and no report to `parent`
  // since the ask: (target, latest_in_chain, outcome).
  let mut idle_done: Vec<(RecordId, RecordId, String)> = Vec::new();
  loop {
    let notified = s.detached.reported.notified();
    tokio::pin!(notified);
    notified.as_mut().enable();
    let asked = s.detached.asked.notified();
    tokio::pin!(asked);
    asked.as_mut().enable();
    let arrival = steer.as_ref().map(|st| st.arrival());
    let mut arrival = std::pin::pin!(async move {
      match arrival {
        Some(a) => a.await,
        None => std::future::pending().await,
      }
    });
    // Polled once, so a message queued from here on wakes it.
    let _ = futures_util::poll!(arrival.as_mut());
    // Backstop: a target that is already idle with a final outcome and no
    // report to `parent` since the ask (e.g. reported elsewhere or its report
    // never synced here) gets one bounded catch-up, then stops blocking `wait`.
    for (t, at) in &targets {
      if report_of(t, *at).is_some() || starting(t) || idle_done.iter().any(|(d, _, _)| d == t) {
        continue;
      }
      if let Some((latest, outcome)) = idle_outcome(s, t) {
        if caught_up.insert(t.clone()) {
          catch_up(s, &latest, true).await;
          if report_of(t, *at).is_some() {
            continue;
          }
          if let Some((latest2, outcome2)) = idle_outcome(s, t) {
            idle_done.push((t.clone(), latest2, outcome2));
          }
        } else {
          idle_done.push((t.clone(), latest, outcome));
        }
      }
    }
    let pending = targets
      .iter()
      .filter(|(t, at)| {
        report_of(t, *at).is_none() && !starting(t) && !idle_done.iter().any(|(d, _, _)| d == t)
      })
      .count();
    if pending == 0 {
      break;
    }
    if steer.as_ref().is_some_and(chat::Steer::has_queued) {
      cut = true;
      break;
    }
    // A thread waited for that is stuck on an approval: the waiting
    // thread is told, once, so it can tell the user rather than wait on
    // something only they can move.
    blocked = targets
      .iter()
      .filter(|(t, at)| report_of(t, *at).is_none())
      .flat_map(|(t, _)| {
        blocked_on_user(s, t)
          .into_iter()
          .map(move |(q, what)| (t.clone(), q, what))
      })
      .filter(|(_, q, _)| {
        s.detached
          .told_blocked
          .lock()
          .expect("told lock")
          .insert(format!("{parent} {q}"))
      })
      .map(|(t, _, what)| (t, what))
      .collect();
    if !blocked.is_empty() {
      break;
    }
    // A thread waited for that stopped abnormally (step limit, failure,
    // budget, or blocked): return early at once with its report and the
    // remaining targets' status so the parent can act without waiting on
    // slower siblings. Checked against `delivered` and `parent_has_report` so
    // a subsequent `wait` never re-breaks on the same report.
    let abnormal_stop = targets.iter().any(|(t, at)| {
      let Some(r) = report_of(t, *at) else {
        return false;
      };
      let outcome = r.fields.get("outcome").and_then(Value::as_str);
      if !matches!(
        outcome,
        Some("stopped" | "failed" | "over-budget" | "blocked")
      ) {
        return false;
      }
      let already_in_mem = s
        .detached
        .delivered
        .lock()
        .expect("delivered lock")
        .contains(r.id.as_str());
      !already_in_mem && !parent_has_report(s, parent, &r.id, report_thread(s, &r.id).as_ref())
    });
    if abnormal_stop {
      break;
    }
    let until = async {
      match deadline {
        Some(d) => tokio::time::sleep_until(d).await,
        None => std::future::pending().await,
      }
    };
    tokio::select! {
      _ = notified => {}
      _ = asked => {}
      _ = arrival => {}
      _ = until => break,
    }
  }
  let mut text = String::new();
  let push_part = |text: &mut String, part: String| {
    if !text.is_empty() {
      text.push_str("\n\n");
    }
    text.push_str(&part);
  };
  let mut usage = Usage::default();
  let mut usd: Option<f64> = None;
  let mut any = false;
  let mut done: Vec<(RecordId, Timestamp)> = Vec::new();
  let mut emitted_reports: std::collections::HashSet<RecordId> = std::collections::HashSet::new();
  for (t, at) in &targets {
    match report_of(t, *at) {
      Some(r) => {
        s.detached
          .delivered
          .lock()
          .expect("delivered lock")
          .insert(r.id.to_string());
        done.push((t.clone(), (*at).max(r.created)));
        if !emitted_reports.insert(r.id.clone()) {
          continue;
        }
        if parent_has_report(s, parent, &r.id, report_thread(s, &r.id).as_ref()) {
          if explicit {
            let outcome = r
              .fields
              .get("outcome")
              .and_then(Value::as_str)
              .unwrap_or("done");
            push_part(
              &mut text,
              format!(
                "{t}: already reported ({outcome}, report {}); its report is already in this \
                 conversation.",
                r.id
              ),
            );
          }
          continue;
        }
        push_part(&mut text, report_message(s, &r, Some(parent)));
        if let Some((u, d)) = crate::detached::spent_by_chain(s, t, Some(*at)) {
          any = true;
          usage.input_tokens += u.input_tokens;
          usage.output_tokens += u.output_tokens;
          usage.cache_read_tokens += u.cache_read_tokens;
          usage.cache_write_tokens += u.cache_write_tokens;
          if let Some(d) = d {
            *usd.get_or_insert(0.0) += d;
          }
        }
      }
      None if starting(t) => push_part(
        &mut text,
        format!(
          "{t}: starts once this step is written (it reads this conversation); wait for it in \
           your next step"
        ),
      ),
      None if idle_done.iter().any(|(d, _, _)| d == t) => {
        let (_, latest, outcome) = idle_done
          .iter()
          .find(|(d, _, _)| d == t)
          .expect("checked above");
        if latest == t {
          push_part(
            &mut text,
            format!("{t}: idle (reported {outcome}), with no report to this thread since the ask"),
          );
        } else {
          push_part(
            &mut text,
            format!(
              "{t} (compacted into {latest}): idle (reported {outcome}), with no report to this \
               thread since the ask"
            ),
          );
        }
        done.push((t.clone(), *at));
      }
      // Blocked whether or not that is what ended the wait: told once
      // (woven in before the wait, say, cutting it short), a thread
      // still waiting on the user is never said to be working.
      None => match blocked
        .iter()
        .find(|(b, _)| b == t)
        .map(|(_, what)| what.clone())
        .or_else(|| blocked_on_user(s, t).into_iter().next().map(|(_, w)| w))
      {
        Some(what) => push_part(
          &mut text,
          format!(
            "{t}: blocked: {what}. It is on the user's attention list (Ctrl+T in the TUI, \
             `stitch attention`); only they can answer it. Tell them, then wait again (its report \
             still wakes you), or cancel it."
          ),
        ),
        None => {
          let (state, _) = state_of(s, t);
          let state = if state == "working" {
            "still working"
          } else {
            &state
          };
          push_part(
            &mut text,
            format!("{t}: {state}; its report wakes you when it is in"),
          );
        }
      },
    }
  }
  for (t, up_to) in &done {
    prune_outstanding(s, parent, t, *up_to);
  }
  drop(waiting);
  if text.is_empty() && strangers.is_empty() {
    text = "Nothing to wait for: no thread this one spawned or sent to is still out.".into();
  }
  if !strangers.is_empty() {
    text = if text.is_empty() {
      strangers
    } else {
      format!("{text}\n\n{strangers}")
    };
  }
  if cut {
    text = format!("Cut short: something came for this thread (it follows this result).\n\n{text}");
  }
  Waited {
    text,
    spent: any.then_some((usage, usd)),
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_turn_waits_on_lan_peers_a_second_and_not_on_failed_ones() {
    let peer = |addr: &str| stitch_net::Peer {
      name: "phone".into(),
      id: String::new(),
      addrs: vec![addr.parse().unwrap()],
    };
    let now = 1_000_000;
    let seen = |path, addr: &str, failed: Option<u64>| stitch_net::Seen {
      path: Some(path),
      addr: Some(addr.into()),
      failed,
      ..Default::default()
    };
    use stitch_net::PathKind::{Direct, Relay};
    let lan = peer("192.168.0.20:1234");
    let far = peer("100.70.1.2:1234");
    // Never reached: by the addresses it lists.
    assert_eq!(catch_up_budget(&lan, None, now), CATCH_UP_LAN);
    assert_eq!(catch_up_budget(&far, None, now), CATCH_UP_REMOTE);
    // Reached: by the path it was last reached on.
    let direct = seen(Direct, "192.168.0.20:1234", None);
    assert_eq!(catch_up_budget(&far, Some(&direct), now), CATCH_UP_LAN);
    let relayed = seen(Relay, "192.168.0.20:1234", None);
    assert_eq!(catch_up_budget(&lan, Some(&relayed), now), CATCH_UP_REMOTE);
    // Failed a moment ago: not waited for; a while ago: as before.
    let failed = seen(Direct, "192.168.0.20:1234", Some(now - 10));
    assert_eq!(catch_up_budget(&lan, Some(&failed), now), Duration::ZERO);
    let failed = seen(Direct, "192.168.0.20:1234", Some(now - 600));
    assert_eq!(catch_up_budget(&lan, Some(&failed), now), CATCH_UP_LAN);
    assert!(CATCH_UP_REMOTE <= Duration::from_secs(3));
  }

  #[tokio::test(start_paused = true)]
  async fn a_peer_not_answering_in_time_is_caught_up_in_the_background() {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let running: Arc<CatchUps> = Default::default();
    let key = |p: &str| (p.to_owned(), "home".to_owned());
    // A peer on the local network that never answers, and a slow one whose
    // segments come after the turn started.
    let asleep = run_once(
      &running,
      key("phone"),
      std::future::pending::<()>(),
      |_, _| async {},
    );
    let taken: Arc<Mutex<Vec<(&str, bool)>>> = Default::default();
    let starts = Arc::new(AtomicUsize::new(0));
    let slow = |taken: Arc<Mutex<Vec<(&'static str, bool)>>>, starts: Arc<AtomicUsize>| {
      run_once(
        &running,
        key("mac"),
        async move {
          starts.fetch_add(1, Ordering::SeqCst);
          tokio::time::sleep(Duration::from_millis(1500)).await;
          "segment"
        },
        move |got, late| async move { taken.lock().unwrap().push((got, late)) },
      )
    };
    let started = tokio::time::Instant::now();
    let (a, b) = (
      slow(taken.clone(), starts.clone()),
      slow(taken.clone(), starts.clone()),
    );
    futures_util::future::join3(
      asleep.wait(CATCH_UP_LAN),
      a.wait(CATCH_UP_LAN),
      b.wait(CATCH_UP_LAN),
    )
    .await;
    assert_eq!(started.elapsed(), CATCH_UP_LAN, "a second, no more");
    assert!(taken.lock().unwrap().is_empty());
    // The slow one goes on, once (the second turn waited on the first's),
    // and is taken in as late.
    for _ in 0..50 {
      if !taken.lock().unwrap().is_empty() {
        break;
      }
      tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(*taken.lock().unwrap(), [("segment", true)]);
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    assert!(!running.lock().unwrap().contains_key(&key("mac")));
    // The one asleep is still running: a turn starting now waits on it.
    assert!(running.lock().unwrap().contains_key(&key("phone")));
  }

  #[test]
  fn a_thread_sent_to_many_times_is_waited_for_once() {
    let child = "2026-11-02T085001Z-gamer-efaw";
    let at = |s: &str| s.parse::<Timestamp>().unwrap();
    let asked: Vec<(String, Timestamp)> = (0..7)
      .map(|i| (child.to_string(), at(&format!("2026-11-02T09:0{i}:00Z"))))
      .collect();
    let targets = wait_targets(&asked, Vec::new());
    assert_eq!(targets.len(), 1, "{targets:?}");
    // From the latest ask: an earlier report is not the answer to it.
    assert_eq!(targets[0].1, at("2026-11-02T09:06:00Z"));
    let twice = vec![child.parse().unwrap(), child.parse().unwrap()];
    assert_eq!(wait_targets(&asked, twice), targets);
  }

  /// Issue 2026-12-09T125819Z-gamer-2xby: a thread reported, was sent to
  /// again from another node and works on it; the sender's node restarted
  /// meanwhile (its asks in memory lost), so a `wait` for it must not take
  /// the report of the turn before.
  #[test]
  fn a_wait_after_a_restart_does_not_take_the_report_before_the_last_send() {
    use stitch_records::{Author, Draft, NodeName, Ref};
    use stitch_store::{Index, RecordRoot, Role};
    let dir = tempfile::tempdir().unwrap();
    let gamer: NodeName = "gamer".parse().unwrap();
    let beast: NodeName = "beast".parse().unwrap();
    let root = RecordRoot::init(dir.path(), "home".parse().unwrap(), Role::Home).unwrap();
    let mut index = Index::open_in_memory().unwrap();
    let publish = |node: &NodeName, draft: Draft, index: &mut Index| {
      // Records a moment apart, as a turn's are.
      std::thread::sleep(std::time::Duration::from_millis(3));
      let id = root.publish(node, draft).unwrap().id;
      index.refresh(&root).unwrap();
      id
    };
    let parent = publish(
      &gamer,
      Draft::new(kinds::THREAD, Author::user(gamer.clone())).unwrap(),
      &mut index,
    );
    let child = publish(
      &beast,
      Draft::new(kinds::THREAD, Author::user(beast.clone()))
        .unwrap()
        .field("detached", true)
        .unwrap()
        .reference("spawned-by", Ref::to(parent.clone()))
        .unwrap()
        .reference("reports-to", Ref::to(parent.clone()))
        .unwrap(),
      &mut index,
    );
    let report = |index: &mut Index| {
      let d = Draft::new(kinds::REPORT, Author::node(beast.clone()))
        .unwrap()
        .field("outcome", "done")
        .unwrap()
        .reference("thread", Ref::to(child.clone()))
        .unwrap()
        .reference("reports-to", Ref::to(parent.clone()))
        .unwrap();
      publish(&beast, d, index)
    };
    let lineage = [child.clone()];
    // Its first turn's report, which a wait took.
    let first = report(&mut index);
    // Sent to from gamer (`forward`), and beast runs the turn (`mark_turn`).
    publish(
      &gamer,
      Draft::new(kinds::ASSIGNMENT, Author::user(gamer.clone()))
        .unwrap()
        .field("node", "beast")
        .unwrap()
        .field("thread", child.as_str())
        .unwrap()
        .field("continue", true)
        .unwrap()
        .reference("thread", Ref::to(child.clone()))
        .unwrap()
        .reference("reports-to", Ref::to(parent.clone()))
        .unwrap(),
      &mut index,
    );
    publish(
      &beast,
      Draft::new(kinds::CLAIM, Author::node(beast.clone()))
        .unwrap()
        .reference("thread", Ref::to(child.clone()))
        .unwrap()
        .reference("reports-to", Ref::to(parent.clone()))
        .unwrap(),
      &mut index,
    );
    // gamer restarted: nothing asked in memory.
    let since = asked_since(&index, &parent, &lineage, Timestamp::UNIX_EPOCH);
    assert!(
      report_since(&index, &parent, &lineage, since).is_none(),
      "the report before the send ({first}) is taken as its answer"
    );
    // Its new turn's report is.
    let second = report(&mut index);
    assert_eq!(
      report_since(&index, &parent, &lineage, since).map(|r| r.id),
      Some(second)
    );
    // An ask in memory later than the records' still counts.
    let later = Timestamp::now() + jiff::SignedDuration::from_secs(60);
    assert_eq!(asked_since(&index, &parent, &lineage, later), later);
  }

  /// Issue 2026-12-09T235645Z-beast-8xu4: the node restarted (its asks in
  /// memory lost) while threads this one spawned or sent to were out; a
  /// `wait` with no threads must still find them out, by the records, and
  /// not one that reported since its last ask.
  #[test]
  fn a_wait_with_no_threads_after_a_restart_finds_the_threads_still_out() {
    use stitch_records::{Author, Draft, NodeName, Ref};
    use stitch_store::{Index, RecordRoot, Role};
    let dir = tempfile::tempdir().unwrap();
    let beast: NodeName = "beast".parse().unwrap();
    let root = RecordRoot::init(dir.path(), "home".parse().unwrap(), Role::Home).unwrap();
    let mut index = Index::open_in_memory().unwrap();
    let publish = |draft: Draft, index: &mut Index| {
      std::thread::sleep(std::time::Duration::from_millis(3));
      let id = root.publish(&beast, draft).unwrap().id;
      index.refresh(&root).unwrap();
      id
    };
    let parent = publish(
      Draft::new(kinds::THREAD, Author::user(beast.clone())).unwrap(),
      &mut index,
    );
    let spawn = |wake: bool, index: &mut Index| {
      let mut d = Draft::new(kinds::THREAD, Author::user(beast.clone()))
        .unwrap()
        .field("detached", true)
        .unwrap()
        .reference("spawned-by", Ref::to(parent.clone()))
        .unwrap()
        .reference("reports-to", Ref::to(parent.clone()))
        .unwrap();
      if !wake {
        d = d.field("wake", false).unwrap();
      }
      publish(d, index)
    };
    let report = |child: &RecordId, index: &mut Index| {
      let d = Draft::new(kinds::REPORT, Author::node(beast.clone()))
        .unwrap()
        .field("outcome", "done")
        .unwrap()
        .reference("thread", Ref::to(child.clone()))
        .unwrap()
        .reference("reports-to", Ref::to(parent.clone()))
        .unwrap();
      publish(d, index)
    };
    // Spawned, still working.
    let working = spawn(true, &mut index);
    // Spawned and reported.
    let reported = spawn(true, &mut index);
    report(&reported, &mut index);
    // Reported, then sent to again here (a turn's claim): out again.
    let sent = spawn(true, &mut index);
    report(&sent, &mut index);
    publish(
      Draft::new(kinds::CLAIM, Author::node(beast.clone()))
        .unwrap()
        .reference("thread", Ref::to(sent.clone()))
        .unwrap()
        .reference("reports-to", Ref::to(parent.clone()))
        .unwrap(),
      &mut index,
    );
    // Spawned to keep its report: nothing asked of it.
    spawn(false, &mut index);
    // Spawned on another node, its thread not synced yet: the assignment.
    let remote = RecordId::random(Timestamp::now(), &"gamer".parse().unwrap());
    publish(
      Draft::new(kinds::ASSIGNMENT, Author::user(beast.clone()))
        .unwrap()
        .field("node", "gamer")
        .unwrap()
        .field("thread", remote.as_str())
        .unwrap()
        .reference("reports-to", Ref::to(parent.clone()))
        .unwrap(),
      &mut index,
    );
    let out = |index: &Index| {
      let asked = asked_threads_in_records(index, &parent)
        .into_iter()
        .map(|(t, at)| (t.clone(), vec![t], at))
        .collect();
      let mut out: Vec<RecordId> = still_out_in_records(index, &parent, asked)
        .into_iter()
        .map(|(t, _)| t)
        .collect();
      out.sort();
      out
    };
    let mut expected = vec![working.clone(), sent.clone(), remote.clone()];
    expected.sort();
    assert_eq!(out(&index), expected);
    // Their reports come: none is out.
    report(&working, &mut index);
    report(&sent, &mut index);
    report(&remote, &mut index);
    assert_eq!(out(&index), Vec::<RecordId>::new());
  }

  #[test]
  fn waits_are_bounded_whatever_the_minutes() {
    // No minutes: no guessed time, it waits for an event.
    assert_eq!(wait_max(None), None);
    assert_eq!(wait_max(Some(2.0)), Some(Duration::from_secs(120)));
    assert_eq!(wait_max(Some(1e300)), Some(WAIT_MAX));
    assert_eq!(wait_max(Some(-1.0)), None);
    assert_eq!(wait_max(Some(f64::INFINITY)), None);
  }

  #[test]
  fn a_goal_is_handed_to_another_node_and_never_round() {
    let goal = "run the sandbox tests on this Mac and report";
    let near = "run the sandbox tests on this Mac and report back";
    let at = |started: &str, current: &str, goal: Option<&str>| Ancestor {
      thread: format!("2026-01-01T120000Z-{started}-abcd")
        .parse()
        .unwrap(),
      goal: goal.map(str::to_owned),
      nodes: [started.into(), current.into()],
      here: true,
    };
    let why = |l: &[Ancestor], me, to| handed_on(l, near, me, to).unwrap_err().to_string();
    // The caller by where it runs (`b`), not where it started (`a`).
    let one = [at("a", "b", Some(goal))];
    assert!(why(&one, "b", "b").contains("your own goal"));
    assert!(handed_on(&one, near, "b", "a").is_ok());
    assert!(handed_on(&one, near, "b", "c").is_ok());
    // A chat's node, or a distinct goal's, is no return.
    let below = [
      at("b", "b", Some(goal)),
      at("c", "c", Some("release the app")),
      at("d", "d", None),
    ];
    assert!(handed_on(&below, near, "b", "c").is_ok());
    assert!(handed_on(&below, near, "b", "d").is_ok());
    // A matching ancestor's, where it started or runs now.
    let two = [at("b", "b", Some(goal)), at("a", "x", Some(goal))];
    assert!(why(&two, "b", "a").contains("already ran on a"));
    assert!(why(&two, "b", "x").contains("already ran on x"));
    assert!(handed_on(&two, near, "b", "c").is_ok());
    // A, B, C, and no further.
    let three = [
      at("c", "c", Some(goal)),
      at("b", "b", Some(goal)),
      at("a", "a", Some(goal)),
    ];
    assert!(why(&three, "c", "a").contains("already ran on a"));
    assert!(why(&three, "c", "d").contains("handed on 2 times"));
    // An ancestor not held: no handing on, other goals as ever.
    let mut cut = [at("b", "b", Some(goal)), at("a", "a", None)];
    cut[1].here = false;
    assert!(why(&cut, "b", "c").contains("is not held here"));
    assert!(handed_on(&cut, "check the screws", "b", "c").is_ok());
  }

  #[test]
  fn a_goal_reworded_is_the_same_goal_and_a_part_of_it_is_not() {
    let goal = "Redesign the gate adapter in ~/home-notes/projects/gate-adapter/ with the \
                corrected measurements from the user's photos. Only change files there. Read \
                the current .scad and README first.";
    // Handed on with a line added, as the 2026-10-19 chain did at each step.
    let again = format!("{goal} OpenSCAD is in /Applications.");
    let again = again.as_str();
    assert!(same_goal(goal, again));
    assert!(same_goal("Fix the build", "fix the build."));
    // A part of it, or another goal, is not.
    assert!(!same_goal(
      goal,
      "Check the screw pilots in gate_adapter.scad"
    ));
    assert!(!same_goal(goal, ""));
  }

  #[test]
  fn where_a_thread_runs_is_said_apart_from_its_id() {
    assert_eq!(runs_on("mbp", "mbp"), "runs on mbp");
    assert_eq!(runs_on("iphone", "mbp"), "runs on iphone (started on mbp)");
  }

  #[test]
  fn a_budget_cut_to_the_spawners_remainder_is_said() {
    let soon = Timestamp::now() + jiff::SignedDuration::from_mins(6);
    let later = Timestamp::now() + jiff::SignedDuration::from_mins(120);
    let asked = Limits {
      until: Some(later),
      ..Default::default()
    };
    let left = Limits {
      until: Some(soon),
      ..Default::default()
    };
    let said = capped_said(asked, left);
    assert!(
      said.contains("this thread's remainder: it must end by "),
      "{said}"
    );
    assert!(said.contains("minutes from now"), "{said}");
    // Nothing cut: nothing said.
    assert_eq!(capped_said(left, asked), "");
    assert_eq!(capped_said(asked, Limits::default()), "");
  }

  #[test]
  fn a_start_failing_is_given_up_after_tries_and_time() {
    let first: Timestamp = "2026-10-27T03:19:00Z".parse().unwrap();
    let after = |secs| first + jiff::SignedDuration::from_secs(secs);
    // Long enough, too few tries (a node that passed once and slept).
    assert!(!give_up_start(first, 1, after(3600)));
    // Tries enough, too soon (a token not refreshed yet).
    assert!(!give_up_start(first, 9, after(60)));
    assert!(give_up_start(first, 3, after(600)));
    // A clock gone back never gives up.
    assert!(!give_up_start(first, 9, after(-600)));
  }

  #[test]
  fn a_report_held_long_says_when_it_was_written() {
    let written: Timestamp = "2026-10-12T16:05:00Z".parse().unwrap();
    // Delivered at once: nothing said.
    let soon = written + jiff::SignedDuration::from_secs(60);
    assert_eq!(late_note(written, soon), "");
    // A clock behind the writer's: nothing said either.
    let before = written - jiff::SignedDuration::from_secs(3600);
    assert_eq!(late_note(written, before), "");
    // Hours later: when, how long ago, and that it was held.
    let later = written + jiff::SignedDuration::from_secs(12 * 3600 + 48 * 60);
    let note = late_note(written, later);
    assert!(note.starts_with("\n[Late: written 2026-10-1"), "{note}");
    assert!(note.contains("12h48m ago, and held until now"), "{note}");
  }

  #[tokio::test]
  async fn missing_inherited_blob_retries_then_reports_once() {
    let (_dir, node, s, root) = test_wait_node().await;
    crate::keys::set(&s.data, "anthropic", "sk-test", crate::keys::Store::File).unwrap();
    let st = s.state();
    let me = st.node.clone();
    let parent = publish_for_test(
      &s,
      &root,
      Draft::new(kinds::THREAD, Author::user(me.clone())).unwrap(),
    );
    let ctx = ChatContext {
      node: &me,
      root: &root,
      index: &st.index,
      blobs: &st.blobs,
    };
    let attachment = stitch_records::Attachment {
      hash: stitch_records::BlobHash::of(b"missing"),
      bytes: 7,
      name: None,
      media_type: "image/png".into(),
    };
    let _ = chat::failed_before_call(
      &ctx,
      &parent,
      "user",
      "look",
      &[attachment],
      None,
      Error::Config("offline".into()),
    );
    let segment = chat::line_to(&ctx, &parent, None)
      .unwrap()
      .segments
      .last()
      .unwrap()
      .header
      .segment
      .clone();
    let child = RecordId::random(Timestamp::now(), &me);
    let draft = Draft::new(kinds::ASSIGNMENT, Author::user(me.clone()))
      .unwrap()
      .field("node", me.as_str())
      .unwrap()
      .field("thread", child.as_str())
      .unwrap()
      .field("model", "anthropic/test")
      .unwrap()
      .field("goal", "look")
      .unwrap()
      .field("wake", false)
      .unwrap()
      .reference("reports-to", Ref::to(parent.clone()))
      .unwrap()
      .reference("continues", Ref::to(parent.clone()))
      .unwrap()
      .field("continues_at", segment.as_str())
      .unwrap();
    let a = publish_for_test(&s, &root, draft);
    claim_all(&s).await;
    assert!(st.index.lock().unwrap().record(&child).unwrap().is_none());
    assert!(!s.detached.claimed.lock().unwrap().contains(a.as_str()));
    s.detached
      .start_failures
      .lock()
      .unwrap()
      .get_mut(a.as_str())
      .unwrap()
      .0 = Timestamp::now() - jiff::SignedDuration::from_secs(601);
    claim_all(&s).await;
    assert!(!assignment_failed(&s, &a));
    claim_all(&s).await;
    assert!(assignment_failed(&s, &a));
    assert!(
      start_failure(&s, &child)
        .unwrap()
        .contains("attachment(s) not on this node")
    );
    s.detached.claimed.lock().unwrap().clear();
    claim_all(&s).await;
    let reports = st
      .index
      .lock()
      .unwrap()
      .sources(kinds::REPORT, "reports-to", &parent, None)
      .unwrap();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].fields["wake"], false);
    node.stop().await.unwrap();
  }

  async fn test_wait_node() -> (
    tempfile::TempDir,
    crate::NodeHandle,
    Arc<Shared>,
    stitch_store::RecordRoot,
  ) {
    let dir = tempfile::tempdir().unwrap();
    let (data, home) = (dir.path().join("data"), dir.path().join("home"));
    crate::config::Config {
      node: Some("beast".into()),
      discovery: Some("local".into()),
      sync_interval_secs: Some(0),
      apps: Some(crate::config::AppsSettings {
        port: Some(0),
        ..Default::default()
      }),
      ..Default::default()
    }
    .save(&data)
    .unwrap();
    let root =
      stitch_store::RecordRoot::init(&home, "home".parse().unwrap(), stitch_store::Role::Home)
        .unwrap();
    stitch_store::Index::open(&data.join("index.sqlite"))
      .unwrap()
      .refresh(&root)
      .unwrap();
    let node = crate::start(&data).await.unwrap();
    let s = node.shared().clone();
    (dir, node, s, root)
  }

  #[tokio::test]
  async fn plain_remote_send_acknowledges_only_forwarding() {
    let (_dir, node, s, root) = test_wait_node().await;
    let peer: NodeName = "remote".parse().unwrap();
    let draft = Draft::new(kinds::THREAD, Author::node(peer.clone())).unwrap();
    let target = root.publish(&peer, draft).unwrap().id;
    s.state().index.lock().unwrap().refresh(&root).unwrap();
    for wake in [true, false] {
      let result = tool(
        Arc::downgrade(&s),
        "2026-01-01T120000Z-local-abcd".parse().unwrap(),
        "call".into(),
        "send".into(),
        serde_json::json!({"thread": target, "message": "hello", "wake": wake}),
        String::new(),
        None,
      )
      .await;
      let text = result.output;
      assert!(result.ok, "{text}");
      assert!(
        text.contains("Queued for forwarding") && text.contains("not confirmed"),
        "{text}"
      );
      assert!(!text.contains("Its reply"), "{text}");
    }
    node.stop().await.unwrap();
  }

  fn publish_for_test(s: &Shared, root: &stitch_store::RecordRoot, draft: Draft) -> RecordId {
    std::thread::sleep(std::time::Duration::from_millis(3));
    let me = s.state().node.clone();
    let id = root.publish(&me, draft).unwrap().id;
    s.state().index.lock().unwrap().refresh(root).unwrap();
    id
  }

  /// Issue 2026-12-25T031136Z-gamer-gu3r: a predecessor ask is in memory and
  /// reported, then another thread continues it and compacts it into a
  /// successor whose `spawned-by` still points at `parent`, reporting only to
  /// that other thread. `wait {}` must not treat the compacted successor as a
  /// new ask or hang on it.
  #[tokio::test]
  async fn wait_does_not_hang_on_compacted_successor_reporting_elsewhere() {
    use stitch_records::{Author, Ref};
    let (_dir, node, s, root) = test_wait_node().await;
    let me = s.state().node.clone();
    let parent = publish_for_test(
      &s,
      &root,
      Draft::new(kinds::THREAD, Author::user(me.clone()))
        .unwrap()
        .field("title", "Parent")
        .unwrap(),
    );
    let other = publish_for_test(
      &s,
      &root,
      Draft::new(kinds::THREAD, Author::user(me.clone()))
        .unwrap()
        .field("title", "Other")
        .unwrap(),
    );
    let child = publish_for_test(
      &s,
      &root,
      Draft::new(kinds::THREAD, Author::node(me.clone()))
        .unwrap()
        .field("title", "Child")
        .unwrap()
        .field("detached", true)
        .unwrap()
        .reference("spawned-by", Ref::to(parent.clone()))
        .unwrap()
        .reference("reports-to", Ref::to(parent.clone()))
        .unwrap(),
    );
    let child_created = s
      .state()
      .index
      .lock()
      .unwrap()
      .record(&child)
      .unwrap()
      .unwrap()
      .created;
    s.detached
      .outstanding
      .lock()
      .unwrap()
      .entry(parent.to_string())
      .or_default()
      .push((child.to_string(), child_created));
    let first_report = publish_for_test(
      &s,
      &root,
      Draft::new(kinds::REPORT, Author::node(me.clone()))
        .unwrap()
        .field("outcome", "done")
        .unwrap()
        .reference("thread", Ref::to(child.clone()))
        .unwrap()
        .reference("reports-to", Ref::to(parent.clone()))
        .unwrap()
        .body("First report to parent."),
    );
    // Another thread continued `child`, compacting it into `compacted`, which
    // copied `spawned-by` and `reports-to` from `child` and reported to `other`.
    let compacted = publish_for_test(
      &s,
      &root,
      Draft::new(kinds::THREAD, Author::node(me.clone()))
        .unwrap()
        .field("title", "✂ Child")
        .unwrap()
        .field("detached", true)
        .unwrap()
        .field("compacted", true)
        .unwrap()
        .reference("continues", Ref::to(child.clone()))
        .unwrap()
        .reference("spawned-by", Ref::to(parent.clone()))
        .unwrap()
        .reference("reports-to", Ref::to(parent.clone()))
        .unwrap(),
    );
    publish_for_test(
      &s,
      &root,
      Draft::new(kinds::REPORT, Author::node(me.clone()))
        .unwrap()
        .field("outcome", "done")
        .unwrap()
        .field("wake", false)
        .unwrap()
        .reference("thread", Ref::to(compacted.clone()))
        .unwrap()
        .reference("reports-to", Ref::to(other.clone()))
        .unwrap()
        .body("Report to other thread."),
    );
    // `asked_threads_in_records` must not treat the compacted successor's
    // copied `spawned-by` as a new ask.
    {
      let index = s.state().index.lock().unwrap();
      let asked_rec = asked_threads_in_records(&index, &parent);
      assert!(
        !asked_rec.iter().any(|(t, _)| t == &compacted),
        "compacted successor must not appear as a new ask: {asked_rec:?}"
      );
    }
    let waited = tokio::time::timeout(Duration::from_secs(2), wait(&s, &parent, Vec::new(), None))
      .await
      .expect("wait {} must not hang on compacted successor reporting elsewhere");
    assert!(
      waited.text.contains(first_report.as_str()),
      "expected first report: {}",
      waited.text
    );
    assert!(
      !waited.text.contains("still working"),
      "must not report compacted successor as still working: {}",
      waited.text
    );
    node.stop().await.unwrap();
  }

  /// Issue 2026-12-25T031136Z-gamer-gu3r: a waited-on thread that is already
  /// idle with a final outcome (e.g. its report went elsewhere or never
  /// arrived here) and has no running/queued/open turn must not block `wait`
  /// forever.
  #[tokio::test]
  async fn wait_returns_promptly_when_target_is_idle_without_report_for_parent() {
    use stitch_records::{Author, Ref};
    let (_dir, node, s, root) = test_wait_node().await;
    let me = s.state().node.clone();
    let parent = publish_for_test(
      &s,
      &root,
      Draft::new(kinds::THREAD, Author::user(me.clone()))
        .unwrap()
        .field("title", "Parent")
        .unwrap(),
    );
    let other = publish_for_test(
      &s,
      &root,
      Draft::new(kinds::THREAD, Author::user(me.clone()))
        .unwrap()
        .field("title", "Other")
        .unwrap(),
    );
    let child = publish_for_test(
      &s,
      &root,
      Draft::new(kinds::THREAD, Author::node(me.clone()))
        .unwrap()
        .field("title", "Child")
        .unwrap()
        .field("detached", true)
        .unwrap()
        .reference("spawned-by", Ref::to(parent.clone()))
        .unwrap()
        .reference("reports-to", Ref::to(parent.clone()))
        .unwrap(),
    );
    let child_created = s
      .state()
      .index
      .lock()
      .unwrap()
      .record(&child)
      .unwrap()
      .unwrap()
      .created;
    // Child reported `done`, but only to `other` (no report to `parent`).
    publish_for_test(
      &s,
      &root,
      Draft::new(kinds::REPORT, Author::node(me.clone()))
        .unwrap()
        .field("outcome", "done")
        .unwrap()
        .reference("thread", Ref::to(child.clone()))
        .unwrap()
        .reference("reports-to", Ref::to(other.clone()))
        .unwrap()
        .body("Reported elsewhere."),
    );
    s.detached
      .outstanding
      .lock()
      .unwrap()
      .entry(parent.to_string())
      .or_default()
      .push((child.to_string(), child_created));
    let waited = tokio::time::timeout(Duration::from_secs(2), wait(&s, &parent, Vec::new(), None))
      .await
      .expect("wait {} must not hang on an idle thread whose report went elsewhere");
    assert!(
      waited.text.contains(child.as_str()) && waited.text.contains("idle"),
      "expected idle status line: {}",
      waited.text
    );
    assert!(
      s.detached
        .outstanding
        .lock()
        .unwrap()
        .get(parent.as_str())
        .is_none_or(Vec::is_empty),
      "idle target must be pruned from outstanding"
    );
    // Explicit wait on the same idle thread also returns promptly.
    let explicit = tokio::time::timeout(
      Duration::from_secs(2),
      wait(&s, &parent, vec![child.clone()], None),
    )
    .await
    .expect("explicit wait must not hang on an idle thread");
    assert!(
      explicit.text.contains(child.as_str()) && explicit.text.contains("idle"),
      "expected idle status line: {}",
      explicit.text
    );
    node.stop().await.unwrap();
  }

  /// Guard: `idle_outcome` must not treat a thread with an open turn (a CLAIM
  /// or continuing ASSIGNMENT after its last report, issue 2xby), an
  /// unconfirmed remote start (missing THREAD record), or a running/queued
  /// local turn as idle.
  #[tokio::test]
  async fn idle_outcome_respects_open_turns_and_unconfirmed_remote_starts() {
    use stitch_records::{Author, Ref};
    let (_dir, node, s, root) = test_wait_node().await;
    let me = s.state().node.clone();
    let parent = publish_for_test(
      &s,
      &root,
      Draft::new(kinds::THREAD, Author::user(me.clone())).unwrap(),
    );
    // Unconfirmed remote start: no THREAD record yet.
    let remote = RecordId::random(Timestamp::now(), &"gamer".parse().unwrap());
    assert!(
      idle_outcome(&s, &remote).is_none(),
      "missing THREAD record must not be idle"
    );
    let child = publish_for_test(
      &s,
      &root,
      Draft::new(kinds::THREAD, Author::node(me.clone()))
        .unwrap()
        .field("detached", true)
        .unwrap()
        .reference("spawned-by", Ref::to(parent.clone()))
        .unwrap()
        .reference("reports-to", Ref::to(parent.clone()))
        .unwrap(),
    );
    // Before first report: detached_state is "running".
    assert!(
      idle_outcome(&s, &child).is_none(),
      "unreported detached thread must not be idle"
    );
    // After report: idle with outcome "done".
    publish_for_test(
      &s,
      &root,
      Draft::new(kinds::REPORT, Author::node(me.clone()))
        .unwrap()
        .field("outcome", "done")
        .unwrap()
        .reference("thread", Ref::to(child.clone()))
        .unwrap()
        .reference("reports-to", Ref::to(parent.clone()))
        .unwrap(),
    );
    assert_eq!(
      idle_outcome(&s, &child),
      Some((child.clone(), "done".to_owned()))
    );
    // A CLAIM after the report re-opens the turn (`turn_open == true`).
    publish_for_test(
      &s,
      &root,
      Draft::new(kinds::CLAIM, Author::node(me.clone()))
        .unwrap()
        .reference("thread", Ref::to(child.clone()))
        .unwrap()
        .reference("reports-to", Ref::to(parent.clone()))
        .unwrap(),
    );
    assert!(
      idle_outcome(&s, &child).is_none(),
      "thread with open CLAIM after last report must not be idle"
    );
    node.stop().await.unwrap();
  }

  /// Issue 2026-12-25T031136Z-gamer-gu3r: a report already delivered outside
  /// `wait` (by wake/weave, or already present in the parent's compaction
  /// chain transcript before or after a restart) must prune `outstanding` and
  /// must not be delivered again by `wait {}` or dumped again by explicit
  /// `wait`.
  #[tokio::test]
  async fn wait_does_not_redeliver_already_delivered_report_before_or_after_restart() {
    use stitch_records::{Author, Ref};
    let (_dir, node, s, root) = test_wait_node().await;
    let me = s.state().node.clone();
    let parent = publish_for_test(
      &s,
      &root,
      Draft::new(kinds::THREAD, Author::user(me.clone()))
        .unwrap()
        .field("title", "Parent")
        .unwrap(),
    );
    let child = publish_for_test(
      &s,
      &root,
      Draft::new(kinds::THREAD, Author::node(me.clone()))
        .unwrap()
        .field("title", "Child")
        .unwrap()
        .field("detached", true)
        .unwrap()
        .reference("spawned-by", Ref::to(parent.clone()))
        .unwrap()
        .reference("reports-to", Ref::to(parent.clone()))
        .unwrap(),
    );
    let child_created = s
      .state()
      .index
      .lock()
      .unwrap()
      .record(&child)
      .unwrap()
      .unwrap()
      .created;
    s.detached
      .outstanding
      .lock()
      .unwrap()
      .entry(parent.to_string())
      .or_default()
      .push((child.to_string(), child_created));
    let report = publish_for_test(
      &s,
      &root,
      Draft::new(kinds::REPORT, Author::node(me.clone()))
        .unwrap()
        .field("outcome", "done")
        .unwrap()
        .reference("thread", Ref::to(child.clone()))
        .unwrap()
        .reference("reports-to", Ref::to(parent.clone()))
        .unwrap()
        .body("Unique report payload 999."),
    );
    // Simulate a running loop on `parent`: `deliver` weaves the report into
    // its steer (not via `wait`). That must prune `outstanding` for asks at
    // or before `report.created`, while keeping any newer ask.
    let report_created = s
      .state()
      .index
      .lock()
      .unwrap()
      .record(&report)
      .unwrap()
      .unwrap()
      .created;
    let newer_ask = report_created + jiff::SignedDuration::from_secs(10);
    s.detached
      .outstanding
      .lock()
      .unwrap()
      .entry(parent.to_string())
      .or_default()
      .push((child.to_string(), newer_ask));
    let steer = chat::Steer::open();
    s.detached
      .steers
      .lock()
      .unwrap()
      .insert(parent.to_string(), steer.clone());
    deliver(&s);
    assert!(
      steer.has_queued(),
      "deliver should weave report into running parent"
    );
    {
      let out = s.detached.outstanding.lock().unwrap();
      let asks = out.get(parent.as_str()).cloned().unwrap_or_default();
      assert_eq!(
        asks,
        vec![(child.to_string(), newer_ask)],
        "delivering a report outside wait must prune old asks and keep newer ones"
      );
    }
    s.detached
      .outstanding
      .lock()
      .unwrap()
      .remove(parent.as_str());
    s.detached.steers.lock().unwrap().remove(parent.as_str());

    // Now write the delivered report into `parent`'s transcript (as a loop
    // would), compact `parent` into `parent2`, clear in-memory `delivered`
    // (simulating a restart), and put the ask back in `outstanding` to verify
    // `wait` checks `has_report` across `parent`'s full compaction chain.
    let report_rec = s
      .state()
      .index
      .lock()
      .unwrap()
      .record(&report)
      .unwrap()
      .unwrap();
    let msg_text = report_message(&s, &report_rec, Some(&parent));
    {
      let state = s.state();
      let ctx = ChatContext {
        node: &state.node,
        root: &root,
        index: &state.index,
        blobs: &state.blobs,
      };
      chat::write_unrun(&ctx, &parent, "stitch", &msg_text, "", None).unwrap();
    }
    let parent2 = publish_for_test(
      &s,
      &root,
      Draft::new(kinds::THREAD, Author::user(me.clone()))
        .unwrap()
        .field("title", "✂ Parent")
        .unwrap()
        .field("compacted", true)
        .unwrap()
        .reference("continues", Ref::to(parent.clone()))
        .unwrap(),
    );
    s.detached.delivered.lock().unwrap().clear();
    s.detached
      .outstanding
      .lock()
      .unwrap()
      .entry(parent2.to_string())
      .or_default()
      .push((child.to_string(), child_created));

    // `wait {}` on `parent2` must drop the already-delivered report (found in
    // predecessor `parent`'s transcript) and return "Nothing to wait for...".
    // Note: `report` has `reports-to = parent`, so also test on `parent` itself
    // where `report_of` directly matches `reports-to = parent`.
    s.detached
      .outstanding
      .lock()
      .unwrap()
      .entry(parent.to_string())
      .or_default()
      .push((child.to_string(), child_created));
    let implicit =
      tokio::time::timeout(Duration::from_secs(2), wait(&s, &parent, Vec::new(), None))
        .await
        .expect("implicit wait must not hang");
    assert!(
      implicit.text.starts_with("Nothing to wait for"),
      "already-delivered report must not be returned by wait {{}}: {}",
      implicit.text
    );
    assert!(
      !implicit.text.contains("Unique report payload 999."),
      "body must not be re-dumped: {}",
      implicit.text
    );
    // Also verify `parent_has_report` finds it from compacted successor `parent2`.
    let report_on_p2 = publish_for_test(
      &s,
      &root,
      Draft::new(kinds::REPORT, Author::node(me.clone()))
        .unwrap()
        .field("outcome", "done")
        .unwrap()
        .reference("thread", Ref::to(child.clone()))
        .unwrap()
        .reference("reports-to", Ref::to(parent2.clone()))
        .unwrap()
        .body("Payload on p2."),
    );
    // Write `report_on_p2` into `parent` (predecessor of `parent2`) to prove
    // backward compaction-chain checking works too.
    let report_p2_rec = s
      .state()
      .index
      .lock()
      .unwrap()
      .record(&report_on_p2)
      .unwrap()
      .unwrap();
    let msg_p2 = report_message(&s, &report_p2_rec, Some(&parent2));
    {
      let state = s.state();
      let ctx = ChatContext {
        node: &state.node,
        root: &root,
        index: &state.index,
        blobs: &state.blobs,
      };
      chat::write_unrun(&ctx, &parent, "stitch", &msg_p2, "", None).unwrap();
    }
    s.detached.delivered.lock().unwrap().clear();
    let implicit_p2 =
      tokio::time::timeout(Duration::from_secs(2), wait(&s, &parent2, Vec::new(), None))
        .await
        .expect("implicit wait on compacted parent must not hang");
    assert!(
      implicit_p2.text.starts_with("Nothing to wait for"),
      "report in predecessor transcript must be recognized as already delivered: {}",
      implicit_p2.text
    );

    // Explicit `wait { threads: [child] }` on `parent` must return a concise
    // one-line note instead of dumping the report body again.
    let explicit = tokio::time::timeout(
      Duration::from_secs(2),
      wait(&s, &parent, vec![child.clone()], None),
    )
    .await
    .expect("explicit wait must not hang");
    assert!(
      !explicit.text.contains("Unique report payload 999."),
      "explicit wait must not re-dump body of already-delivered report: {}",
      explicit.text
    );
    assert!(
      explicit.text.contains(report.as_str()) && explicit.text.contains("already"),
      "explicit wait must note the report is already in the conversation: {}",
      explicit.text
    );
    node.stop().await.unwrap();
  }

  /// Issue 2026-12-25T031136Z-gamer-gu3r: asks on both a predecessor and its
  /// compacted successor must be deduplicated by compaction chain (and emitted
  /// report ID) so the same report is never emitted twice.
  #[tokio::test]
  async fn wait_deduplicates_asks_across_compaction_chain_and_emitted_reports() {
    use stitch_records::{Author, Ref};
    let (_dir, node, s, root) = test_wait_node().await;
    let me = s.state().node.clone();
    let parent = publish_for_test(
      &s,
      &root,
      Draft::new(kinds::THREAD, Author::user(me.clone()))
        .unwrap()
        .field("title", "Parent")
        .unwrap(),
    );
    let child1 = publish_for_test(
      &s,
      &root,
      Draft::new(kinds::THREAD, Author::node(me.clone()))
        .unwrap()
        .field("title", "Child")
        .unwrap()
        .field("detached", true)
        .unwrap()
        .reference("spawned-by", Ref::to(parent.clone()))
        .unwrap()
        .reference("reports-to", Ref::to(parent.clone()))
        .unwrap(),
    );
    let t1 = s
      .state()
      .index
      .lock()
      .unwrap()
      .record(&child1)
      .unwrap()
      .unwrap()
      .created;
    let child2 = publish_for_test(
      &s,
      &root,
      Draft::new(kinds::THREAD, Author::node(me.clone()))
        .unwrap()
        .field("title", "✂ Child")
        .unwrap()
        .field("detached", true)
        .unwrap()
        .field("compacted", true)
        .unwrap()
        .reference("continues", Ref::to(child1.clone()))
        .unwrap()
        .reference("spawned-by", Ref::to(parent.clone()))
        .unwrap()
        .reference("reports-to", Ref::to(parent.clone()))
        .unwrap(),
    );
    let t2 = s
      .state()
      .index
      .lock()
      .unwrap()
      .record(&child2)
      .unwrap()
      .unwrap()
      .created;
    let report = publish_for_test(
      &s,
      &root,
      Draft::new(kinds::REPORT, Author::node(me.clone()))
        .unwrap()
        .field("outcome", "done")
        .unwrap()
        .reference("thread", Ref::to(child2.clone()))
        .unwrap()
        .reference("reports-to", Ref::to(parent.clone()))
        .unwrap()
        .body("Unique compacted result 777."),
    );
    s.detached
      .outstanding
      .lock()
      .unwrap()
      .entry(parent.to_string())
      .or_default()
      .extend([(child1.to_string(), t1), (child2.to_string(), t2)]);
    // Explicit wait passing both predecessor and compacted successor must emit
    // the report once, never twice.
    let explicit = tokio::time::timeout(
      Duration::from_secs(2),
      wait(&s, &parent, vec![child1.clone(), child2.clone()], None),
    )
    .await
    .expect("explicit wait must not hang");
    assert_eq!(
      explicit.text.matches(report.as_str()).count(),
      1,
      "report must be emitted at most once across compaction chain: {}",
      explicit.text
    );
    assert_eq!(
      explicit
        .text
        .matches("Unique compacted result 777.")
        .count(),
      1,
      "report body must appear once: {}",
      explicit.text
    );
    node.stop().await.unwrap();
  }

  /// Issue 2026-12-25T031136Z-gamer-gu3r: a report from a thread NOT in a
  /// targeted `wait { threads: [a] }` must be delivered via `notify` (weaving
  /// into `steer` and cutting `wait` short) instead of being held while `a`
  /// runs; a report from `a` (or its compacted successor) is still taken by
  /// `wait`.
  #[tokio::test]
  async fn report_from_non_waited_thread_cuts_targeted_wait_short() {
    use stitch_records::{Author, Ref};
    let (_dir, node, s, root) = test_wait_node().await;
    let me = s.state().node.clone();
    let parent = publish_for_test(
      &s,
      &root,
      Draft::new(kinds::THREAD, Author::user(me.clone()))
        .unwrap()
        .field("title", "Parent")
        .unwrap(),
    );
    // Create A and B as owned by a remote node ("gamer") so `beast`'s
    // background `resume_all` does not run local model calls for them.
    let gamer: stitch_records::NodeName = "gamer".parse().unwrap();
    let spawn_remote = |title: &str| {
      std::thread::sleep(std::time::Duration::from_millis(3));
      let id = root
        .publish(
          &gamer,
          Draft::new(kinds::THREAD, Author::node(gamer.clone()))
            .unwrap()
            .field("title", title)
            .unwrap()
            .field("detached", true)
            .unwrap()
            .reference("spawned-by", Ref::to(parent.clone()))
            .unwrap()
            .reference("reports-to", Ref::to(parent.clone()))
            .unwrap(),
        )
        .unwrap()
        .id;
      s.state().index.lock().unwrap().refresh(&root).unwrap();
      id
    };
    let a = spawn_remote("Child A");
    let b = spawn_remote("Child B");
    let steer = chat::Steer::open();
    s.detached
      .steers
      .lock()
      .unwrap()
      .insert(parent.to_string(), steer.clone());

    let (s_wait, parent_wait, a_wait) = (s.clone(), parent.clone(), a.clone());
    let handle = tokio::spawn(async move { wait(&s_wait, &parent_wait, vec![a_wait], None).await });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline {
      if !s.detached.waiting.lock().unwrap().is_empty() {
        break;
      }
      tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
      !s.detached.waiting.lock().unwrap().is_empty(),
      "wait should be registered in waiting"
    );

    // Child B (NOT in `wait`'s target set) reports: must NOT be held!
    let _report_b = publish_for_test(
      &s,
      &root,
      Draft::new(kinds::REPORT, Author::node(me.clone()))
        .unwrap()
        .field("outcome", "done")
        .unwrap()
        .reference("thread", Ref::to(b.clone()))
        .unwrap()
        .reference("reports-to", Ref::to(parent.clone()))
        .unwrap()
        .body("B finished while A is running."),
    );
    deliver(&s);

    let waited = tokio::time::timeout(Duration::from_secs(2), handle)
      .await
      .expect("targeted wait must be cut short by report from non-waited thread B")
      .unwrap();
    assert!(
      waited.text.starts_with("Cut short:"),
      "expected Cut short: {}",
      waited.text
    );
    assert!(
      waited.text.contains(a.as_str()) && waited.text.contains("still working"),
      "expected A still working: {}",
      waited.text
    );
    assert!(
      steer.has_queued(),
      "report from non-waited thread B must be woven into parent's steer"
    );
    // Replace steer with a fresh one, then verify a report from a compacted
    // successor of waited thread A IS taken by `wait` directly (not cut short
    // via steer).
    let steer = chat::Steer::open();
    s.detached
      .steers
      .lock()
      .unwrap()
      .insert(parent.to_string(), steer.clone());
    let (s_wait2, parent_wait2, a_wait2) = (s.clone(), parent.clone(), a.clone());
    let handle2 =
      tokio::spawn(async move { wait(&s_wait2, &parent_wait2, vec![a_wait2], None).await });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline {
      if !s.detached.waiting.lock().unwrap().is_empty() {
        break;
      }
      tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let a2 = {
      std::thread::sleep(std::time::Duration::from_millis(3));
      let id = root
        .publish(
          &gamer,
          Draft::new(kinds::THREAD, Author::node(gamer.clone()))
            .unwrap()
            .field("title", "✂ Child A")
            .unwrap()
            .field("detached", true)
            .unwrap()
            .field("compacted", true)
            .unwrap()
            .reference("continues", Ref::to(a.clone()))
            .unwrap()
            .reference("spawned-by", Ref::to(parent.clone()))
            .unwrap()
            .reference("reports-to", Ref::to(parent.clone()))
            .unwrap(),
        )
        .unwrap()
        .id;
      s.state().index.lock().unwrap().refresh(&root).unwrap();
      id
    };
    let report_a2 = publish_for_test(
      &s,
      &root,
      Draft::new(kinds::REPORT, Author::node(gamer.clone()))
        .unwrap()
        .field("outcome", "done")
        .unwrap()
        .reference("thread", Ref::to(a2.clone()))
        .unwrap()
        .reference("reports-to", Ref::to(parent.clone()))
        .unwrap()
        .body("A2 finished after compaction."),
    );
    deliver(&s);
    let waited2 = tokio::time::timeout(Duration::from_secs(2), handle2)
      .await
      .expect("wait on A must receive report from compacted successor A2")
      .unwrap();
    assert!(
      waited2.text.contains(report_a2.as_str())
        && waited2.text.contains("A2 finished after compaction."),
      "expected A2's report directly from wait: {}",
      waited2.text
    );
    assert!(
      !waited2.text.starts_with("Cut short:"),
      "A2 is waited on, must not cut short: {}",
      waited2.text
    );
    assert!(
      !steer.has_queued(),
      "A2's report must be taken by wait, not woven into steer"
    );
    s.detached.steers.lock().unwrap().remove(parent.as_str());
    node.stop().await.unwrap();
  }

  /// Issue 2026-12-25T031136Z-gamer-gu3r: during `wait {}`, once the only
  /// actually running child reports (and any other outstanding child is
  /// already idle with no report to `parent`), `wait {}` returns promptly with
  /// the arriving report instead of holding it.
  #[tokio::test]
  async fn wait_all_returns_promptly_when_nothing_out_has_a_running_turn() {
    use stitch_records::{Author, Ref};
    let (_dir, node, s, root) = test_wait_node().await;
    let me = s.state().node.clone();
    let parent = publish_for_test(
      &s,
      &root,
      Draft::new(kinds::THREAD, Author::user(me.clone()))
        .unwrap()
        .field("title", "Parent")
        .unwrap(),
    );
    let other = publish_for_test(
      &s,
      &root,
      Draft::new(kinds::THREAD, Author::user(me.clone()))
        .unwrap()
        .field("title", "Other")
        .unwrap(),
    );
    // Publish `running` as owned by a remote node ("gamer") so `beast`'s
    // background `resume_all` does not start a local turn on it; we publish
    // its report directly in the test.
    let gamer: stitch_records::NodeName = "gamer".parse().unwrap();
    let running = {
      std::thread::sleep(std::time::Duration::from_millis(3));
      let id = root
        .publish(
          &gamer,
          Draft::new(kinds::THREAD, Author::node(gamer.clone()))
            .unwrap()
            .field("title", "Running Child")
            .unwrap()
            .field("detached", true)
            .unwrap()
            .reference("spawned-by", Ref::to(parent.clone()))
            .unwrap()
            .reference("reports-to", Ref::to(parent.clone()))
            .unwrap(),
        )
        .unwrap()
        .id;
      s.state().index.lock().unwrap().refresh(&root).unwrap();
      id
    };
    let idle_b = publish_for_test(
      &s,
      &root,
      Draft::new(kinds::THREAD, Author::node(me.clone()))
        .unwrap()
        .field("title", "Idle Child")
        .unwrap()
        .field("detached", true)
        .unwrap()
        .reference("spawned-by", Ref::to(parent.clone()))
        .unwrap()
        .reference("reports-to", Ref::to(parent.clone()))
        .unwrap(),
    );
    publish_for_test(
      &s,
      &root,
      Draft::new(kinds::REPORT, Author::node(me.clone()))
        .unwrap()
        .field("outcome", "done")
        .unwrap()
        .reference("thread", Ref::to(idle_b.clone()))
        .unwrap()
        .reference("reports-to", Ref::to(other.clone()))
        .unwrap()
        .body("Reported to other."),
    );

    let (s_wait, parent_wait) = (s.clone(), parent.clone());
    let handle = tokio::spawn(async move { wait(&s_wait, &parent_wait, Vec::new(), None).await });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline {
      if !s.detached.waiting.lock().unwrap().is_empty() {
        break;
      }
      tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let report_a = publish_for_test(
      &s,
      &root,
      Draft::new(kinds::REPORT, Author::node(me.clone()))
        .unwrap()
        .field("outcome", "done")
        .unwrap()
        .reference("thread", Ref::to(running.clone()))
        .unwrap()
        .reference("reports-to", Ref::to(parent.clone()))
        .unwrap()
        .body("Running child finished."),
    );
    deliver(&s);

    let waited = tokio::time::timeout(Duration::from_secs(2), handle)
      .await
      .expect("wait {} must return promptly once nothing out is running")
      .unwrap();
    assert!(
      waited.text.contains(report_a.as_str()) && waited.text.contains("Running child finished."),
      "expected running child's report: {}",
      waited.text
    );
    assert!(
      waited.text.contains(idle_b.as_str()) && waited.text.contains("idle"),
      "expected idle child status: {}",
      waited.text
    );
    s.detached.steers.lock().unwrap().remove(running.as_str());
    node.stop().await.unwrap();
  }

  /// Issue 2026-12-25T031136Z-gamer-gu3r: while `wait` waits on two children
  /// and child A stops at its step limit (`outcome == "stopped"`) while child
  /// B is still working, `wait` returns early at once with A's report and B's
  /// still-working status; a subsequent `wait` does not break again on the
  /// same already-delivered report.
  #[tokio::test]
  async fn wait_returns_early_when_child_stops_at_step_limit_without_rebreaking() {
    use stitch_records::{Author, Ref};
    let (_dir, node, s, root) = test_wait_node().await;
    let me = s.state().node.clone();
    let parent = publish_for_test(
      &s,
      &root,
      Draft::new(kinds::THREAD, Author::user(me.clone()))
        .unwrap()
        .field("title", "Parent")
        .unwrap(),
    );
    let gamer: stitch_records::NodeName = "gamer".parse().unwrap();
    let spawn_remote = |title: &str| {
      std::thread::sleep(std::time::Duration::from_millis(3));
      let id = root
        .publish(
          &gamer,
          Draft::new(kinds::THREAD, Author::node(gamer.clone()))
            .unwrap()
            .field("title", title)
            .unwrap()
            .field("detached", true)
            .unwrap()
            .reference("spawned-by", Ref::to(parent.clone()))
            .unwrap()
            .reference("reports-to", Ref::to(parent.clone()))
            .unwrap(),
        )
        .unwrap()
        .id;
      s.state().index.lock().unwrap().refresh(&root).unwrap();
      id
    };
    let a = spawn_remote("Child A");
    let b = spawn_remote("Child B");

    let (s_wait, parent_wait) = (s.clone(), parent.clone());
    let handle = tokio::spawn(async move { wait(&s_wait, &parent_wait, Vec::new(), None).await });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline {
      if !s.detached.waiting.lock().unwrap().is_empty() {
        break;
      }
      tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Child A hits its step limit while B is still working.
    let report_a = publish_for_test(
      &s,
      &root,
      Draft::new(kinds::REPORT, Author::node(gamer.clone()))
        .unwrap()
        .field("outcome", "stopped")
        .unwrap()
        .reference("thread", Ref::to(a.clone()))
        .unwrap()
        .reference("reports-to", Ref::to(parent.clone()))
        .unwrap()
        .body("Stopped after its most steps.\n\nPartial progress."),
    );
    deliver(&s);

    let waited = tokio::time::timeout(Duration::from_secs(2), handle)
      .await
      .expect("wait must return early when child A stops at its step limit")
      .unwrap();
    assert!(
      waited.text.contains(report_a.as_str())
        && waited.text.contains("Stopped after its most steps."),
      "expected A's stopped report: {}",
      waited.text
    );
    assert!(
      waited.text.contains(b.as_str()) && waited.text.contains("still working"),
      "expected B still working: {}",
      waited.text
    );

    // Waiting again explicitly on [A, B] must NOT re-break immediately on the
    // already-delivered `report_a` while B is still running.
    let (s_wait2, parent_wait2, a2, b2) = (s.clone(), parent.clone(), a.clone(), b.clone());
    let handle2 =
      tokio::spawn(async move { wait(&s_wait2, &parent_wait2, vec![a2, b2], None).await });
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
      !handle2.is_finished(),
      "subsequent wait must not immediately re-break on the already-delivered stopped report"
    );

    // Now B finishes: wait2 returns promptly with B's report.
    let report_b = publish_for_test(
      &s,
      &root,
      Draft::new(kinds::REPORT, Author::node(gamer.clone()))
        .unwrap()
        .field("outcome", "done")
        .unwrap()
        .reference("thread", Ref::to(b.clone()))
        .unwrap()
        .reference("reports-to", Ref::to(parent.clone()))
        .unwrap()
        .body("B done."),
    );
    deliver(&s);
    let waited2 = tokio::time::timeout(Duration::from_secs(2), handle2)
      .await
      .expect("wait2 must finish once B reports")
      .unwrap();
    assert!(
      waited2.text.contains(report_b.as_str()) && waited2.text.contains("B done."),
      "expected B's report: {}",
      waited2.text
    );
    node.stop().await.unwrap();
  }

  #[tokio::test]
  async fn claim_all_skips_assignment_for_deleted_thread() {
    let (_dir, node, s, root) = test_wait_node().await;
    let remote: NodeName = "gamer".parse().unwrap();
    let local = s.state().node.clone();
    let ghost_thread: RecordId = "2026-12-26T165331Z-mac-rvkq".parse().unwrap();

    // Tombstone from an expired ephemeral thread whose assignment survived purge.
    let _del = publish_for_test(
      &s,
      &root,
      Draft::new(kinds::DELETION, Author::node(local.clone()))
        .unwrap()
        .field("reason", "expired")
        .unwrap()
        .reference("deletes", Ref::to(ghost_thread.clone()))
        .unwrap(),
    );
    let assignment = publish_for_test(
      &s,
      &root,
      Draft::new(kinds::ASSIGNMENT, Author::node(remote))
        .unwrap()
        .field("node", local.as_str())
        .unwrap()
        .field("thread", ghost_thread.as_str())
        .unwrap()
        .field("goal", "ephemeral task")
        .unwrap(),
    );

    claim_all(&s).await;
    // Also verify `claim()` itself returns Ok(()) cleanly if called directly.
    let rec = s
      .state()
      .index
      .lock()
      .unwrap()
      .record(&assignment)
      .unwrap()
      .unwrap();
    claim(&s, &rec).await.unwrap();

    assert!(
      s.detached.start_failures.lock().unwrap().is_empty(),
      "deleted-thread assignment must not record start failures or retry"
    );
    assert!(
      s.detached.claimed.lock().unwrap().is_empty(),
      "deleted-thread assignment must not be claimed"
    );
    node.stop().await.unwrap();
  }

  #[tokio::test]
  async fn after_sync_reentrant_call_does_not_deadlock() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let (_dir, node, s, _root) = test_wait_node().await;
    let reentered = Arc::new(AtomicBool::new(false));
    let s2 = s.clone();
    // Simulate a call to `after_sync` while already inside `after_sync_once`
    // (e.g. `claim` -> `scopes::of_record` -> `sync_all` -> `after_sync`).
    let _guard = s.after_sync.gate.lock().await;
    tokio::time::timeout(
      Duration::from_secs(2),
      IN_AFTER_SYNC.scope(reentered.clone(), async move {
        after_sync(&s2).await;
      }),
    )
    .await
    .expect("re-entrant after_sync must not deadlock on gate");
    assert!(
      reentered.load(Ordering::Acquire),
      "re-entrant call must mark follow-up pass needed"
    );
    drop(_guard);
    node.stop().await.unwrap();
  }
}
