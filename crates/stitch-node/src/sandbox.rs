//! Where a thread's sandboxed shells may write (design §2.3, the
//! sandbox): its place (a checkout with its git directory and every
//! worktree of it, or a folder), temporary directories, the build caches
//! and toolchains agents use, the records in the node's data directory
//! (the `stitch` record commands write them; its configuration and keys
//! stay read-only), and what `[shell] writable` adds.
//! Everything else is read-only to them; writing there takes a command
//! run outside the sandbox, which asks. A read-only thread's shells write
//! only temporary directories (design §2.2). On macOS none reads the
//! node's own secrets (`MASKED`; design §2.3, masking); on Linux only a
//! fixer's is kept from them (`fixer::confine_sandbox`).

use std::path::{Path, PathBuf};

use stitch_shell::Sandbox;

/// Whether this process runs in a sandbox (a thread's sandboxed shell's,
/// which its commands carry however they detach): the check the node makes
/// of a caller before a question that is the user's alone. For tests that
/// need to run unsandboxed (an agent's `just quick`).
pub fn confined_here() -> bool {
  crate::peer::confined(std::process::id() as i32)
}

/// The parts of the node's data directory a sandboxed shell writes: the
/// records and their index, blobs and folders (`stitch new`, `stitch ls`).
const DATA_WRITABLE: &[&str] = &[
  "home",
  "projects",
  "blobs",
  "folders",
  "downloads",
  "index.sqlite",
  "index.sqlite-wal",
  "index.sqlite-shm",
  "index.sqlite-journal",
];

/// The node's own secrets in its data directory, which a masked sandbox
/// does not read (design §2.3, masking; `masked_for` says which sandboxes
/// are): a thread's commands have no use for them, and what reads them is
/// the node, or the user's own `stitch`.
/// Every file here that holds a key, a token or a credential is in this
/// list, and nothing else of the data directory: the socket, the records,
/// the index and the configuration stay as they were.
const MASKED: &[&str] = &[
  // The fleet identity (Peer identity v2): the node's bundle key
  // (`bundle.key`, and `bundle.key.old`), the fleet's pin and statements.
  "identity",
  // The node's endpoint key: who has it is this node to its peers.
  "node.key",
  // The key that signs the threads this node shares as files.
  "share.key",
  // Provider keys and secrets' values where there is no keychain, the
  // node's sealing key among them; `.tmp` while one is written.
  "credentials.toml",
  "credentials.toml.tmp",
  // Which secrets this node has (names and scopes, no values); `.tmp`
  // while it is written.
  "secrets.toml",
  "secrets.toml.tmp",
  // The token of the node's apps and web client (`?k=`): with it a local
  // process is the user's browser.
  "apps.token",
  // The vaults' device keys, and an unfinished creation's recovery kit.
  "vault",
  "vault-v4",
  // Google Antigravity's bridge: its sign-in (a link to the CLI's OAuth
  // token), and each running session's home, whose MCP configuration
  // carries the bearer token of the node's loopback server for another
  // thread's tools.
  "antigravity",
  // The spaces' stores, their members' and devices' keys among them, and
  // the stores' index, which holds the text of what members wrote.
  "spaces",
  "spaces-index",
  // Reserved: sealed threads (not made yet).
  "sealed",
];

/// Names in the data directory that are masked by how they start and end:
/// the subscription sign-ins (`oauth-<service>.json`: access and refresh
/// tokens), and a vault turned off, kept aside with its device key
/// (`vault.off-<time>`, `vault-v4.off-<time>`).
const MASKED_LIKE: &[(&str, &str)] = &[
  ("oauth-", ".json"),
  // While one is written (`auth::write_file`).
  ("oauth-", ".json.tmp"),
  ("vault.off-", ""),
  ("vault-v4.off-", ""),
];

/// The sign-ins `MASKED_LIKE` names that may be made while a session
/// runs: Seatbelt denies a path not there yet, so these are listed
/// whether or not they are there.
const SIGN_INS: &[&str] = &["anthropic", "openai", "grok"];

/// What an ordinary thread's sandbox masks in `data`: all of `masked` on
/// macOS, where Seatbelt denies paths at no price. Nothing on Linux:
/// Landlock's way stops a running session reading what is written anew
/// beside a masked path (the configuration once saved, `~/.gitconfig`),
/// which daily work does not take (design §2.3, masking). A fixer's
/// sandbox is masked on both (`fixer::confine_sandbox`).
fn masked_for(data: &Path) -> Vec<PathBuf> {
  if cfg!(target_os = "macos") {
    masked(data)
  } else {
    Vec::new()
  }
}

/// `masked_like` for the same sandboxes as `masked_for`.
fn masked_like_for(data: &Path) -> Vec<(PathBuf, String, String)> {
  if cfg!(target_os = "macos") {
    masked_like(data)
  } else {
    Vec::new()
  }
}

/// Whether this process runs in a sandbox that masks the secrets of
/// `data`: it is confined (`confined_here`), and one of them is refused
/// to it (macOS refuses one not there too; Linux one that is). A file
/// the user's own terminal cannot open (its permissions) is no mask. For
/// the commands that read a key themselves, to say so, or ask the node
/// instead.
pub fn masked_here(data: &Path) -> bool {
  confined_here() && refused_here(data)
}

/// Whether one of the secrets of `data` is refused to this process.
fn refused_here(data: &Path) -> bool {
  masked(data).iter().any(|p| {
    matches!(std::fs::File::open(p), Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied)
  })
}

/// What code that runs unattended for a thread (a schedule's check)
/// keeps its hands off, whatever the mode its shells run in: what a
/// sandbox of its would mask, and a fixer's credentials.
pub(crate) fn kept_unattended(data: &Path, fixer: bool) -> crate::kept::Kept {
  let (masked, masked_like) = if fixer {
    (masked(data), masked_like(data))
  } else {
    (masked_for(data), masked_like_for(data))
  };
  crate::kept::Kept::of(
    Some(&Sandbox {
      masked,
      masked_like,
      ..Sandbox::default()
    }),
    fixer,
    &[],
  )
}

/// `MASKED_LIKE` in `data`, for a sandbox that denies by name what is made
/// while it runs (`Sandbox::masked_like`), and for the tools (`Kept`).
pub fn masked_like(data: &Path) -> Vec<(PathBuf, String, String)> {
  let data = std::path::absolute(data).unwrap_or_else(|_| data.to_owned());
  MASKED_LIKE
    .iter()
    .map(|(start, end)| (data.clone(), (*start).to_owned(), (*end).to_owned()))
    .collect()
}

/// The node's own secrets in the data directory `data`: `MASKED`, and
/// what is there now of `MASKED_LIKE`.
pub fn masked(data: &Path) -> Vec<PathBuf> {
  // A relative path would name nothing to the sandbox.
  let data = std::path::absolute(data).unwrap_or_else(|_| data.to_owned());
  let mut out: Vec<PathBuf> = MASKED.iter().map(|name| data.join(name)).collect();
  out.extend(
    SIGN_INS
      .iter()
      .map(|service| data.join(format!("oauth-{service}.json"))),
  );
  let mut like: Vec<PathBuf> = std::fs::read_dir(&data)
    .into_iter()
    .flatten()
    .flatten()
    .filter(|e| {
      let name = e.file_name();
      let name = name.to_string_lossy();
      MASKED_LIKE
        .iter()
        .any(|(start, end)| name.starts_with(start) && name.ends_with(end))
    })
    .map(|e| e.path())
    .collect();
  like.sort();
  for path in like {
    if !out.contains(&path) {
      out.push(path);
    }
  }
  out
}

/// The sandbox of a thread whose place is `place` (none: a global
/// thread), its shells starting in `start`, with `env` the environment
/// they get (its `CARGO_TARGET_DIR` and the like). A read-only thread's
/// (`read_only`) writes only temporary directories.
pub fn sandbox(
  place: Option<&Path>,
  start: &Path,
  data: &Path,
  extra: &[String],
  env: &[(String, String)],
  read_only: bool,
) -> Sandbox {
  if read_only {
    return Sandbox {
      writable: temporary(),
      masked: masked_for(data),
      masked_like: masked_like_for(data),
      ..Sandbox::default()
    };
  }
  let home = std::env::var_os("HOME").map(PathBuf::from);
  let var = |name: &str| {
    env
      .iter()
      .find(|(k, _)| k == name)
      .map(|(_, v)| PathBuf::from(v))
      .or_else(|| std::env::var_os(name).map(PathBuf::from))
      .filter(|p| p.is_absolute())
  };
  let in_home = |rel: &str| home.as_ref().map(|h| h.join(rel));
  let mut writable: Vec<PathBuf> = Vec::new();
  let mut siblings: Vec<PathBuf> = Vec::new();

  // The place: a global thread started in a directory of its own (not
  // home, not the root) has that one.
  let project = place.map(Path::to_owned).or_else(|| {
    (Some(start) != home.as_deref() && start.parent().is_some()).then(|| start.to_owned())
  });
  if let Some(project) = &project {
    writable.push(project.clone());
    if let Some(git) = repository(project) {
      writable.extend(git.dirs);
      siblings.push(git.main);
    }
  }

  writable.extend(temporary());

  // Toolchains, package caches and build directories.
  writable.extend(var("CARGO_HOME").or_else(|| in_home(".cargo")));
  writable.extend(var("RUSTUP_HOME").or_else(|| in_home(".rustup")));
  writable.extend(var("CARGO_TARGET_DIR"));
  writable.extend(cargo_target_dirs(project.as_deref(), home.as_deref()));
  writable.extend(var("GOPATH").or_else(|| in_home("go")));
  for rel in [".cache", ".npm", ".bun", ".gradle", ".m2", ".pnpm-store"] {
    writable.extend(in_home(rel));
  }
  if cfg!(target_os = "macos") {
    // Xcode's DerivedData, simulators and caches; every tool's caches.
    writable.extend(in_home("Library/Developer"));
    writable.extend(in_home("Library/Caches"));
    // The `shortcuts` CLI's temporary files: `shortcuts sign` stages the
    // workflow there, not in $TMPDIR (issue 2026-11-04T083317Z-gamer-52qq).
    writable.extend(in_home(SHORTCUTS_TEMPORARY));
  }
  // What the record commands write; not the configuration, keys or
  // sign-ins (no command turns yolo on, or replaces a key).
  for part in DATA_WRITABLE {
    writable.push(data.join(part));
  }
  writable.extend(extra.iter().map(|p| crate::place::expand_home(p)));

  // Linux has no patterns: the worktrees there now are listed.
  if !cfg!(target_os = "macos") {
    for main in &siblings {
      writable.extend(worktree_siblings(main));
    }
  }
  let mut seen = std::collections::HashSet::new();
  writable.retain(|p| p.is_absolute() && seen.insert(p.clone()));
  Sandbox {
    writable,
    siblings,
    masked: masked_for(data),
    masked_like: masked_like_for(data),
    ..Sandbox::default()
  }
}

/// The Shortcuts command line's own temporary data vault, under the home.
const SHORTCUTS_TEMPORARY: &str =
  "Library/Group Containers/group.com.apple.shortcuts.storage.ShortcutsCommandLine/Temporary";

/// Temporary directories: macOS's per-user one with its siblings (the
/// caches compilers keep beside it, `…/C`), `/tmp` and `/var/tmp`.
fn temporary() -> Vec<PathBuf> {
  let mut out = Vec::new();
  let tmp = std::env::temp_dir();
  if cfg!(target_os = "macos")
    && let Some(parent) = tmp
      .canonicalize()
      .ok()
      .and_then(|t| t.parent().map(Path::to_owned))
  {
    out.push(parent);
  }
  out.extend([tmp, "/tmp".into(), "/var/tmp".into()]);
  let run = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
  for name in RUNTIME_OWN {
    out.extend(runtime_own(run.clone(), name));
  }
  out
}

/// The tools' own directories in `$XDG_RUNTIME_DIR` a sandbox writes:
/// `just`'s scripts (shebang recipes), and ccache's temporary files (its
/// default `temporary_dir`; llama.cpp's CMake build uses ccache where it
/// is installed, and failed in fixers' sandboxes without it, so they ran
/// builds with `CCACHE_TEMPDIR=/tmp`).
const RUNTIME_OWN: &[&str] = &["just", "ccache-tmp"];

/// `$XDG_RUNTIME_DIR/<name>` when it is set (`run`): that directory only,
/// made if missing (the rest of the runtime directory holds the user's
/// sockets).
fn runtime_own(run: Option<PathBuf>, name: &str) -> Option<PathBuf> {
  let run = run.filter(|r| r.is_absolute() && r.is_dir())?;
  let own = run.join(name);
  (own.is_dir() || std::fs::create_dir(&own).is_ok()).then_some(own)
}

/// A checkout's git directories and worktrees.
struct Repository {
  /// The git directory (shared by its worktrees), and every worktree.
  dirs: Vec<PathBuf>,
  /// The main worktree, whose siblings `<main>-<name>` are worktrees by
  /// convention (`just worktree`).
  main: PathBuf,
}

/// The repository `dir` is a checkout of, read from its files (no git
/// started): `.git` a directory, or a file naming the worktree's git
/// directory, whose `commondir` is the repository's.
fn repository(dir: &Path) -> Option<Repository> {
  let dot = dir.join(".git");
  let common = if dot.is_dir() {
    dot
  } else {
    let text = std::fs::read_to_string(&dot).ok()?;
    let gitdir = dir.join(text.trim().strip_prefix("gitdir:")?.trim());
    match std::fs::read_to_string(gitdir.join("commondir")) {
      Ok(c) => gitdir.join(c.trim()),
      Err(_) => gitdir,
    }
  };
  let common = common.canonicalize().unwrap_or(common);
  let main = match common.file_name() {
    Some(n) if n == ".git" => common.parent()?.to_owned(),
    _ => dir.to_owned(),
  };
  let mut dirs = vec![common.clone(), main.clone()];
  if let Ok(entries) = std::fs::read_dir(common.join("worktrees")) {
    for e in entries.flatten() {
      // `gitdir` names the worktree's `.git` file.
      if let Ok(text) = std::fs::read_to_string(e.path().join("gitdir"))
        && let Some(worktree) = Path::new(text.trim()).parent()
        && worktree.is_dir()
      {
        dirs.push(worktree.to_owned());
      }
    }
  }
  Some(Repository { dirs, main })
}

/// Another checkout a sandbox writes as it writes its place's: a fixer's
/// paired repository (docs/self-improve.md §6, the core an app's fix
/// changes too). Its git directories and worktrees, its main checkout as a
/// sibling (`fixer::own_worktree` makes the fix's worktree beside it), and
/// on Linux, which has no patterns, the worktrees there now. Nothing when
/// `dir` is no checkout.
pub fn add_checkout(sandbox: &mut Sandbox, dir: &Path) {
  let Some(git) = repository(dir) else {
    return;
  };
  let mut add = git.dirs;
  if !cfg!(target_os = "macos") {
    add.extend(worktree_siblings(&git.main));
  }
  for p in add {
    if p.is_absolute() && !sandbox.writable.contains(&p) {
      sandbox.writable.push(p);
    }
  }
  if !sandbox.siblings.contains(&git.main) {
    sandbox.siblings.push(git.main);
  }
}

/// The directories beside `main` named `<main>-<something>`.
fn worktree_siblings(main: &Path) -> Vec<PathBuf> {
  let (Some(parent), Some(name)) = (main.parent(), main.file_name()) else {
    return Vec::new();
  };
  let prefix = format!("{}-", name.to_string_lossy());
  std::fs::read_dir(parent)
    .into_iter()
    .flatten()
    .flatten()
    .filter(|e| e.file_name().to_string_lossy().starts_with(&prefix))
    .map(|e| e.path())
    .filter(|p| p.is_dir())
    .collect()
}

/// `build.target-dir` from Cargo's configuration: the project's, then the
/// user's (relative to the directory holding `.cargo`).
fn cargo_target_dirs(project: Option<&Path>, home: Option<&Path>) -> Vec<PathBuf> {
  let mut out = Vec::new();
  for base in project.into_iter().chain(home) {
    for name in ["config.toml", "config"] {
      let Ok(text) = std::fs::read_to_string(base.join(".cargo").join(name)) else {
        continue;
      };
      let dir = toml::from_str::<toml::Table>(&text).ok().and_then(|t| {
        t.get("build")?
          .get("target-dir")?
          .as_str()
          .map(|d| base.join(crate::place::expand_home(d)))
      });
      out.extend(dir);
      break;
    }
  }
  out
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_checkout_brings_its_git_directory_and_worktrees() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let main = root.join("proj");
    let wt = root.join("proj-feature");
    std::fs::create_dir_all(main.join(".git/worktrees/feature")).unwrap();
    std::fs::create_dir_all(&wt).unwrap();
    std::fs::write(
      wt.join(".git"),
      format!(
        "gitdir: {}\n",
        main.join(".git/worktrees/feature").display()
      ),
    )
    .unwrap();
    std::fs::write(main.join(".git/worktrees/feature/commondir"), "../..\n").unwrap();
    std::fs::write(
      main.join(".git/worktrees/feature/gitdir"),
      format!("{}\n", wt.join(".git").display()),
    )
    .unwrap();
    std::fs::create_dir_all(root.join("other")).unwrap();

    // From the main checkout, and from the worktree: the same repository.
    for from in [&main, &wt] {
      let s = sandbox(
        Some(from),
        from,
        Path::new("/data"),
        &["~/extra".into()],
        &[],
        false,
      );
      for p in [&main, &wt, &main.join(".git")] {
        assert!(
          s.writable.contains(p),
          "{} from {}: {:?}",
          p.display(),
          from.display(),
          s.writable
        );
      }
      assert!(!s.writable.contains(&root.join("other")));
      assert_eq!(s.siblings, vec![main.clone()]);
      assert!(s.writable.contains(&PathBuf::from("/data/home")));
      assert!(
        !s.writable
          .iter()
          .any(|p| p == Path::new("/data") || p.ends_with("config.toml"))
      );
      assert!(s.writable.contains(&crate::place::expand_home("~/extra")));
    }
  }

  /// What is masked is the node's own secrets and nothing a thread's
  /// commands use: in every thread's sandbox on macOS, writable or
  /// read-only, and in none on Linux but a fixer's, which is masked on
  /// both and keeps its own list of what it does not read.
  #[test]
  fn the_nodes_own_secrets_are_masked_where_it_costs_nothing() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().canonicalize().unwrap().join("data");
    std::fs::create_dir_all(data.join("vault.off-1700000000")).unwrap();
    for f in ["oauth-future.json", "oauth-openai.lock", "config.toml"] {
      std::fs::write(data.join(f), "").unwrap();
    }
    let place = Path::new("/somewhere/checkout");
    for read_only in [false, true] {
      let s = sandbox(Some(place), place, &data, &[], &[], read_only);
      let list = masked(&data);
      if cfg!(target_os = "macos") {
        assert_eq!(s.masked, list);
      } else {
        assert!(s.masked.is_empty(), "{:?}", s.masked);
      }
      for name in [
        "identity",
        "node.key",
        "share.key",
        "credentials.toml",
        "credentials.toml.tmp",
        "secrets.toml",
        "secrets.toml.tmp",
        "apps.token",
        "vault",
        "vault-v4",
        "vault.off-1700000000",
        "antigravity",
        "spaces",
        "spaces-index",
        "sealed",
        // Whether or not signed in yet, and one this build does not know.
        "oauth-anthropic.json",
        "oauth-openai.json",
        "oauth-grok.json",
        "oauth-future.json",
      ] {
        assert!(list.contains(&data.join(name)), "{name}: {list:?}");
      }
      // What a thread's commands use stays: the socket, the records, the
      // index, the configuration, the sign-ins' locks.
      for name in [
        "node.sock",
        "home",
        "projects",
        "blobs",
        "folders",
        "downloads",
        "index.sqlite",
        "config.toml",
        "oauth-openai.lock",
      ] {
        let p = data.join(name);
        assert!(
          !list.iter().any(|m| p.starts_with(m) || m.starts_with(&p)),
          "{name}: {list:?}"
        );
      }
      // Not the user's own credentials (a fixer's list): `git push` works.
      assert!(s.unreadable.is_empty());
      let mut fixers = s.clone();
      crate::fixer::confine_sandbox(true, &mut fixers, &data, &[]);
      assert_eq!(fixers.unreadable, crate::fixer::unreadable(&[]));
      assert_eq!(fixers.masked, list);
    }
    // A relative data directory names absolute paths.
    assert!(masked(Path::new("data")).iter().all(|p| p.is_absolute()));
    // What is made later under a name not known before is kept by how its
    // name starts and ends: a sign-in, the file it is written through
    // (`auth::write_file`), a vault set aside.
    let kept = crate::kept::Kept::secrets(&data);
    for name in [
      "oauth-later.json",
      "oauth-openai.4242.json.tmp",
      "vault.off-1800000000/device.key",
      "vault-v4.off-1800000000",
    ] {
      assert!(kept.refuses(&data.join(name)).is_some(), "{name}");
    }
    assert!(kept.refuses(&data.join("oauth-openai.lock")).is_none());
  }

  /// A key this process cannot open is a mask only in a sandbox: the
  /// user's own terminal, with a file's permissions wrong, is told of the
  /// file, not of a sandbox.
  #[test]
  fn a_file_that_cannot_be_opened_is_no_mask_outside_a_sandbox() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(data.join("node.key"), "key").unwrap();
    assert!(!refused_here(&data) && !masked_here(&data));
    std::fs::set_permissions(
      data.join("node.key"),
      std::fs::Permissions::from_mode(0o000),
    )
    .unwrap();
    // (Root opens anything.)
    if std::fs::File::open(data.join("node.key")).is_ok() {
      return;
    }
    assert!(refused_here(&data));
    assert_eq!(masked_here(&data), confined_here());
  }

  /// What a masked sandbox keeps from the thread's tools (`Kept`) is its
  /// masked paths; an unmasked one's, nothing.
  #[test]
  fn a_masked_sandbox_keeps_its_secrets_from_the_tools() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let data = root.join("data");
    std::fs::create_dir_all(data.join("identity")).unwrap();
    std::fs::write(data.join("node.key"), "key").unwrap();
    std::os::unix::fs::symlink(data.join("node.key"), root.join("link")).unwrap();
    let sb = Sandbox {
      masked: masked(&data),
      ..Sandbox::default()
    };
    let kept = crate::kept::Kept::of(Some(&sb), false, &[]);
    for path in [
      "data/node.key",
      "link",
      "data/home/../identity/bundle.key",
      "data/credentials.toml",
      "data/spaces/x/log",
      "data/spaces-index/x/index.sqlite",
    ] {
      assert!(kept.refuses(&root.join(path)).is_some(), "{path}");
    }
    for path in ["data/config.toml", "data/home/record", "elsewhere"] {
      assert!(kept.refuses(&root.join(path)).is_none(), "{path}");
    }
    let kept = crate::kept::Kept::of(Some(&Sandbox::default()), false, &[]);
    assert!(kept.refuses(&data.join("node.key")).is_none());
  }

  #[test]
  fn a_global_thread_in_home_writes_no_project() {
    let home = PathBuf::from(std::env::var_os("HOME").unwrap());
    let s = sandbox(None, &home, Path::new("/data"), &[], &[], false);
    assert!(!s.writable.contains(&home));
    assert!(s.siblings.is_empty());
    let s = sandbox(None, Path::new("/"), Path::new("/data"), &[], &[], false);
    assert!(!s.writable.contains(&PathBuf::from("/")));
  }

  #[test]
  fn a_read_only_thread_writes_only_temporary_directories() {
    let root = tempfile::tempdir().unwrap();
    let main = root.path().canonicalize().unwrap().join("proj");
    std::fs::create_dir_all(main.join(".git")).unwrap();
    let s = sandbox(
      Some(&main),
      &main,
      Path::new("/data"),
      &["~/extra".into()],
      &[("CARGO_TARGET_DIR".into(), "/builds/target".into())],
      true,
    );
    assert_eq!(s.writable, temporary(), "{:?}", s.writable);
    assert!(s.siblings.is_empty());
    for p in [
      main.clone(),
      main.join(".git"),
      PathBuf::from("/data/home"),
      PathBuf::from("/builds/target"),
      crate::place::expand_home("~/extra"),
      crate::place::expand_home("~/.cargo"),
      crate::place::expand_home("~/Library/Caches"),
      crate::place::expand_home(
        "~/Library/Group Containers/group.com.apple.shortcuts.storage.ShortcutsCommandLine/Temporary",
      ),
    ] {
      assert!(!s.writable.contains(&p), "{}", p.display());
    }
    assert!(s.writable.contains(&std::env::temp_dir()));
    assert!(s.writable.contains(&PathBuf::from("/tmp")));
  }

  /// `shortcuts sign` stages the workflow in the CLI's own temporary vault
  /// (issue 2026-11-04T083317Z-gamer-52qq).
  #[cfg(target_os = "macos")]
  #[test]
  fn the_shortcuts_temporary_vault_is_writable() {
    let root = tempfile::tempdir().unwrap();
    let main = root.path().canonicalize().unwrap().join("proj");
    std::fs::create_dir_all(main.join(".git")).unwrap();
    let s = sandbox(Some(&main), &main, Path::new("/data"), &[], &[], false);
    let p = crate::place::expand_home(&format!("~/{SHORTCUTS_TEMPORARY}"));
    assert!(s.writable.contains(&p), "{:?}", s.writable);
  }

  /// `just` runs its shebang recipes from `$XDG_RUNTIME_DIR/just` (issue
  /// 2026-10-29T120308Z-geek-3byv), ccache keeps its temporary files in
  /// `$XDG_RUNTIME_DIR/ccache-tmp`: writable, the runtime directory not.
  #[test]
  fn justs_and_ccaches_runtime_directories_are_writable() {
    let run = tempfile::tempdir().unwrap();
    let run = run.path().to_owned();
    // Made when missing, then as it is.
    assert_eq!(
      runtime_own(Some(run.clone()), "just"),
      Some(run.join("just"))
    );
    assert!(run.join("just").is_dir());
    assert_eq!(
      runtime_own(Some(run.clone()), "just"),
      Some(run.join("just"))
    );
    assert_eq!(
      runtime_own(Some(run.clone()), "ccache-tmp"),
      Some(run.join("ccache-tmp"))
    );
    assert_eq!(runtime_own(None, "just"), None);
    assert_eq!(runtime_own(Some("relative".into()), "just"), None);
    assert_eq!(runtime_own(Some(run.join("gone")), "just"), None);
    // In every sandbox, the runtime directory itself is in none.
    if let Some(run) = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from) {
      let t = temporary();
      assert!(!t.contains(&run));
      assert!(t.contains(&run.join("ccache-tmp")));
    }
  }

  #[test]
  fn the_shells_target_directory_is_writable() {
    let s = sandbox(
      None,
      Path::new("/"),
      Path::new("/data"),
      &[],
      &[("CARGO_TARGET_DIR".into(), "/builds/target".into())],
      false,
    );
    assert!(s.writable.contains(&PathBuf::from("/builds/target")));
  }

  /// This checkout's work runs in its sandbox: cargo (into the shared
  /// target directory), git, and on macOS Xcode when the checkout has the
  /// app's project; home stays read-only.
  /// Long, so by hand: `cargo test -p stitch-node --lib -- --ignored
  /// the_checkouts_own_work`.
  #[tokio::test(flavor = "multi_thread")]
  #[ignore]
  async fn the_checkouts_own_work_runs_in_its_sandbox() {
    use stitch_shell::{Config, Session, Status, Wait};
    let checkout = Path::new(env!("CARGO_MANIFEST_DIR"))
      .join("../..")
      .canonicalize()
      .unwrap();
    let data = tempfile::tempdir().unwrap();
    let mut cfg = Config::new(&checkout);
    cfg.sandbox = Some(sandbox(
      Some(&checkout),
      &checkout,
      data.path(),
      &[],
      &[],
      false,
    ));
    let s = Session::spawn(cfg).await.unwrap();
    let run = |line: &'static str| {
      let s = s.clone();
      async move {
        let o = s
          .run(line, Wait::prompt(std::time::Duration::from_secs(1800)))
          .await
          .unwrap();
        (o.status, o.output)
      }
    };
    let (status, out) = run("cargo build -q -p stitch-records && echo built").await;
    assert_eq!(status, Status::AtPrompt { exit: 0 }, "{out}");
    let (status, out) = run(
      "g=$(mktemp -d) && cd $g && git init -q && echo a > a && git add a && \
       git -c user.name=t -c user.email=t@t commit -qm a && echo committed; cd - >/dev/null",
    )
    .await;
    assert_eq!(status, Status::AtPrompt { exit: 0 }, "{out}");
    let (_, out) = run("touch ~/.stitch-sandbox-probe 2>/dev/null || echo denied").await;
    assert!(out.ends_with("denied"), "{out}");
    // The app's project, where this checkout has one (the iOS app lives in
    // its own repository; a checkout without it skips this part).
    if cfg!(target_os = "macos") && checkout.join("apps/ios/project.yml").is_file() {
      // From scratch: Swift packages resolved, macros expanded, inside.
      let (status, out) = run(
        "rm -rf apps/ios/.build/DerivedData-sandbox; \
         xcodebuild -quiet -project apps/ios/Stitch.xcodeproj -scheme Stitch -configuration Debug \
         -destination generic/platform=iOS -derivedDataPath apps/ios/.build/DerivedData-sandbox \
         CODE_SIGNING_ALLOWED=NO build 2>&1 | tail -5; echo xcode ${PIPESTATUS[0]}",
      )
      .await;
      assert_eq!(status, Status::AtPrompt { exit: 0 });
      assert!(out.ends_with("xcode 0"), "{out}");
    }
    s.close().await;
  }

  /// A fixer's sandbox (`fixer::confine_sandbox`): this checkout still
  /// builds in it, and it reads no credential. By hand, on Linux with the
  /// helper built: `STITCH_SHELL_HELPER=$PWD/target/debug/stitch-shell-helper
  /// cargo test -p stitch-node --lib -- --ignored a_fixers_work`.
  #[tokio::test(flavor = "multi_thread")]
  #[ignore]
  async fn a_fixers_work_runs_in_its_sandbox() {
    use stitch_shell::{Config, Session, Status, Wait};
    let checkout = Path::new(env!("CARGO_MANIFEST_DIR"))
      .join("../..")
      .canonicalize()
      .unwrap();
    // In the home directory, as a node's is: on Linux a fixer reads
    // nothing made later in a directory holding a masked path, and one in
    // `/tmp` would leave the linker without its temporary files.
    let home = PathBuf::from(std::env::var_os("HOME").unwrap());
    let data = tempfile::tempdir_in(home).unwrap();
    std::fs::write(data.path().join("node.key"), "KEY-SECRET").unwrap();
    let mut sb = sandbox(Some(&checkout), &checkout, data.path(), &[], &[], false);
    crate::fixer::confine_sandbox(true, &mut sb, data.path(), &[]);
    let mut cfg = Config::new(&checkout);
    cfg.sandbox = Some(sb);
    let s = Session::spawn(cfg).await.unwrap();
    let run = |line: &'static str| {
      let s = s.clone();
      async move {
        let o = s
          .run(line, Wait::prompt(std::time::Duration::from_secs(1800)))
          .await
          .unwrap();
        (o.status, o.output)
      }
    };
    let (status, out) =
      run("cargo build -q -p stitch-records && git status --short | wc -l && echo built").await;
    assert_eq!(status, Status::AtPrompt { exit: 0 }, "{out}");
    let (_, out) = run(
      "cat ~/.config/gh/hosts.yml >/dev/null 2>&1 && echo gh-read; \
       ls ~/.ssh >/dev/null 2>&1 && echo ssh-read; \
       touch ~/.cargo/bin/.stitch-probe 2>/dev/null && echo cargo-bin-written; \
       touch ~/.cargo/config.toml 2>/dev/null && echo cargo-config-written; \
       echo checked",
    )
    .await;
    assert!(
      out.ends_with("checked") && !out.contains("read") && !out.contains("written"),
      "{out}"
    );
    // Nor the node's own key.
    let line = format!(
      "cat '{}/node.key' 2>/dev/null && echo read; echo checked",
      data.path().display()
    );
    let o = s
      .run(&line, Wait::prompt(std::time::Duration::from_secs(30)))
      .await
      .unwrap();
    let out = o.output;
    assert!(
      out.ends_with("checked") && !out.contains("read") && !out.contains("written"),
      "{out}"
    );
    s.close().await;
  }
}
