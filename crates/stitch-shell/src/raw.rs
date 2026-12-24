//! Raw pseudo-terminal backed by [`crate::spawn`] (`posix_spawn` + optional
//! shell helper), with no session rc or terminal emulator.
//!
//! Used by `stitch-node` to back `otter-shell`'s `Shell.Open` on macOS without
//! calling `fork()` / `forkpty()` in the multithreaded node process (which
//! links Network.framework and would otherwise crash children via
//! `nw_settings_child_has_forked`).

#![allow(unsafe_code)]
#![cfg_attr(
  not(any(target_os = "macos", target_os = "linux")),
  allow(dead_code, unused_imports)
)]

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use pty_process::Size;

use crate::sandbox::Sandbox;
use crate::session::Error;
use crate::spawn::{self, Spawn};

const STARTUP: Duration = Duration::from_secs(10);
const POLL_SLICE_MS: libc::c_int = 50;

/// Configuration for [`RawPty::spawn`].
pub struct RawPtyConfig {
  pub program: OsString,
  pub args: Vec<OsString>,
  /// Full environment passed to the child.
  pub env: BTreeMap<OsString, OsString>,
  pub cwd: PathBuf,
  pub rows: u16,
  pub cols: u16,
  pub helper: Option<PathBuf>,
  pub sandbox: Option<Sandbox>,
}

/// Outcome of one [`RawPty::read_into`] call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RawRead {
  Data(usize),
  Ended,
  Retry,
}

/// Outcome of a failed [`RawPty::write_all`] call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RawWriteError {
  Closed,
  Cancelled,
  Other(String),
}

/// A live PTY child started with `posix_spawn` (and optional shell helper).
pub struct RawPty {
  master: OwnedFd,
  pid: libc::pid_t,
  reaped: Arc<AtomicBool>,
  closed: AtomicBool,
  exit_code: Arc<Mutex<Option<i64>>>,
}

impl RawPty {
  /// Allocates a PTY (retrying macOS `EREDRIVEOPEN`) and spawns `cfg.program`
  /// without calling `fork()` in this process.
  pub async fn spawn(cfg: RawPtyConfig) -> Result<RawPty, Error> {
    if !crate::CAN_SPAWN {
      return Err(Error::Startup(
        "this system does not let Stitch start local programs".into(),
      ));
    }
    let crate::pty::Opened { pty, pts, tty } = crate::pty::open().await?;
    pty.resize(Size::new(cfg.rows, cfg.cols))?;
    let master = rustix::io::fcntl_dupfd_cloexec(pty.as_fd(), 0).map_err(io::Error::from)?;
    drop(pty);
    let program_label = cfg.program.to_string_lossy().into_owned();
    let spec = Spawn {
      program: cfg.program,
      args: cfg.args,
      env: cfg.env,
      cwd: cfg.cwd,
      tty,
      helper: cfg.helper,
      sandbox: cfg.sandbox,
      scope: crate::scope::Scope::Disabled,
    };
    let child = match tokio::time::timeout(
      STARTUP,
      tokio::task::spawn_blocking(move || spawn::spawn(&spec)),
    )
    .await
    {
      Ok(Ok(started)) => started?,
      Ok(Err(e)) => return Err(Error::Io(io::Error::other(e))),
      Err(_) => {
        return Err(Error::Startup(format!(
          "{program_label} was not started within {STARTUP:?} (the shell helper did not answer)"
        )));
      }
    };
    drop(pts);
    let pid = child.id();
    let reaped = child.reaped();
    let exit_code: Arc<Mutex<Option<i64>>> = Arc::new(Mutex::new(None));
    let exit_store = exit_code.clone();
    let _ = std::thread::Builder::new()
      .name("stitch-raw-pty-reap".into())
      .spawn(move || {
        if let Ok(status) = child.wait_blocking() {
          let code = status
            .code()
            .map(i64::from)
            .or_else(|| status.signal().map(|sig| 128 + i64::from(sig)));
          if let Ok(mut guard) = exit_store.lock() {
            *guard = code;
          }
        }
      });
    Ok(RawPty {
      master,
      pid,
      reaped,
      closed: AtomicBool::new(false),
      exit_code,
    })
  }

  /// Waits briefly for data on the master fd and reads what is available.
  pub fn read_into(&self, buf: &mut [u8]) -> RawRead {
    if self.closed.load(Ordering::Acquire) {
      return RawRead::Ended;
    }
    let fd = self.master.as_raw_fd();
    let mut pfd = libc::pollfd {
      fd,
      events: libc::POLLIN,
      revents: 0,
    };
    // SAFETY: `pfd` points to one valid `pollfd` struct.
    let rc = unsafe { libc::poll(&mut pfd, 1, POLL_SLICE_MS) };
    if self.closed.load(Ordering::Acquire) {
      return RawRead::Ended;
    }
    if rc == 0 {
      return if self.reaped.load(Ordering::Acquire) {
        RawRead::Ended
      } else {
        RawRead::Retry
      };
    }
    if rc < 0 {
      let e = io::Error::last_os_error();
      return if e.kind() == io::ErrorKind::Interrupted {
        RawRead::Retry
      } else {
        RawRead::Ended
      };
    }
    // SAFETY: `buf` is valid for `buf.len()` bytes; `fd` stays open until Drop.
    let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
    if n > 0 {
      return RawRead::Data(n as usize);
    }
    if n == 0 {
      return RawRead::Ended;
    }
    let e = io::Error::last_os_error();
    match e.kind() {
      io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted => {
        if (pfd.revents & libc::POLLHUP) != 0 && (pfd.revents & libc::POLLIN) == 0 {
          RawRead::Ended
        } else {
          RawRead::Retry
        }
      }
      // Linux returns EIO on the PTY master once the slave side closes.
      _ => RawRead::Ended,
    }
  }

  /// Writes all of `data` in non-blocking poll slices, honouring `cancelled`
  /// and `close`.
  pub fn write_all(&self, data: &[u8], cancelled: &dyn Fn() -> bool) -> Result<(), RawWriteError> {
    let fd = self.master.as_raw_fd();
    let mut off = 0;
    while off < data.len() {
      if self.closed.load(Ordering::Acquire) {
        return Err(RawWriteError::Closed);
      }
      if cancelled() {
        return Err(RawWriteError::Cancelled);
      }
      let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLOUT,
        revents: 0,
      };
      // SAFETY: `pfd` points to one valid `pollfd` struct.
      let rc = unsafe { libc::poll(&mut pfd, 1, POLL_SLICE_MS) };
      if rc == 0 {
        continue;
      }
      if rc < 0 {
        let e = io::Error::last_os_error();
        if e.kind() == io::ErrorKind::Interrupted {
          continue;
        }
        return Err(RawWriteError::Other(e.to_string()));
      }
      if (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0
        && (pfd.revents & libc::POLLOUT) == 0
      {
        return Err(RawWriteError::Closed);
      }
      let slice = &data[off..];
      // SAFETY: `slice` is valid for `slice.len()` bytes.
      let n = unsafe { libc::write(fd, slice.as_ptr().cast(), slice.len()) };
      if n > 0 {
        off += n as usize;
        continue;
      }
      if n == 0 {
        return Err(RawWriteError::Closed);
      }
      let e = io::Error::last_os_error();
      match e.kind() {
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted => continue,
        io::ErrorKind::BrokenPipe => return Err(RawWriteError::Closed),
        _ if e.raw_os_error() == Some(libc::EIO) => return Err(RawWriteError::Closed),
        _ => return Err(RawWriteError::Other(e.to_string())),
      }
    }
    Ok(())
  }

  /// Resizes the PTY window.
  pub fn resize(&self, rows: u16, cols: u16) -> io::Result<()> {
    rustix::termios::tcsetwinsize(
      &self.master,
      rustix::termios::Winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
      },
    )
    .map_err(io::Error::from)
  }

  /// Signals the child process group to terminate. Idempotent.
  pub fn close(&self) {
    if self.closed.swap(true, Ordering::AcqRel) {
      return;
    }
    if self.pid > 0 && !self.reaped.load(Ordering::Acquire) {
      // SAFETY: signalling our own session leader's process group before reap.
      unsafe {
        libc::kill(-self.pid, libc::SIGHUP);
        libc::kill(-self.pid, libc::SIGTERM);
      }
    }
  }

  /// The child's exit code once reaped, if known.
  pub fn exit_code(&self) -> Option<i64> {
    self.exit_code.lock().ok().and_then(|g| *g)
  }
}

impl Drop for RawPty {
  fn drop(&mut self) {
    self.close();
  }
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
  use super::*;

  #[tokio::test]
  async fn raw_pty_runs_and_reads_output_and_exit_code() {
    let mut env: BTreeMap<OsString, OsString> = std::env::vars_os().collect();
    env.insert("TERM".into(), "dumb".into());
    let pty = RawPty::spawn(RawPtyConfig {
      program: "/bin/sh".into(),
      args: vec!["-c".into(), "printf 'hello-raw-pty\\n'; exit 7".into()],
      env,
      cwd: std::env::temp_dir(),
      rows: 24,
      cols: 80,
      helper: None,
      sandbox: None,
    })
    .await
    .unwrap();
    pty.resize(30, 100).unwrap();
    let mut got = Vec::new();
    let mut buf = [0u8; 256];
    for _ in 0..100 {
      match pty.read_into(&mut buf) {
        RawRead::Data(n) => got.extend_from_slice(&buf[..n]),
        RawRead::Retry => continue,
        RawRead::Ended => break,
      }
    }
    let text = String::from_utf8_lossy(&got);
    assert!(text.contains("hello-raw-pty"), "output was {text:?}");
    for _ in 0..40 {
      if pty.exit_code().is_some() {
        break;
      }
      tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(pty.exit_code(), Some(7));
  }
}
