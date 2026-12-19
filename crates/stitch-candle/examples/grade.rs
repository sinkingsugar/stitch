//! Grades the candle port against llama.cpp (stitch-llama).
//!
//! ```text
//! grade corpus <dir>                      # writes <dir>/corpus.json from the repo, data/, images/, audio/
//! grade tokens <dir>                      # tokenization: candle's port vs llama.cpp's
//! grade embed <dir> <engine> <set> <out>  # engine: llama-cpu|llama-gpu|candle-cpu|candle-cuda|candle-metal
//!                                         # set: text|image|audio ; out: vectors + timings, JSON
//! grade compare <dir> <a.json> <b.json>   # per-item cosine, retrieval agreement
//! ```
//! Model files from `STITCH_EMBED_MODEL` / `STITCH_EMBED_PROJECTOR`, else
//! `~/.stitch/models` (where `stitch memory install` puts them).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde_json::{Value, json};

const QUERY: &str = "task: search result | query: ";
const DOC: &str = "title: none | text: ";

fn models() -> (PathBuf, PathBuf) {
  let dir = PathBuf::from(std::env::var("HOME").unwrap()).join(".stitch/models");
  let m = std::env::var_os("STITCH_EMBED_MODEL")
    .map(PathBuf::from)
    .unwrap_or_else(|| dir.join("embeddinggemma-2-Q8_0.gguf"));
  let p = std::env::var_os("STITCH_EMBED_PROJECTOR")
    .map(PathBuf::from)
    .unwrap_or_else(|| dir.join("mmproj-embeddinggemma-2-Q8_0.gguf"));
  (m, p)
}

fn context() -> usize {
  std::env::var("GRADE_CONTEXT")
    .ok()
    .and_then(|s| s.parse().ok())
    .unwrap_or(8192)
}

fn peak_rss_mb() -> f64 {
  #[cfg(target_os = "linux")]
  {
    let s = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    for l in s.lines() {
      if let Some(v) = l.strip_prefix("VmHWM:") {
        let kb: f64 = v
          .trim()
          .trim_end_matches("kB")
          .trim()
          .parse()
          .unwrap_or(0.0);
        return kb / 1024.0;
      }
    }
    0.0
  }
  #[cfg(not(target_os = "linux"))]
  {
    // getrusage: ru_maxrss in bytes on macOS.
    let out = std::process::Command::new("ps")
      .args(["-o", "rss=", "-p", &std::process::id().to_string()])
      .output()
      .ok();
    out
      .and_then(|o| String::from_utf8(o.stdout).ok())
      .and_then(|s| s.trim().parse::<f64>().ok())
      .map(|kb| kb / 1024.0)
      .unwrap_or(0.0)
  }
}

fn main() {
  let args: Vec<String> = std::env::args().skip(1).collect();
  match args.first().map(String::as_str) {
    Some("corpus") => corpus(Path::new(&args[1])),
    Some("tokens") => tokens(Path::new(&args[1])),
    Some("embed") => embed(Path::new(&args[1]), &args[2], &args[3], Path::new(&args[4])),
    Some("compare") => compare(
      Path::new(&args[1]),
      Path::new(&args[2]),
      Path::new(&args[3]),
    ),
    // xmodal <media-A> <media-B> <captions-A> <captions-B>
    Some("xmodal") => xmodal(&args[1..5]),
    _ => eprintln!("see the doc comment"),
  }
}

// ---------------------------------------------------------------- corpus

fn repo() -> PathBuf {
  Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn corpus(dir: &Path) {
  let data: Value = serde_json::from_str(
    &std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("data/texts.json"))
      .unwrap(),
  )
  .unwrap();
  let mut texts: Vec<Value> = Vec::new();
  let mut push = |id: String, kind: &str, lang: &str, text: String| {
    texts.push(json!({"id": id, "kind": kind, "lang": lang, "text": text}));
  };
  let lang = |s: &str| {
    if s
      .chars()
      .any(|c| ('\u{3040}'..='\u{30ff}').contains(&c) || ('\u{4e00}'..='\u{9fff}').contains(&c))
    {
      "ja"
    } else if s.contains(" il ")
      || s.contains("Come ")
      || s.contains(" la ")
      || s.contains("Il ")
      || s.contains("Quanto")
      || s.contains("Quando")
      || s.contains("Che ")
      || s.contains("Ricetta")
      || s.contains(" di ")
    {
      "it"
    } else {
      "en"
    }
  };
  for (i, p) in data["pairs"].as_array().unwrap().iter().enumerate() {
    let q = p[0].as_str().unwrap();
    let d = p[1].as_str().unwrap();
    push(format!("pq{i}"), "query", lang(q), format!("{QUERY}{q}"));
    push(format!("pd{i}"), "doc", lang(d), format!("{DOC}{d}"));
  }
  for (i, e) in data["extra"].as_array().unwrap().iter().enumerate() {
    let e = e.as_str().unwrap();
    push(format!("x{i}"), "raw", lang(e), e.to_string());
  }
  // The design document's paragraphs: documents, and their first
  // sentence as a query.
  let design = std::fs::read_to_string(repo().join("docs/design.md")).unwrap();
  let paras: Vec<&str> = design
    .split("\n\n")
    .map(str::trim)
    .filter(|p| p.len() > 300 && p.len() < 6000 && !p.starts_with('|'))
    .collect();
  let step = (paras.len() / 150).max(1);
  for (n, p) in paras.iter().step_by(step).take(150).enumerate() {
    push(format!("dd{n}"), "doc", "en", format!("{DOC}{p}"));
    let first: String = p
      .trim_start_matches("- ")
      .split(". ")
      .next()
      .unwrap()
      .chars()
      .take(200)
      .collect();
    push(format!("dq{n}"), "query", "en", format!("{QUERY}{first}"));
  }
  // Code: 60-line chunks of the repository's Rust.
  let mut files: Vec<PathBuf> = Vec::new();
  for c in std::fs::read_dir(repo().join("crates")).unwrap() {
    let crate_dir = c.unwrap().path();
    // Not this crate: its code changes while grading.
    if crate_dir.ends_with("stitch-candle") {
      continue;
    }
    let src = crate_dir.join("src");
    if let Ok(rd) = std::fs::read_dir(&src) {
      for f in rd {
        let f = f.unwrap().path();
        if f.extension().is_some_and(|e| e == "rs") {
          files.push(f);
        }
      }
    }
  }
  files.sort();
  let mut n = 0;
  for f in files.iter().step_by((files.len() / 40).max(1)) {
    let s = std::fs::read_to_string(f).unwrap();
    let lines: Vec<&str> = s.lines().collect();
    if lines.len() < 80 {
      continue;
    }
    let chunk = lines[20..80].join("\n");
    push(format!("code{n}"), "code", "code", format!("{DOC}{chunk}"));
    n += 1;
  }
  // Long inputs: the design document from its start, by characters
  // (about 3.5 per token): ~2k, ~4k, ~7.5k, ~8.1k tokens and well past
  // the context (cut there).
  for (i, chars) in [7_000usize, 14_000, 26_000, 28_500, 60_000]
    .iter()
    .enumerate()
  {
    let s: String = design.chars().skip(50_000).take(*chars).collect();
    push(format!("long{i}"), "long", "en", format!("{DOC}{s}"));
  }
  // Japanese and Italian long-ish: repeated pairs (a few hundred tokens).
  let it: Vec<&str> = data["pairs"]
    .as_array()
    .unwrap()
    .iter()
    .map(|p| p[1].as_str().unwrap())
    .filter(|s| lang(s) == "it")
    .collect();
  let ja: Vec<&str> = data["pairs"]
    .as_array()
    .unwrap()
    .iter()
    .map(|p| p[1].as_str().unwrap())
    .filter(|s| lang(s) == "ja")
    .collect();
  push(
    "longit".into(),
    "long",
    "it",
    format!("{DOC}{}", it.join(" ").repeat(6)),
  );
  push(
    "longja".into(),
    "long",
    "ja",
    format!("{DOC}{}", ja.join("").repeat(6)),
  );

  let list = |sub: &str| -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir.join(sub))
      .map(|rd| {
        rd.filter_map(|e| e.ok())
          .map(|e| format!("{sub}/{}", e.file_name().to_string_lossy()))
          .collect()
      })
      .unwrap_or_default();
    v.sort();
    v
  };
  let out = json!({"texts": texts, "images": list("images"), "audio": list("audio")});
  std::fs::write(
    dir.join("corpus.json"),
    serde_json::to_string_pretty(&out).unwrap(),
  )
  .unwrap();
  eprintln!(
    "{} texts, {} images, {} audio",
    out["texts"].as_array().unwrap().len(),
    out["images"].as_array().unwrap().len(),
    out["audio"].as_array().unwrap().len()
  );
}

fn load_corpus(dir: &Path) -> Value {
  serde_json::from_str(&std::fs::read_to_string(dir.join("corpus.json")).unwrap()).unwrap()
}

// ---------------------------------------------------------------- tokens

#[allow(unsafe_code)]
fn llama_tokens(model: *const stitch_llama::sys::llama_model, text: &str) -> Vec<u32> {
  use stitch_llama::sys;
  unsafe {
    let vocab = sys::llama_model_get_vocab(model);
    let mut toks = vec![0i32; text.len() + 8];
    let n = sys::llama_tokenize(
      vocab,
      text.as_ptr().cast(),
      text.len() as i32,
      toks.as_mut_ptr(),
      toks.len() as i32,
      true,
      false,
    );
    assert!(n >= 0);
    toks.truncate(n as usize);
    toks.into_iter().map(|t| t as u32).collect()
  }
}

#[allow(unsafe_code)]
fn tokens(dir: &Path) {
  use stitch_llama::sys;
  let (m, _) = models();
  let c = load_corpus(dir);
  let mut texts: Vec<String> = c["texts"]
    .as_array()
    .unwrap()
    .iter()
    .map(|t| t["text"].as_str().unwrap().to_string())
    .collect();
  // llama.cpp's own tokenizer tests for Gemma 4.
  let inp = repo().join("crates/stitch-llama/llama.cpp/models/ggml-vocab-gemma-4.gguf.inp");
  if let Ok(s) = std::fs::read_to_string(&inp) {
    texts.extend(s.split("\n__ggml_vocab_test__\n").map(str::to_string));
  }
  let t0 = Instant::now();
  let (content, _) = {
    let f = std::fs::File::open(&m).unwrap();
    let mut r = std::io::BufReader::new(f);
    (
      candle_core::quantized::gguf_file::Content::read(&mut r).unwrap(),
      (),
    )
  };
  let tok = stitch_candle::Tokenizer::from_gguf(&content).unwrap();
  eprintln!("candle tokenizer loaded in {:?}", t0.elapsed());
  let path = std::ffi::CString::new(m.to_string_lossy().as_bytes()).unwrap();
  let model = unsafe {
    let mut p = sys::llama_model_default_params();
    p.vocab_only = true;
    sys::llama_model_load_from_file(path.as_ptr(), p)
  };
  assert!(!model.is_null());
  let (mut same, mut diff) = (0, 0);
  let (mut tl, mut tc) = (0f64, 0f64);
  for t in &texts {
    let a0 = Instant::now();
    let a = llama_tokens(model, t);
    tl += a0.elapsed().as_secs_f64();
    let b0 = Instant::now();
    let b = tok.encode(t, true);
    tc += b0.elapsed().as_secs_f64();
    if a == b {
      same += 1;
    } else {
      diff += 1;
      if diff <= 8 {
        let p = a
          .iter()
          .zip(&b)
          .position(|(x, y)| x != y)
          .unwrap_or(a.len().min(b.len()));
        let show = |v: &[u32]| {
          v[p.saturating_sub(2)..(p + 4).min(v.len())]
            .iter()
            .map(|&i| format!("{i}:{:?}", tok.piece(i)))
            .collect::<Vec<_>>()
            .join(" ")
        };
        eprintln!(
          "DIFF at {p} (llama {} / candle {}) in {:?}\n  llama:  {}\n  candle: {}",
          a.len(),
          b.len(),
          t.chars().take(80).collect::<String>(),
          show(&a),
          show(&b)
        );
      }
    }
  }
  println!(
    "tokenization: {same} identical, {diff} different, of {}; llama {tl:.3}s, candle {tc:.3}s",
    texts.len()
  );
}

// ---------------------------------------------------------------- embed

enum Engine {
  Llama(stitch_llama::Embedder),
  Candle(stitch_candle::Embedder),
}

impl Engine {
  fn text(&mut self, t: &str) -> Result<Vec<f32>, String> {
    match self {
      Engine::Llama(e) => e.embed(t).map_err(|e| e.to_string()),
      Engine::Candle(e) => e.embed(t).map_err(|e| e.to_string()),
    }
  }
  fn image(&mut self, b: &[u8]) -> Result<Vec<f32>, String> {
    match self {
      Engine::Llama(e) => e.embed_image(b, None).map_err(|e| e.to_string()),
      Engine::Candle(e) => e.embed_image(b, None).map_err(|e| e.to_string()),
    }
  }
  fn audio(&mut self, s: &[f32]) -> Result<Vec<f32>, String> {
    match self {
      Engine::Llama(e) => llama_audio(e, s),
      Engine::Candle(e) => e.embed_audio(s, None).map_err(|e| e.to_string()),
    }
  }
}

fn llama_audio(e: &mut stitch_llama::Embedder, s: &[f32]) -> Result<Vec<f32>, String> {
  e.embed_audio(s, None).map_err(|e| e.to_string())
}

fn candle_device(engine: &str) -> candle_core::Device {
  match engine {
    "candle-cpu" => candle_core::Device::Cpu,
    "candle-cuda" => candle_core::Device::new_cuda(0).expect("cuda"),
    "candle-metal" => candle_core::Device::new_metal(0).expect("metal"),
    e => panic!("engine {e}"),
  }
}

fn read_wav16k(path: &Path) -> Vec<f32> {
  // f32le mono 16 kHz raw (`.f32`), as made by ffmpeg in the corpus step.
  let b = std::fs::read(path).unwrap();
  b.chunks_exact(4)
    .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
    .collect()
}

fn embed(dir: &Path, engine: &str, set: &str, out: &Path) {
  let (m, p) = models();
  let c = load_corpus(dir);
  let t0 = Instant::now();
  let mut e = if engine.starts_with("llama") {
    let o = stitch_llama::Options {
      context: context() as u32,
      gpu: engine == "llama-gpu",
    };
    let proj = (set == "image" || set == "audio").then_some(p.as_path());
    Engine::Llama(stitch_llama::Embedder::load(&m, proj, &o).unwrap())
  } else {
    let o = stitch_candle::Options {
      context: context(),
      device: candle_device(engine),
      weights: match std::env::var("GRADE_WEIGHTS").as_deref() {
        Ok("q8") => stitch_candle::Weights::Quantized,
        Ok("f16") => stitch_candle::Weights::F16,
        _ => stitch_candle::Weights::F32,
      },
    };
    let mut x = stitch_candle::Embedder::load(&m, None, &o).unwrap();
    if set == "image" {
      x.load_vision(&p).unwrap();
    }
    if set == "audio" {
      x.load_audio(&p).unwrap();
    }
    if let Ok(b) = std::env::var("GRADE_ATTN_BLOCK") {
      x.text.attn_block = b.parse().unwrap();
    }
    Engine::Candle(x)
  };
  let load = t0.elapsed().as_secs_f64();
  eprintln!(
    "{engine}: loaded in {load:.2}s, rss {:.0} MB",
    peak_rss_mb()
  );
  let items: Vec<(String, String)> = match set {
    "text" => c["texts"]
      .as_array()
      .unwrap()
      .iter()
      .map(|t| {
        (
          t["id"].as_str().unwrap().to_string(),
          t["text"].as_str().unwrap().to_string(),
        )
      })
      .collect(),
    "image" => c["images"]
      .as_array()
      .unwrap()
      .iter()
      .map(|t| {
        (
          t.as_str().unwrap().to_string(),
          t.as_str().unwrap().to_string(),
        )
      })
      .collect(),
    "audio" => c["audio"]
      .as_array()
      .unwrap()
      .iter()
      .map(|t| {
        (
          t.as_str().unwrap().to_string(),
          t.as_str().unwrap().to_string(),
        )
      })
      .collect(),
    // Text queries for cross-modal retrieval (data in captions.json).
    "captions" => {
      let caps: Value = serde_json::from_str(
        &std::fs::read_to_string(
          dir.join(std::env::var("GRADE_CAPTIONS").unwrap_or_else(|_| "captions.json".into())),
        )
        .unwrap(),
      )
      .unwrap();
      caps
        .as_object()
        .unwrap()
        .iter()
        .map(|(k, v)| {
          (
            format!("cap:{k}"),
            format!("{QUERY}{}", v.as_str().unwrap()),
          )
        })
        .collect()
    }
    s => panic!("set {s}"),
  };
  // Warm up (first call pays kernel compilation / allocation).
  let _ = match set {
    "image" => e.image(&std::fs::read(dir.join(&items[0].1)).unwrap()),
    "audio" => e.audio(&read_wav16k(&dir.join(&items[0].1))),
    _ => e.text(&items[0].1),
  };
  let mut vecs = BTreeMap::new();
  let mut times = BTreeMap::new();
  let mut errors = BTreeMap::new();
  let all = Instant::now();
  let skip_long = std::env::var_os("GRADE_SKIP_LONG").is_some();
  for (id, x) in &items {
    if skip_long && id.starts_with("long") {
      continue;
    }
    let s = Instant::now();
    let r = match set {
      "image" => e.image(&std::fs::read(dir.join(x)).unwrap()),
      "audio" => e.audio(&read_wav16k(&dir.join(x))),
      _ => e.text(x),
    };
    let dt = s.elapsed().as_secs_f64();
    match r {
      Ok(v) => {
        vecs.insert(id.clone(), v);
        times.insert(id.clone(), dt);
      }
      Err(err) => {
        errors.insert(id.clone(), err);
      }
    }
  }
  let total = all.elapsed().as_secs_f64();
  let rss = peak_rss_mb();
  eprintln!(
    "{engine} {set}: {} items in {total:.2}s, {} errors, peak rss {rss:.0} MB",
    vecs.len(),
    errors.len()
  );
  for (k, v) in errors.iter().take(5) {
    eprintln!("  error {k}: {v}");
  }
  let o = json!({"engine": engine, "set": set, "load_s": load, "total_s": total, "peak_rss_mb": rss, "vectors": vecs, "times": times, "errors": errors});
  std::fs::write(out, serde_json::to_string(&o).unwrap()).unwrap();
}

// ---------------------------------------------------------------- compare

fn cos(a: &[f32], b: &[f32]) -> f32 {
  a.iter().zip(b).map(|(x, y)| x * y).sum()
}

/// Stitch stores vectors int8-quantized (stitch-memory's pack): x * 127,
/// rounded, clamped.
fn int8(v: &[f32]) -> Vec<f32> {
  let mut q: Vec<f32> = v
    .iter()
    .map(|x| (x * 127.0).round().clamp(-127.0, 127.0) / 127.0)
    .collect();
  let n = q.iter().map(|x| x * x).sum::<f32>().sqrt();
  q.iter_mut().for_each(|x| *x /= n);
  q
}

fn vecs(v: &Value) -> BTreeMap<String, Vec<f32>> {
  v["vectors"]
    .as_object()
    .unwrap()
    .iter()
    .map(|(k, x)| {
      (
        k.clone(),
        x.as_array()
          .unwrap()
          .iter()
          .map(|f| f.as_f64().unwrap() as f32)
          .collect(),
      )
    })
    .collect()
}

fn stats(mut xs: Vec<f32>) -> String {
  if xs.is_empty() {
    return "-".into();
  }
  xs.sort_by(|a, b| a.partial_cmp(b).unwrap());
  let mean = xs.iter().sum::<f32>() / xs.len() as f32;
  let p = |q: f32| xs[((xs.len() - 1) as f32 * q) as usize];
  format!(
    "n={:3} min={:.5} p5={:.5} median={:.5} mean={:.5}",
    xs.len(),
    xs[0],
    p(0.05),
    p(0.5),
    mean
  )
}

fn topk(q: &[f32], docs: &[(&String, &Vec<f32>)], k: usize) -> Vec<String> {
  let mut s: Vec<(f32, &String)> = docs.iter().map(|(id, d)| (cos(q, d), *id)).collect();
  s.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap());
  s.into_iter().take(k).map(|(_, id)| id.clone()).collect()
}

/// Captions (text queries) against media: is the captioned item first,
/// and do old and new vectors rank alike?
fn xmodal(paths: &[String]) {
  let load = |p: &str| vecs(&serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap());
  let (ma, mb, ca, cb) = (
    load(&paths[0]),
    load(&paths[1]),
    load(&paths[2]),
    load(&paths[3]),
  );
  let media_a: Vec<(&String, &Vec<f32>)> = ma.iter().filter(|(k, _)| mb.contains_key(*k)).collect();
  let media_b: Vec<(&String, &Vec<f32>)> = media_a.iter().map(|(k, _)| (*k, &mb[*k])).collect();
  let mut hit = [0usize; 4];
  let mut ov5 = [0f64; 3];
  let mut n = 0;
  let mut margin = Vec::new();
  for (cap, qa) in &ca {
    let Some(qb) = cb.get(cap) else { continue };
    let want = cap.trim_start_matches("cap:");
    n += 1;
    let runs = [
      (qa, &media_a),
      (qb, &media_a),
      (qa, &media_b),
      (qb, &media_b),
    ];
    let base = topk(qa, &media_a, 5);
    for (i, (q, m)) in runs.iter().enumerate() {
      let t = topk(q, m, 5);
      if t[0] == want {
        hit[i] += 1;
      }
      if i > 0 {
        ov5[i - 1] += t.iter().filter(|x| base.contains(x)).count() as f64 / 5.0;
      }
    }
    // Cosine of the caption to its item, old vs new.
    if let (Some(a), Some(b)) = (ma.get(want), mb.get(want)) {
      margin.push((cos(qa, a), cos(qb, b)));
    }
  }
  println!("{n} captions × {} media items", media_a.len());
  println!(
    "top-1 is the captioned item: oldQ·oldM {} newQ·oldM {} oldQ·newM {} newQ·newM {}",
    hit[0], hit[1], hit[2], hit[3]
  );
  println!(
    "top-5 overlap with old·old: newQ·oldM {:.3} oldQ·newM {:.3} newQ·newM {:.3}",
    ov5[0] / n as f64,
    ov5[1] / n as f64,
    ov5[2] / n as f64
  );
  let d: Vec<f32> = margin.iter().map(|(a, b)| (a - b).abs()).collect();
  println!(
    "caption→item cosine: old mean {:.4}, new mean {:.4}, max |Δ| {:.4}",
    margin.iter().map(|m| m.0).sum::<f32>() / margin.len().max(1) as f32,
    margin.iter().map(|m| m.1).sum::<f32>() / margin.len().max(1) as f32,
    d.iter().cloned().fold(0f32, f32::max)
  );
}

fn compare(dir: &Path, a: &Path, b: &Path) {
  let ja: Value = serde_json::from_str(&std::fs::read_to_string(a).unwrap()).unwrap();
  let jb: Value = serde_json::from_str(&std::fs::read_to_string(b).unwrap()).unwrap();
  let (va, vb) = (vecs(&ja), vecs(&jb));
  let c = load_corpus(dir);
  let kind: BTreeMap<String, (String, String)> = c["texts"]
    .as_array()
    .unwrap()
    .iter()
    .map(|t| {
      (
        t["id"].as_str().unwrap().to_string(),
        (
          t["kind"].as_str().unwrap().to_string(),
          t["lang"].as_str().unwrap().to_string(),
        ),
      )
    })
    .collect();
  println!(
    "A = {} ({}), B = {} ({})",
    ja["engine"],
    a.display(),
    jb["engine"],
    b.display()
  );
  let mut all = Vec::new();
  let mut all8 = Vec::new();
  let mut groups: BTreeMap<String, Vec<f32>> = BTreeMap::new();
  let mut worst: Vec<(f32, String)> = Vec::new();
  for (id, x) in &va {
    let Some(y) = vb.get(id) else { continue };
    let s = cos(x, y);
    all.push(s);
    all8.push(cos(&int8(x), &int8(y)));
    worst.push((s, id.clone()));
    let g = kind
      .get(id)
      .map(|(k, l)| format!("{k}/{l}"))
      .unwrap_or_else(|| id.split('/').next().unwrap_or("?").to_string());
    groups.entry(g).or_default().push(s);
  }
  println!("cosine A·B, all      {}", stats(all));
  println!("cosine int8(A)·int8(B) {}", stats(all8));
  for (g, xs) in groups {
    println!("  {g:12} {}", stats(xs));
  }
  worst.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
  println!(
    "  worst: {}",
    worst
      .iter()
      .take(5)
      .map(|(s, id)| format!("{id}={s:.5}"))
      .collect::<Vec<_>>()
      .join(" ")
  );

  // Retrieval: queries against documents, mixing old (A) and new (B).
  let ids_q: Vec<&String> = va
    .keys()
    .filter(|id| kind.get(*id).is_some_and(|(k, _)| k == "query") && vb.contains_key(*id))
    .collect();
  let ids_d: Vec<&String> = va
    .keys()
    .filter(|id| {
      kind
        .get(*id)
        .is_some_and(|(k, _)| k == "doc" || k == "code" || k == "long")
        && vb.contains_key(*id)
    })
    .collect();
  if !ids_q.is_empty() {
    let docs_a: Vec<(&String, &Vec<f32>)> = ids_d.iter().map(|id| (*id, &va[*id])).collect();
    let docs_b: Vec<(&String, &Vec<f32>)> = ids_d.iter().map(|id| (*id, &vb[*id])).collect();
    for k in [1usize, 5, 10] {
      let mut ov = [0f64; 3];
      for q in &ids_q {
        let base = topk(&va[*q], &docs_a, k);
        let new_q_old_d = topk(&vb[*q], &docs_a, k);
        let old_q_new_d = topk(&va[*q], &docs_b, k);
        let new_new = topk(&vb[*q], &docs_b, k);
        let o = |x: &Vec<String>| x.iter().filter(|i| base.contains(i)).count() as f64 / k as f64;
        ov[0] += o(&new_q_old_d);
        ov[1] += o(&old_q_new_d);
        ov[2] += o(&new_new);
      }
      let n = ids_q.len() as f64;
      println!(
        "top-{k:2} overlap with A·A over {} queries × {} docs: newQ·oldD {:.4}  oldQ·newD {:.4}  newQ·newD {:.4}",
        ids_q.len(),
        ids_d.len(),
        ov[0] / n,
        ov[1] / n,
        ov[2] / n
      );
    }
    // Is the right document first (pq_i -> pd_i, dq_i -> dd_i)?
    let mut hit = [0usize; 4];
    for q in &ids_q {
      let want = q.replacen('q', "d", 1);
      for (i, (qv, dv)) in [
        (&va, &docs_a),
        (&vb, &docs_a),
        (&va, &docs_b),
        (&vb, &docs_b),
      ]
      .iter()
      .enumerate()
      {
        if topk(&qv[*q], dv, 1)[0] == want {
          hit[i] += 1;
        }
      }
    }
    println!(
      "top-1 is the paired doc: A·A {} B·A {} A·B {} B·B {} of {}",
      hit[0],
      hit[1],
      hit[2],
      hit[3],
      ids_q.len()
    );
  }
  // Timings.
  for (j, name) in [(&ja, "A"), (&jb, "B")] {
    let t: Vec<f64> = j["times"]
      .as_object()
      .unwrap()
      .values()
      .map(|v| v.as_f64().unwrap())
      .collect();
    let mut s = t.clone();
    s.sort_by(|a, b| a.partial_cmp(b).unwrap());
    if s.is_empty() {
      continue;
    }
    println!(
      "{name} {}: load {:.2}s, total {:.2}s for {}, median {:.1} ms, max {:.1} ms, peak rss {:.0} MB",
      j["engine"],
      j["load_s"].as_f64().unwrap(),
      j["total_s"].as_f64().unwrap(),
      s.len(),
      s[s.len() / 2] * 1e3,
      s[s.len() - 1] * 1e3,
      j["peak_rss_mb"].as_f64().unwrap()
    );
  }
}
