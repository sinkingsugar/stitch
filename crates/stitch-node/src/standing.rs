//! What of the node's own secrets the node hands to whom on its socket
//! (design §2.3, masking). A thread's sandboxed shell reaches the socket,
//! as its `stitch` commands must; so masking the files would be for
//! nothing if the node read them out to whoever asks. Who connects is
//! told from the connecting process itself (`peer`), once per connection
//! (`Who`), and three things follow, no more:
//!
//! - **No secret's value** (`Secret` Get, the Gmail client's secret),
//!   **no file kept from threads as an attachment** (the node would read
//!   it into the conversation), and **no address carrying the apps'
//!   token** in any reply, to a connection that is not the user's own: a
//!   process in a sandbox (`Standing::Confined`), and, best effort, a
//!   thread's command that runs outside one (`Standing::Thread`).
//! - **The web client's, the dashboard's and an app's address are not a
//!   confined process's to ask for** (`Client`, `Dashboard`, `AppOpen`),
//!   nor does the node open a browser for any but the user
//!   (`OpenInBrowser`).
//! - **Handlers that weigh who asks take the connection's `Who`**
//!   (`Who::caller`): the user only from no sandbox. A sandboxed process
//!   that left its shell (`setsid`, a double fork) reads as the user by
//!   its ancestry, and was taken for the user by self-improvement's
//!   settings, the mode and the decision profiles.
//!
//! **This is not the socket's boundary.** Everything else a sandboxed
//! process asks is served as before (chats, sends, spawns, answers, the
//! records it reads): what a confined caller may do on the socket at
//! large is its own design (branch `socket-standing`). Thread against
//! user is told from ancestry, which an unconfined process arranges: best
//! effort. And on Linux an ordinary thread's sandbox reads `apps.token`
//! (not masked there) and reaches the loopback port, where the token
//! makes it the user's web client: there these rules bind fixers only.
//! On Linux a process with `no_new_privs` counts as confined
//! (`peer::confined`): a terminal of the user's inside Flatpak or a
//! hardened unit is refused these few things, and told so.

use std::path::Path;
use std::sync::Arc;

use stitch_records::RecordId;

use crate::api::{GmailOp, Reply, Request, SecretOp};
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

/// A request's name, for a refusal.
fn name(r: &Request) -> String {
  let what = format!("{r:?}");
  what
    .split([' ', '{', '('])
    .next()
    .unwrap_or("this")
    .to_owned()
}

/// Why the node does not serve `r` to this connection, if it does not:
/// only what would hand it one of the node's own secrets.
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
  // The address that lets a browser in, and the node opening one: not a
  // sandboxed process's (the reply would carry no token anyway; refused,
  // it says why).
  if who.standing == Standing::Confined
    && matches!(
      r,
      Request::Client
        | Request::Dashboard
        | Request::AppOpen { .. }
        | Request::OpenInBrowser { .. }
    )
  {
    return Some(format!(
      "the node does not serve {} to a process that runs in a sandbox: the address that lets \
       a browser in is the user's (run it in a terminal of theirs)",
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
pub(crate) mod tests {
  use super::*;
  use serde_json::json;
  use stitch_records::{Author, Draft, kinds};

  fn req(v: serde_json::Value) -> Request {
    serde_json::from_value(v).unwrap()
  }

  fn chat() -> serde_json::Value {
    json!({"Chat": {
      "thread": null, "text": "hi", "attachments": [], "model": null,
      "repo": null, "cwd": null,
    }})
  }

  /// A node with a thread.
  pub(crate) async fn node() -> (
    tempfile::TempDir,
    crate::node::NodeHandle,
    Arc<Shared>,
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
    let thread = root
      .publish(
        &me,
        Draft::new(kinds::THREAD, Author::user(me.clone())).unwrap(),
      )
      .unwrap()
      .id;
    s.state().index.lock().unwrap().refresh(&root).unwrap();
    (dir, node, s, thread)
  }

  #[tokio::test]
  async fn storage_caller_is_bound_to_its_own_thread_and_cannot_wake_it() {
    let (_dir, node, s, thread) = node().await;
    let who = Who {
      standing: Standing::Confined,
      thread: Some(thread.clone()),
    };
    let register = json!({"action":"register","id":"demo","owner":thread,"bytes":8}).to_string();
    let caller = who.caller();
    crate::storage::run(&s, &caller, &register).await.unwrap();
    let lease = json!({"action":"lease","id":"demo"}).to_string();
    assert!(
      crate::storage::run(&s, &Caller::Node, &lease)
        .await
        .is_err()
    );
    crate::storage::run(&s, &caller, &lease).await.unwrap();
    let ask = json!({"action":"ask","id":"demo","pressure_bytes":1}).to_string();
    assert!(
      crate::storage::run(&s, &caller, &ask)
        .await
        .unwrap_err()
        .to_string()
        .contains("only the user")
    );
    node.stop().await.unwrap();
  }

  /// The node hands none of its secrets to a connection that is not the
  /// user's: no secret's value, no kept file as an attachment; a process
  /// in a sandbox is not told the address that lets a browser in. And
  /// nothing else is refused: what a thread's commands do with `stitch`
  /// is served as before.
  #[tokio::test]
  async fn only_the_nodes_secrets_are_refused_to_a_threads_command() {
    let (_dir, node, s, thread) = node().await;
    std::os::unix::fs::symlink(s.data.join("node.key"), s.data.join("link.png")).unwrap();
    std::fs::write(s.data.join("notes.txt"), "plain").unwrap();
    let p = |name: &str| s.data.join(name).display().to_string();
    let attach = |paths: &[String]| {
      let mut c = chat();
      c["Chat"]["attachments"] = json!(paths);
      req(c)
    };
    let with = |key: &str, v: serde_json::Value| {
      let mut c = chat();
      c["Chat"][key] = v;
      req(c)
    };
    // Honest use from a sandboxed shell, tied to a thread or not: served.
    let served = [
      req(chat()),
      with("thread", json!("last")),
      with("tools", json!(["+shell"])),
      with("node", json!("gamer")),
      with("env", json!([["PATH", "/bin"]])),
      req(
        json!({"Detach": {"goal": "g", "model": null, "repo": null, "cwd": null,
        "parent": null, "budget_usd": null, "budget_tokens": null, "budget_minutes": null}}),
      ),
      req(json!({"Send": {"thread": "2026-01-01T000000Z-other-abcd", "text": "x"}})),
      req(json!({"Cancel": {"thread": "t"}})),
      req(json!({"Yolo": {"on": null}})),
      req(json!({"Yolo": {"on": true}})),
      req(json!({"Answer": {"question": "q", "allow": true, "reason": null, "always": false}})),
      req(json!({"Issue": {"input": "{\"action\":\"fix\",\"issue\":\"i\"}", "thread": null}})),
      req(json!({"MemoryForget": {"targets": ["t"]}})),
      req(json!({"Digest": {"thread": "t", "update": true}})),
      req(json!({"Secret": {"op": "List", "cwd": null}})),
      req(json!({"Trust": {"what": "id"}})),
      req(json!({"McpCheck": {"cwd": null}})),
      req(json!("Status")),
      attach(&[p("notes.txt")]),
      attach(&[format!("blake3:{}", "0".repeat(64))]),
    ];
    for standing in [Standing::Thread, Standing::Confined] {
      for thread in [Some(thread.clone()), None] {
        let who = Who { standing, thread };
        for r in &served {
          assert_eq!(refuses(&s, &who, r), None, "{standing:?} {r:?}");
        }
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
        // The address that lets a browser in: not a sandboxed process's.
        for r in [
          req(json!("Client")),
          req(json!("Dashboard")),
          req(json!({"AppOpen": {"what": "x"}})),
          req(json!({"OpenInBrowser": {"url": "http://localhost:1/"}})),
        ] {
          assert_eq!(
            refuses(&s, &who, &r).is_some(),
            standing == Standing::Confined,
            "{standing:?} {r:?}"
          );
        }
      }
    }
    // The user: everything.
    let user = Who {
      standing: Standing::User,
      thread: None,
    };
    for r in [
      attach(&[p("node.key")]),
      req(json!("Client")),
      req(json!({"Secret": {"op": {"Get": {"name": "openai", "scope": ""}}, "cwd": null}})),
    ] {
      assert_eq!(refuses(&s, &user, &r), None, "{r:?}");
    }
    // Who a handler weighs: the user only for the user's standing; a
    // confined process of no thread is neither, however its ancestry
    // reads (`setsid`, a double fork).
    assert_eq!(user.caller(), Caller::User);
    let tied = Who {
      standing: Standing::Confined,
      thread: Some(thread.clone()),
    };
    assert_eq!(tied.caller(), Caller::Thread(thread));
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
