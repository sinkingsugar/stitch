//! The work folder served to the guest (design §2.32): the unkernel SDK's
//! `Fs` by path, answered here against one directory of this device.
//!
//! **Confined.** The guest walks paths itself and follows symlinks itself
//! (9p gives it each one as a link, and its target is resolved in the
//! guest's own tree), so nothing here follows one: a path is walked from
//! the root one directory at a time with `openat(O_NOFOLLOW |
//! O_DIRECTORY)`, its last part is acted on relative to its parent's
//! descriptor (`*at`, never following it), and `.`, `..` and empty parts
//! are refused. A symlink in the work folder that points out of it is a
//! link in the guest too, pointing into the guest's own files, never to
//! this device's.
//!
//! **Read-only** (a read-only thread's mount): every change is EROFS.
//!
//! Errors are errno names, as the SDK takes them (`FsError`'s `code`).

// `stat`'s fields differ by platform (`st_mode` is a u16 on Darwin).
#![allow(clippy::unnecessary_cast, clippy::useless_conversion)]

use std::collections::HashMap;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use base64::Engine;
use rustix::fs::{AtFlags, Mode, OFlags};
use rustix::io::Errno;
use serde_json::{Value, json};

/// An errno name (`ENOENT`).
pub type FsErr = &'static str;

/// The most a read returns at once.
const MAX_READ: u64 = 1 << 20;

/// One directory of this device, as the guest's `Fs`.
pub struct WorkFs {
  root: PathBuf,
  read_only: bool,
  files: Mutex<HashMap<u64, Arc<std::fs::File>>>,
  next: AtomicU64,
}

fn errno(e: Errno) -> FsErr {
  match e {
    Errno::NOENT => "ENOENT",
    Errno::EXIST => "EEXIST",
    Errno::NOTDIR => "ENOTDIR",
    Errno::ISDIR => "EISDIR",
    Errno::NOTEMPTY => "ENOTEMPTY",
    Errno::ACCESS => "EACCES",
    Errno::PERM => "EPERM",
    Errno::LOOP => "ELOOP",
    Errno::INVAL => "EINVAL",
    Errno::XDEV => "EXDEV",
    Errno::NOSPC => "ENOSPC",
    Errno::ROFS => "EROFS",
    Errno::NAMETOOLONG => "ENAMETOOLONG",
    Errno::BADF => "EBADF",
    Errno::MLINK => "EMLINK",
    Errno::FBIG => "EFBIG",
    Errno::BUSY => "EBUSY",
    Errno::NOTSUP => "EOPNOTSUPP",
    _ => "EIO",
  }
}

fn io_err(e: std::io::Error) -> FsErr {
  errno(Errno::from_io_error(&e).unwrap_or(Errno::IO))
}

/// A path's parts, refused when it is not absolute and normal.
fn parts(path: &str) -> Result<Vec<&str>, FsErr> {
  let rest = path.strip_prefix('/').ok_or("EINVAL")?;
  if rest.is_empty() {
    return Ok(Vec::new());
  }
  let parts: Vec<&str> = rest.split('/').collect();
  if parts
    .iter()
    .any(|p| p.is_empty() || *p == "." || *p == ".." || p.contains('\0'))
  {
    return Err("EINVAL");
  }
  Ok(parts)
}

fn kind(mode: u32) -> &'static str {
  match rustix::fs::FileType::from_raw_mode(mode as _) {
    rustix::fs::FileType::Directory => "dir",
    rustix::fs::FileType::Symlink => "symlink",
    _ => "file",
  }
}

/// A regular file: what is opened, truncated or linked (never a FIFO, a
/// device or a socket of the folder's).
fn regular(mode: u32) -> bool {
  rustix::fs::FileType::from_raw_mode(mode as _) == rustix::fs::FileType::RegularFile
}

fn attr(st: &rustix::fs::Stat) -> Value {
  let ms = |s: i64, ns: i64| s as f64 * 1000.0 + ns as f64 / 1e6;
  json!({
    "type": kind(st.st_mode as u32),
    "mode": (st.st_mode as u32) & 0o7777,
    "size": st.st_size as u64,
    "nlink": st.st_nlink as u64,
    "ino": st.st_ino as u64,
    "mtimeMs": ms(st.st_mtime as i64, st.st_mtime_nsec as i64),
    "ctimeMs": ms(st.st_ctime as i64, st.st_ctime_nsec as i64),
    "atimeMs": ms(st.st_atime as i64, st.st_atime_nsec as i64),
  })
}

fn arg<'a>(v: &'a Value, k: &str) -> Result<&'a str, FsErr> {
  v.get(k).and_then(Value::as_str).ok_or("EINVAL")
}

fn num(v: &Value, k: &str) -> Option<u64> {
  v.get(k).and_then(Value::as_u64)
}

fn mode_of(mode: u64) -> Mode {
  Mode::from_bits_truncate((mode & 0o7777) as _)
}

fn timestamp(ms: f64) -> rustix::fs::Timespec {
  let secs = (ms / 1000.0).floor();
  rustix::fs::Timespec {
    tv_sec: secs as _,
    tv_nsec: ((ms - secs * 1000.0) * 1e6) as _,
  }
}

/// `name` in `dir`, opened to act on it by descriptor: never through a
/// link, never blocking (a FIFO), never as a controlling terminal. For
/// writing when it can be (a size), else for reading; on Linux, a path
/// descriptor when neither is allowed (a file of mode 000).
fn pin(dir: &OwnedFd, name: &str) -> Result<OwnedFd, FsErr> {
  let base = OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOCTTY;
  let mut last = Errno::ACCESS;
  for how in [OFlags::RDWR, OFlags::RDONLY] {
    match rustix::fs::openat(dir, name, base | how, Mode::empty()) {
      Ok(f) => return Ok(f),
      // A directory opens for reading only.
      Err(e)
        if e == Errno::ACCESS
          || e == Errno::ISDIR
          || e == Errno::PERM
          || e == Errno::TXTBSY
          || e == Errno::ROFS =>
      {
        last = e
      }
      Err(e) if e == Errno::LOOP => return Err("ELOOP"),
      Err(e) => return Err(errno(e)),
    }
  }
  #[cfg(any(target_os = "linux", target_os = "android"))]
  if let Ok(f) = rustix::fs::openat(
    dir,
    name,
    OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
    Mode::empty(),
  ) {
    return Ok(f);
  }
  Err(errno(last))
}

/// `pin` of an entry whose mode is set too: Apple's have no path descriptor,
/// so one this user may neither read nor write (a file of mode 000) opens
/// only once its mode changed. By its name in `dir`, then, never through a
/// link: one swapped in has its own mode changed, not its target's.
#[cfg(target_vendor = "apple")]
fn pin_for_mode(dir: &OwnedFd, name: &str, mode: Mode) -> Result<Option<OwnedFd>, FsErr> {
  match pin(dir, name) {
    Err("EACCES") => {
      rustix::fs::chmodat(dir, name, mode, AtFlags::SYMLINK_NOFOLLOW).map_err(errno)?;
      Ok(None)
    }
    r => r.map(Some),
  }
}

/// `fchmod` of a pinned entry; a path descriptor (Linux) through its
/// `/proc/self/fd` name, which names that very inode.
fn fchmod_pinned(fd: &OwnedFd, mode: Mode) -> Result<(), FsErr> {
  match rustix::fs::fchmod(fd, mode) {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    Err(Errno::BADF) => {
      use std::os::fd::AsRawFd;
      rustix::fs::chmod(format!("/proc/self/fd/{}", fd.as_raw_fd()), mode).map_err(errno)
    }
    r => r.map_err(errno),
  }
}

impl WorkFs {
  pub fn new(root: impl Into<PathBuf>, read_only: bool) -> WorkFs {
    WorkFs {
      root: root.into(),
      read_only,
      files: Mutex::new(HashMap::new()),
      next: AtomicU64::new(1),
    }
  }

  fn open_root(&self) -> Result<OwnedFd, FsErr> {
    rustix::fs::open(
      &self.root,
      OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
      Mode::empty(),
    )
    .map_err(errno)
  }

  /// The directory `parts` names, walked without following a link.
  fn dir(&self, parts: &[&str]) -> Result<OwnedFd, FsErr> {
    let mut fd = self.open_root()?;
    for p in parts {
      fd = rustix::fs::openat(
        &fd,
        *p,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
      )
      .map_err(|e| {
        if e == Errno::LOOP {
          "ENOTDIR"
        } else {
          errno(e)
        }
      })?;
    }
    Ok(fd)
  }

  /// The parent of `path` and its last part (none for the root).
  fn parent<'a>(&self, path: &'a str) -> Result<(OwnedFd, Option<&'a str>), FsErr> {
    let parts = parts(path)?;
    match parts.split_last() {
      None => Ok((self.open_root()?, None)),
      Some((last, dirs)) => Ok((self.dir(dirs)?, Some(*last))),
    }
  }

  /// The parent and last part of a path that is not the root.
  fn entry<'a>(&self, path: &'a str) -> Result<(OwnedFd, &'a str), FsErr> {
    match self.parent(path)? {
      (fd, Some(name)) => Ok((fd, name)),
      (_, None) => Err("EBUSY"),
    }
  }

  fn writable(&self) -> Result<(), FsErr> {
    if self.read_only { Err("EROFS") } else { Ok(()) }
  }

  fn keep(&self, file: std::fs::File) -> u64 {
    let id = self.next.fetch_add(1, Ordering::Relaxed);
    self
      .files
      .lock()
      .expect("files lock")
      .insert(id, Arc::new(file));
    id
  }

  fn file(&self, v: &Value) -> Result<Arc<std::fs::File>, FsErr> {
    let id = num(v, "fh").ok_or("EINVAL")?;
    self
      .files
      .lock()
      .expect("files lock")
      .get(&id)
      .cloned()
      .ok_or("EBADF")
  }

  /// Open files, for tests.
  #[cfg(test)]
  pub fn open_files(&self) -> usize {
    self.files.lock().unwrap().len()
  }

  /// One operation of the SDK's `Fs` (or of an open file's, by `fh`): its
  /// answer, or an errno name. Blocking: call it off the async threads.
  pub fn call(&self, op: &str, v: &Value) -> Result<Value, FsErr> {
    let b64 = base64::engine::general_purpose::STANDARD;
    match op {
      "getattr" => {
        let st = match self.parent(arg(v, "path")?)? {
          (fd, None) => rustix::fs::fstat(&fd),
          (fd, Some(name)) => rustix::fs::statat(&fd, name, AtFlags::SYMLINK_NOFOLLOW),
        }
        .map_err(errno)?;
        Ok(attr(&st))
      }
      "readdir" => {
        let parts = parts(arg(v, "path")?)?;
        let fd = self.dir(&parts)?;
        let mut out = Vec::new();
        let mut dir = rustix::fs::Dir::read_from(&fd).map_err(errno)?;
        while let Some(e) = dir.read() {
          let e = e.map_err(errno)?;
          let name = e.file_name().to_string_lossy().into_owned();
          if name == "." || name == ".." {
            continue;
          }
          let t = match e.file_type() {
            rustix::fs::FileType::Directory => "dir",
            rustix::fs::FileType::Symlink => "symlink",
            rustix::fs::FileType::Unknown => {
              match rustix::fs::statat(&fd, name.as_str(), AtFlags::SYMLINK_NOFOLLOW) {
                Ok(st) => kind(st.st_mode as u32),
                Err(_) => continue,
              }
            }
            _ => "file",
          };
          out.push(json!({"name": name, "type": t}));
        }
        Ok(Value::Array(out))
      }
      "open" => {
        let (fd, name) = self.entry(arg(v, "path")?)?;
        let flag = |k: &str| v.get(k).and_then(Value::as_bool) == Some(true);
        let (read, write) = (flag("read"), flag("write"));
        if write || flag("truncate") {
          self.writable()?;
        }
        // Non-blocking: a FIFO (or a device) in the folder never holds a
        // thread; anything but a file is refused once open.
        let mut flags = OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOCTTY;
        flags |= match (read, write) {
          (_, false) => OFlags::RDONLY,
          (false, true) => OFlags::WRONLY,
          (true, true) => OFlags::RDWR,
        };
        if flag("truncate") {
          flags |= OFlags::TRUNC;
        }
        if flag("append") {
          flags |= OFlags::APPEND;
        }
        let f = rustix::fs::openat(&fd, name, flags, Mode::empty()).map_err(errno)?;
        let st = rustix::fs::fstat(&f).map_err(errno)?;
        match kind(st.st_mode as u32) {
          "dir" => return Err("EISDIR"),
          _ if !regular(st.st_mode as u32) => return Err("EPERM"),
          _ => {}
        }
        Ok(json!({"fh": self.keep(std::fs::File::from(f)), "attr": attr(&st)}))
      }
      "create" => {
        self.writable()?;
        let (fd, name) = self.entry(arg(v, "path")?)?;
        let mode = Mode::from_bits_truncate((num(v, "mode").unwrap_or(0o644) & 0o7777) as _);
        let f = rustix::fs::openat(
          &fd,
          name,
          OFlags::CREATE
            | OFlags::EXCL
            | OFlags::RDWR
            | OFlags::NOFOLLOW
            | OFlags::CLOEXEC
            | OFlags::NONBLOCK
            | OFlags::NOCTTY,
          mode,
        )
        .map_err(errno)?;
        let st = rustix::fs::fstat(&f).map_err(errno)?;
        Ok(json!({"fh": self.keep(std::fs::File::from(f)), "attr": attr(&st)}))
      }
      "mkdir" => {
        self.writable()?;
        let (fd, name) = self.entry(arg(v, "path")?)?;
        let mode = Mode::from_bits_truncate((num(v, "mode").unwrap_or(0o755) & 0o7777) as _);
        rustix::fs::mkdirat(&fd, name, mode).map_err(errno)?;
        Ok(Value::Null)
      }
      "symlink" => {
        self.writable()?;
        let (fd, name) = self.entry(arg(v, "path")?)?;
        rustix::fs::symlinkat(arg(v, "target")?, &fd, name).map_err(errno)?;
        Ok(Value::Null)
      }
      "readlink" => {
        let (fd, name) = self.entry(arg(v, "path")?)?;
        let t = rustix::fs::readlinkat(&fd, name, Vec::new()).map_err(errno)?;
        Ok(Value::String(t.to_string_lossy().into_owned()))
      }
      "remove" => {
        self.writable()?;
        let (fd, name) = self.entry(arg(v, "path")?)?;
        let flags = if v.get("dir").and_then(Value::as_bool) == Some(true) {
          AtFlags::REMOVEDIR
        } else {
          AtFlags::empty()
        };
        rustix::fs::unlinkat(&fd, name, flags).map_err(errno)?;
        Ok(Value::Null)
      }
      "rename" => {
        self.writable()?;
        let (from_fd, from) = self.entry(arg(v, "from")?)?;
        let (to_fd, to) = self.entry(arg(v, "to")?)?;
        rustix::fs::renameat(&from_fd, from, &to_fd, to).map_err(errno)?;
        Ok(Value::Null)
      }
      "link" => {
        self.writable()?;
        let (t_fd, t) = self.entry(arg(v, "target")?)?;
        let (p_fd, p) = self.entry(arg(v, "path")?)?;
        let st = rustix::fs::statat(&t_fd, t, AtFlags::SYMLINK_NOFOLLOW).map_err(errno)?;
        if !regular(st.st_mode as u32) {
          return Err("EPERM");
        }
        rustix::fs::linkat(&t_fd, t, &p_fd, p, AtFlags::empty()).map_err(errno)?;
        Ok(Value::Null)
      }
      "setattr" => {
        self.writable()?;
        let (fd, name) = self.parent(arg(v, "path")?)?;
        let a = v.get("attr").cloned().unwrap_or(Value::Null);
        let st = match name {
          Some(n) => rustix::fs::statat(&fd, n, AtFlags::SYMLINK_NOFOLLOW),
          None => rustix::fs::fstat(&fd),
        }
        .map_err(errno)?;
        // A link's own times only (its mode means nothing): never through
        // it.
        if kind(st.st_mode as u32) == "symlink" {
          if num(&a, "size").is_some() {
            return Err("EINVAL");
          }
          return self
            .times(&fd, name.unwrap_or("."), &a)
            .map(|()| Value::Null);
        }
        // The entry pinned first (opened without following a link, not
        // blocking), and acted on by its descriptor: a link swapped in
        // after the look above is never followed out of the folder.
        let pinned = match name {
          // Its mode alone (or its times once that lets them be set).
          #[cfg(target_vendor = "apple")]
          Some(n) if num(&a, "size").is_none() && num(&a, "mode").is_some() => {
            let k = kind(st.st_mode as u32);
            if k != "dir" && !regular(st.st_mode as u32) {
              return Err("EPERM");
            }
            match pin_for_mode(&fd, n, mode_of(num(&a, "mode").unwrap_or(0)))? {
              Some(f) => f,
              None if a.get("mtimeMs").is_none() && a.get("atimeMs").is_none() => {
                return Ok(Value::Null);
              }
              None => pin(&fd, n)?,
            }
          }
          Some(n) => pin(&fd, n)?,
          None => fd,
        };
        let st = rustix::fs::fstat(&pinned).map_err(errno)?;
        let k = kind(st.st_mode as u32);
        if k != "dir" && !regular(st.st_mode as u32) {
          return Err("EPERM");
        }
        if let Some(size) = num(&a, "size") {
          if k != "file" {
            return Err("EISDIR");
          }
          rustix::fs::ftruncate(&pinned, size).map_err(errno)?;
        }
        if let Some(mode) = num(&a, "mode") {
          fchmod_pinned(&pinned, mode_of(mode))?;
        }
        if a.get("mtimeMs").is_some() || a.get("atimeMs").is_some() {
          rustix::fs::futimens(&pinned, &Self::stamps(&a, &st)).map_err(errno)?;
        }
        Ok(Value::Null)
      }
      "statfs" => Ok(json!({})),
      // An open file's.
      "read" => {
        let f = self.file(v)?;
        let len = num(v, "length").unwrap_or(0).min(MAX_READ) as usize;
        let mut buf = vec![0u8; len];
        let mut got = 0;
        let offset = num(v, "offset").unwrap_or(0);
        while got < len {
          let n = f
            .read_at(&mut buf[got..], offset + got as u64)
            .map_err(io_err)?;
          if n == 0 {
            break;
          }
          got += n;
        }
        buf.truncate(got);
        Ok(Value::String(b64.encode(buf)))
      }
      "write" => {
        self.writable()?;
        let f = self.file(v)?;
        let data = b64.decode(arg(v, "data")?).map_err(|_| "EINVAL")?;
        f.write_all_at(&data, num(v, "offset").unwrap_or(0))
          .map_err(io_err)?;
        Ok(json!(data.len()))
      }
      "fgetattr" => {
        let f = self.file(v)?;
        Ok(attr(&rustix::fs::fstat(f.as_fd()).map_err(errno)?))
      }
      "fsetattr" => {
        self.writable()?;
        let f = self.file(v)?;
        let a = v.get("attr").cloned().unwrap_or(Value::Null);
        if let Some(size) = num(&a, "size") {
          f.set_len(size).map_err(io_err)?;
        }
        if let Some(mode) = num(&a, "mode") {
          rustix::fs::fchmod(f.as_fd(), mode_of(mode)).map_err(errno)?;
        }
        if a.get("mtimeMs").is_some() || a.get("atimeMs").is_some() {
          let st = rustix::fs::fstat(f.as_fd()).map_err(errno)?;
          rustix::fs::futimens(f.as_fd(), &Self::stamps(&a, &st)).map_err(errno)?;
        }
        Ok(Value::Null)
      }
      "fsync" => {
        let f = self.file(v)?;
        f.sync_all().map_err(io_err)?;
        Ok(Value::Null)
      }
      "close" => {
        let id = num(v, "fh").ok_or("EINVAL")?;
        self.files.lock().expect("files lock").remove(&id);
        Ok(Value::Null)
      }
      _ => Err("ENOSYS"),
    }
  }

  fn stamps(a: &Value, st: &rustix::fs::Stat) -> rustix::fs::Timestamps {
    let now = |ms: Option<f64>, s: i64, ns: i64| match ms {
      Some(ms) => timestamp(ms),
      None => rustix::fs::Timespec {
        tv_sec: s as _,
        tv_nsec: ns as _,
      },
    };
    let f = |k: &str| a.get(k).and_then(Value::as_f64);
    rustix::fs::Timestamps {
      last_access: now(f("atimeMs"), st.st_atime as i64, st.st_atime_nsec as i64),
      last_modification: now(f("mtimeMs"), st.st_mtime as i64, st.st_mtime_nsec as i64),
    }
  }

  fn times(&self, fd: &OwnedFd, name: &str, a: &Value) -> Result<(), FsErr> {
    if a.get("mtimeMs").is_none() && a.get("atimeMs").is_none() {
      return Ok(());
    }
    let st = rustix::fs::statat(fd, name, AtFlags::SYMLINK_NOFOLLOW).map_err(errno)?;
    rustix::fs::utimensat(fd, name, &Self::stamps(a, &st), AtFlags::SYMLINK_NOFOLLOW).map_err(errno)
  }

  /// Closes every open file (the guest went away).
  pub fn close_all(&self) {
    self.files.lock().expect("files lock").clear();
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn call(fs: &WorkFs, op: &str, v: Value) -> Result<Value, FsErr> {
    fs.call(op, &v)
  }

  #[test]
  fn paths_are_absolute_and_normal() {
    assert_eq!(parts("/"), Ok(vec![]));
    assert_eq!(parts("/a/b"), Ok(vec!["a", "b"]));
    for bad in ["a", "/a/../b", "/..", "/a//b", "/a/.", "/a/"] {
      assert_eq!(parts(bad), Err("EINVAL"), "{bad}");
    }
  }

  #[test]
  fn files_are_made_read_and_written_in_the_folder() {
    let dir = tempfile::tempdir().unwrap();
    let fs = WorkFs::new(dir.path(), false);
    call(&fs, "mkdir", json!({"path": "/src", "mode": 0o755})).unwrap();
    let c = call(&fs, "create", json!({"path": "/src/a.txt", "mode": 0o600})).unwrap();
    let fh = c["fh"].as_u64().unwrap();
    let data = base64::engine::general_purpose::STANDARD.encode("hello");
    assert_eq!(
      call(&fs, "write", json!({"fh": fh, "offset": 0, "data": data})).unwrap(),
      json!(5)
    );
    let r = call(&fs, "read", json!({"fh": fh, "offset": 1, "length": 100})).unwrap();
    assert_eq!(
      r,
      json!(base64::engine::general_purpose::STANDARD.encode("ello"))
    );
    call(&fs, "close", json!({"fh": fh})).unwrap();
    assert_eq!(fs.open_files(), 0);
    assert_eq!(
      std::fs::read_to_string(dir.path().join("src/a.txt")).unwrap(),
      "hello"
    );
    let a = call(&fs, "getattr", json!({"path": "/src/a.txt"})).unwrap();
    assert_eq!(
      (a["type"].as_str(), a["size"].as_u64()),
      (Some("file"), Some(5))
    );
    assert_eq!(a["mode"].as_u64(), Some(0o600));
    let l = call(&fs, "readdir", json!({"path": "/src"})).unwrap();
    assert_eq!(l, json!([{"name": "a.txt", "type": "file"}]));
    call(&fs, "rename", json!({"from": "/src/a.txt", "to": "/b.txt"})).unwrap();
    call(
      &fs,
      "setattr",
      json!({"path": "/b.txt", "attr": {"size": 2, "mtimeMs": 1_000_000.0}}),
    )
    .unwrap();
    let a = call(&fs, "getattr", json!({"path": "/b.txt"})).unwrap();
    assert_eq!(a["size"].as_u64(), Some(2));
    assert_eq!(a["mtimeMs"].as_f64(), Some(1_000_000.0));
    call(&fs, "remove", json!({"path": "/src", "dir": true})).unwrap();
    assert_eq!(call(&fs, "getattr", json!({"path": "/src"})), Err("ENOENT"));
  }

  /// A mode change never reaches through a link, even one swapped in
  /// after the look (it acts on the pinned entry); a FIFO in the folder
  /// is refused at once, never waited on.
  #[test]
  fn setattr_acts_on_the_entry_and_a_fifo_never_blocks() {
    use std::os::unix::fs::PermissionsExt;
    let outside = tempfile::tempdir().unwrap();
    let secret = outside.path().join("secret");
    std::fs::write(&secret, "s").unwrap();
    std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600)).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let fs = WorkFs::new(dir.path(), false);
    std::os::unix::fs::symlink(&secret, dir.path().join("s")).unwrap();
    assert!(
      call(
        &fs,
        "setattr",
        json!({"path": "/s", "attr": {"mode": 0o777}})
      )
      .is_ok()
    );
    let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&secret), 0o600, "the link's target untouched");
    // Swapped under it, many times over, while it changes modes.
    let f = dir.path().join("f");
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let racer = {
      let (f, secret, stop) = (f.clone(), secret.clone(), stop.clone());
      std::thread::spawn(move || {
        while !stop.load(Ordering::Relaxed) {
          let _ = std::fs::remove_file(&f);
          let _ = std::fs::write(&f, "x");
          // One that cannot be opened, too.
          let none = std::fs::Permissions::from_mode(0o000);
          let _ = std::fs::set_permissions(&f, none);
          let _ = std::fs::remove_file(&f);
          let _ = std::os::unix::fs::symlink(&secret, &f);
        }
      })
    };
    for _ in 0..2000 {
      let _ = call(
        &fs,
        "setattr",
        json!({"path": "/f", "attr": {"mode": 0o777}}),
      );
    }
    stop.store(true, Ordering::Relaxed);
    racer.join().unwrap();
    assert_eq!(mode(&secret), 0o600, "never chmod outside the folder");
    // A mode-000 file still changes mode (by its path descriptor, or its
    // name where there is none).
    let z = dir.path().join("z");
    std::fs::write(&z, "z").unwrap();
    std::fs::set_permissions(&z, std::fs::Permissions::from_mode(0o000)).unwrap();
    call(
      &fs,
      "setattr",
      json!({"path": "/z", "attr": {"mode": 0o640}}),
    )
    .unwrap();
    assert_eq!(mode(&z), 0o640);
    // A folder of mode 000, the same.
    let sub = dir.path().join("sub");
    std::fs::create_dir(&sub).unwrap();
    std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o000)).unwrap();
    let attr = json!({"mode": 0o750});
    call(&fs, "setattr", json!({"path": "/sub", "attr": attr})).unwrap();
    assert_eq!(mode(&sub), 0o750);
    // With its times too; its size, which needs it open, not.
    let none = || std::fs::Permissions::from_mode(0o000);
    #[cfg(target_vendor = "apple")]
    {
      std::fs::set_permissions(&z, none()).unwrap();
      let attr = json!({"mode": 0o640, "mtimeMs": 5000.0});
      call(&fs, "setattr", json!({"path": "/z", "attr": attr})).unwrap();
      let modified = std::fs::metadata(&z).unwrap().modified().unwrap();
      let since = modified.duration_since(std::time::UNIX_EPOCH).unwrap();
      assert_eq!((mode(&z), since.as_secs()), (0o640, 5));
    }
    std::fs::set_permissions(&z, none()).unwrap();
    let attr = json!({"mode": 0o640, "size": 0});
    assert!(call(&fs, "setattr", json!({"path": "/z", "attr": attr})).is_err());
    assert_eq!((mode(&z), std::fs::metadata(&z).unwrap().len()), (0, 1));
    // A FIFO: refused, at once.
    // `mkfifo` (rustix has no mknodat on Apple targets).
    let made = std::process::Command::new("mkfifo")
      .arg(dir.path().join("p"))
      .status()
      .unwrap();
    assert!(made.success());
    let t = std::time::Instant::now();
    assert!(call(&fs, "open", json!({"path": "/p", "read": true})).is_err());
    assert!(call(&fs, "open", json!({"path": "/p", "write": true})).is_err());
    assert!(call(&fs, "setattr", json!({"path": "/p", "attr": {"size": 0}})).is_err());
    assert!(t.elapsed() < std::time::Duration::from_secs(2));
  }

  #[test]
  fn links_are_never_followed_out_of_the_folder() {
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("secret"), "s").unwrap();
    let dir = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(outside.path(), dir.path().join("out")).unwrap();
    std::os::unix::fs::symlink(outside.path().join("secret"), dir.path().join("s")).unwrap();
    let fs = WorkFs::new(dir.path(), false);
    // A link is a link: its target is the guest's to resolve.
    let a = call(&fs, "getattr", json!({"path": "/out"})).unwrap();
    assert_eq!(a["type"], "symlink");
    assert_eq!(
      call(&fs, "readlink", json!({"path": "/s"})).unwrap(),
      json!(outside.path().join("secret").to_string_lossy())
    );
    // Walking through one, opening one, or writing beneath one fails.
    assert!(call(&fs, "getattr", json!({"path": "/out/secret"})).is_err());
    assert!(call(&fs, "readdir", json!({"path": "/out"})).is_err());
    assert!(call(&fs, "open", json!({"path": "/s", "read": true})).is_err());
    assert!(call(&fs, "create", json!({"path": "/out/new", "mode": 0o644})).is_err());
    assert!(call(&fs, "mkdir", json!({"path": "/out/d"})).is_err());
    assert!(call(&fs, "setattr", json!({"path": "/s", "attr": {"size": 0}})).is_err());
    assert!(call(&fs, "open", json!({"path": "/../x", "read": true})).is_err());
    assert_eq!(
      std::fs::read_to_string(outside.path().join("secret")).unwrap(),
      "s"
    );
    assert!(!outside.path().join("new").exists());
    // Removing the link removes the link.
    call(&fs, "remove", json!({"path": "/s"})).unwrap();
    assert!(outside.path().join("secret").exists());
  }

  #[test]
  fn a_read_only_folder_refuses_every_change() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a"), "x").unwrap();
    let fs = WorkFs::new(dir.path(), true);
    assert!(call(&fs, "open", json!({"path": "/a", "read": true})).is_ok());
    for (op, v) in [
      ("open", json!({"path": "/a", "read": true, "write": true})),
      ("create", json!({"path": "/b"})),
      ("mkdir", json!({"path": "/d"})),
      ("remove", json!({"path": "/a"})),
      ("rename", json!({"from": "/a", "to": "/c"})),
      ("symlink", json!({"path": "/l", "target": "a"})),
      ("setattr", json!({"path": "/a", "attr": {"size": 0}})),
    ] {
      assert_eq!(call(&fs, op, v), Err("EROFS"), "{op}");
    }
  }
}
