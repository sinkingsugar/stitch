//! The node's side of a connection to an engine: a worker process on
//! desktops, the same loop on a thread of the app on iOS and visionOS.
//! Frames go out through a blocking writer (short writes to a pipe) and
//! come back on a channel, read by a thread of their own.

use std::ffi::OsString;
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex};

use tokio::sync::mpsc;

use crate::protocol::{In, Limits, Out, read_frame, write_frame};

/// What the reader hears: a frame, or the end of the engine (why).
pub type Incoming = Result<(Out, Vec<Vec<u8>>), String>;

type SharedWriter = Arc<Mutex<Option<Box<dyn Write + Send>>>>;

/// Sends frames to an engine; cloned for a cancel sent from a dropped
/// request.
#[derive(Clone)]
pub struct Sender(SharedWriter);

impl Sender {
  /// Sends a frame; false when the engine is gone.
  pub fn send(&self, msg: &In, blobs: &[&[u8]]) -> bool {
    let mut w = self
      .0
      .lock()
      .unwrap_or_else(std::sync::PoisonError::into_inner);
    match w.as_mut() {
      Some(w) => write_frame(w, msg, blobs).is_ok(),
      None => false,
    }
  }
}

/// A live connection to an engine.
pub struct Conn {
  writer: SharedWriter,
  pub(crate) events: mpsc::UnboundedReceiver<Incoming>,
  child: Option<std::process::Child>,
  thread: Option<std::thread::JoinHandle<()>>,
}

impl std::fmt::Debug for Conn {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("Conn")
      .field("pid", &self.child.as_ref().map(std::process::Child::id))
      .finish()
  }
}

fn reader(
  mut r: impl std::io::Read + Send + 'static,
  tx: mpsc::UnboundedSender<Incoming>,
  what: String,
) {
  let _ = std::thread::Builder::new()
    .name("local-engine-conn".into())
    .spawn(move || {
      loop {
        match read_frame::<Out>(&mut r, &Limits::DEFAULT) {
          Ok(Some(frame)) => {
            if tx.send(Ok(frame)).is_err() {
              return;
            }
          }
          Ok(None) => {
            let _ = tx.send(Err(format!("{what} ended")));
            return;
          }
          Err(e) => {
            let _ = tx.send(Err(format!("{what}: {e}")));
            return;
          }
        }
      }
    });
}

impl Conn {
  /// Starts a worker process: `program` with `args`, its standard error
  /// appended to `log`.
  #[cfg(unix)]
  pub fn process(program: &Path, args: &[OsString], log: &Path) -> std::io::Result<Conn> {
    use std::process::{Command, Stdio};
    if let Some(dir) = log.parent() {
      std::fs::create_dir_all(dir)?;
    }
    let err = std::fs::OpenOptions::new()
      .create(true)
      .append(true)
      .open(log)?;
    let mut child = Command::new(program)
      .args(args)
      // llama.cpp's own log (placement, buffers) goes to the worker's log.
      .env("STITCH_LLAMA_LOG", "1")
      .stdin(Stdio::piped())
      .stdout(Stdio::piped())
      .stderr(Stdio::from(err))
      .spawn()?;
    let stdin = child.stdin.take().expect("piped");
    let stdout = child.stdout.take().expect("piped");
    let (tx, rx) = mpsc::unbounded_channel();
    reader(stdout, tx, "the local engine's process".into());
    Ok(Conn {
      writer: Arc::new(Mutex::new(Some(Box::new(stdin)))),
      events: rx,
      child: Some(child),
      thread: None,
    })
  }

  /// Runs the engine's loop on a thread of this process (iOS and
  /// visionOS, which cannot start processes), over a pair of pipes.
  #[cfg(unix)]
  #[allow(unsafe_code)]
  pub fn in_process() -> std::io::Result<Conn> {
    use std::os::fd::FromRawFd;
    let pipe = || -> std::io::Result<(std::fs::File, std::fs::File)> {
      let mut fds = [0; 2];
      // SAFETY: pipe() fills two descriptors this process then owns.
      if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
      }
      // SAFETY: fresh descriptors, owned from here on.
      Ok(unsafe {
        (
          std::fs::File::from_raw_fd(fds[0]),
          std::fs::File::from_raw_fd(fds[1]),
        )
      })
    };
    let (to_engine_r, to_engine_w) = pipe()?;
    let (from_engine_r, from_engine_w) = pipe()?;
    let thread = std::thread::Builder::new()
      .name("local-engine".into())
      .spawn(move || crate::worker::serve(to_engine_r, from_engine_w))?;
    let (tx, rx) = mpsc::unbounded_channel();
    reader(from_engine_r, tx, "the local engine".into());
    Ok(Conn {
      writer: Arc::new(Mutex::new(Some(Box::new(to_engine_w)))),
      events: rx,
      child: None,
      thread: Some(thread),
    })
  }

  /// Sends a frame; false when the engine is gone.
  pub fn send(&self, msg: &In, blobs: &[&[u8]]) -> bool {
    self.sender().send(msg, blobs)
  }

  pub fn sender(&self) -> Sender {
    Sender(self.writer.clone())
  }

  /// The next frame from the engine (or its end).
  pub async fn recv(&mut self) -> Option<Incoming> {
    self.events.recv().await
  }

  /// Whether this is a process (it can be killed).
  pub fn is_process(&self) -> bool {
    self.child.is_some()
  }

  /// The process's exit, if it ended (`None`: still running, or a thread).
  pub fn exit_status(&mut self) -> Option<String> {
    self.exit().map(|e| e.why)
  }

  /// The process's end, described and judged, if it ended.
  pub fn exit(&mut self) -> Option<Exit> {
    let child = self.child.as_mut()?;
    match child.try_wait() {
      Ok(Some(s)) => Some(Exit {
        why: describe(s),
        crash: is_crash(s),
      }),
      _ => None,
    }
  }

  /// Ends it: asks it to shut down and closes its input; a process that
  /// has not ended within `grace` is killed. A thread is waited for (its
  /// engine stops after the decode under way).
  pub fn close(mut self, grace: std::time::Duration) -> Option<String> {
    self.send(&In::Shutdown, &[]);
    self
      .writer
      .lock()
      .unwrap_or_else(std::sync::PoisonError::into_inner)
      .take();
    if let Some(mut child) = self.child.take() {
      let deadline = std::time::Instant::now() + grace;
      loop {
        if let Ok(Some(s)) = child.try_wait() {
          return Some(describe(s));
        }
        if std::time::Instant::now() >= deadline {
          let _ = child.kill();
          return child.wait().ok().map(describe);
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
      }
    }
    if let Some(t) = self.thread.take() {
      let _ = t.join();
    }
    None
  }

  /// Kills a process at once (a cancel it did not hear).
  pub fn kill(&mut self) {
    if let Some(child) = self.child.as_mut() {
      let _ = child.kill();
      let _ = child.wait();
    }
  }
}

impl Drop for Conn {
  fn drop(&mut self) {
    self
      .writer
      .lock()
      .unwrap_or_else(std::sync::PoisonError::into_inner)
      .take();
    if let Some(mut child) = self.child.take() {
      let _ = child.kill();
      let _ = child.wait();
    }
  }
}

/// How a worker process ended, as its node saw it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Exit {
  pub why: String,
  /// Whether it counts against its load (design §2.36, the quarantine):
  /// an abort, a crash, a kill (the kernel's for memory) or a failed
  /// exit. A clean exit is not; nor is a stop asked from outside the node
  /// (SIGTERM, SIGINT, SIGHUP, SIGQUIT: a service manager stopping the
  /// node's whole group, Ctrl-C in the node's terminal).
  pub crash: bool,
}

fn is_crash(s: std::process::ExitStatus) -> bool {
  #[cfg(unix)]
  {
    use std::os::unix::process::ExitStatusExt;
    if let Some(sig) = s.signal() {
      return !matches!(
        sig,
        libc::SIGTERM | libc::SIGINT | libc::SIGHUP | libc::SIGQUIT
      );
    }
  }
  !s.success()
}

fn describe(s: std::process::ExitStatus) -> String {
  #[cfg(unix)]
  {
    use std::os::unix::process::ExitStatusExt;
    if let Some(sig) = s.signal() {
      let name = match sig {
        libc::SIGABRT => "SIGABRT (an abort: llama.cpp gave up)",
        libc::SIGKILL => "SIGKILL (killed, perhaps by the kernel for memory)",
        libc::SIGSEGV => "SIGSEGV (a crash)",
        libc::SIGBUS => "SIGBUS (a crash)",
        _ => "a signal",
      };
      return format!("signal {sig}, {name}");
    }
  }
  match s.code() {
    Some(c) => format!("exit status {c}"),
    None => "an unknown end".into(),
  }
}
