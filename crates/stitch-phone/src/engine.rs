//! One session per phone, its operations one at a time, and the rules that
//! keep an action from landing on something nobody looked at (design §2.37).

use std::any::Any;
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::time::Instant;

use crate::screen::{self, BANNER, Now, STATUS_BAR, Screen};
use crate::state::{Call, Kept};
use crate::{App, Backend, Check, Input, Link, Point, Result};

/// A session unused this long is closed.
const IDLE: Duration = Duration::from_secs(60);
/// How old the last look may be when the input goes out: later (a slow disk,
/// a busy machine), it does not.
const FRESH: Duration = Duration::from_secs(3);
/// How long a banner over the screen is waited out, and between looks.
const BANNER_WAIT: Duration = Duration::from_secs(15);
const BANNER_LOOK: Duration = Duration::from_millis(1500);
/// Apps named at most, and the shortest text they are found by.
const APPS: usize = 20;
const APP_TEXT: usize = 3;
/// How long a call that sent something before the node restarted is refused,
/// from the first time: as long as a script making it may run.
const AGAIN_FOR: Duration = Duration::from_secs(600);
/// Captures kept per phone.
const KEPT: usize = 8;

/// The script run a call came from, if any: told apart by address, so it is
/// kept while a capture made in it is.
pub type Run = Arc<dyn Any + Send + Sync>;

/// Whose call it is.
#[derive(Clone)]
pub struct Who {
  pub thread: String,
  /// The tool call, the script's when a script makes it: the same when the
  /// node runs it again after a restart.
  pub call: String,
  pub run: Option<Run>,
}

/// A phone, as listed.
pub struct Listed {
  /// Stable, and does not give the phone's identifier away.
  pub id: String,
  pub checks: Vec<Check>,
  /// Its user has it.
  pub held: bool,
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
  /// The phone's, when it was planned.
  hands: u64,
}

impl Planned {
  pub fn phone(&self) -> &str {
    &self.phone.id
  }

  pub fn input(&self) -> &Input {
    &self.input
  }
}

/// A phone given to its user.
#[derive(Debug)]
pub struct Given {
  pub phone: String,
  pub token: String,
  /// A display stream of ours may still run: it could not be stopped.
  pub streaming: bool,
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
  /// An operation is under way: still set at the next, it was interrupted,
  /// and its answer may yet come for the next one's.
  busy: bool,
}

impl Session {
  /// Forgets a link that failed.
  fn lost(&mut self) {
    self.busy = false;
    self.link = None;
  }
}

struct Phone {
  id: String,
  udid: String,
  session: tokio::sync::Mutex<Session>,
  seen: Mutex<VecDeque<Arc<Seen>>>,
  /// How often its user was given it: what was planned before is void.
  hands: AtomicU64,
}

/// The phones of this machine.
pub struct Engine {
  backend: Arc<dyn Backend>,
  phones: Mutex<HashMap<String, Arc<Phone>>>,
  /// Why it could not be read, when it could not: then nothing is done.
  kept: Result<Kept>,
  /// Calls something was sent for before the node restarted, and when one
  /// was first made again.
  before: Mutex<Vec<(Call, Option<Instant>)>>,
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
  /// `file`: what has to outlive the process.
  pub fn new(backend: Arc<dyn Backend>, file: Option<PathBuf>) -> Arc<Self> {
    let kept = Kept::open(file);
    let sent = kept
      .as_ref()
      .map_or(Vec::new(), |k| k.read(|s| s.sent.clone()));
    Arc::new(Engine {
      backend,
      phones: Mutex::default(),
      kept,
      before: Mutex::new(sent.into_iter().map(|(c, _)| (c, None)).collect()),
      made: AtomicU64::new(0),
    })
  }

  /// Stops a display stream that the node left on a phone when it stopped,
  /// if the phone is here.
  pub fn tidy(self: &Arc<Self>) {
    if !self
      .kept()
      .is_ok_and(|k| k.read(|s| !s.streaming.is_empty()))
    {
      return;
    }
    let engine = self.clone();
    tokio::spawn(async move {
      for phone in engine.phones().await.unwrap_or_default() {
        let mut s = phone.session.lock().await;
        if engine.free(&phone).is_ok() {
          engine.stop_stream(&phone, &mut s).await;
        }
      }
    });
  }

  fn kept(&self) -> Result<&Kept> {
    self.kept.as_ref().map_err(Clone::clone)
  }

  /// Whether a display stream of ours may run on the phone.
  fn streaming(&self, phone: &Phone) -> bool {
    self
      .kept()
      .is_ok_and(|k| k.read(|s| s.streaming.contains(&phone.id)))
  }

  fn set_streaming(&self, phone: &Phone, on: bool) -> Result<()> {
    if self.streaming(phone) == on {
      return Ok(());
    }
    self.kept()?.change(|s| {
      if on {
        s.streaming.insert(phone.id.clone());
      } else {
        s.streaming.remove(&phone.id);
      }
    })
  }

  /// Stops the display stream a lost session left, by opening another.
  async fn stop_stream(&self, phone: &Phone, s: &mut Session) {
    if s.link.is_some() || !self.streaming(phone) {
      return;
    }
    if let Ok(link) = self.backend.open(&phone.udid, true).await {
      let _ = self.set_streaming(phone, false);
      let _ = link.close().await;
    }
  }

  async fn close(&self, phone: &Phone, s: &mut Session) {
    s.busy = false;
    if let Some(link) = s.link.take()
      && link.close().await.is_ok()
    {
      let _ = self.set_streaming(phone, false);
    }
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
            hands: Default::default(),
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
      // In its user's hands, it is not even asked how it is.
      let held = self.free(&p).is_err();
      out.push(Listed {
        id: p.id.clone(),
        checks: if held {
          Vec::new()
        } else {
          self.backend.check(&p.udid).await
        },
        held,
      });
    }
    Ok(out)
  }

  /// The apps whose name has `part` in it, and how many more there are:
  /// never all of them, which would say much of the phone's user.
  pub async fn apps(
    self: &Arc<Self>,
    target: Option<&str>,
    part: &str,
  ) -> Result<(Vec<App>, usize)> {
    let part = part.trim().to_lowercase();
    if part.chars().filter(|c| c.is_alphanumeric()).count() < APP_TEXT {
      return Err(format!("say at least {APP_TEXT} letters of the app's name"));
    }
    let phone = self.phone(target).await?;
    let mut s = phone.session.lock().await;
    for again in [s.link.is_some(), false] {
      self.free(&phone)?;
      let link = self.open(&phone, &mut s).await?;
      match link.apps().await {
        Ok(mut apps) => {
          s.busy = false;
          apps.retain(|a| a.name.to_lowercase().contains(&part));
          apps.sort_by(|a, b| a.name.cmp(&b.name));
          let more = apps.len().saturating_sub(APPS);
          apps.truncate(APPS);
          return Ok((apps, more));
        }
        Err(e) => {
          s.lost();
          if !again {
            return Err(e);
          }
        }
      }
    }
    unreachable!("the last try returns")
  }

  /// A screenshot, which the thread may then aim at.
  pub async fn capture(self: &Arc<Self>, target: Option<&str>, who: &Who) -> Result<Shot> {
    let phone = self.phone(target).await?;
    let mut s = phone.session.lock().await;
    let (screen, shown, _) = self.look(&phone, &mut s, None).await?;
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
    self.not_again(who)?;
    let phone = self.phone(target).await?;
    let hands = phone.hands.load(SeqCst);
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
      // Not compared, since it changes by itself.
      if points.iter().any(|p| p.y < STATUS_BAR) {
        return Err("a touch cannot begin or end in the status bar".into());
      }
      if points.first().is_some_and(|p| p.y < BANNER) && !near_top {
        return Err(format!(
          "that point is in the top fifth of the screen, where a notification can appear just \
           before the touch and take it, opening another app. Prefer another way: launch the \
           app you want, swipe from the left edge to go back, scroll the target down, or hand \
           off to the user. If only this will do, repeat it with near_top: true (from y = {} \
           on, none is needed)",
          (h * BANNER).ceil()
        ));
      }
    } else if !at.is_empty() {
      return Err("a touch names the capture its point was read from".into());
    }
    let input = make(&points);
    Ok(Planned {
      phone,
      who: who.clone(),
      input,
      aimed,
      points,
      hands,
    })
  }

  /// Refuses a call something was sent for before the node restarted. The
  /// node runs again only a call that waited on the user with nothing of it
  /// run; should it take this one for such, it would send it again.
  fn not_again(&self, who: &Who) -> Result<()> {
    let mut before = self.before.lock().expect("before lock");
    before.retain(|(_, first)| first.is_none_or(|t| t.elapsed() < AGAIN_FOR));
    let call = who.call();
    let Some((_, first)) = before.iter_mut().find(|(c, _)| *c == call) else {
      return Ok(());
    };
    first.get_or_insert_with(Instant::now);
    Err(
      "the node restarted while this call ran, after it had sent something to the phone: it may \
       have been delivered, and is not sent again. Capture the screen to see"
        .into(),
    )
  }

  /// Sends a planned action, once, if the screen is still the one it was
  /// aimed at; then looks again after `settle`. Dropped before it is sent,
  /// it never is; dropped while it is, it is finished (a finger is not left
  /// down), but typing, which stops at a whole key.
  pub async fn act(self: &Arc<Self>, plan: Planned, settle: Duration) -> Result<Acted> {
    let dropped = Arc::new(AtomicBool::new(false));
    let _asked = Asked(dropped.clone());
    let engine = self.clone();
    tokio::spawn(async move { engine.perform(plan, settle, &dropped).await })
      .await
      .map_err(|e| format!("the action failed: {e}; it may have been delivered"))?
  }

  async fn perform(
    self: &Arc<Self>,
    plan: Planned,
    settle: Duration,
    dropped: &AtomicBool,
  ) -> Result<Acted> {
    let phone = &plan.phone;
    let mut s = phone.session.lock().await;
    let deadline = Instant::now() + BANNER_WAIT;
    let at = loop {
      if dropped.load(SeqCst) {
        return Err("stopped: nothing was sent".into());
      }
      let (now, _, at) = self.look(phone, &mut s, Some(&plan.input)).await?;
      if !plan.points.is_empty() && now.sideways() {
        return Err(SIDEWAYS.into());
      }
      let Some(aimed) = &plan.aimed else { break at };
      match aimed.screen.compare(&now, &plan.points) {
        Now::Same => break at,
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
    };
    // Taken or stopped while looking, or taken and given back since it was
    // planned.
    self.free(phone)?;
    if phone.hands.load(SeqCst) != plan.hands {
      return Err(format!(
        "nothing was sent: the user had the phone since. {AGAIN}"
      ));
    }
    // Written down before it is sent: a node that stops from here on does
    // not send it again.
    let noted = self.kept()?.change(|s| s.note(plan.who.call()));
    noted.map_err(|e| format!("nothing was sent: {e}"))?;
    let go = || !dropped.load(SeqCst) && self.free(phone).is_ok();
    // Last, since writing takes its time.
    if !go() {
      return Err("stopped, or the user took the phone: nothing was sent".into());
    }
    if at.elapsed() > FRESH {
      return Err(format!(
        "nothing was sent: this computer took too long after the last look. {AGAIN}"
      ));
    }
    let link = s.link.as_mut().ok_or("the session closed")?;
    if let Err(e) = link.send(&plan.input, &go).await {
      // Never sent again: it may have arrived.
      s.lost();
      return Err(format!(
        "the action was not finished ({e}): it may have been delivered, whole or in part, and \
         is not sent again. Capture the screen to see"
      ));
    }
    tokio::time::sleep(settle).await;
    let looked = self.look(phone, &mut s, None).await;
    let after = looked.map(|(screen, shown, _)| self.remember(phone, &plan.who, screen, shown));
    Ok(Acted { after })
  }

  /// The screen, over a session opened for it when there is none, once more
  /// when that one turns out dead: looking is safe to repeat. With `input`,
  /// what it goes through is opened first.
  async fn look(
    self: &Arc<Self>,
    phone: &Arc<Phone>,
    s: &mut Session,
    input: Option<&Input>,
  ) -> Result<(Screen, screen::Shown, Instant)> {
    for again in [s.link.is_some(), false] {
      self.free(phone)?;
      let link = self.open(phone, s).await?;
      let looked = async {
        if let Some(input) = input {
          let mark = |on| self.set_streaming(phone, on);
          link.ready(input, &mark).await?;
        }
        let at = Instant::now();
        let png = link.screenshot().await?;
        // Whether it is locked is asked while the picture is read: as late
        // as it can be, at no cost.
        let read = tokio::task::spawn_blocking(move || screen::decode(&png));
        Ok::<_, String>((read, link.locked().await?, at))
      };
      match looked.await {
        Ok((read, locked, at)) => {
          s.busy = false;
          // Taken while it was made: not theirs to see.
          self.free(phone)?;
          if locked {
            return Err("the phone is locked: ask the user to unlock it (nothing here can)".into());
          }
          let (screen, shown) = read.await.map_err(|e| e.to_string())??;
          return Ok((screen, shown, at));
        }
        Err(e) => {
          s.lost();
          if !again {
            return Err(e);
          }
        }
      }
    }
    unreachable!("the last try returns")
  }

  /// The session's link, opened when there is none, and marked busy.
  async fn open<'a>(
    self: &Arc<Self>,
    phone: &Arc<Phone>,
    s: &'a mut Session,
  ) -> Result<&'a mut Box<dyn Link>> {
    if s.busy {
      s.lost();
    }
    if s.link.is_none() {
      let left = self.streaming(phone);
      let link = match self.backend.open(&phone.udid, left).await {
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
      // Before it is kept: failing here, the session is not left open.
      self.set_streaming(phone, false)?;
      s.link = Some(link);
    }
    self.keep(phone, s);
    s.busy = true;
    Ok(s.link.as_mut().expect("just opened"))
  }

  /// Marks the session used, and closes it once it is not.
  fn keep(self: &Arc<Self>, phone: &Arc<Phone>, s: &mut Session) {
    let now = Instant::now();
    s.used = Some(now);
    let (engine, phone) = (Arc::downgrade(self), Arc::downgrade(phone));
    tokio::spawn(async move {
      tokio::time::sleep(IDLE).await;
      let (Some(engine), Some(phone)) = (engine.upgrade(), phone.upgrade()) else {
        return;
      };
      let mut s = phone.session.lock().await;
      if s.used == Some(now) {
        engine.close(&phone, &mut s).await;
        if engine.free(&phone).is_ok() {
          engine.stop_stream(&phone, &mut s).await;
        }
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

  /// Refused while its user has the phone.
  fn free(&self, phone: &Phone) -> Result<()> {
    if self.kept()?.read(|s| s.held.contains_key(&phone.id)) {
      return Err(format!(
        "the user has {} in hand and has not given it back: call phone_handoff to ask them for it",
        phone.id
      ));
    }
    Ok(())
  }

  /// Gives the phone to its user: nothing more is sent to it or seen of it,
  /// by any thread, until [`Engine::hand_back`] with the token this gives. Given again meanwhile, only the last one's token
  /// counts. Returns once what was going on is over and the session closed,
  /// which happens also when this is dropped.
  pub async fn hand_over(self: &Arc<Self>, target: Option<&str>) -> Result<Given> {
    let phone = self.phone(target).await?;
    let id = phone.id.clone();
    let token = uuid::Uuid::new_v4().to_string();
    self.kept()?.change(|s| {
      s.held.insert(id.clone(), token.clone());
    })?;
    phone.hands.fetch_add(1, SeqCst);
    let engine = self.clone();
    let closing = tokio::spawn(async move {
      let mut s = phone.session.lock().await;
      engine.close(&phone, &mut s).await;
      // The user is not asked before this is over.
      engine.stop_stream(&phone, &mut s).await;
      phone.seen.lock().expect("seen lock").clear();
      engine.streaming(&phone)
    });
    let streaming = closing.await.map_err(|e| e.to_string())?;
    Ok(Given {
      phone: id,
      token,
      streaming,
    })
  }

  /// The user gave the phone back; false when it was handed to them again
  /// since, and the answer to that is what counts.
  pub fn hand_back(&self, phone: &str, token: &str) -> Result<bool> {
    self.kept()?.change(|s| {
      let ours = s.held.get(phone).is_none_or(|t| t == token);
      if ours {
        s.held.remove(phone);
      }
      ours
    })
  }
}

impl Who {
  fn call(&self) -> Call {
    Call {
      thread: self.thread.clone(),
      call: self.call.clone(),
    }
  }
}

const NONE: &str = "no iPhone is on USB: ask the user to plug it in, unlock it and tap Trust if \
  it asks (`stitch phone doctor` says what is missing)";
const AGAIN: &str = "Capture the screen again and look at it before acting.";
const SIDEWAYS: &str = "the screen is held sideways, where touches cannot be placed yet: ask the \
  user to turn it upright";

#[cfg(test)]
mod tests;
