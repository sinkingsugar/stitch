//! The node's local manager (design §2.36): one engine connection, one
//! model loaded and one generation at a time, started when a request
//! needs it and ended when idle; a fair queue (interactive work first);
//! crashes as errors, and a model whose load keeps crashing quarantined.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::Notify;

use crate::client::Conn;
use crate::protocol::{
  ChatRequest, Delta, ErrorKind, FinalMessage, In, Out, PROTOCOL, Phase, Usage,
};

/// A load, as the manager asks for it.
#[derive(Clone, Debug, PartialEq)]
pub struct Spec {
  /// The model's name (`local/<name>`).
  pub name: String,
  /// The load's fingerprint (files, engine, parameters): a different key
  /// is another load; crashes are counted by it.
  pub key: String,
  pub engine: String,
  pub params: Value,
}

/// Who asks: interactive work goes first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Priority {
  Interactive = 0,
  Background = 1,
}

/// What a request streams to its caller.
#[derive(Clone, Debug, PartialEq)]
pub enum Update {
  /// Transient: queued, loading, reading the prompt.
  Status(String),
  Delta(Delta),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Answer {
  pub message: FinalMessage,
  pub usage: Usage,
  /// The loaded context.
  pub n_ctx: u32,
}

#[derive(Debug, thiserror::Error)]
pub enum LocalError {
  #[error("local models are paused while the app is in the background")]
  Suspended,
  #[error(
    "local model `{0}` is quarantined: its engine crashed twice loading or answering with these settings; \
     change its manifest or run `stitch model local retry {0}`"
  )]
  Quarantined(String),
  #[error("local model `{0}` is not loaded, and background work does not load it")]
  NotLoaded(String),
  #[error("local model `{0}` was needed by a conversation: this background work gave way to it")]
  Preempted(String),
  #[error("local model `{name}` did not load: {why}")]
  Load { name: String, why: String },
  #[error("the local engine stopped ({0}); the next request starts it again")]
  Crashed(String),
  #[error("the local model failed: {0}")]
  Request(String),
  #[error("the local engine could not start: {0}")]
  Spawn(String),
  #[error("the local engine speaks protocol {0}, this node {PROTOCOL}")]
  Protocol(u32),
}

/// Starts an engine connection.
pub type Spawner = Arc<dyn Fn() -> std::io::Result<Conn> + Send + Sync>;

/// Crash counts by load, kept in a file so they outlive the node.
///
/// A worker process's crash is counted when the node sees it die (its
/// exit status, while the node lives), never from a marker: the node's
/// own death (killed, out of memory, a panic, power lost) while a worker
/// loads or answers its first request is no crash of that load. Only the
/// engine in the app's process (iOS, visionOS), whose abort ends the app,
/// leaves a marker across launches.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Book {
  #[serde(default)]
  crashes: BTreeMap<String, u32>,
  /// An in-process load under way and not yet proven (no answer since):
  /// a launch that finds it counts a crash. (Named anew: the marker that
  /// builds before wrote for worker processes too, `pending`, is
  /// ignored.)
  #[serde(default, rename = "in_process_pending")]
  pending: Option<String>,
}

/// Crashes in a row that quarantine a load.
pub const QUARANTINE_AFTER: u32 = 2;

struct Store {
  path: PathBuf,
  book: Mutex<Book>,
}

impl Store {
  fn open(path: PathBuf) -> Store {
    let mut book: Book = std::fs::read(&path)
      .ok()
      .and_then(|b| serde_json::from_slice(&b).ok())
      .unwrap_or_default();
    // A load that was never proven: the process ended with it under way.
    if let Some(key) = book.pending.take() {
      *book.crashes.entry(key).or_default() += 1;
    }
    let s = Store {
      path,
      book: Mutex::new(book),
    };
    s.save();
    s
  }

  fn with<T>(&self, f: impl FnOnce(&mut Book) -> T) -> T {
    let mut b = self
      .book
      .lock()
      .unwrap_or_else(std::sync::PoisonError::into_inner);
    f(&mut b)
  }

  fn save(&self) {
    let json = self.with(|b| serde_json::to_vec_pretty(b).unwrap_or_default());
    if let Some(dir) = self.path.parent() {
      let _ = std::fs::create_dir_all(dir);
    }
    let tmp = self.path.with_extension("tmp");
    if std::fs::write(&tmp, json).is_ok() {
      let _ = std::fs::rename(&tmp, &self.path);
    }
  }

  fn quarantined(&self, key: &str) -> bool {
    self.with(|b| b.crashes.get(key).copied().unwrap_or(0) >= QUARANTINE_AFTER)
  }

  fn pending(&self, key: &str) {
    self.with(|b| b.pending = Some(key.to_owned()));
    self.save();
  }

  fn proven(&self, key: &str) {
    let changed = self.with(|b| {
      let was = b.pending.is_some() || b.crashes.contains_key(key);
      b.pending = None;
      b.crashes.remove(key);
      was
    });
    if changed {
      self.save();
    }
  }

  /// The load under way ended without a crash (a clean close, a load or
  /// request error, a stop): its marker goes; its earlier crashes stay.
  fn settled(&self) {
    if self.with(|b| b.pending.take().is_some()) {
      self.save();
    }
  }

  fn crashed(&self, key: &str) {
    self.with(|b| {
      b.pending = None;
      *b.crashes.entry(key.to_owned()).or_default() += 1;
    });
    self.save();
  }

  /// Lifts the quarantine of `name`'s loads.
  fn retry(&self, name: &str) -> bool {
    let prefix = format!("{name}:");
    let n = self.with(|b| {
      let before = b.crashes.len();
      b.crashes.retain(|k, _| !k.starts_with(&prefix));
      before - b.crashes.len()
    });
    self.save();
    n > 0
  }
}

/// The fair queue: one holder at a time, the lowest (priority, arrival)
/// next. A holder that yields (a background call) is asked to give way
/// when an interactive request waits.
#[derive(Default)]
struct QueueState {
  /// Held, and whether its holder yields to an interactive request.
  held: Option<bool>,
  /// Who waits: (priority, arrival).
  waiting: BTreeSet<(Priority, u64)>,
  /// The last arrival number.
  last: u64,
  /// An interactive request waits behind a holder that yields.
  preempt: bool,
}

#[derive(Default)]
struct Queue {
  state: Mutex<QueueState>,
  notify: Notify,
  /// Told when `preempt` is set.
  preempting: Notify,
}

struct Ticket<'a>(&'a Queue);

impl Drop for Ticket<'_> {
  fn drop(&mut self) {
    let mut s = self.0.lock();
    s.held = None;
    s.preempt = false;
    drop(s);
    self.0.notify.notify_waiters();
  }
}

struct Waiting<'a>(&'a Queue, (Priority, u64));

impl Drop for Waiting<'_> {
  fn drop(&mut self) {
    let mut s = self.0.lock();
    if s.waiting.remove(&self.1) {
      drop(s);
      self.0.notify.notify_waiters();
    }
  }
}

impl Queue {
  fn lock(&self) -> std::sync::MutexGuard<'_, QueueState> {
    self
      .state
      .lock()
      .unwrap_or_else(std::sync::PoisonError::into_inner)
  }

  /// Waits for its turn; `ahead` is told how many are before it when it
  /// has to wait. `yields`: its holder gives way to an interactive
  /// request (it watches [`Queue::preempted`]).
  async fn acquire(&self, p: Priority, yields: bool, mut ahead: impl FnMut(usize)) -> Ticket<'_> {
    let me = {
      let mut s = self.lock();
      s.last += 1;
      let me = (p, s.last);
      s.waiting.insert(me);
      me
    };
    let waiting = Waiting(self, me);
    let mut told = None;
    loop {
      let notified = self.notify.notified();
      tokio::pin!(notified);
      notified.as_mut().enable();
      {
        let mut s = self.lock();
        if s.held.is_none() && s.waiting.first() == Some(&me) {
          s.held = Some(yields);
          s.preempt = false;
          s.waiting.remove(&me);
          std::mem::forget(waiting);
          return Ticket(self);
        }
        if p == Priority::Interactive && s.held == Some(true) && !s.preempt {
          s.preempt = true;
          self.preempting.notify_waiters();
        }
        let n = s.waiting.iter().take_while(|k| **k < me).count() + usize::from(s.held.is_some());
        if told != Some(n) {
          told = Some(n);
          ahead(n);
        }
      }
      notified.await;
    }
  }

  /// Whether the holder is asked to give way.
  fn preempted(&self) -> bool {
    self.lock().preempt
  }

  fn busy(&self) -> bool {
    let s = self.lock();
    s.held.is_some() || !s.waiting.is_empty()
  }
}

struct Loaded {
  key: String,
  n_ctx: u32,
  /// No answer yet since the load (its crashes count toward quarantine).
  unproven: bool,
}

#[derive(Default)]
struct State {
  conn: Option<Conn>,
  loaded: Option<Loaded>,
  next_id: u64,
}

/// A request whose future was dropped (the turn was interrupted): its
/// cancel was sent, and the next request waits for its end first.
#[derive(Default)]
struct Draining(Mutex<Option<u64>>);

/// The manager; one per node.
pub struct Manager {
  spawn: Spawner,
  queue: Queue,
  state: tokio::sync::Mutex<State>,
  store: Store,
  draining: Arc<Draining>,
  /// A load whose request was dropped before it ended: the connection's
  /// state is unknown, so it is ended before anything else uses it.
  retire: Arc<AtomicBool>,
  idle: Mutex<Duration>,
  admitted: AtomicBool,
  activity: AtomicU64,
  interrupt: Notify,
}

impl std::fmt::Debug for Manager {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.write_str("Manager")
  }
}

/// How long a cancelled request may take to stop before its process is
/// killed.
const CANCEL_GRACE: Duration = Duration::from_secs(5);

impl Manager {
  /// `dir` keeps its crash book (`state.json`).
  pub fn new(spawn: Spawner, dir: &Path, idle: Duration) -> Arc<Manager> {
    Arc::new(Manager {
      spawn,
      queue: Queue::default(),
      state: tokio::sync::Mutex::new(State::default()),
      store: Store::open(dir.join("state.json")),
      draining: Arc::new(Draining::default()),
      retire: Arc::new(AtomicBool::new(false)),
      idle: Mutex::new(idle),
      admitted: AtomicBool::new(true),
      activity: AtomicU64::new(0),
      interrupt: Notify::new(),
    })
  }

  pub fn set_idle(&self, idle: Duration) {
    *self
      .idle
      .lock()
      .unwrap_or_else(std::sync::PoisonError::into_inner) = idle;
  }

  fn idle(&self) -> Duration {
    *self
      .idle
      .lock()
      .unwrap_or_else(std::sync::PoisonError::into_inner)
  }

  /// Whether `key` is loaded now.
  pub async fn is_loaded(&self, key: &str) -> bool {
    self
      .state
      .lock()
      .await
      .loaded
      .as_ref()
      .is_some_and(|l| l.key == key)
  }

  /// Whether a load is quarantined.
  pub fn quarantined(&self, key: &str) -> bool {
    self.store.quarantined(key)
  }

  /// Lifts `name`'s quarantine; whether there was one.
  pub fn retry(&self, name: &str) -> bool {
    self.store.retry(name)
  }

  /// Ends the engine (after the request under way, if any).
  pub async fn unload(&self) {
    let mut st = self.state.lock().await;
    self.close(&mut st).await;
  }

  /// Ends the connection cleanly, holding the state's lock throughout, so
  /// no new engine loads while the old one still holds its memory (a
  /// thread's is joined).
  async fn close(&self, st: &mut State) {
    st.loaded = None;
    self.retire.store(false, Ordering::SeqCst);
    *self
      .draining
      .0
      .lock()
      .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    if let Some(c) = st.conn.take() {
      let _ = tokio::task::spawn_blocking(move || c.close(Duration::from_secs(10))).await;
    }
    self.store.settled();
  }

  /// Allows requests (the app in the foreground) or refuses them, without
  /// ending anything (a manager made while the app is in the background).
  pub fn set_admitted(&self, on: bool) {
    self.admitted.store(on, Ordering::SeqCst);
  }

  /// Ends the engine now if nothing is queued or running (a turn ended
  /// and `idle` is 0).
  pub async fn release_if_idle(self: &Arc<Self>) {
    if self.queue.busy() {
      return;
    }
    if let Ok(mut st) = self.state.try_lock() {
      self.close(&mut st).await;
    }
  }

  /// A turn ended: with an idle time of 0, the engine ends now.
  pub async fn release_if_idle_zero(self: &Arc<Self>) {
    if self.idle().is_zero() {
      self.release_if_idle().await;
    }
  }

  /// The app's foreground (iOS, visionOS): leaving it closes admission at
  /// once, stops a request under way and ends the engine; coming back
  /// admits again (nothing loads until a request needs it).
  pub async fn set_foreground(self: &Arc<Self>, on: bool) {
    self.admitted.store(on, Ordering::SeqCst);
    if !on {
      self.interrupt.notify_waiters();
      self.unload().await;
    }
  }

  fn schedule_idle(self: &Arc<Self>) {
    let idle = self.idle();
    if idle.is_zero() {
      // Released when the turn ends (`release_if_idle`).
      return;
    }
    let seen = self.activity.load(Ordering::SeqCst);
    let me = Arc::downgrade(self);
    tokio::spawn(async move {
      tokio::time::sleep(idle).await;
      let Some(m) = me.upgrade() else { return };
      if m.activity.load(Ordering::SeqCst) == seen {
        m.release_if_idle().await;
      }
    });
  }

  /// Runs one request on `spec`'s model: queued by `priority`, loading
  /// it first if another (or none) is loaded and `may_load`. Dropping the
  /// future cancels it. A request that may not load (background work:
  /// titles, digests) gives way to an interactive one: it is cancelled
  /// and ends with [`LocalError::Preempted`].
  pub async fn chat(
    self: &Arc<Self>,
    spec: &Spec,
    request: ChatRequest,
    blobs: Vec<Vec<u8>>,
    priority: Priority,
    may_load: bool,
    on: &mut (dyn FnMut(Update) + Send),
  ) -> Result<Answer, LocalError> {
    if !self.admitted.load(Ordering::SeqCst) {
      return Err(LocalError::Suspended);
    }
    if self.store.quarantined(&spec.key) {
      return Err(LocalError::Quarantined(spec.name.clone()));
    }
    let yields = !may_load;
    let _ticket = self
      .queue
      .acquire(priority, yields, |n| {
        if n > 0 {
          on(Update::Status(format!(
            "queued for the local model ({n} ahead)"
          )));
        }
      })
      .await;
    self.activity.fetch_add(1, Ordering::SeqCst);
    // However it ends, dropped included, the idle timer starts again.
    let _idle = IdleOnDrop(self.clone());
    if !self.admitted.load(Ordering::SeqCst) {
      return Err(LocalError::Suspended);
    }
    let mut st = self.state.lock().await;
    // Checked again where it counts: requests queued behind the ones that
    // crashed would crash too, and the app may have left meanwhile.
    if !self.admitted.load(Ordering::SeqCst) {
      return Err(LocalError::Suspended);
    }
    if self.store.quarantined(&spec.key) {
      return Err(LocalError::Quarantined(spec.name.clone()));
    }
    self.run(&mut st, spec, request, blobs, may_load, on).await
  }

  async fn run(
    &self,
    st: &mut State,
    spec: &Spec,
    request: ChatRequest,
    blobs: Vec<Vec<u8>>,
    may_load: bool,
    on: &mut (dyn FnMut(Update) + Send),
  ) -> Result<Answer, LocalError> {
    // A load dropped before it ended: end that engine.
    if self.retire.swap(false, Ordering::SeqCst) {
      self.end_conn(st).await;
    }
    // A request dropped before: wait for its end (or end the engine). It
    // stays marked until its end is seen, so a request dropped while
    // waiting leaves it for the next; the engine answers in order, so the
    // latest dropped request's end follows every earlier one's.
    let draining = *self
      .draining
      .0
      .lock()
      .unwrap_or_else(std::sync::PoisonError::into_inner);
    if draining.is_some() && st.conn.is_none() {
      self.clear_drain(draining);
    }
    if let Some(id) = draining
      && let Some(conn) = st.conn.as_mut()
    {
      let ended = tokio::time::timeout(CANCEL_GRACE, async {
        while let Some(ev) = conn.events.recv().await {
          match ev {
            Ok((Out::Stopped { id: i } | Out::Done { id: i, .. }, _)) if i == id => return true,
            Ok((Out::Error { id: Some(i), .. }, _)) if i == id => return true,
            Ok(_) => {}
            Err(_) => return false,
          }
        }
        false
      })
      .await
      .unwrap_or(false);
      if !ended {
        self.end_conn(st).await;
      }
      self.clear_drain(Some(id));
    }

    if st.conn.is_none() {
      if !may_load {
        return Err(LocalError::NotLoaded(spec.name.clone()));
      }
      let spawn = self.spawn.clone();
      let mut conn = tokio::task::spawn_blocking(move || spawn())
        .await
        .map_err(|e| LocalError::Spawn(e.to_string()))?
        .map_err(|e| LocalError::Spawn(e.to_string()))?;
      match tokio::time::timeout(Duration::from_secs(30), conn.events.recv()).await {
        Ok(Some(Ok((Out::Hello { protocol, .. }, _)))) if protocol == PROTOCOL => {}
        Ok(Some(Ok((Out::Hello { protocol, .. }, _)))) => {
          return Err(LocalError::Protocol(protocol));
        }
        Ok(Some(Err(e))) => return Err(LocalError::Spawn(e)),
        _ => return Err(LocalError::Spawn("it said nothing".into())),
      }
      st.conn = Some(conn);
      st.loaded = None;
    }

    if st.loaded.as_ref().map(|l| l.key.as_str()) != Some(spec.key.as_str()) {
      if !may_load {
        return Err(LocalError::NotLoaded(spec.name.clone()));
      }
      self.load(st, spec, on).await?;
    }

    // Not admitted any more (the app left while it loaded): no chat.
    if !self.admitted.load(Ordering::SeqCst) {
      return Err(LocalError::Suspended);
    }
    st.next_id += 1;
    let id = st.next_id;
    let conn = st.conn.as_mut().expect("connected");
    let refs: Vec<&[u8]> = blobs.iter().map(Vec::as_slice).collect();
    let chat = In::Chat {
      id,
      key: spec.key.clone(),
      request,
    };
    if !conn.send(&chat, &refs) {
      let why = self.crashed(st, spec).await;
      return Err(LocalError::Crashed(why));
    }
    // Dropped before its end: the cancel goes out, and the next request
    // waits for this one's end.
    let mut guard = CancelOnDrop {
      sender: conn.sender(),
      id,
      draining: self.draining.clone(),
      armed: true,
    };
    let result = self.answer(st, spec, id, !may_load, on).await;
    guard.armed = false;
    result
  }

  async fn load(
    &self,
    st: &mut State,
    spec: &Spec,
    on: &mut (dyn FnMut(Update) + Send),
  ) -> Result<(), LocalError> {
    on(Update::Status(format!("loading {}", spec.name)));
    // The marker across launches only for an engine whose abort ends this
    // process; a worker's crash is seen as it happens (`crashed`).
    if !st.conn.as_ref().is_some_and(Conn::is_process) {
      self.store.pending(&spec.key);
    }
    // Nothing is loaded from here until `Loaded`: a request for the model
    // that was loaded must not reach this one.
    st.loaded = None;
    let mut guard = RetireOnDrop {
      retire: self.retire.clone(),
      armed: true,
    };
    let result = self.load_inner(st, spec, on).await;
    guard.armed = false;
    result
  }

  async fn load_inner(
    &self,
    st: &mut State,
    spec: &Spec,
    on: &mut (dyn FnMut(Update) + Send),
  ) -> Result<(), LocalError> {
    let conn = st.conn.as_mut().expect("connected");
    let sent = conn.send(
      &In::Load {
        key: spec.key.clone(),
        engine: spec.engine.clone(),
        params: spec.params.clone(),
      },
      &[],
    );
    if !sent {
      let why = self.crashed(st, spec).await;
      return Err(LocalError::Crashed(why));
    }
    let mut last = -1.0f32;
    loop {
      // The app leaving the foreground while the model loads: given up
      // (the connection is ended by the suspension's unload, or before
      // the next request).
      let interrupted = self.interrupt.notified();
      tokio::pin!(interrupted);
      interrupted.as_mut().enable();
      if !self.admitted.load(Ordering::SeqCst) {
        self.retire.store(true, Ordering::SeqCst);
        self.store.settled();
        return Err(LocalError::Suspended);
      }
      let ev = tokio::select! {
        ev = st.conn.as_mut().expect("connected").events.recv() => ev,
        () = interrupted => continue,
      };
      match ev {
        Some(Ok((
          Out::Loaded {
            key, n_ctx, caps, ..
          },
          _,
        )))
          if key == spec.key =>
        {
          // A drafter left out (it would have cost the model GPU layers)
          // is said; the model runs without it.
          if let Some(why) = caps
            .get("drafter")
            .and_then(Value::as_str)
            .filter(|d| d.starts_with("left out"))
          {
            on(Update::Status(format!("{}: the drafter {why}", spec.name)));
          }
          st.loaded = Some(Loaded {
            key,
            n_ctx,
            unproven: true,
          });
          return Ok(());
        }
        Some(Ok((
          Out::Status {
            id: None,
            phase: Phase::Loading,
            progress,
          },
          _,
        ))) => {
          let p = progress.unwrap_or(0.0);
          if p - last >= 0.1 {
            last = p;
            on(Update::Status(format!(
              "loading {} ({:.0}%)",
              spec.name,
              p * 100.0
            )));
          }
        }
        Some(Ok((
          Out::Error {
            kind: ErrorKind::Load,
            message,
            ..
          },
          _,
        ))) => {
          // A load that failed cleanly is no crash (its earlier ones stay).
          self.store.settled();
          st.loaded = None;
          return Err(LocalError::Load {
            name: spec.name.clone(),
            why: message,
          });
        }
        Some(Ok(_)) => {}
        Some(Err(_)) | None => {
          let why = self.crashed(st, spec).await;
          return Err(LocalError::Crashed(why));
        }
      }
    }
  }

  async fn answer(
    &self,
    st: &mut State,
    spec: &Spec,
    id: u64,
    yields: bool,
    on: &mut (dyn FnMut(Update) + Send),
  ) -> Result<Answer, LocalError> {
    let mut cancelled_at: Option<tokio::time::Instant> = None;
    // Background work that gave way to an interactive request.
    let mut preempted = false;
    loop {
      let conn = st.conn.as_mut().expect("connected");
      let ev = if let Some(t) = cancelled_at {
        match tokio::time::timeout_at(t + CANCEL_GRACE, conn.events.recv()).await {
          Ok(ev) => ev,
          Err(_) => {
            // It did not hear the cancel: end it.
            self.end_conn(st).await;
            if preempted {
              return Err(LocalError::Preempted(spec.name.clone()));
            }
            return Err(LocalError::Request("stopped (the engine was ended)".into()));
          }
        }
      } else {
        // Registered before admission is read, so a suspension between
        // the two is not missed.
        let interrupted = self.interrupt.notified();
        tokio::pin!(interrupted);
        interrupted.as_mut().enable();
        // The same for an interactive request coming while background
        // work holds the engine.
        let preempting = self.queue.preempting.notified();
        tokio::pin!(preempting);
        preempting.as_mut().enable();
        if yields && self.queue.preempted() {
          preempted = true;
        }
        if preempted || !self.admitted.load(Ordering::SeqCst) {
          conn.send(&In::Cancel { id }, &[]);
          cancelled_at = Some(tokio::time::Instant::now());
          continue;
        }
        tokio::select! {
          ev = conn.events.recv() => ev,
          () = interrupted => {
            conn.send(&In::Cancel { id }, &[]);
            cancelled_at = Some(tokio::time::Instant::now());
            continue;
          }
          () = preempting, if yields => continue,
        }
      };
      match ev {
        Some(Ok((Out::Delta { id: i, delta }, _))) if i == id => on(Update::Delta(delta)),
        Some(Ok((
          Out::Status {
            id: Some(i),
            phase,
            progress,
          },
          _,
        )))
          if i == id =>
        {
          match phase {
            Phase::Prefill => on(Update::Status(match progress {
              Some(p) => format!("reading the prompt ({:.0}%)", p * 100.0),
              None => "reading the prompt".into(),
            })),
            Phase::Generating => on(Update::Status("generating".into())),
            Phase::Loading => {}
          }
        }
        Some(Ok((
          Out::Done {
            id: i,
            message,
            usage,
          },
          _,
        )))
          if i == id =>
        {
          let n_ctx = st.loaded.as_ref().map_or(0, |l| l.n_ctx);
          if let Some(l) = st.loaded.as_mut()
            && l.unproven
          {
            l.unproven = false;
            self.store.proven(&spec.key);
          }
          return Ok(Answer {
            message,
            usage,
            n_ctx,
          });
        }
        Some(Ok((Out::Stopped { id: i }, _))) if i == id => {
          self.store.settled();
          if cancelled_at.is_some() && !self.admitted.load(Ordering::SeqCst) {
            return Err(LocalError::Suspended);
          }
          if preempted {
            return Err(LocalError::Preempted(spec.name.clone()));
          }
          return Err(LocalError::Request("stopped".into()));
        }
        Some(Ok((
          Out::Error {
            id: Some(i),
            kind,
            message,
          },
          _,
        )))
          if i == id =>
        {
          if kind == ErrorKind::Engine {
            st.loaded = None;
          }
          self.store.settled();
          return Err(LocalError::Request(message));
        }
        Some(Ok(_)) => {}
        Some(Err(_)) | None => {
          let why = self.crashed(st, spec).await;
          return Err(LocalError::Crashed(why));
        }
      }
    }
  }

  /// The engine died: count it against the load (unless its process was
  /// stopped from outside, or exited cleanly), forget the connection, and
  /// say how it ended.
  async fn crashed(&self, st: &mut State, spec: &Spec) -> String {
    st.loaded = None;
    let (why, crash) = match st.conn.take() {
      None => ("it ended".to_owned(), true),
      // Its exit, waited for off the runtime's threads (a thread's engine
      // is joined: its memory is free before anything loads again).
      Some(c) => tokio::task::spawn_blocking(move || {
        let mut c = c;
        for _ in 0..50 {
          if let Some(e) = c.exit() {
            return (e.why, e.crash);
          }
          if !c.is_process() {
            break;
          }
          std::thread::sleep(Duration::from_millis(10));
        }
        c.close(Duration::from_secs(2));
        ("it ended".to_owned(), true)
      })
      .await
      .unwrap_or_else(|_| ("it ended".into(), true)),
    };
    if crash {
      self.store.crashed(&spec.key);
    } else {
      self.store.settled();
    }
    why
  }

  /// Forgets the drain of `id` (not a later one's).
  fn clear_drain(&self, id: Option<u64>) {
    let mut d = self
      .draining
      .0
      .lock()
      .unwrap_or_else(std::sync::PoisonError::into_inner);
    if *d == id {
      *d = None;
    }
  }

  /// Kills the connection (a cancel it did not hear, a load abandoned):
  /// ended by the manager, not a crash of the load.
  async fn end_conn(&self, st: &mut State) {
    st.loaded = None;
    if let Some(mut c) = st.conn.take() {
      // A process is killed; a thread's engine (iOS, visionOS) cannot be:
      // its input closes (what it runs stops at the next token) and it is
      // joined, so its model is freed before another loads. Off the
      // runtime's threads, under the state's lock.
      let _ = tokio::task::spawn_blocking(move || {
        c.kill();
        c.close(Duration::from_secs(2));
      })
      .await;
    }
    self.store.settled();
  }
}

/// Sends the cancel of a request whose future is dropped.
struct CancelOnDrop {
  sender: crate::client::Sender,
  id: u64,
  draining: Arc<Draining>,
  armed: bool,
}

impl Drop for CancelOnDrop {
  fn drop(&mut self) {
    if self.armed {
      self.sender.send(&In::Cancel { id: self.id }, &[]);
      *self
        .draining
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(self.id);
    }
  }
}

/// Starts the idle timer when a request ends, however it ends.
struct IdleOnDrop(Arc<Manager>);

impl Drop for IdleOnDrop {
  fn drop(&mut self) {
    self.0.activity.fetch_add(1, Ordering::SeqCst);
    if tokio::runtime::Handle::try_current().is_ok() {
      self.0.schedule_idle();
    }
  }
}

/// Marks the connection for ending when a load's request is dropped
/// before the load ended.
struct RetireOnDrop {
  retire: Arc<AtomicBool>,
  armed: bool,
}

impl Drop for RetireOnDrop {
  fn drop(&mut self) {
    if self.armed {
      self.retire.store(true, Ordering::SeqCst);
    }
  }
}
