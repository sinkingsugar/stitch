//! One session per phone, its operations one at a time, and the rules that
//! keep an action from landing on something nobody looked at (design §2.37).

use std::any::Any;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use tokio::time::Instant;

use crate::screen::{self, BANNER, Now, Screen};
use crate::{App, Backend, Check, Input, Link, Point, Result};

/// A session unused this long is closed.
const IDLE: Duration = Duration::from_secs(60);
/// How long a banner over the screen is waited out, and between looks.
const BANNER_WAIT: Duration = Duration::from_secs(15);
const BANNER_LOOK: Duration = Duration::from_millis(1500);
/// Captures kept per phone.
const KEPT: usize = 8;

/// The script run a call came from, if any: told apart by address, so it is
/// kept while a capture made in it is.
pub type Run = Arc<dyn Any + Send + Sync>;

/// Whose call it is.
#[derive(Clone)]
pub struct Who {
  pub thread: String,
  pub run: Option<Run>,
}

/// A phone, as listed.
pub struct Listed {
  /// Stable, and does not give the phone's identifier away.
  pub id: String,
  pub checks: Vec<Check>,
  /// Why its user has it, when they do.
  pub held: Option<String>,
}

/// A capture as the agent gets it.
#[derive(Debug)]
pub struct Shot {
  pub id: String,
  pub phone: String,
  pub jpeg: Vec<u8>,
  pub width: u32,
  pub height: u32,
}

/// An action found sound, not sent yet: what the user is asked about.
pub struct Planned {
  phone: Arc<Phone>,
  who: Who,
  input: Input,
  aimed: Option<Arc<Seen>>,
  points: Vec<Point>,
}

impl Planned {
  pub fn phone(&self) -> &str {
    &self.phone.id
  }

  pub fn input(&self) -> &Input {
    &self.input
  }
}

/// An action that was sent.
#[derive(Debug)]
pub struct Acted {
  /// The screen after it; why there is none, when that failed.
  pub after: Result<Shot>,
}

/// A capture the agent may aim at.
struct Seen {
  id: String,
  who: Who,
  screen: Screen,
  width: u32,
  height: u32,
}

#[derive(Default)]
struct Session {
  link: Option<Box<dyn Link>>,
  used: Option<Instant>,
  /// A link with a display stream was lost: the phone goes on streaming
  /// until told to stop.
  stream_left: bool,
}

struct Phone {
  id: String,
  udid: String,
  session: tokio::sync::Mutex<Session>,
  seen: Mutex<VecDeque<Arc<Seen>>>,
}

/// The phones of this machine.
pub struct Engine {
  backend: Arc<dyn Backend>,
  phones: Mutex<HashMap<String, Arc<Phone>>>,
  /// Phones their user took, and why: kept in `file`, so that a restart
  /// does not hand one back.
  held: Mutex<BTreeMap<String, String>>,
  file: Option<PathBuf>,
  made: AtomicU64,
}

/// `iphone-` and the start of the identifier's hash.
fn id_of(udid: &str) -> String {
  format!("iphone-{}", &blake3::hash(udid.as_bytes()).to_hex()[..6])
}

fn run_of(run: &Option<Run>) -> Option<*const ()> {
  run.as_ref().map(|r| Arc::as_ptr(r).cast())
}

/// Set when the call that asked for an action is dropped: an action not
/// sent yet then never is.
struct Asked(Arc<AtomicBool>);

impl Drop for Asked {
  fn drop(&mut self) {
    self.0.store(true, SeqCst);
  }
}

impl Engine {
  /// `file`: where phones their user took are kept across restarts.
  pub fn new(backend: Arc<dyn Backend>, file: Option<PathBuf>) -> Arc<Self> {
    let held = file
      .as_ref()
      .and_then(|f| std::fs::read(f).ok())
      .and_then(|b| serde_json::from_slice(&b).ok())
      .unwrap_or_default();
    Arc::new(Engine {
      backend,
      phones: Mutex::default(),
      held: Mutex::new(held),
      file,
      made: AtomicU64::new(0),
    })
  }

  async fn phones(&self) -> Result<Vec<Arc<Phone>>> {
    let found = self.backend.list().await?;
    let mut known = self.phones.lock().expect("phones lock");
    let phones = found.into_iter().map(|f| {
      let id = id_of(&f.udid);
      known
        .entry(id.clone())
        .or_insert_with(|| {
          Arc::new(Phone {
            id,
            udid: f.udid,
            session: Default::default(),
            seen: Default::default(),
          })
        })
        .clone()
    });
    Ok(phones.collect())
  }

  /// The phone `target` names; the only one, without it.
  async fn phone(&self, target: Option<&str>) -> Result<Arc<Phone>> {
    let mut phones = self.phones().await?;
    let ids = |phones: &[Arc<Phone>]| {
      let ids: Vec<&str> = phones.iter().map(|p| p.id.as_str()).collect();
      ids.join(", ")
    };
    match target {
      Some(t) => match phones.iter().find(|p| p.id == t) {
        Some(p) => Ok(p.clone()),
        None if phones.is_empty() => Err(NONE.into()),
        None => Err(format!("no phone {t} on USB; there is: {}", ids(&phones))),
      },
      None if phones.len() > 1 => Err(format!(
        "several phones are on USB: say which with target ({})",
        ids(&phones)
      )),
      None => phones.pop().ok_or_else(|| NONE.into()),
    }
  }

  /// The phones on USB, with what each still needs.
  pub async fn list(&self) -> Result<Vec<Listed>> {
    let mut out = Vec::new();
    for p in self.phones().await? {
      out.push(Listed {
        id: p.id.clone(),
        checks: self.backend.check(&p.udid).await,
        held: self.held_by(&p.id),
      });
    }
    Ok(out)
  }

  /// The apps whose name or identifier has `part` in it.
  pub async fn apps(&self, target: Option<&str>, part: &str) -> Result<Vec<App>> {
    let part = part.trim().to_lowercase();
    if part.is_empty() {
      return Err("say part of the app's name".into());
    }
    let phone = self.phone(target).await?;
    let mut s = phone.session.lock().await;
    self.free(&phone)?;
    for again in [true, false] {
      let r = match self.open(&phone, &mut s).await {
        Ok(link) => link.apps().await,
        Err(e) => return Err(e),
      };
      match r {
        Ok(mut apps) => {
          self.keep(&phone, &mut s);
          apps.retain(|a| {
            a.name.to_lowercase().contains(&part) || a.bundle.to_lowercase().contains(&part)
          });
          apps.sort_by(|a, b| a.name.cmp(&b.name));
          return Ok(apps);
        }
        Err(e) => {
          lost(&mut s);
          if !again {
            return Err(e);
          }
        }
      }
    }
    unreachable!("the second try returns")
  }

  /// A screenshot, which the thread may then aim at.
  pub async fn capture(&self, target: Option<&str>, who: &Who) -> Result<Shot> {
    let phone = self.phone(target).await?;
    let mut s = phone.session.lock().await;
    let (screen, shown) = self.look(&phone, &mut s, None).await?;
    self.keep(&phone, &mut s);
    Ok(self.remember(&phone, who, screen, shown))
  }

  /// Checks an action before anyone is asked about it. `at` are its points
  /// in the pixels of the capture `aimed`; `make` turns them into the input.
  pub async fn plan(
    &self,
    target: Option<&str>,
    who: &Who,
    aimed: Option<&str>,
    at: &[(f64, f64)],
    near_top: bool,
    make: impl FnOnce(&[Point]) -> Input,
  ) -> Result<Planned> {
    let phone = self.phone(target).await?;
    self.free(&phone)?;
    let aimed = match aimed {
      None => None,
      Some(id) => {
        let seen = phone.seen.lock().expect("seen lock");
        let found = seen
          .iter()
          .find(|s| s.id == id && s.who.thread == who.thread);
        let found = found
          .ok_or_else(|| format!("no capture {id} of yours is kept for {}: {AGAIN}", phone.id))?;
        // Aimed at a picture that comes back only when the script ends:
        // nobody looked at it.
        if who.run.is_some() && run_of(&who.run) == run_of(&found.who.run) {
          return Err(format!(
            "capture {id} was made in this same script, so you have not seen it: end the \
             script, look at the image, and act in the next one"
          ));
        }
        Some(found.clone())
      }
    };
    let mut points = Vec::with_capacity(at.len());
    if let Some(seen) = &aimed {
      if seen.screen.sideways() && !at.is_empty() {
        return Err(SIDEWAYS.into());
      }
      let (w, h) = (f64::from(seen.width), f64::from(seen.height));
      for &(x, y) in at {
        if !(0.0..w).contains(&x) || !(0.0..h).contains(&y) {
          return Err(format!(
            "({x}, {y}) is outside capture {}, which is {w}x{h}",
            seen.id
          ));
        }
        points.push(Point { x: x / w, y: y / h });
      }
    } else if !at.is_empty() {
      return Err("a touch names the capture its point was read from".into());
    }
    if let Some(p) = points.first()
      && p.y < BANNER
      && !near_top
    {
      return Err(format!(
        "that point is in the top fifth of the screen, where a notification can appear just \
         before the touch and take it, opening another app. Prefer another way: launch the app \
         you want, swipe from the left edge to go back, scroll the target down, or hand off to \
         the user. If only this will do, repeat it with near_top: true (y >= {:.0} needs none)",
        aimed.as_ref().map_or(0.0, |s| f64::from(s.height) * BANNER)
      ));
    }
    let input = make(&points);
    Ok(Planned {
      phone,
      who: who.clone(),
      input,
      aimed,
      points,
    })
  }

  /// Sends a planned action, once, if the screen is still the one it was
  /// aimed at; then looks again after `settle`. Dropped before it is sent,
  /// it never is; dropped while it is, it is finished (a finger is not left
  /// down).
  pub async fn act(self: &Arc<Self>, plan: Planned, settle: Duration) -> Result<Acted> {
    let dropped = Arc::new(AtomicBool::new(false));
    let _asked = Asked(dropped.clone());
    let engine = self.clone();
    tokio::spawn(async move { engine.perform(plan, settle, &dropped).await })
      .await
      .map_err(|e| format!("the action failed: {e}; it may have been delivered"))?
  }

  async fn perform(&self, plan: Planned, settle: Duration, dropped: &AtomicBool) -> Result<Acted> {
    let phone = &plan.phone;
    let mut s = phone.session.lock().await;
    let deadline = Instant::now() + BANNER_WAIT;
    loop {
      if dropped.load(SeqCst) {
        return Err("stopped: nothing was sent".into());
      }
      let (now, _) = self.look(phone, &mut s, Some(&plan.input)).await?;
      if !plan.points.is_empty() && now.sideways() {
        return Err(SIDEWAYS.into());
      }
      let Some(aimed) = &plan.aimed else { break };
      match aimed.screen.compare(&now, &plan.points) {
        Now::Same => break,
        Now::Top if Instant::now() < deadline => tokio::time::sleep(BANNER_LOOK).await,
        Now::Top => {
          return Err(format!(
            "nothing was sent: the top of the screen has not been as in capture {} for {} s (a \
             notification, or the app changed it). {AGAIN}",
            aimed.id,
            BANNER_WAIT.as_secs()
          ));
        }
        Now::Other(changed) => {
          return Err(format!(
            "nothing was sent: the screen is no longer the one in capture {} ({:.1}% of it \
             changed, or what is under the point did). {AGAIN} If another app is in front that \
             you did not open, the user may be using the phone: ask them.",
            aimed.id,
            changed * 100.0
          ));
        }
      }
    }
    // Taken or stopped while looking.
    self.free(phone)?;
    if dropped.load(SeqCst) {
      return Err("stopped: nothing was sent".into());
    }
    let link = s.link.as_mut().ok_or("the session closed")?;
    if let Err(e) = link.send(&plan.input).await {
      // Never sent again: it may have arrived.
      lost(&mut s);
      return Err(format!(
        "the connection failed while sending ({e}): it may have been delivered or not, and is \
         not sent again. Capture the screen to see"
      ));
    }
    tokio::time::sleep(settle).await;
    let after = match self.look(phone, &mut s, None).await {
      Ok((screen, shown)) => Ok(self.remember(phone, &plan.who, screen, shown)),
      Err(e) => Err(e),
    };
    self.keep(phone, &mut s);
    Ok(Acted { after })
  }

  /// The screen, over a session opened for it when there is none, once more
  /// when that one turns out dead: looking is safe to repeat. With `input`,
  /// what it goes through is opened first.
  async fn look(
    &self,
    phone: &Arc<Phone>,
    s: &mut Session,
    input: Option<&Input>,
  ) -> Result<(Screen, screen::Shown)> {
    for again in [s.link.is_some(), false] {
      self.free(phone)?;
      let link = self.open(phone, s).await?;
      let png = async {
        if link.locked().await? {
          return Ok(None);
        }
        if let Some(input) = input {
          link.ready(input).await?;
        }
        link.screenshot().await.map(Some)
      }
      .await;
      match png {
        Ok(Some(png)) => {
          // Taken while it was made: not theirs to see.
          self.free(phone)?;
          return tokio::task::spawn_blocking(move || screen::decode(&png))
            .await
            .map_err(|e| e.to_string())?;
        }
        Ok(None) => {
          return Err("the phone is locked: ask the user to unlock it (nothing here can)".into());
        }
        Err(e) => {
          lost(s);
          if !again {
            return Err(e);
          }
        }
      }
    }
    unreachable!("the last try returns")
  }

  async fn open<'a>(&self, phone: &Phone, s: &'a mut Session) -> Result<&'a mut Box<dyn Link>> {
    if s.link.is_none() {
      let link = match self.backend.open(&phone.udid, s.stream_left).await {
        Ok(link) => link,
        // What the user has to do, when that is why.
        Err(e) => {
          let checks = self.backend.check(&phone.udid).await;
          return Err(match checks.into_iter().find(|c| !c.good) {
            Some(c) => format!(
              "{}: {}. Tell the user: {}",
              c.what,
              c.said,
              c.fix.unwrap_or_default()
            ),
            None => e,
          });
        }
      };
      s.stream_left = false;
      s.link = Some(link);
    }
    Ok(s.link.as_mut().expect("just opened"))
  }

  /// Marks the session used, and closes it once it is not.
  fn keep(&self, phone: &Arc<Phone>, s: &mut Session) {
    let now = Instant::now();
    s.used = Some(now);
    let phone: Weak<Phone> = Arc::downgrade(phone);
    tokio::spawn(async move {
      tokio::time::sleep(IDLE).await;
      let Some(phone) = phone.upgrade() else { return };
      let mut s = phone.session.lock().await;
      if s.used == Some(now)
        && let Some(link) = s.link.take()
      {
        link.close().await;
      }
    });
  }

  fn remember(&self, phone: &Phone, who: &Who, screen: Screen, shown: screen::Shown) -> Shot {
    // Not to be guessed by a call sent along with the capture.
    let n = self.made.fetch_add(1, SeqCst);
    let mut h = blake3::Hasher::new();
    h.update(&shown.jpeg).update(&n.to_le_bytes());
    h.update(who.thread.as_bytes());
    let id = format!("s{}", &h.finalize().to_hex()[..6]);
    let mut seen = phone.seen.lock().expect("seen lock");
    if seen.len() == KEPT {
      seen.pop_front();
    }
    seen.push_back(Arc::new(Seen {
      id: id.clone(),
      who: who.clone(),
      screen,
      width: shown.width,
      height: shown.height,
    }));
    Shot {
      id,
      phone: phone.id.clone(),
      jpeg: shown.jpeg,
      width: shown.width,
      height: shown.height,
    }
  }

  fn held_by(&self, phone: &str) -> Option<String> {
    self.held.lock().expect("held lock").get(phone).cloned()
  }

  /// Refused while its user has the phone.
  fn free(&self, phone: &Phone) -> Result<()> {
    match self.held_by(&phone.id) {
      None => Ok(()),
      Some(why) => Err(format!(
        "the user has {} in hand ({why}) and has not handed it back: call phone_handoff to ask \
         them for it",
        phone.id
      )),
    }
  }

  fn hold(&self, phone: &str, why: Option<&str>) -> Result<()> {
    let mut held = self.held.lock().expect("held lock");
    match why {
      Some(why) => held.insert(phone.to_owned(), why.to_owned()),
      None => held.remove(phone),
    };
    let Some(file) = &self.file else {
      return Ok(());
    };
    let write = || {
      if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
      }
      let new = file.with_extension("new");
      std::fs::write(&new, serde_json::to_vec(&*held)?)?;
      std::fs::rename(&new, file)
    };
    write().map_err(|e| format!("{}: {e}", file.display()))
  }

  /// Gives the phone to its user: nothing more is sent to it or seen of it,
  /// by any thread, until [`Engine::hand_back`]. Returns once what was going
  /// on is over and the session closed.
  pub async fn hand_over(&self, target: Option<&str>, why: &str) -> Result<String> {
    let phone = self.phone(target).await?;
    self.hold(&phone.id, Some(why))?;
    let mut s = phone.session.lock().await;
    if let Some(link) = s.link.take() {
      link.close().await;
    }
    phone.seen.lock().expect("seen lock").clear();
    Ok(phone.id.clone())
  }

  /// The user gave the phone back.
  pub fn hand_back(&self, phone: &str) -> Result<()> {
    self.hold(phone, None)
  }
}

const NONE: &str = "no iPhone is on USB: ask the user to plug it in, unlock it and tap Trust if \
  it asks (`stitch phone doctor` says what is missing)";
const AGAIN: &str = "Capture the screen again and look at it before acting.";
const SIDEWAYS: &str = "the screen is held sideways, where touches cannot be placed yet: ask the \
  user to turn it upright";

/// Forgets a session that failed.
fn lost(s: &mut Session) {
  if let Some(link) = s.link.take() {
    s.stream_left |= link.streaming();
  }
}

#[cfg(test)]
mod tests {
  use std::sync::atomic::AtomicUsize;

  use super::*;
  use crate::screen::tests::png;
  use crate::{Found, Fut};

  /// A phone in memory. Its screen is a flat shade with, on a banner, a
  /// lighter band at the top.
  #[derive(Default)]
  struct Fake {
    sent: Mutex<Vec<Input>>,
    shade: AtomicUsize,
    /// Looks that still see a banner.
    banner: AtomicUsize,
    locked: AtomicBool,
    /// The next operations that fail: of looking, of sending.
    fail_look: AtomicUsize,
    fail_send: AtomicBool,
    streaming: AtomicBool,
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
    fn ready<'a>(&'a mut self, _: &'a Input) -> Fut<'a, Result<()>> {
      Box::pin(async { Ok(()) })
    }
    fn send<'a>(&'a mut self, input: &'a Input) -> Fut<'a, Result<()>> {
      Box::pin(async {
        self.0.sent.lock().unwrap().push(input.clone());
        if self.0.fail_send.swap(false, SeqCst) {
          return Err("gone".into());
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
          app("Diary", "example.private"),
        ])
      })
    }
    fn streaming(&self) -> bool {
      self.0.streaming.load(SeqCst)
    }
    fn close(self: Box<Self>) -> Fut<'static, ()> {
      self.0.closed.fetch_add(1, SeqCst);
      Box::pin(async {})
    }
  }

  fn who(thread: &str) -> Who {
    Who {
      thread: thread.into(),
      run: None,
    }
  }

  fn engine() -> (Arc<Engine>, Arc<Fake>) {
    let fake = Arc::new(Fake::default());
    (Engine::new(Arc::new(Fakes(fake.clone())), None), fake)
  }

  async fn tap(e: &Arc<Engine>, who: &Who, id: &str, y: f64) -> Result<Acted> {
    let plan = e
      .plan(None, who, Some(id), &[(200.0, y)], false, |p| {
        Input::Tap(p[0])
      })
      .await?;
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
    assert!(err.contains("near_top"), "{err}");
    let plan = e
      .plan(None, &me, Some(&shot.id), &[(200.0, 90.0)], true, |p| {
        Input::Tap(p[0])
      })
      .await
      .unwrap();
    e.act(plan, Duration::ZERO).await.unwrap();
    assert_eq!(fake.sent.lock().unwrap().len(), 1);
    for out in [(-1.0, 400.0), (200.0, 874.0), (f64::NAN, 400.0)] {
      let at = [out];
      let plan = e.plan(None, &me, Some(&shot.id), &at, true, |p| Input::Tap(p[0]));
      assert!(plan.await.is_err(), "{out:?}");
    }
  }

  #[tokio::test(start_paused = true)]
  async fn a_capture_made_in_the_same_script_was_not_seen() {
    let (e, fake) = engine();
    let run = |n: u8| Who {
      thread: "t".into(),
      run: Some(Arc::new(n)),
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
    // The link died while unused, with a stream on: the next stops it.
    fake.streaming.store(true, SeqCst);
    fake.fail_look.store(1, SeqCst);
    tap(&e, &me, &shot.id, 437.0).await.unwrap();
    assert_eq!(*fake.opened.lock().unwrap(), [false, true]);
    fake.streaming.store(false, SeqCst);
    fake.fail_send.store(true, SeqCst);
    let err = tap(&e, &me, &shot.id, 437.0).await.unwrap_err();
    assert!(err.contains("may have been delivered"), "{err}");
    assert_eq!(fake.sent.lock().unwrap().len(), 2);
    // Dead for good: an error, after two tries.
    fake.fail_look.store(9, SeqCst);
    assert!(e.capture(None, &me).await.is_err());
  }

  #[tokio::test(start_paused = true)]
  async fn an_action_stopped_before_it_is_sent_never_is() {
    let (e, fake) = engine();
    let me = who("t");
    let shot = e.capture(None, &me).await.unwrap();
    fake.slow_look.store(true, SeqCst);
    let slow = tap(&e, &me, &shot.id, 437.0);
    assert!(
      tokio::time::timeout(Duration::from_millis(500), slow)
        .await
        .is_err()
    );
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert!(fake.sent.lock().unwrap().is_empty());
  }

  #[tokio::test(start_paused = true)]
  async fn a_phone_in_its_users_hands_is_left_alone_until_handed_back() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("phone/held.json");
    let fake = Arc::new(Fake::default());
    let make = || Engine::new(Arc::new(Fakes(fake.clone())), Some(file.clone()));
    let e = make();
    let me = who("t");
    let shot = e.capture(None, &me).await.unwrap();
    let plan = e.plan(None, &me, Some(&shot.id), &[(200.0, 437.0)], false, |p| {
      Input::Tap(p[0])
    });
    let plan = plan.await.unwrap();
    let id = e.hand_over(None, "log in").await.unwrap();
    assert_eq!(fake.closed.load(SeqCst), 1);
    for err in [
      // Planned (and approved) before: still not sent.
      e.act(plan, Duration::ZERO).await.unwrap_err(),
      e.capture(None, &who("other")).await.unwrap_err(),
      e.apps(None, "calc").await.unwrap_err(),
      // Nor after a restart.
      make().capture(None, &me).await.unwrap_err(),
    ] {
      assert!(err.contains("phone_handoff"), "{err}");
    }
    e.hand_back(&id).unwrap();
    assert!(fake.sent.lock().unwrap().is_empty());
    // What was seen before is not to be aimed at.
    assert!(tap(&e, &me, &shot.id, 437.0).await.is_err());
    assert!(make().capture(None, &me).await.is_ok());
  }

  #[tokio::test(start_paused = true)]
  async fn only_the_apps_asked_for_are_named() {
    let (e, _) = engine();
    let apps = e.apps(None, "calc").await.unwrap();
    assert_eq!(apps.len(), 1);
    assert_eq!(apps[0].bundle, "com.apple.calculator");
    assert!(e.apps(None, " ").await.is_err());
  }
}
