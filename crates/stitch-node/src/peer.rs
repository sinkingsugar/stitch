//! Who is on the other end of the socket (docs/self-improve.md §4): the
//! user, or a thread's shell, told from the connecting process itself,
//! never from what it says (`STITCH_THREAD` is the caller's to set).
//!
//! The peer's process (SO_PEERCRED on Linux, LOCAL_PEERPID on macOS) is
//! walked up its parents: one that reaches a shell session this node
//! started is that session's thread; one that reaches the node itself (an
//! MCP server's) is the node's; only one with neither is the user. A
//! process in a shell's session (its session ID is the shell's) is that
//! thread's too, however it was reparented (a command left running in the
//! background once its shell is gone keeps its session).
//!
//! Ancestry alone misses a process a thread's command started in a session
//! of its own (`setsid`) and then orphaned (a double fork): it is taken
//! for the user. What only the user may do (answer a landing's question,
//! `the_user_alone`) also needs the peer outside any sandbox (`confined`):
//! a sandboxed shell's commands carry their sandbox however they detach,
//! and a fixer's shells are always sandboxed (where there is no sandbox,
//! each of its commands asks). An unsandboxed command of another thread
//! runs with the user's powers because the user let it run outside.

use std::sync::Arc;

use stitch_records::RecordId;

use crate::node::Shared;

/// Who asks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Caller {
  /// The user: their terminal, their app.
  User,
  /// A thread's shell (and what its commands start).
  Thread(RecordId),
  /// Something of the node's own that is no thread's shell (an MCP
  /// server's process, an orphan the node took in): never the user.
  Node,
}

impl Caller {
  pub(crate) fn thread(&self) -> Option<&RecordId> {
    match self {
      Caller::Thread(t) => Some(t),
      _ => None,
    }
  }

  pub(crate) fn is_user(&self) -> bool {
    matches!(self, Caller::User)
  }
}

/// A process's parent and session.
#[allow(unsafe_code)]
fn parent_and_session(pid: i32) -> Option<(i32, i32)> {
  // SAFETY: getsid has no preconditions; it fails for a process gone.
  let sid = unsafe { libc::getsid(pid) };
  #[cfg(target_os = "linux")]
  {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rest = &stat[stat.rfind(')')? + 2..];
    let ppid: i32 = rest.split_whitespace().nth(1)?.parse().ok()?;
    Some((ppid, sid))
  }
  #[cfg(target_os = "macos")]
  {
    // PROC_PIDT_SHORTBSDINFO (unlike PROC_PIDTBSDINFO) reads other users'
    // processes too: a macOS terminal shell sits under root-owned
    // `/usr/bin/login` (or `sshd`), so the ancestry walk must cross it.
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdshortinfo>::zeroed();
    let size = std::mem::size_of::<libc::proc_bsdshortinfo>() as i32;
    // SAFETY: the buffer is a proc_bsdshortinfo of the size given.
    let n = unsafe {
      libc::proc_pidinfo(
        pid,
        libc::PROC_PIDT_SHORTBSDINFO,
        0,
        info.as_mut_ptr().cast(),
        size,
      )
    };
    if n != size {
      return None;
    }
    // SAFETY: filled whole, as `n` says.
    let info = unsafe { info.assume_init() };
    Some((info.pbsi_ppid as i32, sid))
  }
  // No shells here (iOS, visionOS): no ancestry to read.
  #[cfg(not(any(target_os = "linux", target_os = "macos")))]
  {
    let _ = sid;
    None
  }
}

/// The shells this node runs, by process: their threads.
async fn shells(s: &Arc<Shared>) -> Vec<(i32, RecordId)> {
  let sessions = s.shells.sessions.lock().await;
  sessions
    .iter()
    .filter_map(|(key, sess)| {
      let pid = sess.shell_pid()?;
      let thread = key.split(':').next()?.parse().ok()?;
      Some((pid, thread))
    })
    .collect()
}

/// Resolve the sandbox's grant from its live PTY session, never shell input.
pub(crate) async fn cargo_grant(s: &Shared, peer: Peer) -> Option<String> {
  let Peer::Process(Some(pid)) = peer else {
    return None;
  };
  let (_, sid) = parent_and_session(pid as i32)?;
  let sessions = s.shells.sessions.lock().await;
  let grants = s.shells.cargo_grants.lock().expect("cargo grants");
  sessions.iter().find_map(|(key, sess)| {
    let (granted, id) = grants.get(key)?;
    (*granted == sid && sess.shell_pid() == Some(sid)).then(|| id.clone())
  })
}

/// The other end of a connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Peer {
  /// In this process: the app that links the node (the phone's). Like
  /// `Web`, a chat typed into another node's thread runs on its owner by
  /// default (`Peer::owner_default`).
  App,
  /// The web client's WebSocket (`apps/ws.rs`): the user, as `App`. The
  /// WebSocket is desktop-only, so a phone never makes one.
  #[cfg_attr(mobile, allow(dead_code))]
  Web,
  /// The web client's WebSocket from a remote browser (design §2.24,
  /// "Remote browser login"): the user for their conversations, but never
  /// for what is the user's alone (`the_user_alone`: landings, fixer and
  /// loose-ends rules, signing browsers in).
  #[cfg_attr(mobile, allow(dead_code))]
  RemoteWeb,
  /// A process on the socket, when its ID could be read.
  Process(Option<u32>),
}

impl Peer {
  /// Whether a chat this peer types into an unpinned thread another node
  /// owns runs on that owner (design §2.7, "Continue on another node"): the
  /// user's clients (the app, the web client) yes; the TUI and other socket
  /// processes run it where typed.
  pub(crate) fn owner_default(self) -> bool {
    matches!(self, Peer::App | Peer::Web | Peer::RemoteWeb)
  }
}

/// The peer, for the node's log: the client kind, or the process and its
/// command line where it can be read (the TUI, `stitch cancel`, a shell's).
pub(crate) fn describe(peer: Peer) -> String {
  match peer {
    Peer::App => "the app".into(),
    Peer::Web => "the web client".into(),
    Peer::RemoteWeb => "a remote web client".into(),
    Peer::Process(None) => "a process on the socket".into(),
    Peer::Process(Some(pid)) => {
      let cmd = std::fs::read(format!("/proc/{pid}/cmdline"))
        .map(|b| {
          b.split(|c| *c == 0)
            .filter(|a| !a.is_empty())
            .take(3)
            .map(|a| String::from_utf8_lossy(a).into_owned())
            .collect::<Vec<_>>()
            .join(" ")
        })
        .unwrap_or_default();
      if cmd.is_empty() {
        format!("process {pid}")
      } else {
        format!("process {pid} ({cmd})")
      }
    }
  }
}

/// Who the peer is. A socket peer whose process cannot be told is never
/// the user: it is taken for the node's own. What holds a caller to its
/// thread's limits asks `told`, since that one may be a thread's.
pub(crate) async fn identify(s: &Arc<Shared>, peer: Peer) -> Caller {
  told(s, peer).await.unwrap_or(Caller::Node)
}

/// Who the peer is, `None` when its process cannot be told (no ID, or gone
/// before it was looked at: a thread's command may write and exit).
pub(crate) async fn told(s: &Arc<Shared>, peer: Peer) -> Option<Caller> {
  let pid = match peer {
    Peer::App | Peer::Web | Peer::RemoteWeb => return Some(Caller::User),
    Peer::Process(None) => return None,
    Peer::Process(Some(p)) => p,
  };
  let shells = shells(s).await;
  classify(
    pid as i32,
    std::process::id() as i32,
    &shells,
    parent_and_session,
  )
}

/// Whether a process is confined by a sandbox, which it cannot leave: a
/// sandboxed shell's commands, however they detach (`setsid`, a double
/// fork). macOS: Seatbelt says so of any process (`sandbox_check`).
/// Linux: the shells' Landlock needs `no_new_privs`, which no process
/// clears. Either way a process whose state cannot be read counts as
/// confined.
#[allow(unsafe_code)]
pub(crate) fn confined(pid: i32) -> bool {
  #[cfg(target_os = "macos")]
  {
    unsafe extern "C" {
      fn sandbox_check(
        pid: libc::pid_t,
        operation: *const libc::c_char,
        kind: libc::c_int,
        ...
      ) -> libc::c_int;
    }
    // SAFETY: no operation and no filter (`SANDBOX_FILTER_NONE`): it only
    // asks whether `pid` runs sandboxed; 1 when it does, -1 for no process.
    let r = unsafe { sandbox_check(pid, std::ptr::null(), 0) };
    r != 0
  }
  #[cfg(target_os = "linux")]
  {
    match std::fs::read_to_string(format!("/proc/{pid}/status")) {
      Ok(status) => status
        .lines()
        .find_map(|l| l.strip_prefix("NoNewPrivs:"))
        .is_none_or(|v| v.trim() != "0"),
      Err(_) => true,
    }
  }
  #[cfg(not(any(target_os = "linux", target_os = "macos")))]
  {
    let _ = pid;
    false
  }
}

/// NoNewPrivileges is also ordinary systemd hardening. For publishing only,
/// recognize another user service started by the node's own user manager.
/// Neither a service-looking command line nor ancestry alone is enough:
/// the manager can adopt orphans, but detaching keeps the shell's cgroup.
pub(crate) fn sibling_service(pid: i32) -> bool {
  cfg!(target_os = "linux")
    && service_tree(pid, std::process::id() as i32, |p| {
      let (parent, _) = parent_and_session(p)?;
      let group = std::fs::read_to_string(format!("/proc/{p}/cgroup")).ok()?;
      Some((parent, group))
    })
}

fn service_tree(pid: i32, node: i32, lookup: impl Fn(i32) -> Option<(i32, String)>) -> bool {
  let Some((manager, own)) = lookup(node) else {
    return false;
  };
  let Some((1, init)) = lookup(manager) else {
    return false;
  };
  let Some(root) = init.strip_suffix("/init.scope\n") else {
    return false;
  };
  if !root.starts_with("0::/user.slice/user-") || !root.ends_with(".service") || root.contains('\n')
  {
    return false;
  }
  let service = |group: &str| {
    let Some(path) = group
      .strip_prefix(root)
      .and_then(|p| p.strip_prefix('/'))
      .and_then(|p| p.strip_suffix(".service\n"))
    else {
      return false;
    };
    let mut parts = path.rsplit('/');
    !path.contains('\n')
      && parts.next().is_some_and(|unit| !unit.is_empty())
      && parts.all(|p| p.ends_with(".slice"))
  };
  let Some((mut parent, group)) = lookup(pid) else {
    return false;
  };
  if group == own || !service(&own) || !service(&group) {
    return false;
  }
  for _ in 0..128 {
    if parent == manager {
      return true;
    }
    let Some((next, ancestor)) = lookup(parent) else {
      return false;
    };
    if ancestor != group {
      return false;
    }
    parent = next;
  }
  false
}

/// Whether the peer may answer a question that is the user's alone (a
/// landing, the fixers' settings): the user, from a process no thread
/// started (its ancestry) and in no sandbox (which a thread's sandboxed
/// commands carry however they detach). `Err` says why not.
pub(crate) async fn the_user_alone(s: &Arc<Shared>, peer: Peer) -> Result<(), String> {
  const REFUSED: &str = "only the user answers this question (the app, or a terminal of \
    theirs), never a thread's commands";
  let pid = match peer {
    Peer::App | Peer::Web => return Ok(()),
    Peer::RemoteWeb => {
      return Err(format!(
        "{REFUSED}: not from a remote browser (the user's own devices only)"
      ));
    }
    Peer::Process(None) => return Err(REFUSED.into()),
    Peer::Process(Some(p)) => p as i32,
  };
  if !identify(s, peer).await.is_user() {
    return Err(REFUSED.into());
  }
  // The node's own process (an app linking it, or a test) is no thread's command: as `is_the_user`.
  if pid != std::process::id() as i32 && confined(pid) {
    return Err(format!("{REFUSED}: this one runs in a sandbox"));
  }
  Ok(())
}

/// Whether a message the peer sends is the user's own (docs/events.md,
/// "Taint"): a turn it starts is not held by its thread's taint. The user
/// (`identify`) from a process in no sandbox, as `the_user_alone`; the
/// node's own process (the app that links it, a test) counts whatever
/// its own confinement, since no thread's command is that process.
pub(crate) async fn is_the_user(s: &Arc<Shared>, peer: Peer) -> bool {
  let pid = match peer {
    Peer::App | Peer::Web | Peer::RemoteWeb => return true,
    Peer::Process(None) => return false,
    Peer::Process(Some(p)) => p as i32,
  };
  identify(s, peer).await.is_user() && (pid == std::process::id() as i32 || !confined(pid))
}

/// `told`, with the process table given (for tests).
fn classify(
  pid: i32,
  node: i32,
  shells: &[(i32, RecordId)],
  lookup: impl Fn(i32) -> Option<(i32, i32)>,
) -> Option<Caller> {
  let thread_of = |p: i32| shells.iter().find(|(s, _)| *s == p).map(|(_, t)| t.clone());
  // The node's own process (its code, not a child's): as the app is.
  if pid == node {
    return Some(Caller::User);
  }
  let mut cur = pid;
  for _ in 0..128 {
    if let Some(t) = thread_of(cur) {
      return Some(Caller::Thread(t));
    }
    if cur == node {
      return Some(Caller::Node);
    }
    let Some((parent, sid)) = lookup(cur) else {
      // Gone, or not to be read, the caller or one above it: not told.
      // Not the user's for sure, and not taken for theirs (a thread's
      // command whose parent is gone would otherwise be), nor for the
      // node's own child where a thread's limits are asked (`told`).
      // Best effort all the same: an unconfined process arranges its
      // own ancestry (`standing`).
      return None;
    };
    if let Some(t) = thread_of(sid) {
      return Some(Caller::Thread(t));
    }
    if parent <= 1 {
      return Some(Caller::User);
    }
    cur = parent;
  }
  None
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn only_a_separate_service_under_the_same_manager() {
    let check = |unit: &str, parent| {
      service_tree(40, 20, |pid| {
        let (ppid, path) = match pid {
          10 => (1, "init.scope"),
          20 => (10, "app.slice/node.service"),
          30 => (10, "app.slice/producer.service"),
          40 => (parent, unit),
          _ => return None,
        };
        Some((
          ppid,
          format!("0::/user.slice/user-1000.slice/user@1000.service/{path}\n"),
        ))
      })
    };
    assert!(check("app.slice/producer.service", 30));
    assert!(check("background.slice/job.service", 10));
    // Orphans adopted by the manager still carry their original group.
    for unit in [
      "app.slice/node.service",
      "app.slice/stitch-sh-a.scope",
      "app.slice/node.service/job.service",
      "init.scope",
      "",
    ] {
      assert!(!check(unit, 10));
    }
    for parent in [1, 20, 30, 99] {
      assert!(!check("app.slice/other.service", parent));
    }
  }

  #[test]
  fn callers_are_told_by_their_ancestry() {
    let t: RecordId = "2026-10-28T120000Z-mbp-abcd".parse().unwrap();
    let shells = vec![(500, t.clone())];
    // pid -> (parent, session)
    let table = |p: i32| match p {
      // A command in the thread's shell, two levels down.
      700 => Some((600, 500)),
      600 => Some((500, 500)),
      500 => Some((100, 500)),
      100 => Some((1, 100)),
      // The same, in a session of its own, still under the shell.
      710 => Some((600, 710)),
      // Orphaned from the shell's session (reparented to init).
      720 => Some((1, 500)),
      // An MCP server under the node.
      800 => Some((100, 100)),
      // The user's terminal.
      900 => Some((850, 850)),
      850 => Some((1, 850)),
      // A process whose parent (851) cannot be read: gone meanwhile.
      910 => Some((851, 910)),
      _ => None,
    };
    let who = |p: i32| classify(p, 100, &shells, table);
    assert_eq!(who(700), Some(Caller::Thread(t.clone())));
    assert_eq!(who(710), Some(Caller::Thread(t.clone())));
    assert_eq!(who(720), Some(Caller::Thread(t)));
    assert_eq!(who(800), Some(Caller::Node));
    assert_eq!(who(900), Some(Caller::User));
    // A caller whose process cannot be read, or whose parents never end,
    // is not told: neither the user nor the node's own.
    assert_eq!(who(999), None);
    assert_eq!(classify(5, 100, &shells, |p| Some((p, 5))), None);
    // Nor is one whose ancestor is gone: what it came from is not known
    // (`identify` takes it for the node's, never for the user).
    assert_eq!(who(910), None);
    // The node's own code, in its process.
    assert_eq!(who(100), Some(Caller::User));
  }

  /// The test runs outside any sandbox (as `just quick` does): itself not
  /// confined; a child under `sandbox-exec` is, and stays so in a session
  /// of its own.
  #[cfg(target_os = "macos")]
  #[test]
  fn a_sandboxed_process_is_told() {
    if confined(std::process::id() as i32) {
      eprintln!("this test runs in a sandbox: not checked");
      return;
    }
    let mut child = std::process::Command::new("/usr/bin/sandbox-exec")
      .args([
        "-p",
        "(version 1)(allow default)",
        "/usr/bin/perl",
        "-MPOSIX",
        "-e",
        "POSIX::setsid(); sleep 5",
      ])
      .spawn()
      .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert!(confined(child.id() as i32));
    child.kill().unwrap();
    let _ = child.wait();
  }

  #[test]
  fn this_process_has_a_parent() {
    let (parent, _) = parent_and_session(std::process::id() as i32).expect("readable");
    assert!(parent >= 1);
  }

  #[test]
  fn this_process_walks_to_root() {
    // Must cross root-owned ancestors (e.g. `/usr/bin/login` on macOS) and
    // read PID 1 without privilege.
    assert!(parent_and_session(1).is_some());
    assert_eq!(
      classify(std::process::id() as i32, -1, &[], parent_and_session),
      Some(Caller::User)
    );
  }
}
