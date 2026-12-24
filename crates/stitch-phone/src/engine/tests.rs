use std::sync::atomic::AtomicUsize;

use super::*;
use crate::screen::tests::png;
use crate::{Found, Fut, Go, Mark};

/// A phone in memory. Its screen is a flat shade with, on a banner, a
/// lighter band at the top.
#[derive(Default)]
struct Fake {
  sent: Mutex<Vec<Input>>,
  /// Inputs made ready.
  readied: AtomicUsize,
  /// Keys typed: text goes at one each 100 ms.
  typed: AtomicUsize,
  shade: AtomicUsize,
  /// Looks that still see a banner.
  banner: AtomicUsize,
  locked: AtomicBool,
  /// The next operations that fail: of looking, of sending.
  fail_look: AtomicUsize,
  fail_send: AtomicBool,
  /// Input takes a display stream.
  streaming: AtomicBool,
  others_stream: AtomicBool,
  /// Each session opened, and whether it stopped a stream left before.
  opened: Mutex<Vec<bool>>,
  closed: AtomicUsize,
  slow_look: AtomicBool,
}

#[derive(Clone)]
struct Fakes(Arc<Fake>);

fn take(n: &AtomicUsize) -> bool {
  n.fetch_update(SeqCst, SeqCst, |n| n.checked_sub(1)).is_ok()
}

impl Backend for Fakes {
  fn list(&self) -> Fut<'_, Result<Vec<Found>>> {
    Box::pin(async {
      Ok(vec![Found {
        udid: "secret-udid".into(),
      }])
    })
  }
  fn check<'a>(&'a self, _: &'a str) -> Fut<'a, Vec<Check>> {
    Box::pin(async { Vec::new() })
  }
  fn open<'a>(&'a self, _: &'a str, left: bool) -> Fut<'a, Result<Box<dyn Link>>> {
    self.0.opened.lock().unwrap().push(left);
    Box::pin(async move { Ok(Box::new(self.clone()) as Box<dyn Link>) })
  }
}

impl Link for Fakes {
  fn locked(&mut self) -> Fut<'_, Result<bool>> {
    Box::pin(async { Ok(self.0.locked.load(SeqCst)) })
  }
  fn screenshot(&mut self) -> Fut<'_, Result<Vec<u8>>> {
    Box::pin(async {
      if self.0.slow_look.load(SeqCst) {
        tokio::time::sleep(Duration::from_secs(1)).await;
      }
      if take(&self.0.fail_look) {
        return Err("gone".into());
      }
      let shade = self.0.shade.load(SeqCst) as u8;
      let banner = take(&self.0.banner);
      Ok(png(|_, y| match y {
        60..160 if banner => [200; 3],
        _ => [shade; 3],
      }))
    })
  }
  fn ready<'a>(&'a mut self, _: &'a Input, streaming: Mark<'a>) -> Fut<'a, Result<()>> {
    self.0.readied.fetch_add(1, SeqCst);
    Box::pin(async {
      if self.0.others_stream.load(SeqCst) {
        return Err("another program is showing the screen".into());
      }
      if self.0.streaming.load(SeqCst) {
        streaming(true)?;
      }
      Ok(())
    })
  }
  fn send<'a>(&'a mut self, input: &'a Input, go: Go<'a>) -> Fut<'a, Result<()>> {
    Box::pin(async move {
      self.0.sent.lock().unwrap().push(input.clone());
      if self.0.fail_send.swap(false, SeqCst) {
        return Err("gone".into());
      }
      if let Input::Text(text) = input {
        for _ in text.chars() {
          if !go() {
            return Err("stopped".into());
          }
          self.0.typed.fetch_add(1, SeqCst);
          tokio::time::sleep(Duration::from_millis(100)).await;
        }
      }
      Ok(())
    })
  }
  fn apps(&mut self) -> Fut<'_, Result<Vec<App>>> {
    Box::pin(async {
      let app = |name: &str, bundle: &str| App {
        name: name.into(),
        bundle: bundle.into(),
      };
      Ok(vec![
        app("Calculator", "com.apple.calculator"),
        app("Diary", "com.example.private"),
      ])
    })
  }
  fn close(self: Box<Self>) -> Fut<'static, Result<()>> {
    self.0.closed.fetch_add(1, SeqCst);
    Box::pin(async { Ok(()) })
  }
}

fn who(thread: &str) -> Who {
  Who {
    thread: thread.into(),
    call: "c1".into(),
    run: None,
  }
}

/// A phone whose engine keeps its state on disk, to be made again.
struct Bench {
  fake: Arc<Fake>,
  dir: tempfile::TempDir,
}

impl Bench {
  fn new() -> Self {
    Bench {
      fake: Arc::default(),
      dir: tempfile::tempdir().unwrap(),
    }
  }

  fn file(&self) -> PathBuf {
    self.dir.path().join("phone/state.json")
  }

  /// The engine of a node just started.
  fn engine(&self) -> Arc<Engine> {
    Engine::new(Arc::new(Fakes(self.fake.clone())), Some(self.file()))
  }
}

fn engine() -> (Arc<Engine>, Arc<Fake>) {
  let fake = Arc::new(Fake::default());
  (Engine::new(Arc::new(Fakes(fake.clone())), None), fake)
}

async fn plan(e: &Engine, who: &Who, id: &str, y: f64, near_top: bool) -> Result<Planned> {
  let at = [(200.0, y)];
  e.plan(None, who, Some(id), &at, near_top, |p| Input::Tap(p[0]))
    .await
}

async fn tap(e: &Arc<Engine>, who: &Who, id: &str, y: f64) -> Result<Acted> {
  let plan = plan(e, who, id, y, false).await?;
  e.act(plan, Duration::ZERO).await
}

#[tokio::test(start_paused = true)]
async fn a_tap_goes_out_once_where_the_capture_said() {
  let (e, fake) = engine();
  let me = who("t");
  let shot = e.capture(None, &me).await.unwrap();
  assert!(!shot.phone.contains("secret"));
  let done = tap(&e, &me, &shot.id, 437.0).await.unwrap();
  assert_ne!(done.after.unwrap().id, shot.id);
  let sent = fake.sent.lock().unwrap().clone();
  assert!(matches!(sent[..], [Input::Tap(p)] if (p.y - 0.5).abs() < 0.001));
  // The session is kept, then closed once unused.
  assert_eq!(fake.opened.lock().unwrap().len(), 1);
  tokio::time::sleep(IDLE * 2).await;
  assert_eq!(fake.closed.load(SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn nothing_is_sent_to_another_screen_or_from_another_threads_capture() {
  let (e, fake) = engine();
  let me = who("t");
  let shot = e.capture(None, &me).await.unwrap();
  let err = tap(&e, &who("other"), &shot.id, 437.0).await.unwrap_err();
  assert!(err.contains("no capture"), "{err}");
  fake.shade.store(120, SeqCst);
  let err = tap(&e, &me, &shot.id, 437.0).await.unwrap_err();
  assert!(err.contains("nothing was sent"), "{err}");
  fake.locked.store(true, SeqCst);
  let err = tap(&e, &me, &shot.id, 437.0).await.unwrap_err();
  assert!(err.contains("locked"), "{err}");
  assert!(fake.sent.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_banner_is_waited_out_for_a_while() {
  let (e, fake) = engine();
  let me = who("t");
  let shot = e.capture(None, &me).await.unwrap();
  fake.banner.store(3, SeqCst);
  tap(&e, &me, &shot.id, 437.0).await.unwrap();
  assert_eq!(fake.sent.lock().unwrap().len(), 1);
  fake.banner.store(1000, SeqCst);
  let err = tap(&e, &me, &shot.id, 437.0).await.unwrap_err();
  assert!(err.contains("top of the screen"), "{err}");
  assert_eq!(fake.sent.lock().unwrap().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn the_top_of_the_screen_is_refused_unless_said() {
  let (e, fake) = engine();
  let me = who("t");
  let shot = e.capture(None, &me).await.unwrap();
  let err = tap(&e, &me, &shot.id, 90.0).await.unwrap_err();
  // The row it names is one it takes.
  assert!(err.contains("near_top") && err.contains("y = 175"), "{err}");
  assert!(plan(&e, &me, &shot.id, 175.0, false).await.is_ok());
  let top = plan(&e, &me, &shot.id, 90.0, true).await.unwrap();
  e.act(top, Duration::ZERO).await.unwrap();
  assert_eq!(fake.sent.lock().unwrap().len(), 1);
  // The status bar is not compared, so never touched; nor what is outside.
  for y in [10.0, -1.0, 874.0, f64::NAN] {
    assert!(plan(&e, &me, &shot.id, y, true).await.is_err(), "{y}");
  }
}

#[tokio::test(start_paused = true)]
async fn a_capture_made_in_the_same_script_was_not_seen() {
  let (e, fake) = engine();
  let run = |n: u8| Who {
    run: Some(Arc::new(n)),
    ..who("t")
  };
  let first = run(1);
  let shot = e.capture(None, &first).await.unwrap();
  let err = tap(&e, &first, &shot.id, 437.0).await.unwrap_err();
  assert!(err.contains("have not seen"), "{err}");
  assert!(fake.sent.lock().unwrap().is_empty());
  // In the next, it was; and it may serve several actions.
  let second = run(2);
  tap(&e, &second, &shot.id, 437.0).await.unwrap();
  tap(&e, &second, &shot.id, 500.0).await.unwrap();
  assert_eq!(fake.sent.lock().unwrap().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn looking_is_tried_again_and_sending_never() {
  let (e, fake) = engine();
  let me = who("t");
  let shot = e.capture(None, &me).await.unwrap();
  // The link died while unused.
  fake.fail_look.store(1, SeqCst);
  tap(&e, &me, &shot.id, 437.0).await.unwrap();
  assert_eq!(fake.opened.lock().unwrap().len(), 2);
  fake.fail_send.store(true, SeqCst);
  let err = tap(&e, &me, &shot.id, 437.0).await.unwrap_err();
  assert!(err.contains("may have been delivered"), "{err}");
  assert_eq!(fake.sent.lock().unwrap().len(), 2);
  // Dead for good: an error, not a loop.
  fake.fail_look.store(9, SeqCst);
  assert!(e.capture(None, &me).await.is_err());
}

/// The phone closes what is left unused: an input over it would be lost, and
/// not sent again.
#[tokio::test(start_paused = true)]
async fn every_input_has_its_way_made_ready_first() {
  let (e, fake) = engine();
  let me = who("t");
  let shot = e.capture(None, &me).await.unwrap();
  for n in 1..=3 {
    tap(&e, &me, &shot.id, 437.0).await.unwrap();
    assert_eq!(fake.readied.load(SeqCst), n);
    tokio::time::sleep(IDLE / 2).await;
  }
  assert_eq!(fake.opened.lock().unwrap().len(), 1);
}

/// Were the node to run a call again after a restart.
#[tokio::test(start_paused = true)]
async fn a_call_that_sent_something_sends_nothing_when_run_again() {
  let b = Bench::new();
  let open = |e: Arc<Engine>, call: &str| {
    let me = Who {
      call: call.into(),
      ..who("t")
    };
    async move {
      let app = Input::Launch("a.b".into());
      let plan = e.plan(None, &me, None, &[], false, |_| app).await?;
      e.act(plan, Duration::ZERO).await
    }
  };
  let e = b.engine();
  open(e.clone(), "c1").await.unwrap();
  // Several of one script's are fine.
  open(e, "c1").await.unwrap();
  let e = b.engine();
  for _ in 0..2 {
    let err = open(e.clone(), "c1").await.unwrap_err();
    assert!(err.contains("not sent again"), "{err}");
  }
  open(e.clone(), "c2").await.unwrap();
  assert_eq!(b.fake.sent.lock().unwrap().len(), 3);
  // Some providers use an ID again: it is not refused for ever.
  tokio::time::sleep(AGAIN_FOR).await;
  open(e, "c1").await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn an_action_stopped_before_it_is_sent_never_is() {
  let (e, fake) = engine();
  let me = who("t");
  let shot = e.capture(None, &me).await.unwrap();
  fake.slow_look.store(true, SeqCst);
  let slow = tap(&e, &me, &shot.id, 437.0);
  let cut = tokio::time::timeout(Duration::from_millis(500), slow).await;
  assert!(cut.is_err());
  tokio::time::sleep(Duration::from_secs(5)).await;
  assert!(fake.sent.lock().unwrap().is_empty());
}

/// Its answer would be taken for the next capture's.
#[tokio::test(start_paused = true)]
async fn a_session_interrupted_while_looking_is_not_used_again() {
  let (e, fake) = engine();
  let me = who("t");
  e.capture(None, &me).await.unwrap();
  fake.slow_look.store(true, SeqCst);
  let slow = e.capture(None, &me);
  let cut = tokio::time::timeout(Duration::from_millis(500), slow).await;
  assert!(cut.is_err());
  e.capture(None, &me).await.unwrap();
  assert_eq!(fake.opened.lock().unwrap().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_phone_in_its_users_hands_is_left_alone_until_handed_back() {
  let b = Bench::new();
  let e = b.engine();
  let me = who("t");
  let shot = e.capture(None, &me).await.unwrap();
  let approved = plan(&e, &me, &shot.id, 437.0, false).await.unwrap();
  let first = e.hand_over(None).await.unwrap();
  let id = first.phone;
  assert!(!first.streaming);
  assert!(e.list().await.unwrap()[0].held);
  assert_eq!(b.fake.closed.load(SeqCst), 1);
  for err in [
    e.capture(None, &who("other")).await.unwrap_err(),
    e.apps(None, "calc").await.unwrap_err(),
    // Nor after a restart.
    b.engine().capture(None, &me).await.unwrap_err(),
  ] {
    assert!(err.contains("phone_handoff"), "{err}");
  }
  // Handed over again meanwhile: the first answer does not give it back.
  let last = e.hand_over(None).await.unwrap().token;
  assert!(!e.hand_back(&id, &first.token).unwrap());
  assert!(e.capture(None, &me).await.is_err());
  assert!(e.hand_back(&id, &last).unwrap());
  // Planned and approved before: void, as is what was seen before.
  let err = e.act(approved, Duration::ZERO).await.unwrap_err();
  assert!(err.contains("had the phone since"), "{err}");
  assert!(tap(&e, &me, &shot.id, 437.0).await.is_err());
  assert!(b.fake.sent.lock().unwrap().is_empty());
  assert!(b.engine().capture(None, &me).await.is_ok());
  // Whether someone has it is not known: nobody touches it.
  for bad in [
    "{",
    "{}",
    "[]",
    r#"{"version":2,"held":{},"streaming":[],"sent":[]}"#,
  ] {
    std::fs::write(b.file(), bad).unwrap();
    let err = b.engine().capture(None, &me).await.unwrap_err();
    assert!(err.contains("cannot be read"), "{bad}: {err}");
  }
}

#[tokio::test(start_paused = true)]
async fn typing_stops_when_the_user_takes_the_phone() {
  let (e, fake) = engine();
  let me = who("t");
  let shot = e.capture(None, &me).await.unwrap();
  let text = Input::Text("x".repeat(100));
  let plan = e.plan(None, &me, Some(&shot.id), &[], false, |_| text);
  let plan = plan.await.unwrap();
  let taking = async {
    while fake.typed.load(SeqCst) < 5 {
      tokio::time::sleep(Duration::from_millis(50)).await;
    }
    e.hand_over(None).await.unwrap()
  };
  let (typed, _) = tokio::join!(e.act(plan, Duration::ZERO), taking);
  let err = typed.unwrap_err();
  assert!(err.contains("in part"), "{err}");
  assert!(fake.typed.load(SeqCst) < 10);
}

#[tokio::test(start_paused = true)]
async fn a_display_stream_is_not_left_running() {
  let b = Bench::new();
  let e = b.engine();
  let me = who("t");
  let opened = || b.fake.opened.lock().unwrap().clone();
  let shot = e.capture(None, &me).await.unwrap();
  // Refused, but its stream was opened: closed once unused.
  b.fake.streaming.store(true, SeqCst);
  b.fake.shade.store(120, SeqCst);
  assert!(tap(&e, &me, &shot.id, 437.0).await.is_err());
  tokio::time::sleep(IDLE * 2).await;
  assert_eq!(b.fake.closed.load(SeqCst), 1);
  assert_eq!(opened(), [false]);
  // Lost with the stream on: another session stops it, unasked.
  let shot = e.capture(None, &me).await.unwrap();
  b.fake.fail_send.store(true, SeqCst);
  assert!(tap(&e, &me, &shot.id, 437.0).await.is_err());
  tokio::time::sleep(IDLE * 2).await;
  assert_eq!(opened(), [false, false, true]);
  // And one left by a node that stopped, as the next starts.
  let shot = e.capture(None, &me).await.unwrap();
  let done = tap(&e, &me, &shot.id, 437.0).await.unwrap();
  assert!(done.after.is_ok());
  b.engine().tidy();
  tokio::time::sleep(Duration::from_secs(1)).await;
  assert_eq!(opened(), [false, false, true, false, true]);
}

/// Stopping ours would stop theirs.
#[tokio::test(start_paused = true)]
async fn another_programs_display_stream_is_not_stopped() {
  let b = Bench::new();
  let e = b.engine();
  let me = who("t");
  let shot = e.capture(None, &me).await.unwrap();
  b.fake.streaming.store(true, SeqCst);
  b.fake.others_stream.store(true, SeqCst);
  assert!(tap(&e, &me, &shot.id, 437.0).await.is_err());
  tokio::time::sleep(IDLE * 2).await;
  b.engine().tidy();
  tokio::time::sleep(Duration::from_secs(1)).await;
  assert!(!b.fake.opened.lock().unwrap().contains(&true));
}

/// The user is asked only once nothing shows the screen any more.
#[tokio::test(start_paused = true)]
async fn a_stream_lost_while_typing_is_stopped_before_the_phone_is_theirs() {
  let b = Bench::new();
  let e = b.engine();
  let me = who("t");
  let shot = e.capture(None, &me).await.unwrap();
  b.fake.streaming.store(true, SeqCst);
  b.fake.fail_send.store(true, SeqCst);
  assert!(tap(&e, &me, &shot.id, 437.0).await.is_err());
  assert!(!e.hand_over(None).await.unwrap().streaming);
  assert_eq!(b.fake.opened.lock().unwrap().last(), Some(&true));
}

#[tokio::test(start_paused = true)]
async fn only_the_apps_asked_for_are_named() {
  let (e, _) = engine();
  let (apps, more) = e.apps(None, "calc").await.unwrap();
  assert_eq!((apps.len(), more), (1, 0));
  assert_eq!(apps[0].bundle, "com.apple.calculator");
  // Nothing that every app has.
  for all in [" ", ".", "a", "..."] {
    assert!(e.apps(None, all).await.is_err(), "{all:?}");
  }
  assert!(e.apps(None, "com.apple").await.unwrap().0.is_empty());
}
