//! The chat engine (llama.cpp's server core in process) against a real
//! tool-capable chat model: `STITCH_CHAT_MODEL` names its GGUF, and
//! `STITCH_CHAT_PROJECTOR` its vision projector for the image test.
//! Without them the tests say so and pass. One engine at a time (the
//! tests run one after the other in one thread: `--test-threads=1` is not
//! needed, they share a lock).

use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use stitch_llama::engine::{Engine, Event, Outcome, Params};

static ONE: Mutex<()> = Mutex::new(());

fn model() -> Option<PathBuf> {
  let p = PathBuf::from(std::env::var_os("STITCH_CHAT_MODEL")?);
  p.is_file().then_some(p)
}

fn projector() -> Option<PathBuf> {
  let p = PathBuf::from(std::env::var_os("STITCH_CHAT_PROJECTOR")?);
  p.is_file().then_some(p)
}

fn params(model: PathBuf) -> Params {
  let mut p = Params::new(model);
  p.context = 8192;
  p
}

const TOOLS: &str = r#"[{"name":"get_weather","description":"The current weather in a city.",
  "parameters":{"type":"object","properties":{"city":{"type":"string"}},"required":["city"]}}]"#;

fn weather_request() -> String {
  format!(
    r#"{{"messages":[{{"role":"system","content":[{{"type":"text","text":"You are a helpful assistant. Use the tools when they help."}}]}},
      {{"role":"user","content":[{{"type":"text","text":"What is the weather in Milan right now? Use the tool."}}]}}],
      "tools":{TOOLS},"max_tokens":400,"sampling":{{"temperature":0}}}}"#
  )
}

#[test]
fn a_tool_call_streams_and_ends_in_the_final_message() {
  let _one = ONE.lock().unwrap();
  let Some(m) = model() else {
    eprintln!("STITCH_CHAT_MODEL not set: skipped");
    return;
  };
  let mut stages = Vec::new();
  let mut e = Engine::load(&params(m), |stage, v| stages.push((stage.to_owned(), v))).unwrap();
  assert!(stages.iter().any(|(_, v)| *v >= 1.0), "{stages:?}");
  let info = e.info().unwrap();
  assert!(info.n_ctx >= 8192, "{info:?}");

  let mut events = Vec::new();
  let out = e
    .chat(&weather_request(), &[], |ev| events.push(ev), || false)
    .unwrap();
  let Outcome::Done { message, usage } = out else {
    panic!("stopped")
  };
  assert_eq!(message.tool_calls.len(), 1, "{message:?}");
  let call = &message.tool_calls[0];
  assert_eq!(call.name, "get_weather");
  assert!(!call.id.is_empty());
  let args: serde_json::Value = serde_json::from_str(&call.arguments).unwrap();
  assert_eq!(args["city"], "Milan");
  assert_eq!(message.finish, "tool_calls");
  assert!(
    events
      .iter()
      .any(|e| matches!(e, Event::ToolStart { name, .. } if name == "get_weather"))
  );
  assert!(usage.prompt > 0 && usage.completion > 0);

  // The same request again reads its prompt from the cache.
  let Outcome::Done {
    usage: again,
    message: same,
  } = e.chat(&weather_request(), &[], |_| {}, || false).unwrap()
  else {
    panic!("stopped")
  };
  assert!(again.cached + 8 >= again.prompt, "{again:?}");
  assert_eq!(same.tool_calls[0].arguments, call.arguments);

  // A request the adapter refuses ends with an error; the engine goes on.
  let bad = r#"{"messages":[{"role":"user","content":[{"type":"image","blob":3,"media_type":"image/png"}]}]}"#;
  assert!(e.chat(bad, &[], |_| {}, || false).is_err());
  assert!(matches!(
    e.chat(&weather_request(), &[], |_| {}, || false).unwrap(),
    Outcome::Done { .. }
  ));
}

#[test]
fn a_stop_ends_the_generation_and_the_next_one_is_the_same() {
  let _one = ONE.lock().unwrap();
  let Some(m) = model() else {
    eprintln!("STITCH_CHAT_MODEL not set: skipped");
    return;
  };
  let mut e = Engine::load(&params(m), |_, _| {}).unwrap();
  let before = e.chat(&weather_request(), &[], |_| {}, || false).unwrap();

  // Stopped mid-answer.
  let seen = AtomicBool::new(false);
  let t = Instant::now();
  let out = e
    .chat(
      &weather_request(),
      &[],
      |ev| {
        if matches!(
          ev,
          Event::Text(_) | Event::Reasoning(_) | Event::ToolStart { .. }
        ) {
          seen.store(true, Ordering::SeqCst);
        }
      },
      || seen.load(Ordering::SeqCst),
    )
    .unwrap();
  assert_eq!(out, Outcome::Stopped);
  assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());

  // Stopped while the prompt is read (a long one).
  let long = "The quick brown fox jumps over the lazy dog. ".repeat(600);
  let req = format!(
    r#"{{"messages":[{{"role":"user","content":[{{"type":"text","text":{}}}]}}],"max_tokens":50}}"#,
    serde_json::to_string(&format!("{long}\nSummarise.")).unwrap()
  );
  let reading = AtomicBool::new(false);
  let stop_at = std::sync::Mutex::new(None::<Instant>);
  let out = e
    .chat(
      &req,
      &[],
      |ev| {
        if matches!(ev, Event::Progress { .. }) && !reading.swap(true, Ordering::SeqCst) {
          *stop_at.lock().unwrap() = Some(Instant::now());
        }
      },
      || reading.load(Ordering::SeqCst),
    )
    .unwrap();
  assert_eq!(out, Outcome::Stopped);
  let after = stop_at.lock().unwrap().map(|t| t.elapsed());
  eprintln!("stop during the prompt took {after:?}");
  assert!(
    after.is_some_and(|d| d < Duration::from_secs(3)),
    "{after:?}"
  );

  // The engine answers the same as before the stops.
  let again = e.chat(&weather_request(), &[], |_| {}, || false).unwrap();
  match (before, again) {
    (Outcome::Done { message: a, .. }, Outcome::Done { message: b, .. }) => {
      assert_eq!(a.tool_calls.len(), b.tool_calls.len());
      assert_eq!(
        a.tool_calls.first().map(|c| &c.arguments),
        b.tool_calls.first().map(|c| &c.arguments)
      );
    }
    other => panic!("{other:?}"),
  }
}

#[test]
fn an_image_is_seen() {
  let _one = ONE.lock().unwrap();
  let (Some(m), Some(p)) = (model(), projector()) else {
    eprintln!("STITCH_CHAT_MODEL or STITCH_CHAT_PROJECTOR not set: skipped");
    return;
  };
  let mut params = params(m);
  params.mmproj = Some(p);
  let mut e = Engine::load(&params, |_, _| {}).unwrap();
  assert!(e.info().unwrap().vision);
  // A red square on white.
  let img = image::RgbImage::from_fn(256, 256, |x, y| {
    if (64..192).contains(&x) && (64..192).contains(&y) {
      image::Rgb([220, 20, 20])
    } else {
      image::Rgb([255, 255, 255])
    }
  });
  let mut png = std::io::Cursor::new(Vec::new());
  img.write_to(&mut png, image::ImageFormat::Png).unwrap();
  let png = png.into_inner();
  let req = r#"{"messages":[{"role":"user","content":[{"type":"image","blob":0,"media_type":"image/png"},
    {"type":"text","text":"What colour is the square? One word."}]}],"max_tokens":300,"sampling":{"temperature":0}}"#;
  let Outcome::Done { message, .. } = e.chat(req, &[&png], |_| {}, || false).unwrap() else {
    panic!("stopped")
  };
  assert!(
    message.content.to_lowercase().contains("red"),
    "{message:?}"
  );
}

#[test]
fn thinking_turns_on_and_off() {
  let _one = ONE.lock().unwrap();
  let Some(m) = model() else {
    eprintln!("STITCH_CHAT_MODEL not set: skipped");
    return;
  };
  let mut e = Engine::load(&params(m), |_, _| {}).unwrap();
  let caps = e.info().unwrap().template_caps;
  let ask = |thinking: bool| {
    format!(
      r#"{{"messages":[{{"role":"user","content":[{{"type":"text","text":"What is 17 times 3? Answer with the number."}}]}}],
        "max_tokens":600,"thinking":{thinking},"sampling":{{"temperature":0}}}}"#
    )
  };
  let Outcome::Done { message: off, .. } = e.chat(&ask(false), &[], |_| {}, || false).unwrap()
  else {
    panic!("stopped")
  };
  assert!(off.reasoning.is_empty(), "{off:?}");
  assert!(off.content.contains("51"), "{off:?}");
  let Outcome::Done { message: on, .. } = e.chat(&ask(true), &[], |_| {}, || false).unwrap() else {
    panic!("stopped")
  };
  assert!(on.content.contains("51"), "{on:?}");
  if caps["supports_thinking"].as_bool() == Some(true) || caps.get("supports_reasoning").is_some() {
    assert!(!on.reasoning.is_empty(), "{caps} {on:?}");
  }
}
