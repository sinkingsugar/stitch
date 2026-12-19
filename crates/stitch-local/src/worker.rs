//! The engine's side of the protocol: frames in, a model loaded and run,
//! frames out. In a worker process on desktops (`stitch internal
//! local-worker`: [`worker_main`]), on a thread of the app on iOS and
//! visionOS ([`crate::client::Conn::in_process`]): the same loop.

use std::collections::HashSet;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::engines::{self, ChatEngine, ChatOutcome, EngineEvent};
use crate::protocol::{self, ErrorKind, In, Limits, Out, Phase, read_frame, write_frame};

type Writer = Arc<Mutex<Box<dyn Write + Send>>>;

fn send(out: &Writer, msg: &Out) -> bool {
  let mut w = out
    .lock()
    .unwrap_or_else(std::sync::PoisonError::into_inner);
  write_frame(&mut *w, msg, &[]).is_ok()
}

/// Cancels, by request ID, as the reader hears them (also of a request
/// not started yet).
#[derive(Default)]
struct Cancels {
  ids: Mutex<HashSet<u64>>,
  /// The input closed: whatever runs stops.
  closed: AtomicBool,
}

impl Cancels {
  fn cancel(&self, id: u64) {
    self
      .ids
      .lock()
      .unwrap_or_else(std::sync::PoisonError::into_inner)
      .insert(id);
  }

  fn is(&self, id: u64) -> bool {
    self.closed.load(Ordering::SeqCst)
      || self
        .ids
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains(&id)
  }

  fn forget(&self, id: u64) {
    self
      .ids
      .lock()
      .unwrap_or_else(std::sync::PoisonError::into_inner)
      .remove(&id);
  }
}

/// Serves the protocol on `input` and `output` until the input ends or a
/// `shutdown` comes. Requests run one at a time; a `cancel` is heard while
/// one runs. The engine is freed before it returns (the in-process engine
/// on iOS and visionOS: its input closing is how it is stopped).
pub fn serve(input: impl Read + Send + 'static, output: impl Write + Send + 'static) {
  serve_with(input, output, None);
}

/// [`serve`], with what to do when the input ends without a `shutdown`
/// (the worker process: its node is gone), called on the reader's thread
/// while the engine may still be running.
fn serve_with(
  input: impl Read + Send + 'static,
  output: impl Write + Send + 'static,
  orphaned: Option<fn()>,
) {
  let out: Writer = Arc::new(Mutex::new(Box::new(output)));
  send(
    &out,
    &Out::Hello {
      protocol: protocol::PROTOCOL,
      engine: engines::LLAMA.into(),
      version: engines::LLAMA_VERSION.into(),
    },
  );
  let cancels = Arc::new(Cancels::default());
  let (tx, rx) = std::sync::mpsc::channel::<(In, Vec<Vec<u8>>)>();
  let reader = {
    let cancels = cancels.clone();
    let out = out.clone();
    std::thread::Builder::new()
      .name("local-engine-reader".into())
      .spawn(move || {
        let mut input = input;
        loop {
          match read_frame::<In>(&mut input, &Limits::DEFAULT) {
            Ok(Some((In::Cancel { id }, _))) => cancels.cancel(id),
            Ok(Some((In::Shutdown, blobs))) => {
              // A clean end: the loop frees the engine first. Nothing
              // after it is read.
              let _ = tx.send((In::Shutdown, blobs));
              break;
            }
            Ok(Some(frame)) => {
              if tx.send(frame).is_err() {
                break;
              }
            }
            Ok(None) => {
              if let Some(f) = orphaned {
                f();
              }
              break;
            }
            Err(e) => {
              send(
                &out,
                &Out::Error {
                  id: None,
                  kind: ErrorKind::Protocol,
                  message: e.to_string(),
                },
              );
              break;
            }
          }
        }
        cancels.closed.store(true, Ordering::SeqCst);
      })
      .ok()
  };

  let mut engine: Option<Box<dyn ChatEngine>> = None;
  let mut loaded_key: Option<String> = None;
  while let Ok((msg, blobs)) = rx.recv() {
    match msg {
      In::Load {
        key,
        engine: name,
        params,
      } => {
        engine = None;
        loaded_key = None;
        send(
          &out,
          &Out::Status {
            id: None,
            phase: Phase::Loading,
            progress: Some(0.0),
          },
        );
        let progress_out = out.clone();
        let mut last = -1.0f32;
        let loaded = engines::load(&name, &params, &mut |p| {
          if p - last >= 0.05 || p >= 1.0 {
            last = p;
            send(
              &progress_out,
              &Out::Status {
                id: None,
                phase: Phase::Loading,
                progress: Some(p),
              },
            );
          }
        });
        match loaded {
          Ok(e) => {
            let info = e.info();
            engine = Some(e);
            loaded_key = Some(key.clone());
            send(
              &out,
              &Out::Loaded {
                key,
                n_ctx: info.n_ctx,
                n_ctx_train: info.n_ctx_train,
                vision: info.vision,
                caps: info.caps,
              },
            );
          }
          Err(message) => {
            send(
              &out,
              &Out::Error {
                id: None,
                kind: ErrorKind::Load,
                message,
              },
            );
          }
        }
      }
      In::Chat { id, key, request } => {
        if loaded_key.as_deref() != Some(key.as_str()) {
          cancels.forget(id);
          send(
            &out,
            &Out::Error {
              id: Some(id),
              kind: ErrorKind::Engine,
              message: format!("`{key}` is not the model loaded"),
            },
          );
          continue;
        }
        let Some(e) = engine.as_mut() else {
          send(
            &out,
            &Out::Error {
              id: Some(id),
              kind: ErrorKind::Engine,
              message: "no model is loaded".into(),
            },
          );
          continue;
        };
        if cancels.is(id) {
          cancels.forget(id);
          send(&out, &Out::Stopped { id });
          continue;
        }
        let mut generating = false;
        let mut last = -1.0f32;
        let ev_out = out.clone();
        let stop = || cancels.is(id);
        let result = e.chat(
          &request,
          &blobs,
          &mut |ev| match ev {
            EngineEvent::Prefill(p) => {
              if p - last >= 0.05 || p >= 1.0 {
                last = p;
                send(
                  &ev_out,
                  &Out::Status {
                    id: Some(id),
                    phase: Phase::Prefill,
                    progress: Some(p),
                  },
                );
              }
            }
            EngineEvent::Delta(delta) => {
              if !generating {
                generating = true;
                send(
                  &ev_out,
                  &Out::Status {
                    id: Some(id),
                    phase: Phase::Generating,
                    progress: None,
                  },
                );
              }
              send(&ev_out, &Out::Delta { id, delta });
            }
          },
          &stop,
        );
        cancels.forget(id);
        let reply = match result {
          Ok(ChatOutcome::Done(message, usage)) => Out::Done { id, message, usage },
          Ok(ChatOutcome::Stopped) => Out::Stopped { id },
          Err(message) => Out::Error {
            id: Some(id),
            kind: ErrorKind::Request,
            message,
          },
        };
        send(&out, &reply);
      }
      In::Cancel { .. } => {}
      In::Unload => {
        engine = None;
        loaded_key = None;
        send(&out, &Out::Unloaded);
      }
      In::Shutdown => break,
    }
  }
  drop(engine);
  send(&out, &Out::Unloaded);
  drop(reader);
}

/// The worker process's entry (`stitch internal local-worker`): frames on
/// standard input and output. Returns its exit status.
///
/// Before anything of llama.cpp, CUDA or Metal runs: the frames get a
/// private copy of standard output, and standard output becomes standard
/// error, so nothing they print can corrupt a frame. On Linux its
/// `oom_score_adj` is 1000: under memory pressure the kernel's OOM killer
/// picks it before the node. That biases the choice; it is no isolation
/// from a kill of the whole cgroup (systemd's `OOMPolicy`, systemd-oomd).
/// It exits when its parent changes (the node died: checked every second)
/// or its input closes without a `shutdown`, with [`exit_now`]: never
/// through `exit()` while an engine is live. A `shutdown` (the node
/// stopping, an idle end, an unload) frees the engine first, then
/// returns.
#[cfg(unix)]
#[allow(unsafe_code)]
pub fn worker_main() -> i32 {
  use std::os::fd::FromRawFd;
  // SAFETY: plain descriptor calls on this process's own descriptors.
  let frames = unsafe {
    let fd = libc::dup(1);
    if fd < 0 || libc::dup2(2, 1) < 0 {
      eprintln!("local-worker: could not set its standard output aside");
      return 1;
    }
    std::fs::File::from_raw_fd(fd)
  };
  // Not PR_SET_PDEATHSIG: it fires when the parent's *thread* that
  // started the process ends (the node starts it from a pool thread that
  // ends when idle), which killed a healthy worker mid-answer. The parent
  // is watched below instead.
  #[cfg(target_os = "linux")]
  let _ = std::fs::write("/proc/self/oom_score_adj", "1000");
  // SAFETY: getppid has no preconditions.
  let parent = unsafe { libc::getppid() };
  if parent == 1 {
    return 0;
  }
  std::thread::Builder::new()
    .name("local-worker-parent".into())
    .spawn(move || {
      loop {
        std::thread::sleep(std::time::Duration::from_secs(1));
        // SAFETY: as above.
        if unsafe { libc::getppid() } != parent {
          exit_now();
        }
      }
    })
    .ok();
  serve_with(std::io::stdin(), frames, Some(exit_now));
  0
}

/// Ends the worker process at once, its node gone: `_exit`, not `exit`.
/// `exit` runs C++ static destructors and `atexit` handlers while the
/// engine may be mid-decode on another thread; ggml's Metal device
/// destructor then asserts that no residency set is left
/// (`ggml_metal_device_free`: `GGML_ASSERT([rsets->data count] == 0)`)
/// and aborts, leaving a crash report every time. Nothing needs tearing
/// down: the process's end frees its memory and GPU context. What was
/// written to standard error (the log) is flushed first; nobody reads the
/// frames any more.
#[cfg(unix)]
#[allow(unsafe_code)]
fn exit_now() {
  let _ = std::io::stderr().flush();
  // SAFETY: fflush(NULL) flushes C's streams (llama.cpp's log); _exit
  // ends the process without running anything else.
  unsafe {
    libc::fflush(std::ptr::null_mut());
    libc::_exit(0);
  }
}
