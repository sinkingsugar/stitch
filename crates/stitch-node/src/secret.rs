//! The OS keychain, for provider keys and OAuth tokens: native stores via
//! `keyring-core` on desktop; on iOS and visionOS, which they do not
//! cover, the data protection keychain through Security.framework, on this
//! device only and readable after the first unlock (background refresh runs
//! while the phone is locked).

use std::path::Path;

/// The keychain cannot be reached: not the same as an entry that is not
/// there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Unavailable {
  /// It refused, or there is none (locked, no secret service).
  Refused,
  /// It does not answer: an entry may well be there.
  #[cfg_attr(mobile, allow(dead_code))]
  Unanswered,
}

/// What makes a data directory's entries its own, put in their account
/// names: a hash of its path, so a second node on the machine, or a test,
/// never reads another's. None on iOS and visionOS: the app has one data
/// directory, and its path changes when the app is reinstalled or updated.
pub(crate) fn scope(data: &Path) -> std::io::Result<Option<String>> {
  if cfg!(mobile) {
    return Ok(None);
  }
  let canonical = std::fs::canonicalize(data)?;
  Ok(Some(
    blake3::hash(canonical.to_string_lossy().as_bytes()).to_string(),
  ))
}

/// The keychain's calls block (on Linux, on a secret service that may never
/// answer: one the bus starts and that hangs, a prompt nobody sees), and
/// async code all over the node makes them. A tokio worker blocked in one
/// may be the one that polled the sockets, and no other is woken to do it:
/// the node then reads nothing until the call returns (issue vqfb: a `y`
/// typed in the TUI, never read). So one thread makes the calls, in order,
/// and who asks waits a bounded time, its worker given up meanwhile.
#[cfg(not(mobile))]
mod bounded {
  use std::panic::{AssertUnwindSafe, catch_unwind};
  use std::sync::atomic::{AtomicBool, Ordering};
  use std::sync::{Arc, Mutex, mpsc};
  use std::time::Duration;

  use super::Unavailable;

  type Job = Box<dyn FnOnce() + Send>;

  pub(super) struct Calls {
    limit: Duration,
    /// To the thread; `None` when it could not be started.
    jobs: Option<mpsc::Sender<Job>>,
    /// A call went past the limit, and none has returned since.
    hung: Arc<Mutex<bool>>,
  }

  impl Calls {
    pub(super) fn new(limit: Duration) -> Calls {
      let (jobs, todo) = mpsc::channel::<Job>();
      let hung = Arc::new(Mutex::new(false));
      let still = hung.clone();
      let thread = std::thread::Builder::new()
        .name("keychain".into())
        .spawn(move || {
          for job in todo {
            // One that panics is Unavailable to who asked, no more.
            let _ = catch_unwind(AssertUnwindSafe(job));
            if std::mem::take(&mut *still.lock().expect("hung lock")) {
              eprintln!("keychain: it answers again");
            }
          }
        });
      Calls {
        limit,
        jobs: thread.is_ok().then_some(jobs),
        hung,
      }
    }

    /// `f`'s result, waited for up to the limit; at once `Unanswered`
    /// while a call that went past it is out. An `f` given up on before
    /// its turn never runs; one that began goes on, its result dropped.
    pub(super) fn call<T: Send + 'static>(
      &self,
      f: impl FnOnce() -> Result<T, Unavailable> + Send + 'static,
    ) -> Result<T, Unavailable> {
      if *self.hung.lock().expect("hung lock") {
        return Err(Unavailable::Unanswered);
      }
      let given_up = Arc::new(AtomicBool::new(false));
      let skip = given_up.clone();
      let got = self.run(move || {
        if skip.load(Ordering::SeqCst) {
          return Err(Unavailable::Unanswered);
        }
        f()
      });
      if got.is_none() {
        given_up.store(true, Ordering::SeqCst);
      }
      got.unwrap_or(Err(Unavailable::Unanswered))
    }

    /// `f` run in its turn however long that takes (a deletion: what was
    /// removed must not come back, nor a write still out land after it),
    /// waited for as `call` does.
    pub(super) fn surely(&self, f: impl FnOnce() + Send + 'static) {
      if *self.hung.lock().expect("hung lock") {
        if let Some(jobs) = &self.jobs {
          let _ = jobs.send(Box::new(f));
        }
        return;
      }
      let _ = self.run(move || {
        f();
        Ok(())
      });
    }

    /// `None` past the limit.
    fn run<T: Send + 'static>(
      &self,
      f: impl FnOnce() -> Result<T, Unavailable> + Send + 'static,
    ) -> Option<Result<T, Unavailable>> {
      let (tx, rx) = mpsc::channel();
      let job: Job = Box::new(move || {
        let _ = tx.send(f());
      });
      if self.jobs.as_ref().is_none_or(|j| j.send(job).is_err()) {
        return Some(Err(Unavailable::Refused));
      }
      match off_the_worker(|| rx.recv_timeout(self.limit)) {
        Ok(r) => Some(r),
        // It panicked.
        Err(mpsc::RecvTimeoutError::Disconnected) => Some(Err(Unavailable::Refused)),
        Err(mpsc::RecvTimeoutError::Timeout) => {
          // The thread sends, then clears `hung`: with the lock held, a
          // result not here yet is cleared after this.
          let mut hung = self.hung.lock().expect("hung lock");
          if let Ok(r) = rx.try_recv() {
            return Some(r);
          }
          if !std::mem::replace(&mut *hung, true) {
            eprintln!(
              "keychain: no answer within {:?}: done without until it answers",
              self.limit
            );
          }
          None
        }
      }
    }
  }

  /// Runs what blocks with the runtime's worker given up, when on one.
  fn off_the_worker<T>(f: impl FnOnce() -> T) -> T {
    use tokio::runtime::{Handle, RuntimeFlavor};
    match Handle::try_current() {
      Ok(h) if h.runtime_flavor() == RuntimeFlavor::MultiThread => tokio::task::block_in_place(f),
      // No runtime, or one of a single thread, where it would panic.
      _ => f(),
    }
  }

  #[cfg(test)]
  mod tests {
    use std::time::Instant;

    use super::*;

    const LIMIT: Duration = Duration::from_millis(200);

    fn until(f: impl Fn() -> bool) {
      let start = Instant::now();
      while !f() {
        assert!(start.elapsed() < Duration::from_secs(20));
        std::thread::sleep(Duration::from_millis(5));
      }
    }

    #[test]
    fn a_call_that_hangs_is_given_up_and_the_next_ones_at_once_until_it_returns() {
      let calls = Calls::new(LIMIT);
      assert_eq!(calls.call(|| Ok(1)), Ok(1));
      assert_eq!(
        calls.call(|| Err::<(), _>(Unavailable::Refused)),
        Err(Unavailable::Refused)
      );
      let (go, wait) = mpsc::channel::<()>();
      let began = Instant::now();
      let r = calls.call(move || {
        let _ = wait.recv();
        Ok(2)
      });
      assert_eq!(r, Err(Unavailable::Unanswered));
      assert!(began.elapsed() >= LIMIT);
      // Not even tried: they would wait behind it.
      let ran = Arc::new(AtomicBool::new(false));
      for _ in 0..100 {
        let ran = ran.clone();
        let r = calls.call(move || {
          ran.store(true, Ordering::SeqCst);
          Ok(())
        });
        assert_eq!(r, Err(Unavailable::Unanswered));
      }
      // A deletion waits its turn, and is not lost.
      let deleted = Arc::new(AtomicBool::new(false));
      let d = deleted.clone();
      calls.surely(move || d.store(true, Ordering::SeqCst));
      assert!(!deleted.load(Ordering::SeqCst));
      go.send(()).unwrap();
      until(|| deleted.load(Ordering::SeqCst));
      until(|| calls.call(|| Ok(3)) == Ok(3));
      assert!(!ran.load(Ordering::SeqCst));
    }

    #[test]
    fn a_call_that_panics_ends_only_itself() {
      let calls = Calls::new(LIMIT);
      assert_eq!(
        calls.call(|| -> Result<(), _> { panic!("the store's lock") }),
        Err(Unavailable::Refused)
      );
      assert_eq!(calls.call(|| Ok(1)), Ok(1));
    }

    /// The only worker asks a keychain that hangs: what else the runtime
    /// has to do (timers, sockets) goes on meanwhile.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn a_runtime_goes_on_while_a_call_hangs() {
      let calls = Arc::new(Calls::new(Duration::from_secs(20)));
      let (go, wait) = mpsc::channel::<()>();
      let asked = tokio::spawn({
        let calls = calls.clone();
        async move {
          calls.call(move || {
            let _ = wait.recv();
            Ok(1)
          })
        }
      });
      tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        go.send(()).unwrap();
      })
      .await
      .unwrap();
      assert_eq!(asked.await.unwrap(), Ok(1));
    }

    #[tokio::test]
    async fn a_runtime_of_one_thread_may_ask() {
      assert_eq!(Calls::new(LIMIT).call(|| Ok(1)), Ok(1));
    }
  }
}

#[cfg(not(mobile))]
mod imp {
  use std::sync::LazyLock;
  use std::time::Duration;

  use super::Unavailable;
  use super::bounded::Calls;

  /// How long an answer is waited for: a keychain in use answers in
  /// milliseconds.
  static CALLS: LazyLock<Calls> = LazyLock::new(|| Calls::new(Duration::from_secs(10)));

  // Like keyring 4, initialize once, on the bounded worker. Use the store
  // directly rather than registering a process-wide default.
  static STORE: LazyLock<keyring_core::Result<std::sync::Arc<keyring_core::CredentialStore>>> =
    LazyLock::new(|| {
      #[cfg(target_os = "macos")]
      use apple_native_keyring_store::keychain::Store;
      #[cfg(windows)]
      use windows_native_keyring_store::Store;
      #[cfg(all(unix, not(any(target_os = "macos", target_os = "android"))))]
      use zbus_secret_service_keyring_store::Store;

      #[cfg(any(windows, all(unix, not(target_os = "android"))))]
      return Ok(Store::new()?);
      #[cfg(not(any(windows, all(unix, not(target_os = "android")))))]
      Err(keyring_core::Error::NoDefaultStore)
    });

  fn entry(service: &str, account: &str) -> Result<keyring_core::Entry, Unavailable> {
    // Store 1 wrote UTF-8 passwords as binary. Keep its MIME type, default
    // collection and service/username lookup (no target or application).
    #[cfg(all(unix, not(any(target_os = "macos", target_os = "android"))))]
    let modifiers = Some(std::collections::HashMap::from([(
      "password-content-type",
      "application/octet-stream",
    )]));
    #[cfg(not(all(unix, not(any(target_os = "macos", target_os = "android")))))]
    let modifiers = None;
    STORE
      .as_ref()
      .map_err(|_| Unavailable::Refused)?
      .build(service, account, modifiers.as_ref())
      .map_err(|_| Unavailable::Refused)
  }

  pub(crate) fn get(service: &str, account: &str) -> Result<Option<String>, Unavailable> {
    let (service, account) = (service.to_owned(), account.to_owned());
    CALLS.call(move || match entry(&service, &account)?.get_password() {
      Ok(s) => Ok(Some(s)),
      Err(keyring_core::Error::NoEntry) => Ok(None),
      Err(_) => Err(Unavailable::Refused),
    })
  }

  /// Not saved when it says so; one given up on (`Unanswered`) may be
  /// written later all the same, so who asked keeps the value where it is
  /// looked for first.
  pub(crate) fn set(service: &str, account: &str, secret: &str) -> Result<(), Unavailable> {
    let (service, account) = (service.to_owned(), account.to_owned());
    let secret = secret.to_owned();
    CALLS.call(move || {
      entry(&service, &account)?
        .set_password(&secret)
        .map_err(|_| Unavailable::Refused)
    })
  }

  pub(crate) fn delete(service: &str, account: &str) {
    let (service, account) = (service.to_owned(), account.to_owned());
    CALLS.surely(move || {
      if let Ok(e) = entry(&service, &account) {
        let _ = e.delete_credential();
      }
    });
  }
}

#[cfg(mobile)]
mod imp {
  use super::Unavailable;
  use security_framework::access_control::{ProtectionMode, SecAccessControl};
  use security_framework::passwords::{
    PasswordOptions, delete_generic_password, generic_password, set_generic_password_options,
  };

  const NOT_FOUND: i32 = -25300; // errSecItemNotFound

  pub(crate) fn get(service: &str, account: &str) -> Result<Option<String>, Unavailable> {
    match generic_password(PasswordOptions::new_generic_password(service, account)) {
      Ok(bytes) => String::from_utf8(bytes)
        .map(Some)
        .map_err(|_| Unavailable::Refused),
      Err(e) if e.code() == NOT_FOUND => Ok(None),
      Err(_) => Err(Unavailable::Refused),
    }
  }

  pub(crate) fn set(service: &str, account: &str, secret: &str) -> Result<(), Unavailable> {
    // Replaced whole: an update would match on the protection too.
    delete(service, account);
    let mut options = PasswordOptions::new_generic_password(service, account);
    let protection = SecAccessControl::create_with_protection(
      Some(ProtectionMode::AccessibleAfterFirstUnlockThisDeviceOnly),
      0,
    )
    .map_err(|_| Unavailable::Refused)?;
    options.set_access_control(protection);
    set_generic_password_options(secret.as_bytes(), options).map_err(|_| Unavailable::Refused)
  }

  pub(crate) fn delete(service: &str, account: &str) {
    let _ = delete_generic_password(service, account);
  }
}

pub(crate) use imp::{delete, get, set};
