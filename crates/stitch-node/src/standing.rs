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
//! Every request is named in `confined_allows`, so a new one needs a
//! decision here.

use std::path::Path;
use std::sync::Arc;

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

/// The peer's standing, from its process.
pub(crate) async fn of(s: &Arc<Shared>, peer: Peer) -> Standing {
  let pid = match peer {
    Peer::App | Peer::Web | Peer::RemoteWeb => return Standing::User,
    // Not to be told: the least.
    Peer::Process(None) => return Standing::Confined,
    Peer::Process(Some(p)) => p as i32,
  };
  // The node's own process (an app linking it, a test) is no thread's.
  if pid == std::process::id() as i32 {
    return Standing::User;
  }
  if crate::peer::confined(pid) {
    return Standing::Confined;
  }
  match crate::peer::identify(s, peer).await {
    Caller::User => Standing::User,
    Caller::Thread(_) | Caller::Node => Standing::Thread,
  }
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
    | Request::Digest { .. }
    | Request::DigestStatus { .. }
    | Request::LooseEnds { .. }
    // The node's endpoint and peers (`stitch id`, `peer ls`), and its MCP
    // servers as they are (none started for a confined caller).
    | Request::Trust { .. }
    | Request::McpCheck { .. }
    // Memory: the thread's own to recall, note and forget.
    | Request::Memory { .. }
    | Request::MemoryAudit
    | Request::MemoryNotes
    | Request::MemoryRecall { .. }
    | Request::MemoryGists { .. }
    | Request::MemoryShow { .. }
    | Request::MemoryForget { .. }
    | Request::MemoryPenalize { .. }
    | Request::Remember { .. }
    // What agents do with `stitch` in their shell, unasked: chat, spawn,
    // send, steer the chat they run, fork, name, pin, cancel, notify, file
    // an issue, publish an event, ask the decision model, sync.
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
    | Request::Issue { .. }
    | Request::Event { .. }
    | Request::Sync { .. }
    | Request::SyncRepo { .. }
    | Request::FetchBlobs { .. }
    | Request::RoomCreate { .. }
    | Request::RoomUpdate { .. }
    // Read marks of the conversations it reads.
    | Request::Read { .. }
    | Request::ReadAll { .. }
    | Request::Opened { .. }
    | Request::Quote { .. }
    // Apps: listed, opened (the node opens the user's browser; no token is
    // handed out), pinned, exported, shared as a file; publishing has its
    // own question.
    | Request::Apps
    | Request::AppOpen { .. }
    | Request::AppPin { .. }
    | Request::AppUnpin { .. }
    | Request::AppExport { .. }
    | Request::AppPublish { .. }
    | Request::Dashboard
    | Request::Client
    | Request::Share { .. }
    // The user's own browser, as `stitch browser call` has it: its own
    // rules ask (and cannot, from here).
    | Request::BrowserCall { .. }
    | Request::BrowserProfiles { .. } => true,

    // Reading forms of requests that also change.
    Request::Mode { mode, .. } => mode.is_none(),
    Request::Instructions { set, .. } => set.is_none(),
    Request::Toolset { tools, skills, .. } => tools.is_empty() && skills.is_empty(),
    Request::LooseEndsAuto { mode, rules } => mode.is_none() && rules.is_none(),
    Request::Schedule { input, .. } => matches!(action(input).as_str(), "list" | "show" | "next"),
    Request::Events { input, .. } => matches!(action(input).as_str(), "" | "ls" | "list"),
    Request::ModelSettings { input } => matches!(action(input).as_str(), "" | "ls" | "list" | "stats"),
    Request::Decide { input } => action(input) != "set",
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
    Request::Yolo { .. }
    | Request::Answer { .. }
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
    | Request::WebRelayConnect { .. } => false,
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

/// Why the node does not serve `r` to a connection of this standing, if
/// it does not. `data`: the node's data directory (its secrets are no
/// attachment for a thread's command).
pub(crate) fn refuses(standing: Standing, data: &Path, r: &Request) -> Option<String> {
  if standing == Standing::User {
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
  // into the conversation).
  let attachments: &[String] = match r {
    Request::Chat { attachments, .. } | Request::Interject { attachments, .. } => attachments,
    _ => &[],
  };
  if !attachments.is_empty() {
    let kept = crate::kept::Kept::secrets(data);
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
  if standing == Standing::Confined && !confined_allows(r) {
    return Some(format!(
      "the node does not serve {} to a process in a sandbox: it is the user's (the app, or a \
       terminal of theirs). A thread's command that needs it runs outside the sandbox \
       (`outside: true`), which asks the user",
      name(r)
    ));
  }
  None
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

  fn chat(attachments: &[&str]) -> Request {
    serde_json::from_value(serde_json::json!({"Chat": {
      "thread": null, "text": "hi", "attachments": attachments, "model": null,
      "repo": null, "cwd": null, "global": false, "env": [], "tools": [], "skills": [],
      "place": null, "memory": null, "end_user": null, "node": null,
    }}))
    .unwrap()
  }

  /// A confined process (a sandboxed shell's command, or a program of its
  /// own on the socket) is served what `stitch` does unasked there, and
  /// nothing the rules ask the user for; the user everything.
  #[test]
  fn a_confined_process_is_served_what_a_sandboxed_shell_does_unasked() {
    let data = Path::new("/data");
    let json = |v: serde_json::Value| -> Request { serde_json::from_value(v).unwrap() };
    let refused = [
      json(serde_json::json!({"Yolo": {"on": true}})),
      json(serde_json::json!({"Mode": {"mode": "yolo", "cwd": null}})),
      json(
        serde_json::json!({"Answer": {"question": "q", "allow": true, "reason": null, "always": false}}),
      ),
      json(serde_json::json!({"ReadOnly": {"thread": "t", "on": false}})),
      json(
        serde_json::json!({"Secret": {"op": {"Get": {"name": "openai", "scope": ""}}, "cwd": null}}),
      ),
      json(
        serde_json::json!({"Secret": {"op": {"Set": {"name": "x", "scope": "", "value": "v", "device_only": null, "file": false}}, "cwd": null}}),
      ),
      json(serde_json::json!({"Gmail": {"op": "GetClient"}})),
      json(serde_json::json!({"Invite": {"ttl_secs": 60}})),
      json(serde_json::json!({"Restart": {"now": true, "successor": true}})),
      json(serde_json::json!("Stop")),
      json(serde_json::json!({"ShellInput": [1, 2]})),
      json(serde_json::json!({"Schedule": {"input": "{\"action\":\"create\"}", "cwd": null}})),
      json(serde_json::json!({"Events": {"input": "{\"action\":\"subscribe\"}", "cwd": null}})),
      json(serde_json::json!({"StopJob": {"id": "j"}})),
    ];
    for r in &refused {
      let why = refuses(Standing::Confined, data, r);
      assert!(why.is_some(), "{r:?}");
      assert!(refuses(Standing::User, data, r).is_none(), "{r:?}");
    }
    let served = [
      json(serde_json::json!("Status")),
      json(serde_json::json!("Jobs")),
      json(serde_json::json!({"Trust": {"what": "id"}})),
      json(serde_json::json!({"McpCheck": {"cwd": null}})),
      json(serde_json::json!({"Mode": {"mode": null, "cwd": null}})),
      json(serde_json::json!({"Secret": {"op": "List", "cwd": null}})),
      json(serde_json::json!({"Notify": {"title": null, "body": "b", "thread": null}})),
      json(serde_json::json!({"Schedule": {"input": "{\"action\":\"list\"}", "cwd": null}})),
      json(serde_json::json!("Client")),
      json(serde_json::json!("Dashboard")),
    ];
    for r in &served {
      assert_eq!(refuses(Standing::Confined, data, r), None, "{r:?}");
    }
    // A thread's unconfined command (approved to run outside, or a node
    // in yolo): as the user, but no secret's value.
    for r in &refused {
      let value = matches!(
        r,
        Request::Secret {
          op: SecretOp::Get { .. },
          ..
        } | Request::Gmail {
          op: GmailOp::GetClient
        }
      );
      assert_eq!(refuses(Standing::Thread, data, r).is_some(), value, "{r:?}");
    }
  }

  /// A thread's command attaches no file kept from threads: the node
  /// would read it into the conversation.
  #[test]
  fn a_threads_command_attaches_none_of_the_nodes_secrets() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().canonicalize().unwrap().join("data");
    std::fs::create_dir_all(data.join("identity")).unwrap();
    std::fs::write(data.join("node.key"), "KEY").unwrap();
    std::fs::write(data.join("notes.txt"), "plain").unwrap();
    std::os::unix::fs::symlink(data.join("node.key"), data.join("link.png")).unwrap();
    let with = |paths: &[&str]| -> Request {
      let mut r = chat(&[]);
      let Request::Chat { attachments, .. } = &mut r else {
        panic!("a Chat");
      };
      *attachments = paths.iter().map(|p| (*p).to_owned()).collect();
      r
    };
    let p = |name: &str| data.join(name).display().to_string();
    for standing in [Standing::Thread, Standing::Confined] {
      for kept in [
        p("node.key"),
        p("link.png"),
        p("identity/bundle.key"),
        p("credentials.toml"),
      ] {
        let why = refuses(standing, &data, &with(&[&p("notes.txt"), &kept]));
        assert!(why.is_some_and(|w| w.contains("not attached")), "{kept}");
      }
      assert_eq!(refuses(standing, &data, &with(&[&p("notes.txt")])), None);
      // An image already in the blob store is no path.
      let blob = format!("blake3:{}", "0".repeat(64));
      assert_eq!(refuses(standing, &data, &with(&[&blob])), None);
    }
    assert_eq!(
      refuses(Standing::User, &data, &with(&[&p("node.key")])),
      None
    );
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
