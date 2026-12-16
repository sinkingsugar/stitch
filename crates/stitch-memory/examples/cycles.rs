//! The encoder's memory over an app's trips to the background, each with
//! one text encoding after coming back (a turn), as the iOS app does:
//! `cargo run --release -p stitch-memory --example cycles -- <models dir>
//! [text|images] [cycles] [quick|long]`. `long`: each trip lasts past
//! `RELEASE_AFTER` (the model is freed and loaded again); `quick`: the app
//! is back sooner (kept). Reads the process's physical footprint with
//! macOS's `footprint`; `images` makes the encoder able to embed images
//! (the projector loads on the first one only, never here).
use stitch_memory::{Encoder, ModelFiles};

fn footprint() -> f64 {
  let Ok(out) = std::process::Command::new("footprint")
    .arg(std::process::id().to_string())
    .output()
  else {
    return 0.0;
  };
  let s = String::from_utf8_lossy(&out.stdout);
  for l in s.lines() {
    if let Some(i) = l.find("Footprint: ") {
      let r: Vec<&str> = l[i + 11..].split_whitespace().collect();
      let v: f64 = r[0].parse().unwrap_or(0.0);
      return match r.get(1).copied() {
        Some("GB") => v * 1024.0,
        Some("KB") => v / 1024.0,
        _ => v,
      };
    }
  }
  0.0
}

fn main() {
  let mut args = std::env::args().skip(1);
  let dir = args.next().expect("the models directory");
  let images = args.next().as_deref() == Some("images");
  let n: usize = args.next().map_or(10, |s| s.parse().expect("cycles"));
  let long = args.next().as_deref() != Some("quick");
  let files = ModelFiles::in_dir(std::path::Path::new(&dir)).expect("no model there");
  let enc = Encoder::new(files, images, true, 2048);
  eprintln!("start {:.0} MB", footprint());
  for i in 1..=n {
    let t = std::time::Instant::now();
    enc.suspend(false);
    enc.query("what did we decide about the encoder").unwrap();
    let took = t.elapsed();
    let up = footprint();
    let epoch = enc.suspend(true);
    if long {
      enc.release(Some(epoch));
    }
    let mut after = Vec::new();
    for _ in 0..4 {
      std::thread::sleep(std::time::Duration::from_millis(500));
      after.push(format!("{:.0}", footprint()));
    }
    let (loaded, vision) = enc.loaded();
    eprintln!(
      "cycle {i}: in front {up:.0} MB (resume + encode {took:.2?}), away: {} MB every 0.5 s (loaded {loaded}, projector {vision})",
      after.join(" ")
    );
  }
}
