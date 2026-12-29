//! What the node serves on its socket to whom (design §2.3, masking: "the
//! node's socket"). A thread's sandboxed shell reaches the socket, as its
//! `stitch` commands must; so who connects is told from the connecting
//! process itself (`peer`), once per connection, and what it is served
//! follows from that, not from the command line it claims to be.
//!
//! - **The user** (`Standing::User`): their app, their web client, a
//!   terminal of theirs: everything, as before.
//! - **A thread's command, unconfined** (`Standing::Thread`): a command
//!   the user let run outside the sandbox (an approved `stitch yolo on`),
//!   a shell of a node in yolo, an MCP server. It runs with the user's
//!   powers because the user let it: served as the user, but never a
//!   secret's value, a path kept from a thread as an attachment, or an
//!   address carrying the apps' token.
//! - **A confined process** (`Standing::Confined`): in a sandbox, so a
//!   command the user did not approve. It is served what `stitch` does
//!   from a sandboxed shell without asking (`rules::beyond`: reading,
//!   chatting, sending, spawning, notifying, filing an issue), and none
//!   of what those rules ask the user for first: such a command runs
//!   outside the sandbox once approved, and connects unconfined. A
//!   program that writes to the socket itself gets no further than the
//!   command line would.
//!
//! A confined process is tied to a thread when it is one of that thread's
//! shell's (`peer::identify`); what it starts or instructs stays within
//! that thread's reach (`tied`): no tools, skills or environment of its
//! choosing, no thread in another place or on another node, none more
//! than its own (writable from a read-only one), and messages only to its
//! own thread's tree. One tied to no thread (it left its shell: `setsid`,
//! a double fork) starts and messages nothing.
//!
//! **What this is not.** Thread against User is told from the process's
//! ancestry, which an unconfined process arranges as it likes (`setsid`
//! and a double fork make it nobody's child): best effort, not a
//! boundary; an unconfined command has the user's powers because the
//! user let it run. Confined against the rest is the kernel's word (a
//! sandbox is not left). **And on Linux the rule binds fixers only**,
//! until ordinary threads are masked there: an ordinary thread's sandbox
//! reads `apps.token` and reaches the loopback port, where that token
//! makes it the user's web client. A fixer's sandbox masks the token.
//! On Linux a process with `no_new_privs` counts as confined
//! (`peer::confined`): a terminal of the user's inside Flatpak or a
//! hardened unit is refused what a sandboxed shell is, and told so.
//!
//! Every request is named in `confined_allows`, so a new one needs a
//! decision here. Handlers that weigh who asks take the connection's
//! `Who` (`Who::caller`), never the process's ancestry again.

use std::path::Path;
use std::sync::Arc;

use stitch_records::RecordId;

use crate::api::{GmailOp, Reply, Request, SecretOp, SshOp};
use crate::node::Shared;
use crate::peer::{Caller, Peer};

/// How far a connection is trusted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Standing {
  User,
  Thread,
  Confined,
}

/// Who a connection is, told once from its process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Who {
  pub standing: Standing,
  /// The thread whose shell it comes from, when it does.
  pub thread: Option<RecordId>,
}

impl Who {
  /// The caller a handler weighs: the user only for a connection of the
  /// user's standing; a thread's command as that thread; anything else
  /// (a confined process tied to no thread, however its ancestry reads)
  /// as neither.
  pub(crate) fn caller(&self) -> Caller {
    match (self.standing, &self.thread) {
      (Standing::User, _) => Caller::User,
      (_, Some(t)) => Caller::Thread(t.clone()),
      (_, None) => Caller::Node,
    }
  }
}

/// Who the peer is.
pub(crate) async fn who(s: &Arc<Shared>, peer: Peer) -> Who {
  let pid = match peer {
    Peer::App | Peer::Web | Peer::RemoteWeb => {
      return Who {
        standing: Standing::User,
        thread: None,
      };
    }
    // Not to be told: the least.
    Peer::Process(None) => {
      return Who {
        standing: Standing::Confined,
        thread: None,
      };
    }
    Peer::Process(Some(p)) => p as i32,
  };
  // The node's own process (an app linking it, a test) is no thread's.
  if pid == std::process::id() as i32 {
    return Who {
      standing: Standing::User,
      thread: None,
    };
  }
  let caller = crate::peer::identify(s, peer).await;
  let thread = caller.thread().cloned();
  let standing = if crate::peer::confined(pid) {
    Standing::Confined
  } else {
    match caller {
      Caller::User => Standing::User,
      Caller::Thread(_) | Caller::Node => Standing::Thread,
    }
  };
  Who { standing, thread }
}

/// The peer's standing, from its process.
pub(crate) async fn of(s: &Arc<Shared>, peer: Peer) -> Standing {
  who(s, peer).await.standing
}
/// The action of a request whose input is JSON (`{"action": …}`).
fn action(input: &str) -> String {
  serde_json::from_str::<serde_json::Value>(input)
    .ok()
    .and_then(|v| v["action"].as_str().map(str::to_owned))
    .unwrap_or_default()
}

/// Whether a confined process is served `r` (the module's doc says the
/// rule). Every variant is named.
pub(crate) fn confined_allows(r: &Request) -> bool {
  match r {
    // Reading: lists, transcripts, state, search, models.
    Request::Hello { .. }
    | Request::Status
    | Request::Threads { .. }
    | Request::Transcript { .. }
    | Request::InFlight { .. }
    | Request::Models { .. }
    | Request::EffectiveModel { .. }
    | Request::Runners
    | Request::RunsOn { .. }
    | Request::SearchWords { .. }
    | Request::Search { .. }
    | Request::Live { .. }
    | Request::Artefacts { .. }
    | Request::Touched { .. }
    | Request::Jobs
    | Request::RoomInfo { .. }
    | Request::EventStatus { .. }
    | Request::ScreenTargets { .. }
    | Request::ScreenHandoffs
    | Request::Scope { .. }
    | Request::GuestStatus
    | Request::GuestInfo
    // The node's endpoint and peers (`stitch id`, `peer ls`), and its MCP
    // servers as they are (none started for a confined caller).
    | Request::Trust { .. }
    | Request::McpCheck { .. }
    // Memory: read.
    | Request::Memory { .. }
    | Request::MemoryAudit
    | Request::MemoryNotes
    | Request::MemoryRecall { .. }
    | Request::MemoryGists { .. }
    | Request::MemoryShow { .. }
    // What agents do with `stitch` in their shell, unasked: chat, spawn,
    // send, steer the chat they run, fork, name, pin, cancel, notify,
    // publish an event, sync. Whom they start and message: `tied`.
    | Request::Chat { .. }
    | Request::Interject { .. }
    | Request::Retract { .. }
    | Request::Interrupt
    | Request::Resume { .. }
    | Request::Suspend
    | Request::Detach { .. }
    | Request::Send { .. }
    | Request::Fork { .. }
    | Request::Rename { .. }
    | Request::Pin { .. }
    | Request::Cancel { .. }
    | Request::Notify { .. }
    | Request::Event { .. }
    | Request::Sync { .. }
    | Request::SyncRepo { .. }
    | Request::FetchBlobs { .. }
    // Read marks of the conversations it reads.
    | Request::Read { .. }
    | Request::ReadAll { .. }
    | Request::Opened { .. }
    | Request::Quote { .. }
    // Apps: listed (no token is handed out), pinned, exported;
    // publishing has its own question.
    | Request::Apps
    | Request::AppPin { .. }
    | Request::AppUnpin { .. }
    | Request::AppExport { .. }
    | Request::AppPublish { .. }
    // The user's own browser, as `stitch browser call` has it: its own
    // rules ask (and cannot, from here).
    | Request::BrowserCall { .. } => true,

    // Reading forms of what also changes, spends or forgets.
    Request::Yolo { on } => on.is_none(),
    Request::Digest { update, .. } => !update.unwrap_or(false),
    Request::DigestStatus { sweep } => !sweep.unwrap_or(false),
    Request::LooseEnds { check, dismiss } => !check && dismiss.is_none(),
    Request::BrowserProfiles { disable } => disable.is_none(),
    // What a shared file would hold, never the file.
    Request::Share { preview, .. } => *preview,
    // Issues: read, reported, and what a thread does about its own (the
    // node weighs it by the thread: `selfimprove::request`); never the
    // settings, starting a fixer, reverting, the schedule.
    Request::Issue { input, .. } => {
      let v: serde_json::Value = serde_json::from_str(input).unwrap_or_default();
      match v["action"].as_str().unwrap_or("list") {
        "list" | "show" | "report" | "propose" | "set" | "land" | "push" | "ci" | "fetch" => true,
        "settings" => crate::selfimprove::SETTINGS
          .iter()
          .all(|k| v.get(*k).is_none_or(serde_json::Value::is_null)),
        _ => false,
      }
    }

    // Reading forms of requests that also change.
    Request::Mode { mode, .. } => mode.is_none(),
    Request::Instructions { set, .. } => set.is_none(),
    Request::Toolset { tools, skills, .. } => tools.is_empty() && skills.is_empty(),
    Request::LooseEndsAuto { mode, rules } => mode.is_none() && rules.is_none(),
    Request::Schedule { input, .. } => matches!(action(input).as_str(), "list" | "show" | "next"),
    Request::Events { input, .. } => matches!(action(input).as_str(), "" | "ls" | "list"),
    Request::ModelSettings { input } => matches!(action(input).as_str(), "" | "ls" | "list" | "stats"),
    Request::Decide { input } => matches!(action(input).as_str(), "" | "profiles" | "log"),
    Request::AppStorage { remove } => remove.is_none(),
    // Names and scopes, never a value; setting and removing are the user's.
    Request::Secret { op, .. } => matches!(op, SecretOp::List),
    Request::Gmail { op } => matches!(op, GmailOp::List),
    Request::Ssh { op } => matches!(
      op,
      SshOp::Hosts | SshOp::HostKeys | SshOp::Key | SshOp::Authorizations
    ),

    // The user's alone: the approval mode and answers, the thread's own
    // mode and tools, what is trusted, the node's lifecycle, its shells
    // and screen, deleting and rewinding, grants to apps, transfers.
    Request::Answer { .. }
    | Request::Approval { .. }
    | Request::Press { .. }
    | Request::ReadOnly { .. }
    | Request::SetExpiry { .. }
    | Request::SetAvailability { .. }
    | Request::Split { .. }
    | Request::Rebind { .. }
    | Request::DeleteThreads { .. }
    | Request::Rewind { .. }
    | Request::RunOn { .. }
    | Request::Stop
    | Request::Restart { .. }
    | Request::Invite { .. }
    | Request::FleetInvite { .. }
    | Request::RegisterDevice { .. }
    | Request::RegisterVoip { .. }
    | Request::RingOutcome { .. }
    | Request::ApnsTest
    | Request::FolderSync { .. }
    | Request::Transfer { .. }
    | Request::ProjectFetch { .. }
    | Request::ProjectCloneQuestion { .. }
    | Request::ProjectClone { .. }
    | Request::ProjectSwitch { .. }
    | Request::ProjectDiscard { .. }
    | Request::ProjectCommit { .. }
    | Request::GuestRemove
    | Request::GuestReset { .. }
    | Request::GuestSet { .. }
    | Request::GuestInstall
    | Request::Guest { .. }
    | Request::ShellAttach { .. }
    | Request::ShellInput(_)
    | Request::StopJob { .. }
    | Request::AppLive { .. }
    | Request::AppThreads { .. }
    | Request::AppContainer { .. }
    | Request::AppServices { .. }
    | Request::BrowserLink { .. }
    | Request::BrowserMsg(_)
    | Request::Import { .. }
    | Request::ScreenAttach { .. }
    | Request::ScreenInput(_)
    | Request::ScreenHandBack { .. }
    | Request::ScreenSelect { .. }
    | Request::ScreenTune { .. }
    | Request::ScreenDetach
    | Request::WebLoginInspect { .. }
    | Request::WebLoginApprove { .. }
    | Request::WebSessions { .. }
    | Request::WebSessionRevoke { .. }
    | Request::WebRelayConnect { .. }
    // The address that lets a browser in, and the node opening one: the
    // user's own terminal's.
    | Request::Client
    | Request::Dashboard
    | Request::AppOpen { .. }
    | Request::OpenInBrowser { .. }
    // What forgets, and a thread's memory switched.
    | Request::MemoryForget { .. }
    | Request::MemoryPenalize { .. }
    | Request::Remember { .. }
    // Rooms are the user's to make and change.
    | Request::RoomCreate { .. }
    | Request::RoomUpdate { .. } => false,
  }
}

/// A request's name, for a refusal.
fn name(r: &Request) -> String {
  let what = format!("{r:?}");
  what
    .split([' ', '{', '('])
    .next()
    .unwrap_or("this")
    .to_owned()
}

/// Why the node does not serve `r` to this connection, if it does not.
pub(crate) fn refuses(s: &Shared, who: &Who, r: &Request) -> Option<String> {
  if who.standing == Standing::User {
    return None;
  }
  // No secret's value, to any thread's command.
  let value = match r {
    Request::Secret {
      op: SecretOp::Get { .. },
      ..
    } => Some("a secret's value"),
    Request::Gmail {
      op: GmailOp::GetClient,
    } => Some("the Gmail client's secret"),
    _ => None,
  };
  if let Some(what) = value {
    return Some(format!(
      "the node tells {what} to the user alone (the app, or a terminal of theirs), never to \
       a thread's commands: secrets are given to shells by `[env]`, and never shown"
    ));
  }
  // No file kept from threads as an attachment (the node would read it
  // into the conversation; read through `Kept` again as it is opened).
  let attachments: &[String] = match r {
    Request::Chat { attachments, .. } | Request::Interject { attachments, .. } => attachments,
    _ => &[],
  };
  if !attachments.is_empty() {
    let kept = crate::kept::Kept::secrets(&s.data);
    for a in attachments {
      let path = a.split_once('#').map_or(a.as_str(), |(p, _)| p);
      if path.parse::<stitch_records::BlobHash>().is_ok() {
        continue;
      }
      let path = Path::new(path);
      // A relative path is the node's to resolve, against its own
      // directory: judged there.
      let path = std::path::absolute(path).unwrap_or_else(|_| path.to_owned());
      if let Some(why) = kept.refuses(&path) {
        return Some(format!("not attached for a thread's command: {why}"));
      }
    }
  }
  if who.standing != Standing::Confined {
    return None;
  }
  if !confined_allows(r) {
    return Some(format!(
      "the node does not serve {} to a process that runs in a sandbox: it is the user's (the \
       app, or a terminal of theirs). A thread's command that needs it runs outside the \
       sandbox (`outside: true`), which asks the user",
      name(r)
    ));
  }
  tied(s, who.thread.as_ref(), r).map(|why| {
    format!(
      "the node does not serve this {} to a process that runs in a sandbox: {why}. Outside \
       the sandbox (`outside: true`, which asks the user) it is served",
      name(r)
    )
  })
}

/// Why a confined process, of thread `me`'s shell (none: of no thread's),
/// may not start or instruct what `r` asks: beyond its own thread's reach.
fn tied(s: &Shared, me: Option<&RecordId>, r: &Request) -> Option<String> {
  let starts = matches!(
    r,
    Request::Chat { .. } | Request::Detach { .. } | Request::Resume { .. }
  );
  let target: Option<&str> = match r {
    Request::Chat { thread, .. } => thread.as_deref(),
    Request::Resume { thread, .. }
    | Request::Send { thread, .. }
    | Request::Fork { thread, .. }
    | Request::Cancel { thread }
    | Request::Rename { thread, .. }
    | Request::Pin { thread, .. } => Some(thread.as_str()),
    Request::Detach { .. } => None,
    _ => return None,
  };
  let Some(me) = me else {
    return Some(
      "it is no thread's command (it left its shell), so it starts and messages no thread".into(),
    );
  };
  // A thread named: one of its own tree, by its ID.
  if let Some(t) = target {
    let Ok(t) = t.parse::<RecordId>() else {
      return Some(format!(
        "`{t}` is no thread's ID (from a sandbox a thread is named by its ID, and is one of \
         this thread's own tree)"
      ));
    };
    if !own_tree(s, me, &t) {
      return Some(format!(
        "{t} is not of this thread's own tree ({me}, the threads above it and those it spawned)"
      ));
    }
  }
  if !starts {
    return None;
  }
  // Nothing of its own choosing in what the turn runs with.
  let (tools, skills, env): (&[String], &[String], &[(String, String)]) = match r {
    Request::Chat {
      tools, skills, env, ..
    } => (tools, skills, env),
    Request::Detach { tools, skills, .. } => (tools, skills, &[]),
    _ => (&[], &[], &[]),
  };
  if !tools.is_empty() || !skills.is_empty() {
    return Some("it changes the tools or skills of the turn it starts".into());
  }
  if !env.is_empty() {
    return Some(
      "it gives the turn's shells an environment of its own (`PATH`, `BASH_ENV`, …)".into(),
    );
  }
  // A new thread: where its own thread is, and no more than it.
  let (repo, cwd, global, node, place) = match r {
    Request::Chat {
      thread: None,
      repo,
      cwd,
      global,
      node,
      place,
      ..
    } => (repo, cwd, *global, node, place.as_deref()),
    Request::Detach {
      repo,
      cwd,
      global,
      node,
      parent,
      read_only,
      budget_usd,
      budget_tokens,
      budget_minutes,
      max_steps,
      ..
    } => {
      if parent.as_deref() != Some(me.as_str()) {
        return Some(format!(
          "what it spawns is its own thread's child (`--parent {me}`, as `STITCH_THREAD` says)"
        ));
      }
      if s.read_only(me) && !read_only {
        return Some("a read-only thread spawns read-only threads".into());
      }
      // Its parent's budget holds (`weave`); none of its own is raised
      // above it here.
      let _ = (budget_usd, budget_tokens, budget_minutes, max_steps);
      (repo, cwd, *global, node, None)
    }
    _ => return None,
  };
  if matches!(r, Request::Chat { .. }) && s.read_only(me) {
    return Some(
      "a read-only thread starts no chat of its own (it spawns read-only threads)".into(),
    );
  }
  if node.is_some() {
    return Some("it starts a thread on another node".into());
  }
  let mine = s.thread_place(me).ok().map(|(_, p)| p.key());
  let asked = if global {
    Some("global".to_owned())
  } else if let Some(p) = place {
    Some(p.to_owned())
  } else if let Some(r) = repo {
    Some(format!("project:{r}"))
  } else {
    Some(s.place_of_dir(cwd.as_deref()).0.key())
  };
  if mine.is_none() || mine != asked {
    return Some(format!(
      "it starts a thread in another place ({}) than its own thread's ({})",
      asked.as_deref().unwrap_or("?"),
      mine.as_deref().unwrap_or("unknown")
    ));
  }
  None
}

/// Whether `other` is `me`, a thread above it, or one below it.
fn own_tree(s: &Shared, me: &RecordId, other: &RecordId) -> bool {
  if me == other {
    return true;
  }
  let index = s.state().index.lock().expect("index lock");
  let above = |from: &RecordId, to: &RecordId| {
    let mut cur = from.clone();
    for _ in 0..64 {
      match crate::meta::parent(&index, &cur) {
        Some(p) if &p == to => return true,
        Some(p) => cur = p,
        None => return false,
      }
    }
    false
  };
  above(me, other) || above(other, me)
}

/// A reply as a connection that is not the user's gets it: no address
/// carries the apps' token (`?k=`), with which a local process is the
/// user's browser.
pub(crate) fn untokened(reply: Reply, token: &str) -> Reply {
  if token.is_empty() {
    return reply;
  }
  let Ok(text) = serde_json::to_string(&reply) else {
    return reply;
  };
  if !text.contains(token) {
    return reply;
  }
  let text = text
    .replace(&format!("?k={token}&"), "?")
    .replace(&format!("?k={token}"), "")
    .replace(&format!("&k={token}"), "")
    .replace(token, "");
  serde_json::from_str(&text).unwrap_or(Reply::Error(
    "the reply carried the apps' token, which a thread's command is not told".into(),
  ))
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::json;
  use stitch_records::{Author, Draft, Ref, kinds};

  fn req(v: serde_json::Value) -> Request {
    serde_json::from_value(v).unwrap()
  }

  fn chat(thread: Option<&str>) -> serde_json::Value {
    json!({"Chat": {
      "thread": thread, "text": "hi", "attachments": [], "model": null,
      "repo": null, "cwd": null,
    }})
  }

  fn detach(parent: Option<&str>) -> serde_json::Value {
    json!({"Detach": {
      "goal": "g", "model": null, "repo": null, "cwd": null, "parent": parent,
      "budget_usd": null, "budget_tokens": null, "budget_minutes": null,
    }})
  }

  /// A confined process (a sandboxed shell's command, or a program of its
  /// own on the socket) is served what `stitch` does unasked there, and
  /// nothing the rules ask the user for, in its reading forms only.
  #[test]
  fn a_confined_process_is_served_what_a_sandboxed_shell_does_unasked() {
    let issue =
      |v: serde_json::Value| req(json!({"Issue": {"input": v.to_string(), "thread": null}}));
    let refused = [
      req(json!({"Yolo": {"on": true}})),
      req(json!({"Mode": {"mode": "yolo", "cwd": null}})),
      req(json!({"Answer": {"question": "q", "allow": true, "reason": null, "always": false}})),
      req(json!({"ReadOnly": {"thread": "t", "on": false}})),
      req(
        json!({"Secret": {"op": {"Set": {"name": "x", "scope": "", "value": "v", "device_only": null, "file": false}}, "cwd": null}}),
      ),
      req(json!({"Invite": {"ttl_secs": 60}})),
      req(json!({"Restart": {"now": true, "successor": true}})),
      req(json!("Stop")),
      req(json!({"ShellInput": [1, 2]})),
      req(json!({"Schedule": {"input": "{\"action\":\"create\"}", "cwd": null}})),
      req(json!({"Events": {"input": "{\"action\":\"subscribe\"}", "cwd": null}})),
      req(json!({"StopJob": {"id": "j"}})),
      // The address that lets a browser in, and the node opening one.
      req(json!("Client")),
      req(json!("Dashboard")),
      req(json!({"AppOpen": {"what": "x"}})),
      req(json!({"OpenInBrowser": {"url": "http://localhost:1/"}})),
      // Self-improvement's settings, a fixer started, a fix reverted.
      issue(json!({"action": "settings", "on": true})),
      issue(json!({"action": "settings", "delivery": "maintainer"})),
      issue(json!({"action": "fix", "issue": "i"})),
      issue(json!({"action": "revert", "issue": "i"})),
      issue(json!({"action": "schedule"})),
      issue(json!({"action": "anything-new"})),
      // Forms that change, spend or forget.
      req(json!({"BrowserProfiles": {"disable": "p"}})),
      req(json!({"Digest": {"thread": "t", "update": true}})),
      req(json!({"DigestStatus": {"sweep": true}})),
      req(json!({"LooseEnds": {"check": true, "dismiss": null}})),
      req(json!({"LooseEnds": {"check": false, "dismiss": "t"}})),
      req(json!({"Decide": {"input": "{\"action\":\"set\"}"}})),
      req(json!({"Decide": {"input": "{\"action\":\"try\"}"}})),
      req(json!({"MemoryForget": {"targets": ["t"]}})),
      req(json!({"MemoryPenalize": {"targets": ["t"]}})),
      req(json!({"Remember": {"thread": "t", "on": false, "cwd": null}})),
      req(
        json!({"Share": {"thread": "t", "effort": false, "level": "all", "preview": false, "confirm": null}}),
      ),
    ];
    for r in &refused {
      assert!(!confined_allows(r), "{r:?}");
    }
    let served = [
      req(json!("Status")),
      req(json!("Jobs")),
      req(json!({"Trust": {"what": "id"}})),
      req(json!({"McpCheck": {"cwd": null}})),
      req(json!({"Mode": {"mode": null, "cwd": null}})),
      // `stitch yolo`, alone: the mode, read.
      req(json!({"Yolo": {"on": null}})),
      req(json!({"Secret": {"op": "List", "cwd": null}})),
      req(json!({"Notify": {"title": null, "body": "b", "thread": null}})),
      req(json!({"Schedule": {"input": "{\"action\":\"list\"}", "cwd": null}})),
      issue(json!({})),
      issue(json!({"action": "show", "issue": "i"})),
      issue(json!({"action": "report", "title": "t", "what_happened": "w"})),
      issue(json!({"action": "set", "issue": "i", "note": "n"})),
      issue(json!({"action": "land", "issue": "i", "commit": "c"})),
      issue(json!({"action": "settings"})),
      req(json!({"BrowserProfiles": {"disable": null}})),
      req(json!({"Digest": {"thread": "t", "update": null}})),
      req(json!({"Decide": {"input": "{}"}})),
      req(
        json!({"Share": {"thread": "t", "effort": false, "level": "all", "preview": true, "confirm": null}}),
      ),
      req(json!({"Event": {"topic": "a/b", "payload": "{}", "ask": null, "wait": false}})),
    ];
    for r in &served {
      assert!(confined_allows(r), "{r:?}");
    }
  }

  /// A node with a thread, its child, and a thread of another tree.
  async fn node() -> (
    tempfile::TempDir,
    crate::node::NodeHandle,
    Arc<Shared>,
    RecordId,
    RecordId,
    RecordId,
  ) {
    let dir = tempfile::tempdir().unwrap();
    let (data, home) = (dir.path().join("data"), dir.path().join("home"));
    crate::config::Config {
      node: Some("laptop".into()),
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
    std::fs::write(data.join("node.key"), [7u8; 32]).unwrap();
    let root =
      stitch_store::RecordRoot::init(&home, "home".parse().unwrap(), stitch_store::Role::Home)
        .unwrap();
    stitch_store::Index::open(&data.join("index.sqlite"))
      .unwrap()
      .refresh(&root)
      .unwrap();
    let node = crate::start(&data).await.unwrap();
    let s = node.shared().clone();
    let me = s.state().node.clone();
    let publish = |d: Draft| {
      let id = root.publish(&me, d).unwrap().id;
      s.state().index.lock().unwrap().refresh(&root).unwrap();
      id
    };
    let thread = publish(Draft::new(kinds::THREAD, Author::user(me.clone())).unwrap());
    let child = publish(
      Draft::new(kinds::THREAD, Author::node(me.clone()))
        .unwrap()
        .reference("spawned-by", Ref::to(thread.clone()))
        .unwrap(),
    );
    let other = publish(Draft::new(kinds::THREAD, Author::user(me.clone())).unwrap());
    (dir, node, s, thread, child, other)
  }

  /// A confined process starts and messages within its own thread's
  /// reach: nothing when it is no thread's; no tools, skills or
  /// environment of its choosing; no other place or node; only its own
  /// thread's tree. The user, and a thread's unconfined command, as
  /// before.
  #[tokio::test]
  async fn a_confined_process_stays_within_its_own_threads_reach() {
    let (_dir, node, s, thread, child, other) = node().await;
    let of = |t: &RecordId| Who {
      standing: Standing::Confined,
      thread: Some(t.clone()),
    };
    let nobody = Who {
      standing: Standing::Confined,
      thread: None,
    };
    let with = |base: serde_json::Value, key: &str, v: serde_json::Value| {
      let mut b = base;
      let (name, fields) = b.as_object_mut().unwrap().iter_mut().next().unwrap();
      let _ = name;
      fields[key] = v;
      req(b)
    };
    let (t, c, o) = (thread.as_str(), child.as_str(), other.as_str());
    let send = |to: &str| req(json!({"Send": {"thread": to, "text": "x"}}));
    // Tied to no thread (it left its shell): nothing started, no one told.
    for r in [req(chat(None)), req(detach(None)), send(t)] {
      let why = refuses(&s, &nobody, &r);
      assert!(
        why.is_some_and(|w| w.contains("no thread's command")),
        "{r:?}"
      );
    }
    // Reading stays.
    assert_eq!(refuses(&s, &nobody, &req(json!("Status"))), None);
    // Its own thread's shell: a chat where its thread is, a child of its
    // own, messages within its tree.
    for r in [
      req(chat(None)),
      req(chat(Some(c))),
      req(detach(Some(t))),
      send(c),
      send(t),
      req(json!({"Cancel": {"thread": c}})),
    ] {
      assert_eq!(refuses(&s, &of(&thread), &r), None, "{r:?}");
    }
    // The child messages the thread above it.
    assert_eq!(refuses(&s, &of(&child), &send(t)), None);
    for (r, why) in [
      (send(o), "not of this thread's own tree"),
      (req(chat(Some(o))), "not of this thread's own tree"),
      (req(chat(Some("last"))), "no thread's ID"),
      (
        req(json!({"Cancel": {"thread": o}})),
        "not of this thread's own tree",
      ),
      (
        req(
          json!({"Fork": {"thread": o, "upto": null, "last": null, "no_attachments": false, "no_tools": false, "summarize": false}}),
        ),
        "not of this thread's own tree",
      ),
      (
        with(chat(None), "tools", json!(["+shell"])),
        "tools or skills",
      ),
      (with(chat(None), "skills", json!(["+x"])), "tools or skills"),
      (
        with(chat(None), "env", json!([["BASH_ENV", "/tmp/x"]])),
        "environment",
      ),
      (with(chat(None), "node", json!("gamer")), "another node"),
      (with(chat(None), "repo", json!("abc")), "another place"),
      (
        with(detach(Some(t)), "tools", json!(["+shell"])),
        "tools or skills",
      ),
      (
        with(detach(Some(t)), "node", json!("gamer")),
        "another node",
      ),
      (req(detach(None)), "its own thread's child"),
      (req(detach(Some(o))), "its own thread's child"),
    ] {
      let said = refuses(&s, &of(&thread), &r);
      assert!(
        said.as_deref().is_some_and(|w| w.contains(why)),
        "{r:?}: {said:?}"
      );
    }
    // The user, and a thread's command the user let run outside.
    for standing in [Standing::User, Standing::Thread] {
      let who = Who {
        standing,
        thread: Some(thread.clone()),
      };
      for r in [
        send(o),
        with(chat(None), "env", json!([["PATH", "/x"]])),
        req(detach(None)),
      ] {
        assert_eq!(refuses(&s, &who, &r), None, "{standing:?} {r:?}");
      }
    }
    node.stop().await.unwrap();
  }

  /// No secret's value to a thread's command, confined or not; no file
  /// kept from threads as an attachment; and who a handler weighs is the
  /// user only for a connection of the user's standing.
  #[tokio::test]
  async fn a_threads_command_gets_no_secret_and_attaches_none() {
    let (_dir, node, s, thread, _, _) = node().await;
    std::os::unix::fs::symlink(s.data.join("node.key"), s.data.join("link.png")).unwrap();
    std::fs::write(s.data.join("notes.txt"), "plain").unwrap();
    let p = |name: &str| s.data.join(name).display().to_string();
    let attach = |paths: &[String]| {
      let mut c = chat(None);
      c["Chat"]["attachments"] = json!(paths);
      req(c)
    };
    for standing in [Standing::Thread, Standing::Confined] {
      let who = Who {
        standing,
        thread: Some(thread.clone()),
      };
      for r in [
        req(json!({"Secret": {"op": {"Get": {"name": "openai", "scope": ""}}, "cwd": null}})),
        req(json!({"Gmail": {"op": "GetClient"}})),
      ] {
        let why = refuses(&s, &who, &r);
        assert!(
          why.is_some_and(|w| w.contains("to the user alone")),
          "{r:?}"
        );
      }
      for kept in [
        "node.key",
        "link.png",
        "identity/bundle.key",
        "credentials.toml",
      ] {
        let why = refuses(&s, &who, &attach(&[p("notes.txt"), p(kept)]));
        assert!(why.is_some_and(|w| w.contains("not attached")), "{kept}");
      }
      assert_eq!(refuses(&s, &who, &attach(&[p("notes.txt")])), None);
      let blob = format!("blake3:{}", "0".repeat(64));
      assert_eq!(refuses(&s, &who, &attach(&[blob])), None);
      assert_eq!(who.caller(), Caller::Thread(thread.clone()));
    }
    let user = Who {
      standing: Standing::User,
      thread: None,
    };
    assert_eq!(refuses(&s, &user, &attach(&[p("node.key")])), None);
    assert_eq!(user.caller(), Caller::User);
    // A confined process of no thread is neither, however its ancestry
    // reads (`setsid`, a double fork).
    let nobody = Who {
      standing: Standing::Confined,
      thread: None,
    };
    assert_eq!(nobody.caller(), Caller::Node);
    node.stop().await.unwrap();
  }

  /// No reply to a thread's command carries the apps' token.
  #[test]
  fn replies_to_a_threads_command_carry_no_token() {
    let token = "0123456789abcdef0123456789abcdef01234567";
    let reply = Reply::App {
      name: "Client".into(),
      url: Some(format!("http://c.localhost:7177/?k={token}")),
    };
    let Reply::App { url, .. } = untokened(reply, token) else {
      panic!("an App");
    };
    assert_eq!(url.as_deref(), Some("http://c.localhost:7177/"));
    let lines = Reply::Lines(vec![
      format!("http://a.localhost:7177/x?y=1&k={token}"),
      format!("http://a.localhost:7177/x?k={token}&y=1"),
      "plain".into(),
    ]);
    let Reply::Lines(l) = untokened(lines, token) else {
      panic!("lines");
    };
    assert_eq!(
      l,
      [
        "http://a.localhost:7177/x?y=1",
        "http://a.localhost:7177/x?y=1",
        "plain"
      ]
    );
  }
}
