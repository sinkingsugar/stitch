//! The memory encoder's compatibility check: does a build of the encoder
//! (a llama.cpp bump, another backend, another engine) still make the
//! vectors memory already stores? Run on every llama.cpp bump
//! (`just encoder-compat`).
//!
//! ```text
//! encoder_compat check [--cpu] [--vectors <file>]   # against assets/encoder-compat/reference.json; exit 1 on failure
//! encoder_compat embed [--cpu] --out <file>         # the corpus's vectors, packed as memory stores them
//! encoder_compat record                             # new reference: GPU vectors, CPU-vs-GPU noise, thresholds
//! encoder_compat export <dir>                       # the corpus as files, for another engine
//! ```
//!
//! Everything is graded on the int8 vectors memory stores and searches
//! (`pack`, as every vector the encoder hands out is round-tripped), not on
//! floats: per-item cosine, query → document retrieval mixing old and new
//! vectors (top-1 agreement, top-10 overlap, the paired document first),
//! and caption → image retrieval. An item missing or failing is a failure.
//! The thresholds come from llama.cpp's own variation between backends,
//! measured when the reference was recorded (`noise`, widened by `margin`)
//! and kept with it. Another engine is graded by writing a vectors file in
//! the same format (`{"vectors": {id: base64 int8}}`) and `--vectors`.
//!
//! The model files: `STITCH_EMBED_MODEL` / `STITCH_EMBED_PROJECTOR`, else
//! `~/.stitch/models` (`stitch memory install`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use serde_json::{Value, json};
use stitch_memory::{DOC_PREFIX, ModelFiles, QUERY_PREFIX, from_base64, pack, to_base64, unpack};

/// How far past llama.cpp's own CPU-vs-GPU variation a candidate may go.
const MARGIN: f64 = 2.0;

fn assets() -> PathBuf {
  Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/encoder-compat")
}

fn model_files() -> Result<ModelFiles, String> {
  if let Some(m) = std::env::var_os("STITCH_EMBED_MODEL") {
    let p = std::env::var_os("STITCH_EMBED_PROJECTOR").map(PathBuf::from);
    return Ok(ModelFiles {
      model: PathBuf::from(m),
      projector: p,
    });
  }
  let home = std::env::var_os("HOME").ok_or("no HOME")?;
  let dir = PathBuf::from(home).join(".stitch/models");
  ModelFiles::in_dir(&dir).ok_or_else(|| {
    format!(
      "no model in {} (`stitch memory install`, or set STITCH_EMBED_MODEL)",
      dir.display()
    )
  })
}

fn main() -> ExitCode {
  let args: Vec<String> = std::env::args().skip(1).collect();
  let flag = |f: &str| args.iter().any(|a| a == f);
  let value = |f: &str| {
    args
      .iter()
      .position(|a| a == f)
      .and_then(|i| args.get(i + 1))
      .map(PathBuf::from)
  };
  let r = match args.first().map(String::as_str) {
    Some("embed") => match value("--out") {
      Some(out) => embed(!flag("--cpu"), &out),
      None => Err("embed needs --out <file>".into()),
    },
    Some("check") => check(!flag("--cpu"), value("--vectors").as_deref()),
    Some("record") => record(),
    Some("export") => match args.get(1) {
      Some(dir) => export(Path::new(dir)),
      None => Err("export needs a directory".into()),
    },
    _ => Err("usage: encoder_compat check [--cpu] [--vectors <file>] | embed [--cpu] --out <file> | record".into()),
  };
  match r {
    Ok(true) => ExitCode::SUCCESS,
    Ok(false) => ExitCode::FAILURE,
    Err(e) => {
      eprintln!("encoder-compat: {e}");
      ExitCode::FAILURE
    }
  }
}

// ---------------------------------------------------------------- corpus

enum Item {
  Text(String),
  Image(Vec<u8>),
}

struct Corpus {
  items: Vec<(String, Item)>,
  /// id -> kind (query, doc, raw, long, image, caption).
  kind: BTreeMap<String, String>,
  /// query id -> the document it is paired with.
  pairs: BTreeMap<String, String>,
}

fn read_json(p: &Path) -> Result<Value, String> {
  let s = std::fs::read_to_string(p).map_err(|e| format!("{}: {e}", p.display()))?;
  serde_json::from_str(&s).map_err(|e| format!("{}: {e}", p.display()))
}

fn corpus() -> Result<Corpus, String> {
  let c = read_json(&assets().join("corpus.json"))?;
  let mut items = Vec::new();
  let mut kind = BTreeMap::new();
  let mut pairs = BTreeMap::new();
  let mut docs = Vec::new();
  for t in c["texts"].as_array().ok_or("corpus: no texts")? {
    let id = t["id"]
      .as_str()
      .ok_or("corpus: a text without id")?
      .to_string();
    let k = t["kind"].as_str().unwrap_or("raw").to_string();
    let text = t["text"].as_str().unwrap_or_default();
    let full = match k.as_str() {
      "query" => format!("{QUERY_PREFIX}{text}"),
      "doc" => {
        docs.push(text.to_string());
        format!("{DOC_PREFIX}{text}")
      }
      _ => text.to_string(),
    };
    if k == "query" {
      pairs.insert(id.clone(), id.replacen('q', "d", 1));
    }
    kind.insert(id.clone(), k);
    items.push((id, Item::Text(full)));
  }
  // Long inputs: the documents repeated to a length (the longest past the
  // context, where the encoder cuts).
  let all = docs.join("\n\n");
  for (i, n) in c["long"].as_array().into_iter().flatten().enumerate() {
    let n = n.as_u64().unwrap_or(0) as usize;
    let text: String = all.chars().cycle().take(n).collect();
    let id = format!("long{i}");
    kind.insert(id.clone(), "long".into());
    items.push((id, Item::Text(format!("{DOC_PREFIX}{text}"))));
  }
  for img in c["images"].as_array().ok_or("corpus: no images")? {
    let id = img["id"]
      .as_str()
      .ok_or("corpus: an image without id")?
      .to_string();
    let (w, h) = (
      img["w"].as_u64().unwrap_or(1) as u32,
      img["h"].as_u64().unwrap_or(1) as u32,
    );
    let png = draw(img["draw"].as_str().unwrap_or(""), w, h)?;
    kind.insert(id.clone(), "image".into());
    items.push((id.clone(), Item::Image(png)));
    if let Some(cap) = img["caption"].as_str() {
      let cid = format!("cap-{id}");
      kind.insert(cid.clone(), "caption".into());
      items.push((cid, Item::Text(format!("{QUERY_PREFIX}{cap}"))));
    }
  }
  Ok(Corpus { items, kind, pairs })
}

/// Draws a test image, PNG-encoded: deterministic pixels, nothing fetched.
fn draw(what: &str, w: u32, h: u32) -> Result<Vec<u8>, String> {
  use image::{Rgb, RgbImage};
  let (fw, fh) = (w as f32, h as f32);
  let img = RgbImage::from_fn(w, h, |x, y| {
    let (fx, fy) = (x as f32, y as f32);
    let (cx, cy) = (fw / 2.0, fh / 2.0);
    let r = ((fx - cx).powi(2) + (fy - cy).powi(2)).sqrt();
    let m = fw.min(fh);
    match what {
      "circle" => {
        if r < m * 0.3 {
          Rgb([220, 20, 30])
        } else {
          Rgb([255, 255, 255])
        }
      }
      "stripes" => {
        if (x / (w / 8).max(1)).is_multiple_of(2) {
          Rgb([30, 60, 200])
        } else {
          Rgb([255, 255, 255])
        }
      }
      "checker" => {
        let s = (m / 8.0).max(1.0) as u32;
        if (x / s + y / s).is_multiple_of(2) {
          Rgb([0, 0, 0])
        } else {
          Rgb([255, 255, 255])
        }
      }
      "triangle" => {
        // Apex at the top centre, base along the bottom fifth.
        let t = (fy - fh * 0.15) / (fh * 0.65);
        if (0.0..=1.0).contains(&t) && (fx - cx).abs() <= t * fw * 0.35 {
          Rgb([30, 170, 60])
        } else {
          Rgb([255, 255, 255])
        }
      }
      "square" => {
        if (fx - cx).abs() < m * 0.25 && (fy - cy).abs() < m * 0.25 {
          Rgb([240, 210, 20])
        } else {
          Rgb([0, 0, 0])
        }
      }
      "gradient" => {
        let t = fx / fw.max(1.0);
        Rgb([
          (255.0 * (1.0 - t) + 120.0 * t) as u8,
          (140.0 * (1.0 - t) + 30.0 * t) as u8,
          (20.0 * (1.0 - t) + 160.0 * t) as u8,
        ])
      }
      "target" => {
        if ((r / (m * 0.06)) as u32).is_multiple_of(2) {
          Rgb([210, 20, 20])
        } else {
          Rgb([255, 255, 255])
        }
      }
      "dots" => {
        let s = (m / 6.0).max(2.0);
        let (gx, gy) = ((fx / s).floor(), (fy / s).floor());
        let d = ((fx - (gx + 0.5) * s).powi(2) + (fy - (gy + 0.5) * s).powi(2)).sqrt();
        let palette = [
          [230, 40, 40],
          [40, 160, 230],
          [250, 200, 30],
          [60, 190, 90],
          [170, 60, 200],
        ];
        if d < s * 0.3 {
          Rgb(palette[((gx + gy * 3.0) as usize) % palette.len()])
        } else {
          Rgb([250, 250, 245])
        }
      }
      // A phone-sized screen: a status bar, a header and rows of cells.
      "phone" => {
        let row = (fy / 140.0) as u32;
        if fy < 120.0 {
          Rgb([20, 20, 20])
        } else if fy < 300.0 {
          Rgb([40, 110, 230])
        } else if (fy % 140.0) < 4.0 {
          Rgb([220, 220, 225])
        } else if fx > 60.0 && fx < 180.0 && (fy % 140.0) > 30.0 && (fy % 140.0) < 110.0 {
          Rgb([(row * 37 % 200) as u8 + 40, 120, 160])
        } else {
          Rgb([255, 255, 255])
        }
      }
      _ => Rgb([128, 128, 128]),
    }
  });
  let mut out = std::io::Cursor::new(Vec::new());
  image::DynamicImage::ImageRgb8(img)
    .write_to(&mut out, image::ImageFormat::Png)
    .map_err(|e| e.to_string())?;
  Ok(out.into_inner())
}

/// The corpus as another engine needs it: `items.json` (each text with its
/// prefix applied, each image as a PNG file beside it).
fn export(dir: &Path) -> Result<bool, String> {
  std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
  let c = corpus()?;
  let mut items = Vec::new();
  for (id, item) in &c.items {
    match item {
      Item::Text(t) => items.push(json!({"id": id, "kind": c.kind[id], "text": t})),
      Item::Image(png) => {
        let file = format!("{id}.png");
        std::fs::write(dir.join(&file), png).map_err(|e| e.to_string())?;
        items.push(json!({"id": id, "kind": "image", "file": file}));
      }
    }
  }
  std::fs::write(
    dir.join("items.json"),
    serde_json::to_string_pretty(&items).unwrap(),
  )
  .map_err(|e| e.to_string())?;
  println!("{} items in {}", items.len(), dir.display());
  Ok(true)
}

// ---------------------------------------------------------------- embed

fn embed_corpus(gpu: bool) -> Result<Value, String> {
  let files = model_files()?;
  let c = corpus()?;
  let t0 = Instant::now();
  let mut e = stitch_llama::Embedder::load(
    &files.model,
    files.projector.as_deref(),
    &stitch_llama::Options { context: 8192, gpu },
  )
  .map_err(|e| e.to_string())?;
  if !e.sees() {
    return Err("the vision projector is missing (mmproj-embeddinggemma-2-Q8_0.gguf)".into());
  }
  let mut vectors = BTreeMap::new();
  let mut errors = BTreeMap::new();
  for (id, item) in &c.items {
    let r = match item {
      Item::Text(t) => e.embed(t),
      Item::Image(b) => e.embed_image(b, None),
    };
    match r {
      Ok(v) => {
        vectors.insert(id.clone(), to_base64(&pack(&v)));
      }
      Err(err) => {
        errors.insert(id.clone(), err.to_string());
      }
    }
  }
  Ok(json!({
    "engine": "stitch-llama",
    "backend": if gpu { "gpu" } else { "cpu" },
    "model": files.model.file_name().map(|n| n.to_string_lossy().into_owned()),
    "seconds": t0.elapsed().as_secs_f64(),
    "vectors": vectors,
    "errors": errors,
  }))
}

fn embed(gpu: bool, out: &Path) -> Result<bool, String> {
  let v = embed_corpus(gpu)?;
  std::fs::write(out, serde_json::to_string_pretty(&v).unwrap()).map_err(|e| e.to_string())?;
  Ok(v["errors"].as_object().is_none_or(|e| e.is_empty()))
}

/// The vectors of `backend` from a child process: the CPU run hides any
/// CUDA device, so llama.cpp puts nothing on the GPU.
fn embed_child(gpu: bool) -> Result<Value, String> {
  let out = std::env::temp_dir().join(format!(
    "encoder-compat-{}-{}.json",
    if gpu { "gpu" } else { "cpu" },
    std::process::id()
  ));
  let mut cmd = std::process::Command::new(std::env::current_exe().map_err(|e| e.to_string())?);
  cmd.args(["embed", "--out"]).arg(&out);
  if !gpu {
    cmd.arg("--cpu").env("CUDA_VISIBLE_DEVICES", "");
  }
  let status = cmd.status().map_err(|e| e.to_string())?;
  let v = read_json(&out);
  let _ = std::fs::remove_file(&out);
  if !status.success() {
    return Err(format!(
      "embedding on the {} failed",
      if gpu { "GPU" } else { "CPU" }
    ));
  }
  v
}

// ---------------------------------------------------------------- grading

fn vectors(v: &Value) -> Result<BTreeMap<String, Vec<f32>>, String> {
  let mut out = BTreeMap::new();
  for (id, b) in v["vectors"].as_object().ok_or("no vectors")? {
    let packed = b
      .as_str()
      .and_then(from_base64)
      .ok_or_else(|| format!("{id}: not a packed vector"))?;
    let mut f = unpack(&packed);
    let n = f.iter().map(|x| x * x).sum::<f32>().sqrt().max(1e-9);
    f.iter_mut().for_each(|x| *x /= n);
    out.insert(id.clone(), f);
  }
  Ok(out)
}

fn dot(a: &[f32], b: &[f32]) -> f32 {
  a.iter().zip(b).map(|(x, y)| x * y).sum()
}

fn ranked<'a>(q: &[f32], docs: &[(&'a String, &'a Vec<f32>)], k: usize) -> Vec<&'a String> {
  let mut s: Vec<(f32, &String)> = docs.iter().map(|(id, d)| (dot(q, d), *id)).collect();
  s.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(b.1)));
  s.into_iter().take(k).map(|(_, id)| id).collect()
}

/// Agreement of `new` with `old`, as memory sees it. Every metric is
/// "higher is better", 1.0 for identical vectors.
fn grade(
  c: &Corpus,
  old: &BTreeMap<String, Vec<f32>>,
  new: &BTreeMap<String, Vec<f32>>,
) -> BTreeMap<&'static str, f64> {
  let mut m = BTreeMap::new();
  let cos: Vec<f64> = old
    .iter()
    .filter_map(|(id, a)| new.get(id).map(|b| f64::from(dot(a, b))))
    .collect();
  m.insert(
    "cosine_min",
    cos.iter().cloned().fold(f64::INFINITY, f64::min),
  );
  m.insert(
    "cosine_mean",
    cos.iter().sum::<f64>() / cos.len().max(1) as f64,
  );

  let of = |k: &[&str]| -> Vec<&String> {
    c.kind
      .iter()
      .filter(|(id, kind)| {
        k.contains(&kind.as_str()) && old.contains_key(*id) && new.contains_key(*id)
      })
      .map(|(id, _)| id)
      .collect()
  };
  let retrieval = |qs: &[&String],
                   ds: &[&String],
                   m: &mut BTreeMap<&'static str, f64>,
                   tag: [&'static str; 4]| {
    let d_old: Vec<(&String, &Vec<f32>)> = ds.iter().map(|id| (*id, &old[*id])).collect();
    let d_new: Vec<(&String, &Vec<f32>)> = ds.iter().map(|id| (*id, &new[*id])).collect();
    let (mut t1_nq, mut t1_nd, mut o_nq, mut o_nd) = (0.0, 0.0, 0.0, 0.0);
    let k = 10.min(ds.len());
    for q in qs {
      let base = ranked(&old[*q], &d_old, k);
      let nq = ranked(&new[*q], &d_old, k);
      let nd = ranked(&old[*q], &d_new, k);
      t1_nq += f64::from(u8::from(nq[0] == base[0]));
      t1_nd += f64::from(u8::from(nd[0] == base[0]));
      o_nq += nq.iter().filter(|x| base.contains(x)).count() as f64 / k as f64;
      o_nd += nd.iter().filter(|x| base.contains(x)).count() as f64 / k as f64;
    }
    let n = qs.len().max(1) as f64;
    m.insert(tag[0], t1_nq / n);
    m.insert(tag[1], t1_nd / n);
    m.insert(tag[2], o_nq / n);
    m.insert(tag[3], o_nd / n);
  };
  let queries = of(&["query"]);
  let docs = of(&["doc", "long"]);
  retrieval(
    &queries,
    &docs,
    &mut m,
    [
      "text_top1_newq_oldd",
      "text_top1_oldq_newd",
      "text_top10_newq_oldd",
      "text_top10_oldq_newd",
    ],
  );
  // The paired document first, new against new, relative to old against old.
  let d_old: Vec<(&String, &Vec<f32>)> = docs.iter().map(|id| (*id, &old[*id])).collect();
  let d_new: Vec<(&String, &Vec<f32>)> = docs.iter().map(|id| (*id, &new[*id])).collect();
  let hits = |q: &BTreeMap<String, Vec<f32>>, d: &[(&String, &Vec<f32>)]| {
    queries
      .iter()
      .filter(|id| {
        c.pairs
          .get(**id)
          .is_some_and(|want| ranked(&q[**id], d, 1)[0] == want)
      })
      .count() as f64
  };
  let (h_old, h_new) = (hits(old, &d_old), hits(new, &d_new));
  m.insert(
    "paired_hits_ratio",
    if h_old > 0.0 {
      (h_new / h_old).min(1.0)
    } else {
      1.0
    },
  );
  let caps = of(&["caption"]);
  let imgs = of(&["image"]);
  retrieval(
    &caps,
    &imgs,
    &mut m,
    [
      "image_top1_newq_oldm",
      "image_top1_oldq_newm",
      "image_top10_newq_oldm",
      "image_top10_oldq_newm",
    ],
  );
  m
}

/// The threshold of each metric: llama.cpp's own deficit between backends,
/// widened by `MARGIN`, and never tighter than one item of the set.
fn thresholds(noise: &BTreeMap<&'static str, f64>, c: &Corpus) -> BTreeMap<String, f64> {
  let count = |k: &str| c.kind.values().filter(|v| *v == k).count().max(1) as f64;
  noise
    .iter()
    .map(|(name, v)| {
      let floor = if name.starts_with("text_") || name.starts_with("paired") {
        1.0 / count("query")
      } else if name.starts_with("image_") {
        1.0 / count("caption")
      } else {
        1e-4
      };
      let deficit = (MARGIN * (1.0 - v)).max(floor);
      (name.to_string(), 1.0 - deficit)
    })
    .collect()
}

fn print_metrics(m: &BTreeMap<&'static str, f64>, thr: Option<&BTreeMap<String, f64>>) -> bool {
  let mut ok = true;
  for (k, v) in m {
    match thr.and_then(|t| t.get(*k)) {
      Some(t) => {
        let pass = *v + 1e-9 >= *t;
        ok &= pass;
        println!(
          "  {k:24} {v:.5}  (≥ {t:.5}) {}",
          if pass { "ok" } else { "FAIL" }
        );
      }
      None => println!("  {k:24} {v:.5}"),
    }
  }
  ok
}

fn check(gpu: bool, given: Option<&Path>) -> Result<bool, String> {
  let reference = read_json(&assets().join("reference.json"))?;
  let c = corpus()?;
  let candidate = match given {
    Some(p) => read_json(p)?,
    None if gpu => embed_corpus(true)?,
    None => embed_child(false)?,
  };
  let old = vectors(&reference)?;
  let new = vectors(&candidate)?;
  let mut ok = true;
  // Every corpus item in the reference (else it is stale) and in the
  // candidate (else something failed or was skipped): no intersections.
  for (id, _) in &c.items {
    if !old.contains_key(id) {
      println!("  {id}: not in the reference (the corpus changed: `just encoder-compat record`)");
      ok = false;
    }
    if !new.contains_key(id) {
      let why = candidate["errors"][id].as_str().unwrap_or("missing");
      println!("  {id}: no vector from the candidate ({why})");
      ok = false;
    }
  }
  if !ok {
    println!("encoder-compat: FAIL (missing items)");
    return Ok(false);
  }
  let thr: BTreeMap<String, f64> =
    serde_json::from_value(reference["thresholds"].clone()).map_err(|e| e.to_string())?;
  println!(
    "candidate {} ({}) against the reference {} ({}, llama.cpp {}):",
    candidate["engine"].as_str().unwrap_or("?"),
    candidate["backend"].as_str().unwrap_or("?"),
    reference["engine"].as_str().unwrap_or("?"),
    reference["backend"].as_str().unwrap_or("?"),
    reference["llama_cpp"].as_str().unwrap_or("?"),
  );
  let m = grade(&c, &old, &new);
  ok &= print_metrics(&m, Some(&thr));
  println!("encoder-compat: {}", if ok { "ok" } else { "FAIL" });
  Ok(ok)
}

fn record() -> Result<bool, String> {
  let c = corpus()?;
  let gpu = embed_child(true)?;
  let cpu = embed_child(false)?;
  for v in [&gpu, &cpu] {
    if let Some(e) = v["errors"].as_object().filter(|e| !e.is_empty()) {
      return Err(format!("{} item(s) failed to embed: {e:?}", e.len()));
    }
  }
  let (g, p) = (vectors(&gpu)?, vectors(&cpu)?);
  if g == p {
    return Err("the GPU and CPU vectors are identical: recording needs a GPU build (CUDA or Metal) to measure llama.cpp's own variation".into());
  }
  let noise = grade(&c, &g, &p);
  println!("llama.cpp CPU against GPU (the noise):");
  print_metrics(&noise, None);
  let thr = thresholds(&noise, &c);
  let llama = std::process::Command::new("git")
    .args([
      "-C",
      concat!(env!("CARGO_MANIFEST_DIR"), "/../stitch-llama/llama.cpp"),
      "rev-parse",
      "--short=12",
      "HEAD",
    ])
    .output()
    .ok()
    .and_then(|o| String::from_utf8(o.stdout).ok())
    .map(|s| s.trim().to_string())
    .unwrap_or_default();
  let out = json!({
    "about": "Reference vectors of the memory encoder (int8, base64, as memory stores them) for the corpus beside this file, the CPU-vs-GPU noise they were recorded with, and the thresholds derived from it (examples/encoder_compat.rs).",
    "engine": gpu["engine"],
    "backend": gpu["backend"],
    "model": gpu["model"],
    "llama_cpp": llama,
    "margin": MARGIN,
    "noise": noise,
    "thresholds": thr,
    "vectors": gpu["vectors"],
  });
  let path = assets().join("reference.json");
  std::fs::write(&path, serde_json::to_string_pretty(&out).unwrap() + "\n")
    .map_err(|e| e.to_string())?;
  println!("wrote {}", path.display());
  Ok(true)
}
