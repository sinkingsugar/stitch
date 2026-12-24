//! The phone tools' calls: inputs read, the user asked, `stitch-phone`'s
//! engine called.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Duration;

use serde_json::Value;
use stitch_phone::{Button, Engine, Input, Key, Point, Shot, Who};

use crate::desktop::tools::CallCtx;
use crate::tools::{ApprovalRequest, ToolImage, ToolOutcome};

const MAX_TEXT: usize = 500;

pub(super) async fn call(
  engine: &Arc<Engine>,
  ctx: &CallCtx<'_>,
  id: &str,
  name: &str,
  input: &Value,
) -> ToolOutcome {
  let who = Who {
    thread: ctx.thread.to_string(),
    call: id.to_owned(),
    run: crate::otter::calls::run(),
  };
  let done = match name {
    "phone_list" => list(engine, ctx, input).await,
    "phone_capture" => {
      let target = input.get("target").and_then(Value::as_str);
      match engine.capture(target, &who).await {
        Ok(shot) => shown(ctx, shot, "Captured").await,
        Err(e) => Err(e),
      }
    }
    "phone_act" => act(engine, ctx, &who, input).await,
    "phone_handoff" => handoff(engine, ctx, input).await,
    _ => Err(format!("no phone tool {name}")),
  };
  done.unwrap_or_else(ToolOutcome::err)
}

async fn list(
  engine: &Arc<Engine>,
  ctx: &CallCtx<'_>,
  input: &Value,
) -> Result<ToolOutcome, String> {
  let phones = engine.list().await?;
  if phones.is_empty() {
    return Ok(ToolOutcome::ok(format!(
      "No iPhone is on USB on {}. Ask the user to plug it in, unlock it and tap Trust if it asks.",
      ctx.node
    )));
  }
  let mut out = format!("iPhones on {}:", ctx.node);
  for p in phones {
    out.push_str(&format!("\n- `{}`", p.id));
    if p.held {
      out.push_str(", in the user's hands");
    }
    match p.checks.iter().find(|c| !c.good) {
      None => out.push_str(": ready"),
      Some(c) => out.push_str(&format!(
        ": not ready. {}: {}. Tell the user: {}",
        c.what,
        c.said,
        c.fix.as_deref().unwrap_or("run `stitch phone doctor`")
      )),
    }
  }
  if let Some(part) = input.get("apps").and_then(Value::as_str) {
    let target = input.get("target").and_then(Value::as_str);
    let (apps, more) = engine.apps(target, part).await?;
    if apps.is_empty() {
      out.push_str(&format!("\nNo app has \"{part}\" in its name."));
    }
    for a in apps {
      out.push_str(&format!("\n- {}: `{}`", a.name, a.bundle));
    }
    if more > 0 {
      out.push_str(&format!("\n{more} more: say more of the name."));
    }
  }
  Ok(ToolOutcome::ok(out))
}

/// `shot` as a tool's result, its image in the thread's scratch directory.
async fn shown(ctx: &CallCtx<'_>, shot: Shot, before: &str) -> Result<ToolOutcome, String> {
  let dir = ctx.scratch.to_path_buf();
  let path = dir.join(format!("phone-{}.jpg", shot.id));
  let (to, jpeg) = (path.clone(), shot.jpeg);
  tokio::task::spawn_blocking(move || {
    std::fs::create_dir_all(&dir)?;
    std::fs::write(&to, jpeg)
  })
  .await
  .map_err(|e| e.to_string())?
  .map_err(|e| format!("the capture was not saved: {e}"))?;
  let mut out = ToolOutcome::ok(format!(
    "{before} `{}`: capture `{}`, {}x{} px. Points for phone_act are in this image's pixels, \
     with capture: \"{}\".",
    shot.phone, shot.id, shot.width, shot.height, shot.id
  ));
  out.images.push(ToolImage {
    path,
    media_type: "image/jpeg".into(),
    label: None,
  });
  Ok(out)
}

/// An action as read from the tool's input: its points, and what they make.
struct Asked {
  at: Vec<(f64, f64)>,
  what: What,
}

enum What {
  Tap,
  LongPress(u64),
  Swipe(u64),
  Whole(Input),
}

impl What {
  fn on(self, p: &[Point]) -> Input {
    match self {
      What::Tap => Input::Tap(p[0]),
      What::LongPress(ms) => Input::LongPress(p[0], ms),
      What::Swipe(ms) => Input::Swipe(p[0], p[1], ms),
      What::Whole(input) => input,
    }
  }
}

fn parse(input: &Value) -> Result<Asked, String> {
  let text = |k: &str| input.get(k).and_then(Value::as_str);
  let action = text("action").ok_or("phone_act needs `action`")?;
  let need = |k: &str| text(k).ok_or_else(|| format!("{action} needs `{k}`"));
  let point = |x: &str, y: &str| {
    let n = |k: &str| {
      let n = input.get(k).and_then(Value::as_f64);
      n.ok_or_else(|| format!("{action} needs a number in `{k}`"))
    };
    Ok::<_, String>((n(x)?, n(y)?))
  };
  let ms = |or: u64| match input.get("ms").filter(|v| !v.is_null()) {
    None => Ok(or),
    Some(v) => match v.as_u64() {
      Some(n @ 50..=5000) => Ok(n),
      _ => Err("`ms` is between 50 and 5000".to_owned()),
    },
  };
  let one_of = |k: &str, names: &[&str]| format!("`{k}` is one of {}", names.join(", "));
  Ok(match action {
    "tap" => Asked {
      at: vec![point("x", "y")?],
      what: What::Tap,
    },
    "long_press" => Asked {
      at: vec![point("x", "y")?],
      what: What::LongPress(ms(800)?),
    },
    "swipe" => Asked {
      at: vec![point("x", "y")?, point("to_x", "to_y")?],
      what: What::Swipe(ms(300)?),
    },
    other => Asked {
      at: Vec::new(),
      what: What::Whole(match other {
        "text" => {
          let t = need("text")?;
          if t.is_empty() || t.len() > MAX_TEXT {
            return Err(format!("`text` has 1 to {MAX_TEXT} characters"));
          }
          if let Some(c) = t.chars().find(|c| !(' '..='~').contains(c)) {
            return Err(format!(
              "{c:?} cannot be typed: only printable ASCII can (nothing was typed). For a new \
               line or to submit, use the key return; for other characters, phone_handoff"
            ));
          }
          Input::Text(t.to_owned())
        }
        "key" => Input::Key(Key::parse(need("key")?).ok_or_else(|| one_of("key", &Key::NAMES))?),
        "button" => Input::Button(
          Button::parse(need("button")?).ok_or_else(|| one_of("button", &Button::NAMES))?,
        ),
        "launch" => {
          let app = need("app")?;
          let ok = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_');
          if app.is_empty() || !app.chars().all(ok) {
            return Err("`app` is a bundle ID (phone_list with `apps` finds it)".into());
          }
          Input::Launch(app.to_owned())
        }
        _ => return Err(format!("unknown phone_act action `{other}`")),
      }),
    },
  })
}

/// The action in words, for the user and the result; points as the agent
/// gave them.
fn describe(input: &Input, at: &[(f64, f64)]) -> String {
  let p = |i: usize| {
    at.get(i)
      .map_or(String::new(), |(x, y)| format!("({x:.0}, {y:.0})"))
  };
  match input {
    Input::Tap(_) => format!("tap at {}", p(0)),
    Input::LongPress(_, ms) => format!("press at {} for {ms} ms", p(0)),
    Input::Swipe(_, _, ms) => format!("swipe from {} to {} in {ms} ms", p(0), p(1)),
    Input::Text(t) => format!("type {t:?}"),
    Input::Key(k) => format!("press the {k:?} key"),
    Input::Button(b) => format!("press the {b:?} button"),
    Input::Launch(app) => format!("open the app {app}"),
  }
}

async fn act(
  engine: &Arc<Engine>,
  ctx: &CallCtx<'_>,
  who: &Who,
  input: &Value,
) -> Result<ToolOutcome, String> {
  if ctx.read_only {
    return Err(
      "phone_act is refused in a read-only thread; use phone_handoff or ask the user to switch \
       the thread to writable."
        .into(),
    );
  }
  let asked = parse(input)?;
  let capture = input.get("capture").and_then(Value::as_str);
  let blind = matches!(asked.what, What::Whole(Input::Button(_) | Input::Launch(_)));
  if capture.is_none() && !blind {
    return Err(
      "phone_act needs `capture`: the ID of the phone_capture you looked at to decide this".into(),
    );
  }
  let near_top = input.get("near_top").and_then(Value::as_bool) == Some(true);
  let settle = input.get("settle_ms").and_then(Value::as_u64);
  let settle = Duration::from_millis(settle.unwrap_or(800).min(10_000));
  let Asked { at, what } = asked;
  let target = input.get("target").and_then(Value::as_str);
  // What is wrong with it is said before the user is asked.
  let plan = engine
    .plan(target, who, capture, &at, near_top, |p| what.on(p))
    .await?;
  let said = describe(plan.input(), &at);
  let phone = plan.phone().to_owned();
  let typed = match plan.input() {
    Input::Text(t) => Some(format!("{} characters typed", t.chars().count())),
    _ => None,
  };
  // Fail closed: without yolo and nobody to ask, nothing is sent.
  if !ctx.asker.yolo {
    let Some(approver) = &ctx.asker.approver else {
      return Err("phone_act needs the user's approval, and there is nobody to ask here".into());
    };
    let top = if near_top {
      " (near the top, where a notification may take it)"
    } else {
      ""
    };
    let line = format!("On {phone} ({}): {said}{top} {}", ctx.node, tag());
    let mut ask = ApprovalRequest::new(ctx.thread.clone(), "phone".into(), line);
    // The user's alone to answer, never a thread's commands.
    ask.user_only = true;
    if !approver(ask).await.allow {
      return Err("the user declined the phone action".into());
    }
  }
  // The screen is checked after the answer, however long it took.
  let done = engine.act(plan, settle).await?;
  // The user saw the text in the question; it is not said again.
  let said = typed.unwrap_or(said);
  let after = match done.after {
    Ok(shot) => {
      let before = format!("Sent to `{phone}`: {said}. Look whether it did what you meant. Now");
      shown(ctx, shot, &before).await
    }
    Err(e) => Err(e),
  };
  // It was sent, whatever came after.
  Ok(after.unwrap_or_else(|e| {
    ToolOutcome::ok(format!(
      "Sent to `{phone}`: {said}. There is no picture of the screen after it ({e}): do not send it \
       again before you see the screen."
    ))
  }))
}

/// Makes a question its own: an answer to another with the same words, asked
/// before or at the same time, is not an answer to it.
fn tag() -> String {
  static ASKED: AtomicU64 = AtomicU64::new(0);
  let n = ASKED.fetch_add(1, Relaxed);
  let now = jiff::Timestamp::now().as_millisecond();
  format!("[{now:x}-{n}]")
}

async fn handoff(
  engine: &Arc<Engine>,
  ctx: &CallCtx<'_>,
  input: &Value,
) -> Result<ToolOutcome, String> {
  let reason = input.get("reason").and_then(Value::as_str).map(str::trim);
  let reason = reason
    .filter(|r| !r.is_empty())
    .ok_or("phone_handoff needs `reason`: what the user has to do")?;
  let minutes = input.get("timeout_minutes").and_then(Value::as_u64);
  let minutes = minutes.unwrap_or(30).clamp(1, 30);
  let Some(approver) = &ctx.asker.approver else {
    return Err("there is nobody to hand the phone to here".into());
  };
  let target = input.get("target").and_then(Value::as_str);
  let given = engine.hand_over(target).await?;
  let phone = given.phone;
  // Theirs all the same, and they have to know.
  let warning = if given.streaming {
    " Before you begin, unplug it: Stitch could not make sure that the phone stopped sending its \
     screen to this computer."
  } else {
    ""
  };
  let mut ask = ApprovalRequest::new(
    ctx.thread.clone(),
    "phone".into(),
    format!(
      "Your turn on your iPhone ({phone}, plugged into {}): {reason}.{warning} Stitch leaves it alone \
       meanwhile. Allow: you are done and Stitch may use it again. Decline: you will not do it, \
       and Stitch may use it again. {}",
      ctx.node,
      tag()
    ),
  );
  ask.user_only = true;
  // Not answered (time out, the thread stopped): the phone stays theirs.
  let Ok(answer) = tokio::time::timeout(Duration::from_secs(minutes * 60), approver(ask)).await
  else {
    return Err(format!(
      "the user has not said they are done with {phone} after {minutes} minutes: it stays theirs. \
       Call phone_handoff again to ask for it back"
    ));
  };
  let why = answer.reason.filter(|r| !r.is_empty());
  if !answer.allow
    && let Some(r) = &why
    && (r.starts_with("the approval could not be recorded") || r.starts_with("withdrawn"))
  {
    return Err(format!(
      "the user was not asked ({r}): {phone} stays theirs. Call phone_handoff again"
    ));
  }
  if !engine.hand_back(&phone, &given.token)? {
    return Err(format!(
      "{phone} was handed to the user again meanwhile, and stays theirs until they answer that"
    ));
  }
  if answer.allow {
    Ok(ToolOutcome::ok(format!(
      "The user is done and handed `{phone}` back. Capture the screen before acting."
    )))
  } else {
    let why = why.map(|r| format!(": {r}")).unwrap_or_default();
    Err(format!("the user declined to take the phone{why}"))
  }
}

#[cfg(test)]
mod tests {
  use std::sync::Mutex;
  use std::sync::atomic::{AtomicU8, Ordering::SeqCst};

  use serde_json::json;
  use stitch_phone::{App, Backend, Check, Found, Fut, Go, Link, Mark};

  use super::*;
  use crate::tools::{Asker, Decision};

  /// A phone in memory: one flat shade.
  #[derive(Clone, Default)]
  struct Fake(Arc<(Mutex<Vec<Input>>, AtomicU8)>);

  impl Backend for Fake {
    fn list(&self) -> Fut<'_, Result<Vec<Found>, String>> {
      let found = Found { udid: "u".into() };
      Box::pin(async { Ok(vec![found]) })
    }
    fn check<'a>(&'a self, _: &'a str) -> Fut<'a, Vec<Check>> {
      Box::pin(async { Vec::new() })
    }
    fn open<'a>(&'a self, _: &'a str, _: bool) -> Fut<'a, Result<Box<dyn Link>, String>> {
      Box::pin(async { Ok(Box::new(self.clone()) as Box<dyn Link>) })
    }
  }

  impl Link for Fake {
    fn locked(&mut self) -> Fut<'_, Result<bool, String>> {
      Box::pin(async { Ok(false) })
    }
    fn screenshot(&mut self) -> Fut<'_, Result<Vec<u8>, String>> {
      let shade = self.0.1.load(SeqCst);
      let img = image::RgbImage::from_pixel(200, 400, image::Rgb([shade; 3]));
      let mut out = std::io::Cursor::new(Vec::new());
      img.write_to(&mut out, image::ImageFormat::Png).unwrap();
      Box::pin(async { Ok(out.into_inner()) })
    }
    fn ready<'a>(&'a mut self, _: &'a Input, _: Mark<'a>) -> Fut<'a, Result<(), String>> {
      Box::pin(async { Ok(()) })
    }
    fn send<'a>(&'a mut self, input: &'a Input, _: Go<'a>) -> Fut<'a, Result<(), String>> {
      self.0.0.lock().unwrap().push(input.clone());
      Box::pin(async { Ok(()) })
    }
    fn apps(&mut self) -> Fut<'_, Result<Vec<App>, String>> {
      Box::pin(async { Ok(Vec::new()) })
    }
    fn close(self: Box<Self>) -> Fut<'static, Result<(), String>> {
      Box::pin(async { Ok(()) })
    }
  }

  struct Bench {
    fake: Fake,
    engine: Arc<Engine>,
    dir: tempfile::TempDir,
    asked: Arc<Mutex<Vec<ApprovalRequest>>>,
  }

  impl Bench {
    fn new() -> Self {
      let fake = Fake::default();
      Bench {
        engine: Engine::new(Arc::new(fake.clone()), None),
        fake,
        dir: tempfile::tempdir().unwrap(),
        asked: Default::default(),
      }
    }

    /// An asker answering `allow`; `None`: nobody to ask.
    fn asker(&self, yolo: bool, allow: Option<bool>) -> Asker {
      let asked = self.asked.clone();
      Asker {
        read_only: false,
        yolo,
        approver: allow.map(|allow| {
          let approver: crate::tools::Approver = Arc::new(move |r| {
            asked.lock().unwrap().push(r);
            Box::pin(async move {
              Decision {
                allow,
                ..Decision::default()
              }
            })
          });
          approver
        }),
      }
    }

    async fn call(&self, asker: &Asker, read_only: bool, name: &str, input: Value) -> ToolOutcome {
      let ctx = CallCtx {
        node: "here",
        thread: &"2026-12-24T120000Z-n-aaaa".parse().unwrap(),
        asker,
        read_only,
        scratch: self.dir.path(),
      };
      super::call(&self.engine, &ctx, "c1", name, &input).await
    }

    async fn capture(&self) -> String {
      let out = self
        .call(&self.asker(false, None), true, "phone_capture", json!({}))
        .await;
      assert!(out.ok && out.images.len() == 1 && out.images[0].path.is_file());
      let id = out.output.split("capture `").nth(1).unwrap();
      id.split('`').next().unwrap().to_owned()
    }

    fn sent(&self) -> usize {
      self.fake.0.0.lock().unwrap().len()
    }
  }

  #[tokio::test]
  async fn an_action_asks_first_and_fails_closed() {
    let b = Bench::new();
    let tap = json!({"action": "tap", "capture": b.capture().await, "x": 100, "y": 200});
    for (asker, read_only, why) in [
      (b.asker(true, Some(true)), true, "read-only"),
      (b.asker(false, None), false, "nobody to ask"),
      (b.asker(false, Some(false)), false, "declined"),
    ] {
      let out = b.call(&asker, read_only, "phone_act", tap.clone()).await;
      assert!(!out.ok && out.output.contains(why), "{}", out.output);
    }
    assert_eq!(b.sent(), 0);
    assert!(b.asked.lock().unwrap()[0].user_only);
    let line = b.asked.lock().unwrap()[0].command.clone();
    assert!(line.contains("tap at (100, 200)"), "{line}");
    let out = b
      .call(&b.asker(false, Some(true)), false, "phone_act", tap)
      .await;
    assert!(out.ok && out.images.len() == 1, "{}", out.output);
    assert_eq!(b.sent(), 1);
  }

  /// What the screen became while the user made up their mind counts.
  #[tokio::test]
  async fn the_screen_is_checked_after_the_answer() {
    let b = Bench::new();
    let tap = json!({"action": "tap", "capture": b.capture().await, "x": 100, "y": 200});
    let mut asker = b.asker(false, None);
    let fake = b.fake.clone();
    asker.approver = Some(Arc::new(move |_| {
      fake.0.1.store(200, SeqCst);
      Box::pin(async {
        Decision {
          allow: true,
          ..Decision::default()
        }
      })
    }));
    let out = b.call(&asker, false, "phone_act", tap).await;
    assert!(!out.ok && out.output.contains("nothing was sent"));
    assert_eq!(b.sent(), 0);
  }

  #[tokio::test]
  async fn what_cannot_be_done_is_said_before_asking() {
    let b = Bench::new();
    let id = b.capture().await;
    let yes = b.asker(false, Some(true));
    for bad in [
      json!({"action": "tap", "x": 1, "y": 200}),
      json!({"action": "tap", "capture": id, "y": 200}),
      json!({"action": "tap", "capture": id, "x": 1, "y": 20}),
      json!({"action": "tap", "capture": id, "x": 200, "y": 200}),
      json!({"action": "swipe", "capture": id, "x": 1, "y": 200}),
      json!({"action": "long_press", "capture": id, "x": 1, "y": 200, "ms": 60000}),
      json!({"action": "text", "capture": id, "text": "caffè"}),
      json!({"action": "text", "capture": id, "text": "send\n"}),
      json!({"action": "text", "capture": id, "text": ""}),
      json!({"action": "text", "text": "hi"}),
      json!({"action": "button", "button": "lock"}),
      json!({"action": "launch", "app": "Calculator; rm"}),
      json!({"action": "unlock"}),
    ] {
      let out = b.call(&yes, false, "phone_act", bad.clone()).await;
      assert!(!out.ok, "{bad}");
    }
    assert!(b.asked.lock().unwrap().is_empty() && b.sent() == 0);
    let open = json!({"action": "launch", "app": "com.apple.calculator"});
    assert!(b.call(&yes, false, "phone_act", open).await.ok);
  }

  #[tokio::test(start_paused = true)]
  async fn a_handoff_not_answered_leaves_the_phone_to_its_user() {
    let b = Bench::new();
    let give = json!({"reason": "log in", "timeout_minutes": 1});
    let mut never = b.asker(true, None);
    never.approver = Some(Arc::new(|_| Box::pin(std::future::pending())));
    let out = b.call(&never, true, "phone_handoff", give.clone()).await;
    assert!(
      !out.ok && out.output.contains("stays theirs"),
      "{}",
      out.output
    );
    let out = b.call(&never, true, "phone_capture", json!({})).await;
    assert!(!out.ok && out.output.contains("phone_handoff"));
    let done = b.asker(true, Some(true));
    for _ in 0..2 {
      std::thread::sleep(Duration::from_millis(5));
      assert!(b.call(&done, true, "phone_handoff", give.clone()).await.ok);
    }
    // For the user alone, whatever the mode, and a new question each time.
    {
      let asked = b.asked.lock().unwrap();
      assert!(asked.iter().all(|a| a.user_only));
      assert_ne!(asked[0].command, asked[1].command);
    }
    b.capture().await;
  }

  /// The tools on a real phone, by hand: a JSON line `{"tool": …, "input":
  /// {…}}` each, results printed, captures left in the directory it names.
  /// Every action it is given is sent: watch the phone.
  ///
  /// `cargo test -p stitch-node --lib drive_a_real_phone -- --ignored --nocapture`
  #[tokio::test]
  #[ignore = "acts on the iPhone plugged in"]
  async fn drive_a_real_phone() {
    let mut b = Bench::new();
    b.engine = Engine::new(Arc::new(stitch_phone::usb::Usb), None);
    let yes = b.asker(false, Some(true));
    println!("captures in {}", b.dir.path().display());
    for line in std::io::stdin().lines() {
      let Ok(v) = serde_json::from_str::<Value>(&line.unwrap()) else {
        println!("not JSON");
        continue;
      };
      let begun = std::time::Instant::now();
      let tool = v["tool"].as_str().unwrap_or("");
      let out = b.call(&yes, false, tool, v["input"].clone()).await;
      let ms = begun.elapsed().as_millis();
      println!(
        "[{} in {ms} ms] {}",
        if out.ok { "ok" } else { "failed" },
        out.output
      );
      for i in out.images {
        println!("image: {}", i.path.display());
      }
    }
  }
}
