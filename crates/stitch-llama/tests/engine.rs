//! The chat engine (llama.cpp's server core in process) against a real
//! tool-capable chat model: `STITCH_CHAT_MODEL` names its GGUF, and
//! `STITCH_CHAT_PROJECTOR` its vision projector for the image test;
//! `STITCH_CHAT_GPU_LAYERS` pins the placement (a count of layers on the
//! GPU, or `all`; fitted to free memory otherwise); `STITCH_CHAT_DRAFTER`
//! a DFlash drafter made for the model (with `STITCH_CHAT_CVEC` and
//! `STITCH_CHAT_LORA` the adapters' tests use, optional). Without them the tests say so and pass. One engine at a time (the
//! tests run one after the other in one thread: `--test-threads=1` is not
//! needed, they share a lock).

use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use stitch_llama::engine::{
  Adapter, AdapterKind, Drafter, Engine, Event, Layers, Outcome, Params, ThinkingOff, TokenLogprob,
  template_thinking,
};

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
  match std::env::var("STITCH_CHAT_GPU_LAYERS").as_deref() {
    Ok("all") => p.gpu_layers = Layers::All,
    Ok(n) => p.gpu_layers = Layers::Count(n.parse().expect("STITCH_CHAT_GPU_LAYERS")),
    Err(_) => {}
  }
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

/// Issue 2026-12-21T203041Z-beast-4tju: a `-march=native` llama.cpp cached
/// in CI by a newer runner CPU died with SIGILL on an older one.
#[test]
fn ci_builds_llama_portably() {
  let built = env!("STITCH_LLAMA_GGML_NATIVE");
  assert!(matches!(built, "ON" | "OFF"), "{built}");
  let var = |v: &str| std::env::var(v).ok().filter(|s| !s.is_empty());
  match var("STITCH_LLAMA_NATIVE").map(|v| v.to_ascii_lowercase()) {
    Some(v) if matches!(v.as_str(), "off" | "0" | "false") => assert_eq!(built, "OFF"),
    Some(v) if matches!(v.as_str(), "on" | "1" | "true") => assert_eq!(built, "ON"),
    Some(v) => panic!("{v}"),
    None => {
      let ci = var("CI").is_some_and(|v| !matches!(v.to_ascii_lowercase().as_str(), "0" | "false"));
      if ci {
        assert_eq!(built, "OFF");
      }
    }
  }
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
  // On the GPU (the default), where an F16 projector's GEMMs may run with
  // F16 accumulation: a projector graph that does not ask for more
  // overflowed there to NaN embeddings, and the model answered `::::…`
  // (design §2.36).
  params.mmproj_gpu = true;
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
    {"type":"text","text":"What colour is the square? One word."}]}],"max_tokens":600,"thinking":false,"sampling":{"temperature":0}}"#;
  let Outcome::Done { message, .. } = e.chat(req, &[&png], |_| {}, || false).unwrap() else {
    panic!("stopped")
  };
  assert!(
    message.content.to_lowercase().contains("red"),
    "{message:?}"
  );
}

/// Supply a short WAV saying STITCH_CHAT_SPOKEN. The expected word never
/// appears in the prompt: the only way to get it is through the projector.
#[test]
fn a_recording_is_heard() {
  let (Some(m), Some(p), Ok(path), Ok(word)) = (
    model(),
    projector(),
    std::env::var("STITCH_CHAT_WAV"),
    std::env::var("STITCH_CHAT_SPOKEN"),
  ) else {
    return;
  };
  let _one = ONE.lock().unwrap();
  let mut params = params(m);
  params.mmproj = Some(p);
  let mut e = Engine::load(&params, |_, _| {}).unwrap();
  assert!(e.info().unwrap().audio);
  let wav = std::fs::read(path).unwrap();
  let req = r#"{"messages":[{"role":"user","content":[{"type":"audio","blob":0},{"type":"text","text":"What word is spoken?"}]}],"max_tokens":600,"thinking":false,"sampling":{"temperature":0}}"#;
  let Outcome::Done { message, .. } = e.chat(req, &[&wav], |_| {}, || false).unwrap() else {
    panic!("stopped")
  };
  assert!(
    !word.is_empty()
      && message
        .content
        .to_lowercase()
        .contains(&word.to_lowercase()),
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
  let info = e.info().unwrap();
  eprintln!(
    "thinking off: {:?} {}",
    info.thinking_off, info.thinking_off_effort
  );
  let Outcome::Done { message: off, .. } = e.chat(&ask(false), &[], |_| {}, || false).unwrap()
  else {
    panic!("stopped")
  };
  assert!(off.content.contains("51"), "{off:?}");
  let Outcome::Done { message: on, .. } = e.chat(&ask(true), &[], |_| {}, || false).unwrap() else {
    panic!("stopped")
  };
  assert!(on.content.contains("51"), "{on:?}");
  match info.thinking_off {
    ThinkingOff::Template | ThinkingOff::EffortNone => {
      assert!(off.reasoning.is_empty(), "{off:?}")
    }
    // The template cannot turn it off: its least, parsed as reasoning (not
    // leaked into the answer), and no longer than at its default.
    ThinkingOff::LowestEffort => {
      assert!(!off.content.contains("to=self"), "{off:?}");
      assert!(
        off.reasoning.len() <= on.reasoning.len().max(1) * 2,
        "{off:?} {on:?}"
      );
    }
    ThinkingOff::Never => {}
  }
  if caps["supports_thinking"].as_bool() == Some(true) || caps.get("supports_reasoning").is_some() {
    assert!(!on.reasoning.is_empty(), "{caps} {on:?}");
  }
}

/// A control-vector GGUF (`controlvector`, F32 `direction.<n>`): GGUF v3
/// written by hand, for tests.
fn write_control_vector(path: &std::path::Path, dirs: &[(u32, Vec<f32>)]) {
  fn s(out: &mut Vec<u8>, v: &str) {
    out.extend_from_slice(&(v.len() as u64).to_le_bytes());
    out.extend_from_slice(v.as_bytes());
  }
  let mut out = Vec::new();
  out.extend_from_slice(b"GGUF");
  out.extend_from_slice(&3u32.to_le_bytes());
  out.extend_from_slice(&(dirs.len() as u64).to_le_bytes());
  out.extend_from_slice(&1u64.to_le_bytes());
  s(&mut out, "general.architecture");
  out.extend_from_slice(&8u32.to_le_bytes());
  s(&mut out, "controlvector");
  let mut offset = 0u64;
  for (il, v) in dirs {
    s(&mut out, &format!("direction.{il}"));
    out.extend_from_slice(&1u32.to_le_bytes());
    out.extend_from_slice(&(v.len() as u64).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // F32
    out.extend_from_slice(&offset.to_le_bytes());
    offset += (v.len() as u64 * 4).next_multiple_of(32);
  }
  while !out.len().is_multiple_of(32) {
    out.push(0);
  }
  for (_, v) in dirs {
    let start = out.len();
    for x in v {
      out.extend_from_slice(&x.to_le_bytes());
    }
    while !(out.len() - start).is_multiple_of(32) {
      out.push(0);
    }
  }
  std::fs::write(path, out).unwrap();
}

/// A greedy answer: its text (reasoning and content), its tokens with
/// their top-10 log-probabilities, and how much of its prompt came from
/// the cache.
struct Answer {
  text: String,
  tokens: Vec<TokenLogprob>,
  cached: u64,
}

fn answer(e: &mut Engine, adapter: Option<&str>) -> Answer {
  let adapter = adapter.map_or(String::new(), |a| format!(r#","adapter":"{a}""#));
  let req = format!(
    r#"{{"messages":[{{"role":"system","content":[{{"type":"text","text":"You are a concise assistant."}}]}},
      {{"role":"user","content":[{{"type":"text","text":"Describe a lighthouse at night in three sentences."}}]}}],
      "max_tokens":32,"logprobs":10,"thinking":false,"sampling":{{"temperature":0}}{adapter}}}"#
  );
  let Outcome::Done { message, usage } = e.chat(&req, &[], |_| {}, || false).unwrap() else {
    panic!("stopped")
  };
  assert!(!message.logprobs.is_empty());
  Answer {
    text: format!("{}|{}", message.reasoning, message.content),
    tokens: message.logprobs,
    cached: usage.cached,
  }
}

/// How far two answers' distributions are: the largest difference of a
/// token's probability over the positions where both chose the same
/// tokens so far, and how many positions that was. A greedy answer
/// computed from a reused cache and one read cold differ by the numerics
/// of other batch shapes only (a few hundredths): a near-tie may then
/// go the other way, which is why texts are not compared.
fn distance(a: &Answer, b: &Answer) -> (f64, usize) {
  let p = |t: &TokenLogprob, id: i32| {
    t.top
      .iter()
      .find(|c| c.id == id)
      .map_or(0.0, |c| c.logprob.exp())
  };
  let mut worst = 0.0f64;
  let mut n = 0;
  for (x, y) in a.tokens.iter().zip(&b.tokens) {
    for c in x.top.iter().chain(&y.top) {
      worst = worst.max((p(x, c.id) - p(y, c.id)).abs());
    }
    n += 1;
    if x.id != y.id {
      break;
    }
  }
  (worst, n)
}

#[test]
fn adapters_switch_per_request_and_the_cache_never_crosses_them() {
  let _one = ONE.lock().unwrap();
  let Some(m) = model() else {
    eprintln!("STITCH_CHAT_MODEL not set: skipped");
    return;
  };
  // The model's width, from a stock load.
  let n_embd = {
    let e = Engine::load(&params(m.clone()), |_, _| {}).unwrap();
    let info = e.info().unwrap();
    assert!(info.adapters.is_empty());
    info.n_embd as usize
  };
  let dir = std::env::temp_dir().join(format!("stitch-adapters-{}", std::process::id()));
  std::fs::create_dir_all(&dir).unwrap();
  // An ablation: a real one (`STITCH_CHAT_CVEC`), else a direction of our
  // own after every block from 1 on, scaled far past 1 so that it moves
  // the answer.
  let (cvec, scale) = match std::env::var_os("STITCH_CHAT_CVEC") {
    Some(p) => (PathBuf::from(p), 1.0),
    None => {
      let p = dir.join("cvec.gguf");
      let mut seed = 0x9e3779b97f4a7c15u64;
      let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed >> 11) as f32 / (1u64 << 53) as f32 - 0.5
      };
      let dirs: Vec<(u32, Vec<f32>)> = (1..24)
        .map(|il| (il, (0..n_embd).map(|_| next()).collect()))
        .collect();
      write_control_vector(&p, &dirs);
      (p, 8.0)
    }
  };
  let mut p = params(m);
  p.cache_ram_mib = 1024;
  p.adapters.push(Adapter {
    name: "abl".into(),
    kind: AdapterKind::Ablation,
    path: cvec,
    scale,
    layers: None,
  });
  let lora = std::env::var_os("STITCH_CHAT_LORA").map(PathBuf::from);
  if let Some(l) = &lora {
    p.adapters.push(Adapter {
      name: "lora".into(),
      kind: AdapterKind::Lora,
      path: l.clone(),
      scale: 1.0,
      layers: None,
    });
  }
  let mut variants = vec![None, Some("abl")];
  if lora.is_some() {
    variants.push(Some("lora"));
  }

  // Cold: each variant first thing on a fresh engine.
  let mut cold = std::collections::HashMap::new();
  for v in &variants {
    let mut e = Engine::load(&p, |_, _| {}).unwrap();
    let a = answer(&mut e, *v);
    assert_eq!(a.cached, 0);
    eprintln!("cold {v:?}: {:?}", a.text);
    cold.insert(*v, a);
  }
  // How far an answer read from a cached prefix may be from the same
  // answer read cold: the numerics of another batch shape (5 tokens
  // computed against 162 cached, where cold computes all 167 at once),
  // which depend on the model and the placement, not on adapters.
  // Measured with no adapter switching at all (design §2.36), stock Muse
  // Glimmer 1.5 Q5_K_M on an RTX 4090: 0.0198 with 52 of 53 layers on the
  // GPU, 0.0323 with 44, 0.0426 with all of them (the same figure after a
  // switch to an adapter and back), deterministic across runs; Gemma 4
  // E2B about 0.02. Each first request under a state, computed cold, is
  // 0.0000 from its reference.
  const NOISE: f64 = 0.06;
  // Each adapter moves the distribution far enough that an answer
  // computed on another state's cache would show past the noise of both:
  // Glimmer's ablation 0.30, its LoRA 0.134 to 0.147 by placement.
  for v in &variants[1..] {
    let (d, n) = distance(&cold[v], &cold[&None]);
    eprintln!("{v:?} against stock: {d:.3} over {n} tokens");
    assert!(d > 2.0 * NOISE, "adapter {v:?} moved the answer by {d}");
  }
  let same = |a: &Answer, v: Option<&str>, what: &str| {
    let (d, n) = distance(a, &cold[&v]);
    eprintln!(
      "{what} {v:?}: cached {}, {d:.4} from cold over {n} tokens",
      a.cached
    );
    assert!(
      d < NOISE,
      "{what} {v:?}: {d} from cold ({:?} / {:?})",
      a.text,
      cold[&v].text
    );
  };

  // Warm: one engine, switching back and forth.
  let mut e = Engine::load(&p, |_, _| {}).unwrap();
  let names: Vec<String> = e
    .info()
    .unwrap()
    .adapters
    .into_iter()
    .map(|a| a.name)
    .collect();
  assert_eq!(names.len(), variants.len() - 1, "{names:?}");
  let mut seen = std::collections::HashSet::new();
  let mut order = vec![None, None, Some("abl"), None, Some("abl"), Some("abl")];
  if lora.is_some() {
    order.extend([Some("lora"), None, Some("lora"), Some("abl"), Some("lora")]);
  }
  let mut prev = None::<Option<&str>>;
  for v in order {
    let a = answer(&mut e, v);
    same(&a, v, "warm");
    if seen.insert(v) {
      // The first request under a state: nothing computed under it yet,
      // so nothing may come from the cache.
      assert_eq!(a.cached, 0, "{v:?} reused another state's cache");
    } else if prev == Some(v) {
      assert!(a.cached > 0, "{v:?}: its own state was not reused");
    }
    prev = Some(v);
  }

  // A request under the ablation stopped mid-answer, then stock at once:
  // the stopped one ends under its own state, stock is stock.
  let seen_text = AtomicBool::new(false);
  let req = r#"{"messages":[{"role":"user","content":[{"type":"text","text":"Count from one to two hundred in words."}]}],
    "max_tokens":400,"thinking":false,"sampling":{"temperature":0},"adapter":"abl"}"#;
  let out = e
    .chat(
      req,
      &[],
      |ev| {
        if matches!(ev, Event::Text(_) | Event::Reasoning(_)) {
          seen_text.store(true, Ordering::SeqCst);
        }
      },
      || seen_text.load(Ordering::SeqCst),
    )
    .unwrap();
  assert_eq!(out, Outcome::Stopped);
  same(&answer(&mut e, None), None, "after a stop");
  same(&answer(&mut e, Some("abl")), Some("abl"), "after a stop");

  // An adapter not loaded is an error; the engine goes on.
  let bad = r#"{"messages":[{"role":"user","content":[{"type":"text","text":"Hi"}]}],"max_tokens":4,"adapter":"nope"}"#;
  assert!(
    e.chat(bad, &[], |_| {}, || false)
      .unwrap_err()
      .contains("nope")
  );
  same(&answer(&mut e, None), None, "after an error");
  let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn how_a_template_turns_thinking_off_is_read_from_it() {
  // A template with an enable_thinking switch.
  let flag = "{%- for m in messages %}<|{{ m.role }}|>{{ m.content }}{% endfor -%}\
    {%- if add_generation_prompt %}<|assistant|>{% if enable_thinking is defined and not enable_thinking %}<think></think>{% endif %}{% endif -%}";
  assert_eq!(template_thinking(flag).unwrap().0, ThinkingOff::Template);
  // Effort levels with none among them, and no switch.
  let none = "{%- set e = reasoning_effort | default('high') -%}\
    {%- if e not in ['none', 'low', 'high'] %}{{ raise_exception('effort ' ~ e) }}{% endif -%}\
    {%- for m in messages %}<|{{ m.role }}|>{{ m.content }}{% endfor -%}\
    {%- if add_generation_prompt %}<|assistant|>[{{ e }}]{% endif -%}";
  assert_eq!(template_thinking(none).unwrap().0, ThinkingOff::EffortNone);
  // Levels without none, no switch: it always thinks, at its least with
  // the lowest level (a recipient-style template, as some models have).
  let lowest = "{%- set e = reasoning_effort | default('xhigh', true) -%}\
    {%- set map = {'low': 8, 'medium': 32, 'high': 256, 'xhigh': 512} -%}\
    {%- if e not in map %}{{ raise_exception('Unsupported reasoning_effort: ' ~ e) }}{% endif -%}\
    <|start|>system<|message|>Reasoning strength: {{ map[e] }}.<|eot|>\
    {%- for m in messages %}<|start|>{{ m.role }}<|message|>{{ m.content }}<|eot|>{% endfor -%}\
    {%- if add_generation_prompt %}<|start|>assistant{% endif -%}";
  assert_eq!(
    template_thinking(lowest).unwrap(),
    (ThinkingOff::LowestEffort, "low".into())
  );
  // Nothing about thinking at all.
  let plain = "{%- for m in messages %}<|{{ m.role }}|>{{ m.content }}{% endfor -%}\
    {%- if add_generation_prompt %}<|assistant|>{% endif -%}";
  assert_eq!(template_thinking(plain).unwrap().0, ThinkingOff::Never);
  assert!(template_thinking("{% if %}").is_err());
}

#[test]
fn a_bad_control_vector_is_refused_at_load() {
  let _one = ONE.lock().unwrap();
  let Some(m) = model() else {
    eprintln!("STITCH_CHAT_MODEL not set: skipped");
    return;
  };
  let dir = std::env::temp_dir().join(format!("stitch-badcvec-{}", std::process::id()));
  std::fs::create_dir_all(&dir).unwrap();
  let p = dir.join("narrow.gguf");
  write_control_vector(&p, &[(1, vec![1.0; 7])]);
  let mut params = params(m);
  params.adapters.push(Adapter {
    name: "narrow".into(),
    kind: AdapterKind::Ablation,
    path: p.clone(),
    scale: 1.0,
    layers: None,
  });
  let err = Engine::load(&params, |_, _| {}).err().unwrap();
  assert!(err.contains("width"), "{err}");
  // A direction after block 0: llama.cpp's control vectors start at 1.
  write_control_vector(&p, &[(0, vec![1.0; 7]), (1, vec![1.0; 7])]);
  let err = Engine::load(&params, |_, _| {}).err().unwrap();
  assert!(err.contains("direction.0"), "{err}");
  // Its marker is gone however the load ended.
  let left: Vec<_> = std::fs::read_dir(std::env::temp_dir())
    .unwrap()
    .flatten()
    .filter(|e| {
      e.file_name()
        .to_string_lossy()
        .starts_with(&format!("stitch-adapter-{}-", std::process::id()))
    })
    .collect();
  assert!(left.is_empty(), "{left:?}");
  let _ = std::fs::remove_dir_all(&dir);
}

fn drafter() -> Option<PathBuf> {
  let p = PathBuf::from(std::env::var_os("STITCH_CHAT_DRAFTER")?);
  p.is_file().then_some(p)
}

fn with_drafter(p: &Params, path: PathBuf) -> Params {
  let mut p = p.clone();
  p.drafter = Some(Drafter {
    path,
    n_max: 15,
    p_min: None,
    gpu_layers: Layers::All,
    sampling: "greedy".into(),
  });
  p
}

/// Whether the drafter was left out for room the GPU does not have now
/// (another program holds it): the test says so and passes.
fn busy(e: &Engine) -> bool {
  let d = e.info().unwrap().drafter;
  let busy = d.starts_with("left out: it does not fit");
  if busy {
    eprintln!("skipped: the GPU has no room for the drafter now ({d})");
  }
  busy
}

/// A code request, greedy, under an adapter or none, optionally a step
/// later in the same conversation.
fn code_request(adapter: Option<&str>, earlier: Option<&str>) -> String {
  let adapter = adapter.map_or(String::new(), |a| format!(r#","adapter":"{a}""#));
  let follow = earlier.map_or(String::new(), |reply| {
    format!(
      r#",{{"role":"assistant","content":[{{"type":"text","text":{}}}]}},
        {{"role":"user","content":[{{"type":"text","text":"Now add type hints and a docstring."}}]}}"#,
      serde_json::to_string(reply).unwrap()
    )
  });
  format!(
    r#"{{"messages":[{{"role":"system","content":[{{"type":"text","text":"You are a concise programming assistant."}}]}},
      {{"role":"user","content":[{{"type":"text","text":"Write a Python function that merges two sorted lists into one sorted list."}}]}}{follow}],
      "max_tokens":160,"thinking":false,"sampling":{{"temperature":0}}{adapter}}}"#
  )
}

/// The answer's text, its usage, and how many drafted tokens the model
/// accepted of how many.
fn run(e: &mut Engine, req: &str) -> (String, stitch_llama::engine::Usage, (u64, u64)) {
  let Outcome::Done { message, usage } = e.chat(req, &[], |_| {}, || false).unwrap() else {
    panic!("stopped")
  };
  let drafted = (
    usage.timings["draft_n_accepted"].as_u64().unwrap_or(0),
    usage.timings["draft_n"].as_u64().unwrap_or(0),
  );
  let mut text = format!("{}|{}", message.reasoning, message.content);
  for c in &message.tool_calls {
    text.push_str(&format!("|{}({})", c.name, c.arguments));
  }
  (text, usage, drafted)
}

/// Greedy output is the model's own with a drafter as without, under
/// every adapter (the ablation is the model's context's control vector:
/// the drafter's own context is never projected); its cache is
/// reused across steps; a stop and a tool call work with it.
#[test]
fn a_drafter_keeps_the_models_output_and_its_cache() {
  let _one = ONE.lock().unwrap();
  let (Some(m), Some(d)) = (model(), drafter()) else {
    eprintln!("STITCH_CHAT_MODEL or STITCH_CHAT_DRAFTER not set: skipped");
    return;
  };
  let mut p = params(m);
  // A smaller margin than the node's: the GPU may be shared, and the test
  // needs the drafter on (a drafter left out is the next test's).
  p.margin_mib = 512;
  let mut variants = vec![None];
  if let Some(c) = std::env::var_os("STITCH_CHAT_CVEC") {
    p.adapters.push(Adapter {
      name: "abl".into(),
      kind: AdapterKind::Ablation,
      path: PathBuf::from(c),
      scale: 1.0,
      layers: None,
    });
    variants.push(Some("abl"));
  }
  if let Some(l) = std::env::var_os("STITCH_CHAT_LORA") {
    p.adapters.push(Adapter {
      name: "lora".into(),
      kind: AdapterKind::Lora,
      path: PathBuf::from(l),
      scale: 1.0,
      layers: None,
    });
    variants.push(Some("lora"));
  }
  // Without the drafter: each variant's code answer, its distribution
  // (`answer`), and the tool call.
  let mut plain = Vec::new();
  let mut dists = Vec::new();
  {
    let mut e = Engine::load(&p, |_, _| {}).unwrap();
    assert_eq!(e.info().unwrap().drafter, "");
    for v in &variants {
      let (text, usage, drafted) = run(&mut e, &code_request(*v, None));
      eprintln!(
        "plain {v:?}: {:.1} tok/s",
        usage.timings["predicted_per_second"]
          .as_f64()
          .unwrap_or(0.0)
      );
      assert_eq!(drafted.1, 0);
      plain.push(text);
      dists.push(answer(&mut e, *v));
    }
    let (text, ..) = run(&mut e, &weather_request());
    plain.push(text);
  }
  // With it. Stock greedy is the same text. Under an adapter the
  // distribution is the adapter's (within the noise of other batch shapes:
  // the model verifies drafts in batches of up to 16 tokens, so its
  // numerics are those of a 16-row batch rather than one row, enough to
  // flip a near-tie; see `adapters_switch_per_request…`), and not
  // closer to stock's: the ablation is in the model's graph, not the
  // drafter's.
  const NOISE: f64 = 0.06;
  let mut e = Engine::load(&with_drafter(&p, d), |_, _| {}).unwrap();
  if busy(&e) {
    return;
  }
  assert_eq!(e.info().unwrap().drafter, "on");
  let mut first = None;
  for (i, v) in variants.iter().enumerate() {
    let (text, usage, drafted) = run(&mut e, &code_request(*v, None));
    eprintln!(
      "drafted {v:?}: {:.1} tok/s, {} of {} drafted tokens accepted",
      usage.timings["predicted_per_second"]
        .as_f64()
        .unwrap_or(0.0),
      drafted.0,
      drafted.1
    );
    assert!(drafted.1 > 0, "{v:?}: nothing drafted");
    let a = answer(&mut e, *v);
    let (d, n) = distance(&a, &dists[i]);
    eprintln!("drafted {v:?}: {d:.4} from without over {n} tokens");
    assert!(d < NOISE, "{v:?}: {d} from the answer without the drafter");
    if i > 0 {
      let (s, n) = distance(&a, &dists[0]);
      eprintln!("drafted {v:?}: {s:.4} from stock over {n} tokens");
      assert!(d < s, "{v:?}: closer to stock ({s}) than to itself ({d})");
    }
    if v.is_none() {
      assert_eq!(text, plain[i], "the drafter changed the greedy output");
      first = Some((text, usage));
    }
  }
  let i = variants.len();
  let (text, ..) = run(&mut e, &weather_request());
  assert_eq!(text, plain[i], "the tool call");
  assert!(text.contains("get_weather"), "{text}");

  // The next step of the conversation reads its prefix from the cache.
  let (reply, usage) = first.unwrap();
  let reply = reply
    .split_once('|')
    .map_or(reply.as_str(), |(_, c)| c)
    .to_owned();
  let _ = run(&mut e, &code_request(None, None));
  let (_, next, drafted) = run(&mut e, &code_request(None, Some(&reply)));
  eprintln!(
    "next step: {} of {} prompt tokens cached, {} of {} drafted accepted",
    next.cached, next.prompt, drafted.0, drafted.1
  );
  assert!(next.cached + 8 >= usage.prompt, "{next:?} after {usage:?}");
  assert!(drafted.1 > 0);

  // Stopped mid-answer, then the same answer.
  let seen = AtomicBool::new(false);
  let out = e
    .chat(
      &code_request(None, None),
      &[],
      |ev| {
        if matches!(ev, Event::Text(_) | Event::Reasoning(_)) {
          seen.store(true, Ordering::SeqCst);
        }
      },
      || seen.load(Ordering::SeqCst),
    )
    .unwrap();
  assert_eq!(out, Outcome::Stopped);
  let (text, ..) = run(&mut e, &code_request(None, None));
  assert_eq!(text, plain[0], "after a stop");
}

/// An image with a drafter: the drafter is fed the image's embeddings
/// with the prompt, and the model still sees it.
#[test]
fn an_image_is_seen_with_a_drafter() {
  let _one = ONE.lock().unwrap();
  let (Some(m), Some(d), Some(proj)) = (model(), drafter(), projector()) else {
    eprintln!("STITCH_CHAT_MODEL, STITCH_CHAT_DRAFTER or STITCH_CHAT_PROJECTOR not set: skipped");
    return;
  };
  let mut p = with_drafter(&params(m), d);
  p.mmproj = Some(proj);
  // The projector on the CPU and a small margin: room for the drafter on
  // a 24 GB GPU (a shared one, maybe).
  p.mmproj_gpu = false;
  p.margin_mib = 512;
  let mut e = Engine::load(&p, |_, _| {}).unwrap();
  if busy(&e) {
    return;
  }
  let info = e.info().unwrap();
  assert!(info.vision);
  assert_eq!(info.drafter, "on");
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
    {"type":"text","text":"What colour is the square? One word."}]}],"max_tokens":600,"thinking":false,"sampling":{"temperature":0}}"#;
  let Outcome::Done { message, usage } = e.chat(req, &[&png], |_| {}, || false).unwrap() else {
    panic!("stopped")
  };
  eprintln!("{message:?} {}", usage.timings);
  assert!(
    message.content.to_lowercase().contains("red"),
    "{message:?}"
  );
}

/// A drafter that does not fit beside a pinned placement is left out, said
/// why, and the model runs without it.
#[test]
fn a_drafter_that_does_not_fit_is_left_out() {
  let _one = ONE.lock().unwrap();
  let (Some(m), Some(d)) = (model(), drafter()) else {
    eprintln!("STITCH_CHAT_MODEL or STITCH_CHAT_DRAFTER not set: skipped");
    return;
  };
  let mut p = with_drafter(&params(m), d);
  // Pinned, with a margin no device has: the server does not fit a pinned
  // load, so the margin only weighs on the drafter's check.
  p.gpu_layers = Layers::Count(1);
  p.margin_mib = 1 << 30;
  let mut e = Engine::load(&p, |_, _| {}).unwrap();
  let why = e.info().unwrap().drafter;
  eprintln!("{why}");
  assert!(why.starts_with("left out: it does not fit"), "{why}");
  let (_, _, drafted) = run(&mut e, &code_request(None, None));
  assert_eq!(drafted.1, 0);
}
