//! The one answer to "may this thread's tools read or write this path":
//! `Kept`, the paths a thread's own tools open nothing of (design §2.3,
//! masking). They are what its shells do not read: the node's own secrets
//! where its sandbox masks them (`Sandbox::masked`), and for a fixer the
//! user's credentials (`fixer::unreadable`). Every tool of the node's
//! that opens a path the model names goes through it (`view_file`, the
//! video tool, `write_file`, `edit_file`, `show_app`, `watch_file`,
//! `transfer`, Otter's `FS.*`, `@read` and `@include`), and so do the
//! requests a thread's commands make of the node (an attachment by its
//! path).
//!
//! A path is judged as it is on disk: links followed, `..` taken, what
//! does not exist yet by where it would be. A file opened later than it
//! was judged (a watch polling, a walk) is judged again as it is opened
//! (`open`), by where the open descriptor really is: a link put in its
//! place meanwhile opens nothing.

use std::path::{Path, PathBuf};

/// What a thread's tools neither read nor write. Empty: nothing is kept
/// from them (an unsandboxed thread's, an ordinary thread's on Linux).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Kept {
  /// As given, and as they are on disk.
  paths: Vec<PathBuf>,
}

/// A path with what exists of it resolved (links, `..`), the rest as
/// written, `..` taken lexically: never left with a `..`.
pub(crate) fn real(path: &Path) -> PathBuf {
  use std::path::Component;
  let mut out = PathBuf::new();
  let mut exists = true;
  for c in path.components() {
    match c {
      Component::Prefix(_) | Component::RootDir => out.push(c.as_os_str()),
      Component::CurDir => {}
      Component::ParentDir => {
        out.pop();
      }
      Component::Normal(n) => out.push(n),
    }
    if exists || out.symlink_metadata().is_ok() {
      match std::fs::canonicalize(&out) {
        Ok(r) => {
          out = r;
          exists = true;
        }
        Err(_) => exists = false,
      }
    }
  }
  out
}

/// Whether `path` is `kept` or under it, by its components; without
/// regard to letter case where the file system has none (macOS).
fn within(path: &Path, kept: &Path) -> bool {
  if cfg!(target_os = "macos") {
    let lower = |p: &Path| PathBuf::from(p.to_string_lossy().to_lowercase());
    lower(path).starts_with(lower(kept))
  } else {
    path.starts_with(kept)
  }
}

impl Kept {
  /// What a thread with this sandbox (none: unsandboxed) keeps from its
  /// tools; `fixer`: a fixer's credentials too, sandboxed or not.
  pub(crate) fn of(
    sandbox: Option<&stitch_shell::Sandbox>,
    fixer: bool,
    env: &[(String, String)],
  ) -> Kept {
    let mut paths: Vec<PathBuf> = Vec::new();
    if let Some(s) = sandbox {
      paths.extend(s.masked.iter().cloned());
      paths.extend(s.unreadable.iter().cloned());
    }
    if fixer {
      paths.extend(crate::fixer::unreadable(env));
    }
    Kept::paths(paths)
  }

  /// These paths, and what is under them.
  pub fn paths(given: impl IntoIterator<Item = PathBuf>) -> Kept {
    let mut paths: Vec<PathBuf> = Vec::new();
    for p in given {
      for p in [real(&p), p] {
        if p.is_absolute() && !paths.contains(&p) {
          paths.push(p);
        }
      }
    }
    Kept { paths }
  }

  /// The node's own secrets in `data`, whatever the system: what a
  /// caller that is a thread's command, or confined, is not handed by
  /// the node.
  pub(crate) fn secrets(data: &Path) -> Kept {
    Kept::paths(crate::sandbox::masked(data))
  }

  pub fn is_empty(&self) -> bool {
    self.paths.is_empty()
  }

  /// Why `path` (absolute) is neither read nor written, if it is kept:
  /// itself or something above it, as it is on disk.
  pub fn refuses(&self, path: &Path) -> Option<String> {
    if self.paths.is_empty() {
      return None;
    }
    let lexical = real_lexical(path);
    let on_disk = real(path);
    self
      .paths
      .iter()
      .any(|k| within(&on_disk, k) || within(&lexical, k))
      .then(|| refusal(path))
  }

  /// `refuses`, as a result.
  pub fn check(&self, path: &Path) -> Result<(), String> {
    match self.refuses(path) {
      Some(why) => Err(why),
      None => Ok(()),
    }
  }

  /// Why the directory `dir` is not taken whole (walked, copied, shown):
  /// it is kept, or holds something kept.
  pub fn refuses_tree(&self, dir: &Path) -> Option<String> {
    if let Some(why) = self.refuses(dir) {
      return Some(why);
    }
    let on_disk = real(dir);
    self
      .paths
      .iter()
      .find(|k| within(k, &on_disk) && k.symlink_metadata().is_ok())
      .map(|k| {
        format!(
          "{} holds {}, which this thread's tools do not read (the node's own secrets, or \
           credentials): not taken whole",
          dir.display(),
          k.display()
        )
      })
  }

  /// Opens `path` to read, judged as it is opened: where the open file
  /// really is (a link swapped in since the path was judged opens
  /// nothing).
  pub fn open(&self, path: &Path) -> std::io::Result<std::fs::File> {
    let denied = |why: String| std::io::Error::new(std::io::ErrorKind::PermissionDenied, why);
    if let Some(why) = self.refuses(path) {
      return Err(denied(why));
    }
    let file = std::fs::File::open(path)?;
    if !self.paths.is_empty() {
      match opened_at(&file) {
        Some(at) => {
          if self.paths.iter().any(|k| within(&at, k)) {
            return Err(denied(refusal(path)));
          }
        }
        // Not known where it is: judged once more by its name.
        None => {
          if let Some(why) = self.refuses(path) {
            return Err(denied(why));
          }
        }
      }
    }
    Ok(file)
  }

  /// Reads `path` whole, through `open`.
  pub fn read(&self, path: &Path) -> std::io::Result<Vec<u8>> {
    let mut out = Vec::new();
    std::io::Read::read_to_end(&mut self.open(path)?, &mut out)?;
    Ok(out)
  }
}

fn refusal(path: &Path) -> String {
  format!(
    "{} is not read or written by this thread's tools (the node's own secrets, or \
     credentials, which its sandbox keeps from it)",
    path.display()
  )
}

/// `path` with `.` and `..` taken, nothing resolved.
fn real_lexical(path: &Path) -> PathBuf {
  use std::path::Component;
  let mut out = PathBuf::new();
  for c in path.components() {
    match c {
      Component::ParentDir => {
        out.pop();
      }
      Component::CurDir => {}
      c => out.push(c),
    }
  }
  out
}

/// Where an open file is, as the system says.
#[allow(unsafe_code)]
fn opened_at(file: &std::fs::File) -> Option<PathBuf> {
  use std::os::fd::AsRawFd;
  #[cfg(target_os = "linux")]
  {
    std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd())).ok()
  }
  #[cfg(any(target_os = "macos", target_os = "ios", target_os = "visionos"))]
  {
    use std::os::unix::ffi::OsStringExt;
    let mut buf = vec![0u8; libc::PATH_MAX as usize];
    // SAFETY: F_GETPATH fills at most PATH_MAX bytes of the buffer, which
    // is that long, for a descriptor this process holds open.
    let r = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETPATH, buf.as_mut_ptr()) };
    if r != 0 {
      return None;
    }
    let end = buf.iter().position(|b| *b == 0)?;
    buf.truncate(end);
    Some(PathBuf::from(std::ffi::OsString::from_vec(buf)))
  }
  #[cfg(not(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "ios",
    target_os = "visionos"
  )))]
  {
    let _ = file.as_raw_fd();
    None
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn tree() -> (tempfile::TempDir, PathBuf, Kept) {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().canonicalize().unwrap();
    std::fs::create_dir_all(dir.join("data/identity")).unwrap();
    std::fs::create_dir_all(dir.join("work")).unwrap();
    std::fs::write(dir.join("data/node.key"), "KEY").unwrap();
    std::fs::write(dir.join("data/identity/bundle.key"), "KEY").unwrap();
    std::fs::write(dir.join("data/config.toml"), "x").unwrap();
    let kept = Kept::paths([
      dir.join("data/node.key"),
      dir.join("data/identity"),
      dir.join("data/share.key"),
    ]);
    (root, dir, kept)
  }

  #[test]
  fn a_kept_path_is_refused_however_it_is_named() {
    let (_root, dir, kept) = tree();
    std::os::unix::fs::symlink(dir.join("data/node.key"), dir.join("work/link")).unwrap();
    std::os::unix::fs::symlink(dir.join("data"), dir.join("work/dir")).unwrap();
    for p in [
      "data/node.key",
      "data/identity",
      "data/identity/bundle.key",
      "data/identity/later/x",
      "data/share.key",
      "work/link",
      "work/dir/node.key",
      "work/dir/identity/bundle.key",
      "work/../data/node.key",
      "work/missing/../../data/node.key",
    ] {
      assert!(kept.refuses(&dir.join(p)).is_some(), "{p}");
      assert!(kept.open(&dir.join(p)).is_err(), "{p}");
    }
    for p in ["data/config.toml", "work", "data", "work/new"] {
      assert!(kept.refuses(&dir.join(p)).is_none(), "{p}");
    }
    assert_eq!(kept.read(&dir.join("data/config.toml")).unwrap(), b"x");
    // Nothing kept: nothing refused.
    assert!(
      Kept::default()
        .refuses(&dir.join("data/node.key"))
        .is_none()
    );
    assert_eq!(
      Kept::default().read(&dir.join("data/node.key")).unwrap(),
      b"KEY"
    );
  }

  #[test]
  fn a_directory_holding_a_kept_path_is_not_taken_whole() {
    let (_root, dir, kept) = tree();
    std::os::unix::fs::symlink(dir.join("data"), dir.join("work/dir")).unwrap();
    for p in ["data", "", "work/dir", "data/identity"] {
      assert!(kept.refuses_tree(&dir.join(p)).is_some(), "{p}");
    }
    std::fs::remove_file(dir.join("work/dir")).unwrap();
    assert!(kept.refuses_tree(&dir.join("work")).is_none());
  }

  /// Judged as it is opened: a link put where a plain file was is not
  /// followed to a kept file.
  #[test]
  fn a_link_swapped_in_later_opens_nothing() {
    let (_root, dir, kept) = tree();
    let watched = dir.join("work/log");
    std::fs::write(&watched, "plain").unwrap();
    assert_eq!(kept.read(&watched).unwrap(), b"plain");
    std::fs::remove_file(&watched).unwrap();
    std::os::unix::fs::symlink(dir.join("data/node.key"), &watched).unwrap();
    let e = kept.open(&watched).unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied);
    // Where an open file is, is known here.
    let f = std::fs::File::open(dir.join("data/config.toml")).unwrap();
    assert_eq!(opened_at(&f), Some(dir.join("data/config.toml")));
  }

  /// macOS's file system has no letter case: a kept path under another
  /// case is the same file.
  #[cfg(target_os = "macos")]
  #[test]
  fn another_letter_case_is_the_same_path() {
    let (_root, dir, kept) = tree();
    for p in [
      "data/NODE.KEY",
      "DATA/node.key",
      "data/Share.Key",
      "data/Identity/x",
    ] {
      assert!(kept.refuses(&dir.join(p)).is_some(), "{p}");
    }
  }
}
