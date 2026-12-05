//! A "long exposure" of a desktop target: a burst of captures over a second
//! or a few (`expose_ms` on `desktop_capture` and `desktop_act`) composited
//! into one image an agent reads, so a toast, a tooltip, an error line or a
//! combat number that showed for half a second is not lost between two
//! captures.
//!
//! The composite ([`strip`]) is the final frame, untouched but for thin
//! numbered boxes where something transient showed, and below it a strip of
//! crops of each such event at the frame it showed best, labelled with when
//! it appeared (`[1] +0.4s`). When nothing transient happened it is the
//! final frame alone.
//!
//! What counts as transient (a *plateau*): a pixel that differed from the
//! final frame, held still (within [`Params::t_stable`]) for at least
//! [`Params::min_plateau_ms`] (and a floor of samples: more at a high
//! capture rate), then changed. A moving 3D scene changes from one sample to
//! the next, so it makes few plateaus; UI text sits still. Plateau pixels
//! with too few plateau neighbours are noise; the rest are counted per tile
//! and per frame, grouped into regions frame by frame, and linked over time
//! into events (a region whose pixels mostly start a new plateau is a new
//! event: the same box with new text). An event covering most of the frame
//! is a camera that paused, not a popup, and is dropped; one smaller than
//! [`Params::min_area_frac`] of the frame (a cooldown sweep) too. Events side
//! by side on one line (the words of a banner) are merged into one, and the
//! same thing shown twice is one event, repeated.
//!
//! The strip shows only what appeared during the burst (what was there from
//! the first frame may be the screen's old state, unless it went and came
//! back), at most [`Params::max_strip_events`] of them, the most salient
//! first: contrast, duration, a readable size, and sharp edges (text and UI
//! outrank a smooth blob such as a creature that paused).
//!
//! Large frames are analysed at half resolution (the plateaus and boxes), the
//! crops cut from the full-resolution frames. Frames are `(elapsed_ms,
//! RgbImage)`, all of one size (a burst with frames of another size has no
//! events), in time order.

use image::{Rgb, RgbImage, imageops};
use serde::Serialize;

/// A frame of the burst: when it was taken (ms since the burst started) and
/// its pixels.
#[derive(Clone, Debug)]
pub struct Frame {
  pub t_ms: u64,
  pub img: RgbImage,
}

/// The heuristics' knobs. Pixel quantities are in the frames' pixels.
#[derive(Clone, Debug)]
pub struct Params {
  /// A pixel differs from the final frame when a channel moved further.
  pub t_final: u8,
  /// A pixel holds still between two samples when no channel moved further.
  pub t_stable: u8,
  /// How long a plateau must hold (from its first sample to its last, plus
  /// one sample interval).
  pub min_plateau_ms: u64,
  /// Samples a plateau must hold at least …
  pub min_plateau: usize,
  /// … and at a capture rate of 8 fps or more.
  pub min_plateau_fast: usize,
  /// The side of a tile, in pixels.
  pub tile: u32,
  /// The fraction of a tile's pixels in a plateau for it to be active.
  pub tile_min_frac: f32,
  /// Plateau neighbours (of 8) a plateau pixel needs to count.
  pub min_neighbours: u32,
  /// A region whose plateau pixels start there more than this fraction is
  /// a new event (new text in the same box), not the one before going on.
  pub split_frac: f32,
  /// Active tiles this many tiles apart are one region (bridges the gaps
  /// between letters).
  pub bridge: u32,
  /// An event larger than this fraction of the frame is global motion.
  pub max_area_frac: f32,
  /// An event smaller than this fraction of the frame is dropped …
  pub min_area_frac: f32,
  /// … and one thinner than this, in pixels.
  pub min_side_px: u32,
  /// Events overlapping more than this (IoU) …
  pub dedup_iou: f32,
  /// … whose pixels differ less than this on average are one event.
  pub dedup_diff: f32,
  /// Events with fewer plateau pixels (at their best frame) are noise.
  pub min_event_px: u32,
  /// Events on one line (overlapping vertically by half the smaller's
  /// height, heights within 2.5x) at most this far apart horizontally (or
  /// twice the smaller height, whichever is more) and seen at the same time
  /// are one event.
  pub line_gap_px: u32,
  /// A luma step between neighbours larger than this is a sharp edge (for
  /// salience: text and UI have many).
  pub edge_step: u8,
  /// Frames at least this wide are analysed at half resolution (0: never).
  pub half_res_min_width: u32,
  /// Crops in the strip, at most (the most salient).
  pub max_strip_events: usize,
  /// The strip also shows events there from the first frame.
  pub strip_open: bool,
  /// The first frame is itself new (the frame that showed a change, with
  /// no frame from before it): where this coarse mask of what changed
  /// says, what it shows counts as appeared; elsewhere it may be the old
  /// state, as any first frame's.
  pub first_changed: Option<ChangeMask>,
  /// The first frames are encoded captures (taken before the shutter):
  /// stillness from them to the next frame is judged within …
  pub lead_frames: usize,
  /// … this, the encoder's noise.
  pub t_lead_stable: u8,
}

/// Where a frame changed, on a coarse grid over it (a change fingerprint's
/// thumbnail): `bits[y * w + x]`.
#[derive(Clone, Debug)]
pub struct ChangeMask {
  pub w: u32,
  pub h: u32,
  pub bits: Vec<bool>,
}

impl ChangeMask {
  /// Whether anything changed under `[x0, y0, x1, y1)` of a `fw` x `fh`
  /// frame.
  fn touches(&self, [x0, y0, x1, y1]: [u32; 4], fw: u32, fh: u32) -> bool {
    if self.w == 0 || self.h == 0 || fw == 0 || fh == 0 {
      return false;
    }
    let gx = |x: u32| (x as u64 * self.w as u64 / fw as u64) as u32;
    let gy = |y: u32| (y as u64 * self.h as u64 / fh as u64) as u32;
    let (cx0, cy0) = (gx(x0), gy(y0));
    let cx1 = gx(x1.saturating_sub(1)).min(self.w - 1);
    let cy1 = gy(y1.saturating_sub(1)).min(self.h - 1);
    (cy0..=cy1).any(|y| (cx0..=cx1).any(|x| self.bits[(y * self.w + x) as usize]))
  }
}

impl Default for Params {
  fn default() -> Self {
    Self {
      t_final: 40,
      t_stable: 10,
      min_plateau_ms: 300,
      min_plateau: 2,
      min_plateau_fast: 3,
      tile: 8,
      tile_min_frac: 0.25,
      min_neighbours: 3,
      split_frac: 0.08,
      bridge: 2,
      max_area_frac: 0.45,
      min_area_frac: 0.0004,
      min_side_px: 8,
      dedup_iou: 0.6,
      dedup_diff: 14.0,
      min_event_px: 48,
      line_gap_px: 24,
      edge_step: 48,
      half_res_min_width: 960,
      max_strip_events: 6,
      strip_open: false,
      first_changed: None,
      lead_frames: 0,
      t_lead_stable: 32,
    }
  }
}

/// Something that showed for a while during the burst.
#[derive(Clone, Debug, Serialize)]
pub struct Event {
  /// 1-based, in order of appearance.
  pub id: usize,
  /// Its box in the frames' pixels: x, y, width, height.
  pub bbox: [u32; 4],
  /// When it was first and last seen (ms since the burst's first frame).
  pub start_ms: u64,
  pub end_ms: u64,
  /// The frame shown for it (where it deviated most from the final frame).
  pub rep_ms: u64,
  pub rep_frame: usize,
  /// The frames it was first and last seen in.
  pub first_frame: usize,
  pub last_frame: usize,
  /// Frames it was seen in.
  pub samples: usize,
  /// Whether it appeared during the burst (false: it was there from the
  /// first frame, so it may be the screen's old state rather than a popup).
  pub onset: bool,
  /// It was also there at the first frame, went, and came back (at
  /// `start_ms`).
  pub seen_at_start: bool,
  /// Mean deviation from the final frame over its plateau pixels (0–255).
  pub deviation: f32,
  /// The fraction of its pixels on a sharp edge (text is high).
  pub edges: f32,
  /// Start times of the later duplicates merged into it.
  pub repeats_ms: Vec<u64>,
  /// How much it deserves a place in the strip (higher first).
  pub salience: f32,
  /// Whether the strip shows it.
  pub in_strip: bool,
  /// The fraction of its box in a plateau (internal: for salience).
  #[serde(skip)]
  fill: f32,
}

/// What [`analyze`] found in a burst.
#[derive(Clone, Debug, Serialize)]
pub struct Analysis {
  pub width: u32,
  pub height: u32,
  pub frames: usize,
  pub duration_ms: u64,
  /// The analysis ran at 1/`scale` of the frames' resolution.
  pub scale: u32,
  pub events: Vec<Event>,
  /// Events the strip had no room for.
  pub strip_overflow: usize,
}

impl Analysis {
  /// The events the strip shows (the most salient, chosen by
  /// [`analyze`]), in order of appearance.
  pub fn shown(&self) -> impl Iterator<Item = &Event> {
    self.events.iter().filter(|e| e.in_strip)
  }

  /// One line per event, for a test's failure.
  #[cfg(test)]
  pub fn summary_text(&self) -> String {
    let mut s = format!(
      "{} frames over {:.2}s at {}x{} (1/{}): {} transient event(s), {} in the strip{}\n",
      self.frames,
      self.duration_ms as f64 / 1000.0,
      self.width,
      self.height,
      self.scale,
      self.events.len(),
      self.shown().count(),
      if self.strip_overflow > 0 {
        format!(" ({} more had no room)", self.strip_overflow)
      } else {
        String::new()
      }
    );
    for e in &self.events {
      let [x, y, w, h] = e.bbox;
      s.push_str(&format!(
        "[{}]{} {}{:.2}s..{:.2}s ({} samples, best at {:.2}s) box {x},{y} {w}x{h} dev {:.0} edges {:.2} sal {:.2}{}{}\n",
        e.id,
        if e.in_strip { "*" } else { "" },
        if e.onset { "+" } else { "<" },
        e.start_ms as f64 / 1000.0,
        e.end_ms as f64 / 1000.0,
        e.samples,
        e.rep_ms as f64 / 1000.0,
        e.deviation,
        e.edges,
        e.salience,
        if e.seen_at_start { " (also at the start)" } else { "" },
        if e.repeats_ms.is_empty() {
          String::new()
        } else {
          format!(" (again at {:?} ms)", e.repeats_ms)
        }
      ));
    }
    s
  }
}

#[inline]
fn dist(a: &[u8], b: &[u8]) -> u8 {
  a[0]
    .abs_diff(b[0])
    .max(a[1].abs_diff(b[1]))
    .max(a[2].abs_diff(b[2]))
}

fn threads() -> usize {
  std::thread::available_parallelism()
    .map(|n| n.get())
    .unwrap_or(1)
    .clamp(1, 16)
}

/// `img` at half its size, each pixel the mean of the four it covers.
fn halve(img: &RgbImage) -> RgbImage {
  let (w, h) = (img.width() / 2, img.height() / 2);
  let src = img.as_raw();
  let stride = img.width() as usize * 3;
  let mut out = vec![0u8; (w * h * 3) as usize];
  for (y, row) in out.chunks_mut(w as usize * 3).enumerate() {
    let (r0, r1) = (2 * y * stride, (2 * y + 1) * stride);
    for x in 0..w as usize {
      for c in 0..3 {
        let i = 6 * x + c;
        let s =
          src[r0 + i] as u16 + src[r0 + i + 3] as u16 + src[r1 + i] as u16 + src[r1 + i + 3] as u16;
        row[3 * x + c] = ((s + 2) / 4) as u8;
      }
    }
  }
  RgbImage::from_raw(w, h, out).expect("halve size")
}

/// Plateau masks of a burst, and its tile counts.
struct Masks {
  w: u32,
  h: u32,
  /// Per frame, which pixels count as in a plateau (bitsets).
  masks: Vec<Vec<u64>>,
}

impl Masks {
  fn in_plateau(&self, frame: usize, x: u32, y: u32) -> bool {
    let i = (y * self.w + x) as usize;
    self.masks[frame][i / 64] >> (i % 64) & 1 == 1
  }
}

struct Open {
  tiles: [u32; 4], // x0, y0, x1, y1 inclusive, in tiles
  first: usize,
  last: usize,
}

/// Finds the transient events of a burst of frames of one size, in time
/// order, and picks those the strip shows.
pub fn analyze(frames: &[Frame], p: &Params) -> Analysis {
  let n = frames.len();
  let (w, h) = frames.last().map(|f| f.img.dimensions()).unwrap_or((0, 0));
  let t0 = frames.first().map(|f| f.t_ms).unwrap_or(0);
  let half = p.half_res_min_width > 0 && w >= p.half_res_min_width && h >= 2;
  let scale = if half { 2 } else { 1 };
  let mut a = Analysis {
    width: w,
    height: h,
    frames: n,
    duration_ms: frames.last().map(|f| f.t_ms - t0).unwrap_or(0),
    scale,
    events: Vec::new(),
    strip_overflow: 0,
  };
  if n < 2 || w < 2 || h < 2 || frames.iter().any(|f| f.img.dimensions() != (w, h)) {
    return a;
  }
  // The analysis grid: half resolution for large frames, with the knobs
  // measured in pixels scaled to it.
  let small: Vec<Frame>;
  let (grid, q) = if half {
    small = parallel_map(frames, |f| Frame {
      t_ms: f.t_ms,
      img: halve(&f.img),
    });
    let q = Params {
      tile: (p.tile / 2).max(4),
      min_event_px: (p.min_event_px / 4).max(4),
      line_gap_px: p.line_gap_px / 2,
      min_side_px: p.min_side_px / 2,
      ..p.clone()
    };
    (&small[..], q)
  } else {
    (frames, p.clone())
  };
  let mut events = detect(grid, &q);

  // Back to the frames' pixels; the floors; salience on the full frames.
  let frame_area = w as f64 * h as f64;
  events.retain_mut(|e| {
    if half {
      let [x, y, bw, bh] = e.bbox;
      let (x0, y0) = (x * 2, y * 2);
      let (x1, y1) = (((x + bw) * 2).min(w), ((y + bh) * 2).min(h));
      e.bbox = [x0, y0, x1 - x0, y1 - y0];
    }
    let [_, _, bw, bh] = e.bbox;
    let area = bw as f64 * bh as f64;
    if area < p.min_area_frac as f64 * frame_area || bw.min(bh) < p.min_side_px {
      return false;
    }
    e.edges = edge_density(&frames[e.rep_frame].img, e.bbox, p.edge_step);
    e.salience = salience(e, area / frame_area);
    true
  });
  for (k, e) in events.iter_mut().enumerate() {
    e.id = k + 1;
  }

  // The strip's events: those that appeared during the burst, the most
  // salient first.
  let mut ranked: Vec<usize> = (0..events.len())
    .filter(|&k| events[k].onset || p.strip_open)
    .collect();
  ranked.sort_by(|&x, &y| events[y].salience.total_cmp(&events[x].salience));
  a.strip_overflow = ranked.len().saturating_sub(p.max_strip_events);
  for &k in ranked.iter().take(p.max_strip_events) {
    events[k].in_strip = true;
  }
  a.events = events;
  a
}

/// `f` over `items`, in order, spread over the cores.
fn parallel_map<T: Sync, U: Send>(items: &[T], f: impl Fn(&T) -> U + Sync) -> Vec<U> {
  let per = items.len().div_ceil(threads()).max(1);
  std::thread::scope(|s| {
    let handles: Vec<_> = items
      .chunks(per)
      .map(|chunk| {
        let f = &f;
        s.spawn(move || chunk.iter().map(f).collect::<Vec<U>>())
      })
      .collect();
    handles
      .into_iter()
      .flat_map(|h| h.join().expect("expose worker"))
      .collect()
  })
}

/// The events of a burst on the analysis grid (boxes in its pixels), merged
/// by line and deduplicated, in order of appearance; no ids, salience or
/// strip yet.
fn detect(frames: &[Frame], p: &Params) -> Vec<Event> {
  let n = frames.len();
  let (w, h) = frames[n - 1].img.dimensions();
  let npx = (w * h) as usize;
  let nwords = npx.div_ceil(64);
  let t: Vec<u64> = frames.iter().map(|f| f.t_ms).collect();
  // The capture's sample interval (the median), and the plateau floor.
  let mut gaps: Vec<u64> = t.windows(2).map(|g| g[1] - g[0]).collect();
  gaps.sort_unstable();
  let interval = gaps.get(gaps.len() / 2).copied().unwrap_or(0);
  let min_samples = if interval > 0 && interval <= 125 {
    p.min_plateau_fast
  } else {
    p.min_plateau
  }
  .max(2);
  if n < min_samples + 1 {
    return Vec::new();
  }
  let lasts = |s: usize, len: usize| {
    len >= min_samples && t[s + len - 1] - t[s] + interval >= p.min_plateau_ms
  };

  // Runs per pixel, over the frames: raw plateau pixels per frame, and where
  // each plateau starts. In bands of whole 64-pixel words over the cores.
  let fin = frames[n - 1].img.as_raw();
  let bands: Vec<(usize, usize)> = {
    let per = nwords.div_ceil(threads()).max(1);
    (0..nwords)
      .step_by(per)
      .map(|w0| (w0, (w0 + per).min(nwords)))
      .collect()
  };
  let parts = parallel_map(&bands, |&(w0, w1)| {
    let (p0, p1) = (w0 * 64, (w1 * 64).min(npx));
    let words = w1 - w0;
    let mut raw = vec![vec![0u64; words]; n];
    let mut began = vec![vec![0u64; words]; n];
    let mut run_start = vec![0u32; p1 - p0];
    let mut run_len = vec![0u32; p1 - p0];
    // The final frame never differs from itself: every run closes by it.
    for i in 0..n {
      let cur = frames[i].img.as_raw();
      let prev = (i > 0).then(|| frames[i - 1].img.as_raw());
      // (Only from the last lead frame, an encoded capture, to the first
      // raw one: between lead frames, encoded alike, the usual tolerance.)
      let t_stable = if p.lead_frames > 0 && i == p.lead_frames {
        p.t_lead_stable
      } else {
        p.t_stable
      };
      for px in p0..p1 {
        let k = px - p0;
        let o = px * 3;
        let differs = i + 1 < n && dist(&cur[o..o + 3], &fin[o..o + 3]) > p.t_final;
        let still = prev.is_some_and(|pr| dist(&cur[o..o + 3], &pr[o..o + 3]) <= t_stable);
        if differs && still && run_len[k] > 0 {
          run_len[k] += 1;
          continue;
        }
        if run_len[k] > 0 && lasts(run_start[k] as usize, run_len[k] as usize) {
          let s = run_start[k] as usize;
          began[s][k / 64] |= 1 << (k % 64);
          for m in raw.iter_mut().take(s + run_len[k] as usize).skip(s) {
            m[k / 64] |= 1 << (k % 64);
          }
        }
        if differs {
          run_start[k] = i as u32;
          run_len[k] = 1;
        } else {
          run_len[k] = 0;
        }
      }
    }
    (raw, began)
  });
  let mut raw = vec![vec![0u64; nwords]; n];
  let mut began = vec![vec![0u64; nwords]; n];
  for (&(w0, w1), (r, b)) in bands.iter().zip(parts) {
    for i in 0..n {
      raw[i][w0..w1].copy_from_slice(&r[i]);
      began[i][w0..w1].copy_from_slice(&b[i]);
    }
  }

  // Coherence: a plateau pixel counts when at least `min_neighbours` of its
  // eight neighbours plateau too (strokes and panels do; the odd pixel of a
  // moving texture that happened to match its previous sample does not).
  // Then per frame and tile: plateau pixels, and those starting there.
  let tile = p.tile.max(1);
  let (tw, th) = (w.div_ceil(tile), h.div_ceil(tile));
  let ntiles = (tw * th) as usize;
  let frame_ix: Vec<usize> = (0..n).collect();
  let per_frame = parallel_map(&frame_ix, |&i| {
    let m = &raw[i];
    let bit = |x: u32, y: u32| {
      let j = (y * w + x) as usize;
      (m[j / 64] >> (j % 64)) & 1
    };
    let mut mask = vec![0u64; nwords];
    let mut tot = vec![0u32; ntiles];
    let mut starts = vec![0u32; ntiles];
    for (wi, &word) in m.iter().enumerate() {
      if word == 0 {
        continue;
      }
      for b in 0..64 {
        if word >> b & 1 == 0 {
          continue;
        }
        let px = wi * 64 + b;
        let (x, y) = (px as u32 % w, px as u32 / w);
        let mut k = 0;
        for yy in y.saturating_sub(1)..=(y + 1).min(h - 1) {
          for xx in x.saturating_sub(1)..=(x + 1).min(w - 1) {
            k += bit(xx, yy);
          }
        }
        // (`k` counts the pixel itself.)
        if k > p.min_neighbours as u64 {
          mask[wi] |= 1 << b;
          let ti = ((y / tile) * tw + x / tile) as usize;
          tot[ti] += 1;
          if began[i][wi] >> b & 1 == 1 {
            starts[ti] += 1;
          }
        }
      }
    }
    (mask, tot, starts)
  });
  drop(raw);
  drop(began);
  let mut masks = Masks {
    w,
    h,
    masks: Vec::with_capacity(n),
  };
  let mut tot = Vec::with_capacity(n);
  let mut starts = Vec::with_capacity(n);
  for (m, t_, s) in per_frame {
    masks.masks.push(m);
    tot.push(t_);
    starts.push(s);
  }

  // Regions per frame (active tiles, bridged), linked over time into events.
  let tile_min_px = ((p.tile_min_frac * (tile * tile) as f32).ceil() as u32).max(1);
  let mut open: Vec<Open> = Vec::new();
  let mut done: Vec<Open> = Vec::new();
  let r = p.bridge as i64;
  fn find(p: &mut [usize], mut x: usize) -> usize {
    while p[x] != x {
      p[x] = p[p[x]];
      x = p[x];
    }
    x
  }
  for i in 0..n - 1 {
    let active: Vec<usize> = (0..ntiles).filter(|&k| tot[i][k] >= tile_min_px).collect();
    let mut parent: Vec<usize> = (0..active.len()).collect();
    let mut at = vec![usize::MAX; ntiles];
    for (k, &ti) in active.iter().enumerate() {
      at[ti] = k;
    }
    for (k, &ti) in active.iter().enumerate() {
      let (tx, ty) = ((ti as u32 % tw) as i64, (ti as u32 / tw) as i64);
      for dy in -r..=r {
        for dx in -r..=r {
          let (nx, ny) = (tx + dx, ty + dy);
          if nx < 0 || ny < 0 || nx >= tw as i64 || ny >= th as i64 {
            continue;
          }
          let j = at[(ny * tw as i64 + nx) as usize];
          if j != usize::MAX {
            let (ra, rb) = (find(&mut parent, k), find(&mut parent, j));
            parent[ra] = rb;
          }
        }
      }
    }
    // root -> (bbox, total, starts)
    let mut comps: std::collections::HashMap<usize, ([u32; 4], u64, u64)> = Default::default();
    for (k, &ti) in active.iter().enumerate() {
      let root = find(&mut parent, k);
      let (tx, ty) = (ti as u32 % tw, ti as u32 / tw);
      let e = comps.entry(root).or_insert(([tx, ty, tx, ty], 0, 0));
      e.0 = union(&e.0, &[tx, ty, tx, ty]);
      e.1 += tot[i][ti] as u64;
      e.2 += starts[i][ti] as u64;
    }
    let mut comps: Vec<_> = comps.into_values().collect();
    comps.sort_by_key(|c| (c.0[1], c.0[0]));
    let mut still_open = Vec::new();
    let mut linked = vec![false; open.len()];
    for (bb, total, st) in comps {
      let fresh = st as f64 > total as f64 * p.split_frac as f64;
      let target = if fresh {
        None
      } else {
        open
          .iter()
          .enumerate()
          .filter(|(_, o)| overlap(&o.tiles, &bb, p.bridge) > 0)
          .max_by_key(|(_, o)| overlap(&o.tiles, &bb, p.bridge))
          .map(|(k, _)| k)
      };
      match target {
        Some(k) => {
          let o = &mut open[k];
          o.tiles = union(&o.tiles, &bb);
          o.last = i;
          linked[k] = true;
        }
        None => still_open.push(Open {
          tiles: bb,
          first: i,
          last: i,
        }),
      }
    }
    for (k, o) in open.drain(..).enumerate() {
      if linked[k] {
        still_open.push(o);
      } else {
        done.push(o);
      }
    }
    open = still_open;
  }
  done.extend(open);
  done.sort_by_key(|o| o.first);

  // Each event: its tight box, its best frame, its filters.
  let tiles_px = |tl: &[u32; 4]| {
    [
      tl[0] * tile,
      tl[1] * tile,
      ((tl[2] + 1) * tile).min(w),
      ((tl[3] + 1) * tile).min(h),
    ]
  };
  let mut events: Vec<Event> = done
    .iter()
    .filter_map(|o| {
      finalize(
        frames,
        &masks,
        p,
        min_samples,
        o.first,
        o.last,
        tiles_px(&o.tiles),
      )
    })
    .collect();

  // The words of one line, side by side at the same time: one event.
  loop {
    let mut merged = false;
    'pairs: for i in 0..events.len() {
      for j in i + 1..events.len() {
        if same_line(&events[i], &events[j], p.line_gap_px) {
          let (ei, ej) = (&events[i], &events[j]);
          let [ax, ay, aw, ah] = ei.bbox;
          let [bx, by, bw, bh] = ej.bbox;
          let bb = [
            ax.min(bx),
            ay.min(by),
            (ax + aw).max(bx + bw),
            (ay + ah).max(by + bh),
          ];
          let (first, last) = (
            ei.first_frame.min(ej.first_frame),
            ei.last_frame.max(ej.last_frame),
          );
          if let Some(e) = finalize(frames, &masks, p, min_samples, first, last, bb) {
            events[i] = e;
            events.remove(j);
            merged = true;
            break 'pairs;
          }
        }
      }
    }
    if !merged {
      break;
    }
  }
  events.sort_by_key(|e| (e.first_frame, e.bbox[1], e.bbox[0]));

  // The same thing shown twice (a flicker, a repeated toast): one event.
  let mut kept: Vec<Event> = Vec::new();
  for e in events {
    let dup = kept.iter_mut().find(|k| {
      iou(&k.bbox, &e.bbox) > p.dedup_iou
        && region_diff(
          &frames[k.rep_frame].img,
          &frames[e.rep_frame].img,
          &k.bbox,
          &e.bbox,
        ) < p.dedup_diff
    });
    match dup {
      // There at the start, gone, and back: the event is its return.
      Some(k) if !k.onset && e.onset => {
        let repeats = std::mem::take(&mut k.repeats_ms);
        *k = Event {
          seen_at_start: true,
          repeats_ms: repeats,
          ..e
        };
      }
      Some(k) => k.repeats_ms.push(e.start_ms),
      None => kept.push(e),
    }
  }
  kept.sort_by_key(|e| (e.start_ms, e.bbox[1], e.bbox[0]));
  kept
}

/// An event over frames `first..=last` in the pixel box `[x0, y0, x1, y1)`:
/// its tight box over its plateau pixels and its best frame (the one
/// deviating most from the final frame there); none when it is too small,
/// too brief or too large (global motion).
fn finalize(
  frames: &[Frame],
  m: &Masks,
  p: &Params,
  min_samples: usize,
  first: usize,
  last: usize,
  [x0, y0, x1, y1]: [u32; 4],
) -> Option<Event> {
  let (w, h) = (m.w, m.h);
  let fin = frames.last()?.img.as_raw();
  let t0 = frames[0].t_ms;
  let mut bb = [u32::MAX, u32::MAX, 0, 0];
  let mut best = (first, 0u64, 0u64); // frame, deviation sum, pixels
  for (f, frame) in frames.iter().enumerate().take(last + 1).skip(first) {
    let img = frame.img.as_raw();
    let (mut sum, mut cnt) = (0u64, 0u64);
    for y in y0..y1.min(h) {
      for x in x0..x1.min(w) {
        if m.in_plateau(f, x, y) {
          let px = ((y * w + x) * 3) as usize;
          sum += dist(&img[px..px + 3], &fin[px..px + 3]) as u64;
          cnt += 1;
          bb = [bb[0].min(x), bb[1].min(y), bb[2].max(x), bb[3].max(y)];
        }
      }
    }
    if sum > best.1 {
      best = (f, sum, cnt);
    }
  }
  let samples = last - first + 1;
  if best.2 < p.min_event_px as u64 || bb[0] == u32::MAX || samples < min_samples {
    return None;
  }
  let (bw, bh) = (bb[2] - bb[0] + 1, bb[3] - bb[1] + 1);
  let frac = (bw as f64 * bh as f64) / (w as f64 * h as f64);
  if frac > p.max_area_frac as f64 {
    return None;
  }
  Some(Event {
    id: 0,
    bbox: [bb[0], bb[1], bw, bh],
    start_ms: frames[first].t_ms - t0,
    end_ms: frames[last].t_ms - t0,
    rep_ms: frames[best.0].t_ms - t0,
    rep_frame: best.0,
    first_frame: first,
    last_frame: last,
    samples,
    onset: first > 0
      || p
        .first_changed
        .as_ref()
        .is_some_and(|m| m.touches([bb[0], bb[1], bb[2] + 1, bb[3] + 1], w, h)),
    seen_at_start: false,
    deviation: best.1 as f32 / best.2.max(1) as f32,
    edges: 0.0,
    repeats_ms: Vec::new(),
    salience: 0.0,
    in_strip: false,
    fill: (best.2 as f64 / (bw as f64 * bh as f64)).min(1.0) as f32,
  })
}

/// The fraction of `bbox`'s pixels in `img` whose luma steps by more than
/// `step` to the right or below: high for text and UI chrome, low for a
/// smooth shape.
fn edge_density(img: &RgbImage, [x, y, w, h]: [u32; 4], step: u8) -> f32 {
  let luma =
    |px: &Rgb<u8>| ((px[0] as u32 * 77 + px[1] as u32 * 150 + px[2] as u32 * 29) >> 8) as u8;
  let (x1, y1) = ((x + w).min(img.width()), (y + h).min(img.height()));
  let (mut edges, mut n) = (0u32, 0u32);
  for yy in y..y1 {
    for xx in x..x1 {
      let l = luma(img.get_pixel(xx, yy));
      let right = xx + 1 < x1 && luma(img.get_pixel(xx + 1, yy)).abs_diff(l) > step;
      let below = yy + 1 < y1 && luma(img.get_pixel(xx, yy + 1)).abs_diff(l) > step;
      edges += (right || below) as u32;
      n += 1;
    }
  }
  if n == 0 { 0.0 } else { edges as f32 / n as f32 }
}

/// Salience: contrast, times how long it showed (diminishing), times how
/// fit its size is to read (a speck or a third of the screen less so),
/// times how much of its box it fills, times its sharp edges (text and UI
/// chrome over a smooth shape that paused).
fn salience(e: &Event, area_frac: f64) -> f32 {
  let size = if area_frac < 0.001 {
    area_frac / 0.001
  } else if area_frac > 0.08 {
    0.08 / area_frac
  } else {
    1.0
  };
  let edges = 0.2 + 0.8 * (e.edges as f64 / 0.12).min(1.0);
  ((e.deviation as f64 / 255.0)
    * (1.0 + (e.end_ms - e.start_ms) as f64 / 250.0).ln_1p()
    * size
    * (0.5 + e.fill as f64 * 0.5)
    * edges) as f32
}

/// Whether two events are words of one line: overlapping vertically by
/// half the smaller's height, of similar heights, close horizontally, and
/// seen at the same time.
fn same_line(a: &Event, b: &Event, gap_px: u32) -> bool {
  let [ax, ay, aw, ah] = a.bbox;
  let [bx, by, bw, bh] = b.bbox;
  let (lo, hi) = (ah.min(bh), ah.max(bh));
  let v = (ay + ah).min(by + bh) as i64 - ay.max(by) as i64;
  if v * 2 < lo as i64 || hi as f32 > lo as f32 * 2.5 {
    return false;
  }
  let gap = (ax.max(bx) as i64) - ((ax + aw).min(bx + bw) as i64);
  if gap > gap_px.max(2 * lo) as i64 {
    return false;
  }
  a.first_frame <= b.last_frame && b.first_frame <= a.last_frame
}

/// Overlap area (in tiles) of two inclusive tile boxes, `margin` tiles apart
/// counting as touching.
fn overlap(a: &[u32; 4], b: &[u32; 4], margin: u32) -> u64 {
  let x0 = a[0].max(b[0].saturating_sub(margin));
  let y0 = a[1].max(b[1].saturating_sub(margin));
  let x1 = a[2].min(b[2] + margin);
  let y1 = a[3].min(b[3] + margin);
  if x0 > x1 || y0 > y1 {
    0
  } else {
    (x1 - x0 + 1) as u64 * (y1 - y0 + 1) as u64
  }
}

fn union(a: &[u32; 4], b: &[u32; 4]) -> [u32; 4] {
  [
    a[0].min(b[0]),
    a[1].min(b[1]),
    a[2].max(b[2]),
    a[3].max(b[3]),
  ]
}

/// IoU of two x, y, w, h boxes.
fn iou(a: &[u32; 4], b: &[u32; 4]) -> f32 {
  let x0 = a[0].max(b[0]);
  let y0 = a[1].max(b[1]);
  let x1 = (a[0] + a[2]).min(b[0] + b[2]);
  let y1 = (a[1] + a[3]).min(b[1] + b[3]);
  if x0 >= x1 || y0 >= y1 {
    return 0.0;
  }
  let i = (x1 - x0) as f32 * (y1 - y0) as f32;
  i / ((a[2] * a[3]) as f32 + (b[2] * b[3]) as f32 - i)
}

/// Mean channel distance of two frames over the intersection of two boxes.
fn region_diff(a: &RgbImage, b: &RgbImage, ba: &[u32; 4], bb: &[u32; 4]) -> f32 {
  let x0 = ba[0].max(bb[0]);
  let y0 = ba[1].max(bb[1]);
  let x1 = (ba[0] + ba[2]).min(bb[0] + bb[2]);
  let y1 = (ba[1] + ba[3]).min(bb[1] + bb[3]);
  let (mut s, mut c) = (0u64, 0u64);
  for y in y0..y1 {
    for x in x0..x1 {
      s += dist(&a.get_pixel(x, y).0, &b.get_pixel(x, y).0) as u64;
      c += 1;
    }
  }
  if c == 0 {
    f32::MAX
  } else {
    s as f32 / c as f32
  }
}

/// The narrowest frame a strip goes under: a narrower one's crops and
/// labels would be unreadable slivers, so its events are only told.
pub const MIN_STRIP_WIDTH: u32 = 240;

/// Whether a frame `width` wide gets a strip (see [`MIN_STRIP_WIDTH`]).
pub fn strip_fits(width: u32) -> bool {
  width >= MIN_STRIP_WIDTH
}

const PALETTE: [[u8; 3]; 6] = [
  [255, 220, 0],
  [0, 230, 255],
  [255, 60, 200],
  [120, 255, 60],
  [255, 140, 0],
  [160, 120, 255],
];

/// The final frame with a numbered box around each event the strip shows
/// (see [`Event::in_strip`]), and below it a strip of crops of them at their
/// best frame, labelled `[n] +0.4s` (`<0.0s`: there from the first frame,
/// with [`Params::strip_open`]), then `+N more` when some had no room. With
/// nothing to show, the final frame alone. The final frame keeps its place
/// and size at the top: its pixels are the screen's.
pub fn strip(frames: &[Frame], a: &Analysis) -> RgbImage {
  let Some(last) = frames.last() else {
    return RgbImage::new(1, 1);
  };
  let (w, h) = last.img.dimensions();
  if !strip_fits(w) {
    return last.img.clone();
  }
  const PAD: u32 = 6;
  const GAP: u32 = 8;
  const SCALE: u32 = 2;
  let label_h = 7 * SCALE + 6;
  // Crops, scaled to fit.
  let mut crops: Vec<(String, RgbImage, [u8; 3])> = a
    .shown()
    .map(|e| {
      let [bx, by, bw, bh] = e.bbox;
      let x0 = bx.saturating_sub(PAD);
      let y0 = by.saturating_sub(PAD);
      let x1 = (bx + bw + PAD).min(w);
      let y1 = (by + bh + PAD).min(h);
      let mut c = imageops::crop_imm(&frames[e.rep_frame].img, x0, y0, x1 - x0, y1 - y0).to_image();
      // At most the strip's width, and a third of the frame's height.
      let maxw = w.saturating_sub(2 * GAP).max(16);
      let maxh = (h / 3).max(16);
      let k = (maxw as f64 / c.width() as f64).min(maxh as f64 / c.height() as f64);
      if k < 1.0 {
        let nw = (c.width() as f64 * k).round().max(1.0) as u32;
        let nh = (c.height() as f64 * k).round().max(1.0) as u32;
        c = imageops::resize(&c, nw, nh, imageops::FilterType::Triangle);
      }
      let label = format!(
        "[{}] {}{:.1}s",
        e.id,
        if e.onset { "+" } else { "<" },
        e.start_ms as f64 / 1000.0
      );
      (label, c, PALETTE[(e.id - 1) % PALETTE.len()])
    })
    .collect();
  if crops.is_empty() {
    return last.img.clone();
  }
  // What did not fit: a label alone.
  if a.strip_overflow > 0 {
    crops.push((
      format!("+{} more", a.strip_overflow),
      RgbImage::new(0, 0),
      [160, 160, 170],
    ));
  }
  // Shelf packing.
  let mut placed = Vec::new();
  let (mut x, mut y, mut row_h) = (GAP, GAP, 0u32);
  for (k, (label, c, _)) in crops.iter().enumerate() {
    let cw = c.width().max(text_width(label, SCALE));
    if x + cw + GAP > w && x > GAP {
      x = GAP;
      y += row_h + GAP;
      row_h = 0;
    }
    placed.push((k, x, y));
    x += cw + GAP;
    row_h = row_h.max(label_h + c.height());
  }
  let strip_h = y + row_h + GAP;
  let mut out = RgbImage::from_pixel(w, h + strip_h, Rgb([24, 24, 28]));
  imageops::replace(&mut out, &last.img, 0, 0);
  for e in a.shown() {
    let col = PALETTE[(e.id - 1) % PALETTE.len()];
    let [bx, by, bw, bh] = e.bbox;
    let (x0, y0) = (bx.saturating_sub(3), by.saturating_sub(3));
    let (x1, y1) = ((bx + bw + 2).min(w - 1), (by + bh + 2).min(h - 1));
    rect(&mut out, x0, y0, x1, y1, 2, col);
    let tag = e.id.to_string();
    let tw = text_width(&tag, SCALE) + 4;
    let ty = y0.saturating_sub(7 * SCALE + 4);
    fill(&mut out, x0, ty, x0 + tw, ty + 7 * SCALE + 4, col);
    draw_text(&mut out, x0 + 2, ty + 2, &tag, SCALE, [0, 0, 0]);
  }
  fill(&mut out, 0, h, w - 1, h + 1, [90, 90, 96]);
  for (k, px, py) in placed {
    let (label, c, col) = &crops[k];
    let oy = h + py;
    draw_text(&mut out, px, oy + 2, label, SCALE, *col);
    let cy = oy + label_h;
    if c.width() == 0 {
      continue;
    }
    imageops::replace(&mut out, c, px as i64, cy as i64);
    rect(
      &mut out,
      px.saturating_sub(1),
      cy.saturating_sub(1),
      px + c.width(),
      cy + c.height(),
      1,
      *col,
    );
  }
  out
}

fn fill(img: &mut RgbImage, x0: u32, y0: u32, x1: u32, y1: u32, c: [u8; 3]) {
  for y in y0..=y1.min(img.height() - 1) {
    for x in x0..=x1.min(img.width() - 1) {
      img.put_pixel(x, y, Rgb(c));
    }
  }
}

fn rect(img: &mut RgbImage, x0: u32, y0: u32, x1: u32, y1: u32, t: u32, c: [u8; 3]) {
  fill(img, x0, y0, x1, y0 + t - 1, c);
  fill(img, x0, y1.saturating_sub(t - 1), x1, y1, c);
  fill(img, x0, y0, x0 + t - 1, y1, c);
  fill(img, x1.saturating_sub(t - 1), y0, x1, y1, c);
}

/// 5x7 glyphs, one byte per row (the low five bits, the leftmost highest).
fn glyph(ch: char) -> [u8; 7] {
  match ch {
    '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
    '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
    '2' => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1F],
    '3' => [0x1F, 0x02, 0x04, 0x02, 0x01, 0x11, 0x0E],
    '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
    '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
    '6' => [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
    '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
    '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
    '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
    '[' => [0x0E, 0x08, 0x08, 0x08, 0x08, 0x08, 0x0E],
    ']' => [0x0E, 0x02, 0x02, 0x02, 0x02, 0x02, 0x0E],
    '+' => [0x00, 0x04, 0x04, 0x1F, 0x04, 0x04, 0x00],
    '-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
    '<' => [0x02, 0x04, 0x08, 0x10, 0x08, 0x04, 0x02],
    '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x0C],
    's' => [0x00, 0x00, 0x0E, 0x10, 0x0E, 0x01, 0x1E],
    'm' => [0x00, 0x00, 0x1A, 0x15, 0x15, 0x11, 0x11],
    'o' => [0x00, 0x00, 0x0E, 0x11, 0x11, 0x11, 0x0E],
    'r' => [0x00, 0x00, 0x16, 0x19, 0x10, 0x10, 0x10],
    'e' => [0x00, 0x00, 0x0E, 0x11, 0x1F, 0x10, 0x0E],
    _ => [0; 7],
  }
}

fn text_width(s: &str, scale: u32) -> u32 {
  s.chars().count() as u32 * 6 * scale
}

fn draw_text(img: &mut RgbImage, x: u32, y: u32, s: &str, scale: u32, c: [u8; 3]) {
  for (k, ch) in s.chars().enumerate() {
    let g = glyph(ch);
    let gx = x + k as u32 * 6 * scale;
    for (row, bits) in g.iter().enumerate() {
      for col in 0..5u32 {
        if bits >> (4 - col) & 1 == 1 {
          let px = gx + col * scale;
          let py = y + row as u32 * scale;
          if px + scale <= img.width() && py + scale <= img.height() {
            fill(img, px, py, px + scale - 1, py + scale - 1, c);
          }
        }
      }
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  const W: u32 = 320;
  const H: u32 = 200;

  fn noise(x: u32, y: u32, seed: u32) -> u8 {
    let mut v =
      x.wrapping_mul(374_761_393) ^ y.wrapping_mul(668_265_263) ^ seed.wrapping_mul(2_246_822_519);
    v = (v ^ (v >> 13)).wrapping_mul(1_274_126_177);
    (v >> 24) as u8
  }

  /// A popup: a dark panel with bright "text" bars, whose pattern `variant`
  /// picks.
  fn popup(img: &mut RgbImage, rx: u32, ry: u32, variant: u32) {
    panel(img, rx, ry, 90, 30, variant)
  }

  fn panel(img: &mut RgbImage, rx: u32, ry: u32, pw: u32, ph: u32, variant: u32) {
    for y in ry..ry + ph {
      for x in rx..rx + pw {
        let text = (y - ry) % 10 >= 3
          && (y - ry) % 10 <= 6
          && !((x - rx + variant * 7) / 6).is_multiple_of(3);
        let c = if text { [250, 240, 120] } else { [20, 20, 60] };
        img.put_pixel(x, y, Rgb(c));
      }
    }
  }

  fn burst(n: usize, f: impl Fn(usize) -> RgbImage) -> Vec<Frame> {
    burst_every(100, n, f)
  }

  fn burst_every(ms: u64, n: usize, f: impl Fn(usize) -> RgbImage) -> Vec<Frame> {
    (0..n)
      .map(|i| Frame {
        t_ms: i as u64 * ms,
        img: f(i),
      })
      .collect()
  }

  fn static_bg() -> RgbImage {
    bg(W, H)
  }

  fn bg(w: u32, h: u32) -> RgbImage {
    RgbImage::from_fn(w, h, |x, y| {
      Rgb([(x / 2 % 256) as u8, (y % 256) as u8, 128])
    })
  }

  #[test]
  fn a_brief_popup_on_a_static_screen_is_one_event_in_the_strip() {
    let frames = burst(20, |i| {
      let mut img = static_bg();
      if (5..9).contains(&i) {
        popup(&mut img, 100, 60, 0);
      }
      img
    });
    let a = analyze(&frames, &Params::default());
    assert_eq!(a.events.len(), 1, "{}", a.summary_text());
    let e = &a.events[0];
    assert_eq!(e.bbox, [100, 60, 90, 30]);
    assert_eq!((e.start_ms, e.end_ms, e.samples), (500, 800, 4));
    assert!(e.onset && e.in_strip);
    let s = strip(&frames, &a);
    assert_eq!(s.width(), W);
    assert!(s.height() > H + 30);
    // Above the strip: the final frame, but for the callout box.
    assert_eq!(s.get_pixel(5, 5), frames[19].img.get_pixel(5, 5));
    // In the strip, the popup at full contrast (its crop starts 6 px left
    // and above the box, below the label).
    let crop_top = H + 8 + 20;
    let mut want = static_bg();
    popup(&mut want, 100, 60, 0);
    assert_eq!(
      s.get_pixel(8 + 6 + 10, crop_top + 6 + 4),
      want.get_pixel(110, 64)
    );
  }

  #[test]
  fn nothing_transient_is_the_final_frame_alone() {
    let p = Params::default();
    // No frames, one frame, identical frames: no events, the final frame.
    let a = analyze(&[], &p);
    assert!(a.events.is_empty());
    assert_eq!(strip(&[], &a).dimensions(), (1, 1));
    let one = burst(1, |_| static_bg());
    let a = analyze(&one, &p);
    assert!(a.events.is_empty());
    assert_eq!(strip(&one, &a), one[0].img);
    let same = burst(12, |_| static_bg());
    let a = analyze(&same, &p);
    assert!(a.events.is_empty() && a.strip_overflow == 0);
    assert_eq!(strip(&same, &a), same[11].img);
    // A change that stays (a page that loaded) is not transient either.
    let loaded = burst(12, |i| {
      let mut img = static_bg();
      if i >= 4 {
        popup(&mut img, 100, 60, 0);
      }
      img
    });
    let a = analyze(&loaded, &p);
    assert_eq!(a.shown().count(), 0, "{}", a.summary_text());
    assert_eq!(strip(&loaded, &a), loaded[11].img);
  }

  #[test]
  fn two_popups_in_the_same_place_are_two_events() {
    let frames = burst(24, |i| {
      let mut img = static_bg();
      if (4..8).contains(&i) {
        popup(&mut img, 100, 60, 0);
      }
      // The second replaces the first's text with no gap…
      if (8..11).contains(&i) {
        popup(&mut img, 100, 60, 1);
      }
      // … and a third, after a gap, says the first's again.
      if (15..18).contains(&i) {
        popup(&mut img, 100, 60, 0);
      }
      img
    });
    let a = analyze(&frames, &Params::default());
    assert_eq!(a.events.len(), 2, "{}", a.summary_text());
    assert_eq!(a.events[0].start_ms, 400);
    assert_eq!(a.events[0].repeats_ms, vec![1500]);
    assert_eq!(a.events[1].start_ms, 800);
    assert_ne!(
      frames[a.events[0].rep_frame].img.get_pixel(103, 64),
      frames[a.events[1].rep_frame].img.get_pixel(103, 64)
    );
  }

  #[test]
  fn a_popup_there_at_the_start_that_comes_back_is_labelled_by_its_return() {
    let frames = burst(20, |i| {
      let mut img = static_bg();
      if i < 4 || (10..14).contains(&i) {
        popup(&mut img, 100, 60, 0);
      }
      img
    });
    let a = analyze(&frames, &Params::default());
    assert_eq!(a.events.len(), 1, "{}", a.summary_text());
    let e = &a.events[0];
    assert!(e.onset && e.seen_at_start && e.in_strip);
    assert_eq!((e.start_ms, e.first_frame), (1000, 10));
    assert!(e.repeats_ms.is_empty());
    assert_eq!(
      frames[e.rep_frame].img.get_pixel(110, 64),
      frames[11].img.get_pixel(110, 64)
    );
  }

  #[test]
  fn a_still_popup_over_a_moving_scene_is_found_and_the_motion_is_not() {
    let frames = burst(20, |i| {
      // A textured scene panning 5 px a frame (a 3D camera turning).
      let mut img = RgbImage::from_fn(W, H, |x, y| {
        let v = noise(x + i as u32 * 5, y, 1);
        Rgb([v, v / 2 + 60, 255 - v])
      });
      if (6..10).contains(&i) {
        popup(&mut img, 40, 120, 2);
      }
      img
    });
    let a = analyze(&frames, &Params::default());
    assert_eq!(a.events.len(), 1, "{}", a.summary_text());
    let [x, y, w, h] = a.events[0].bbox;
    assert!(
      x >= 38 && y >= 118 && x + w <= 140 && y + h <= 158,
      "{:?}",
      a.events[0].bbox
    );
    assert!(w >= 80 && h >= 26);
    assert_eq!(a.events[0].start_ms, 600);
  }

  #[test]
  fn a_camera_that_pauses_is_not_a_popup() {
    // Pans, holds still for 4 frames, pans on: every pixel plateaus.
    let frames = burst(16, |i| {
      let off = match i {
        0..5 => i as u32 * 5,
        5..9 => 25,
        _ => 25 + (i as u32 - 8) * 5,
      };
      RgbImage::from_fn(W, H, |x, y| {
        let v = noise(x + off, y, 3);
        Rgb([v, v, v])
      })
    });
    let a = analyze(&frames, &Params::default());
    assert!(a.events.is_empty(), "{}", a.summary_text());
  }

  #[test]
  fn a_plateau_must_last_min_plateau_ms_and_more_samples_at_a_high_rate() {
    // 80 ms a frame (12.5 fps): 3 frames (~240 ms) is too brief, 5 (~400
    // ms) is not.
    let popup_for = |every: u64, k: usize| {
      burst_every(every, 16, move |i| {
        let mut img = static_bg();
        if (4..4 + k).contains(&i) {
          popup(&mut img, 100, 60, 0);
        }
        img
      })
    };
    let p = Params::default();
    assert!(analyze(&popup_for(80, 3), &p).events.is_empty());
    assert_eq!(analyze(&popup_for(80, 5), &p).events.len(), 1);
    // Shorter gates let the brief one through.
    let quick = Params {
      min_plateau_ms: 200,
      ..Params::default()
    };
    assert_eq!(analyze(&popup_for(80, 3), &quick).events.len(), 1);
    // At 4 fps two samples (~500 ms) are enough, one is not a plateau.
    assert_eq!(analyze(&popup_for(250, 2), &p).events.len(), 1);
    assert!(analyze(&popup_for(250, 1), &p).events.is_empty());
  }

  #[test]
  fn what_was_there_from_the_first_frame_stays_out_of_the_strip() {
    // A popup there at the start, gone at 0.5 s: maybe the old state.
    let frames = burst(12, |i| {
      let mut img = static_bg();
      if i < 5 {
        popup(&mut img, 100, 60, 0);
      }
      img
    });
    let a = analyze(&frames, &Params::default());
    assert_eq!(a.events.len(), 1, "{}", a.summary_text());
    assert!(!a.events[0].onset && !a.events[0].in_strip);
    assert_eq!(strip(&frames, &a), frames[11].img, "no box, no strip");
    // For debugging, the strip can show it.
    let open = Params {
      strip_open: true,
      ..Params::default()
    };
    let a = analyze(&frames, &open);
    assert!(a.events[0].in_strip);
    assert!(strip(&frames, &a).height() > H);
  }

  #[test]
  fn the_words_of_one_line_are_one_event() {
    // Three words on a line, 26 and 20 px apart (more than the tiles
    // bridge), and a line below them, further down.
    let frames = burst(14, |i| {
      let mut img = static_bg();
      if (4..9).contains(&i) {
        panel(&mut img, 20, 40, 50, 14, 0);
        panel(&mut img, 96, 40, 40, 14, 1);
        panel(&mut img, 156, 42, 60, 12, 2);
        panel(&mut img, 20, 120, 80, 14, 0);
      }
      img
    });
    let a = analyze(&frames, &Params::default());
    assert_eq!(a.events.len(), 2, "{}", a.summary_text());
    assert_eq!(a.events[0].bbox, [20, 40, 196, 14]);
    assert_eq!(a.events[1].bbox, [20, 120, 80, 14]);
    // Words further apart than twice their height are apart.
    let far = burst(14, |i| {
      let mut img = static_bg();
      if (4..9).contains(&i) {
        panel(&mut img, 20, 40, 50, 14, 0);
        panel(&mut img, 120, 40, 40, 14, 1);
      }
      img
    });
    assert_eq!(analyze(&far, &Params::default()).events.len(), 2);
  }

  #[test]
  fn the_strip_shows_the_most_salient_few() {
    // Nine popups at nine places and times; one long-lived.
    let frames = burst(30, |i| {
      let mut img = static_bg();
      for k in 0..9u32 {
        let (x, y) = (8 + (k % 3) * 104, 8 + (k / 3) * 64);
        let from = 2 + k as usize * 2;
        let len = if k == 8 { 8 } else { 4 };
        if (from..from + len).contains(&i) {
          panel(&mut img, x, y, 60, 20, k);
        }
      }
      img
    });
    let a = analyze(&frames, &Params::default());
    assert_eq!(a.events.len(), 9, "{}", a.summary_text());
    let shown: Vec<usize> = a.shown().map(|e| e.id).collect();
    assert_eq!(shown.len(), 6);
    assert_eq!(a.strip_overflow, 3, "{}", a.summary_text());
    assert!(shown.contains(&9), "the longest-lived ranks: {shown:?}");
    let few = Params {
      max_strip_events: 2,
      ..Params::default()
    };
    let a2 = analyze(&frames, &few);
    assert_eq!(a2.strip_overflow, 7);
    assert!(strip(&frames, &a2).height() < strip(&frames, &a).height());
  }

  #[test]
  fn text_outranks_a_smooth_shape_and_specks_drop_out() {
    // A smooth blob (a creature that paused) and a line of text, alike in
    // size, contrast and time, and a speck of a cooldown sweep.
    let frames = burst(16, |i| {
      let mut img = static_bg();
      if (4..9).contains(&i) {
        for y in 40..100 {
          for x in 20..120 {
            let d = ((x as i32 - 70).pow(2) + (y as i32 - 70).pow(2)) as f32;
            let v = (220.0 - d.sqrt() * 2.0).max(60.0) as u8;
            img.put_pixel(x, y, Rgb([v, 30, 30]));
          }
        }
        panel(&mut img, 180, 120, 100, 40, 1);
        panel(&mut img, 40, 170, 6, 6, 0);
      }
      img
    });
    let p = Params {
      max_strip_events: 1,
      ..Params::default()
    };
    let a = analyze(&frames, &p);
    assert_eq!(a.events.len(), 2, "the speck dropped: {}", a.summary_text());
    let text = a.events.iter().find(|e| e.bbox[0] >= 180).unwrap();
    let blob = a.events.iter().find(|e| e.bbox[0] < 180).unwrap();
    assert!(text.edges > 3.0 * blob.edges, "{}", a.summary_text());
    assert!(text.salience > blob.salience);
    assert!(text.in_strip && !blob.in_strip);
    assert_eq!(a.strip_overflow, 1);
    // Without the floor, the speck is an event too.
    let all = Params {
      min_area_frac: 0.0,
      min_side_px: 0,
      min_event_px: 4,
      ..Params::default()
    };
    assert_eq!(analyze(&frames, &all).events.len(), 3);
  }

  #[test]
  fn large_frames_are_analysed_at_half_resolution_with_the_same_events() {
    let (w, h) = (1000, 300);
    let frames = burst_every(80, 16, |i| {
      let mut img = bg(w, h);
      if (4..9).contains(&i) {
        panel(&mut img, 101, 61, 180, 40, 0);
      }
      if (8..13).contains(&i) {
        panel(&mut img, 600, 200, 120, 30, 1);
      }
      img
    });
    let full = analyze(
      &frames,
      &Params {
        half_res_min_width: 0,
        ..Params::default()
      },
    );
    let half = analyze(&frames, &Params::default());
    assert_eq!((full.scale, half.scale), (1, 2));
    assert_eq!(full.events.len(), 2, "{}", full.summary_text());
    assert_eq!(half.events.len(), 2, "{}", half.summary_text());
    for (f, h) in full.events.iter().zip(&half.events) {
      assert_eq!((f.start_ms, f.end_ms), (h.start_ms, h.end_ms));
      for k in 0..4 {
        assert!(
          f.bbox[k].abs_diff(h.bbox[k]) <= 2,
          "{:?} vs {:?}",
          f.bbox,
          h.bbox
        );
      }
    }
    // The crops come from the full frames: the strip's width is theirs.
    assert_eq!(strip(&frames, &half).width(), w);
  }

  #[test]
  fn a_narrow_target_gets_no_strip_and_mixed_sizes_no_events() {
    let narrow = |w: u32| {
      burst(14, move |i| {
        let mut img = bg(w, 120);
        if (4..9).contains(&i) {
          panel(&mut img, 10, 20, 60, 30, 0);
        }
        img
      })
    };
    // Too narrow for readable crops: the events, but the final frame alone.
    let frames = narrow(200);
    let a = analyze(&frames, &Params::default());
    assert_eq!(a.shown().count(), 1, "{}", a.summary_text());
    assert_eq!(strip(&frames, &a), frames[13].img);
    let frames = narrow(MIN_STRIP_WIDTH);
    let a = analyze(&frames, &Params::default());
    assert!(strip(&frames, &a).height() > 120);
    // Frames of two sizes: no events (the caller keeps one size).
    let mut mixed = narrow(MIN_STRIP_WIDTH);
    mixed[0].img = bg(100, 50);
    let a = analyze(&mixed, &Params::default());
    assert!(a.events.is_empty());
  }

  #[test]
  fn a_first_frame_that_is_itself_new_counts_as_appeared_where_it_changed() {
    // The frame that showed a change, first: two toasts there, both gone
    // at 0.5 s; the change's coarse mask (16x10 over 320x200) covers only
    // the first.
    let frames = burst(12, |i| {
      let mut img = static_bg();
      if i < 5 {
        popup(&mut img, 100, 60, 0);
        popup(&mut img, 200, 150, 1);
      }
      img
    });
    let mut bits = vec![false; 16 * 10];
    for y in 3..5 {
      for x in 5..9 {
        bits[y * 16 + x] = true;
      }
    }
    let p = Params {
      first_changed: Some(ChangeMask { w: 16, h: 10, bits }),
      ..Params::default()
    };
    let a = analyze(&frames, &p);
    assert_eq!(a.events.len(), 2, "{}", a.summary_text());
    let shown: Vec<[u32; 4]> = a.shown().map(|e| e.bbox).collect();
    assert_eq!(shown, [[100, 60, 90, 30]], "{}", a.summary_text());
    // No mask (nothing known of before): neither is claimed as appeared.
    assert_eq!(analyze(&frames, &Params::default()).shown().count(), 0);
  }

  #[test]
  fn the_encoders_tolerance_holds_only_from_the_lead_to_the_burst() {
    // Two lead frames (a baseline and a trigger, both encoded), then the
    // burst; a popup in all of them until 0.6 s, its colour 20 off in the
    // trigger and back after it (within the lead tolerance, past the usual
    // one).
    let frames = burst(14, |i| {
      let mut img = static_bg();
      if i < 6 {
        popup(&mut img, 100, 60, 0);
        if i == 1 {
          for y in 60..90 {
            for x in 100..190 {
              let p = img.get_pixel_mut(x, y);
              p.0 = p.0.map(|c| c.saturating_add(20));
            }
          }
        }
      }
      img
    });
    let p = Params {
      lead_frames: 2,
      strip_open: true,
      ..Params::default()
    };
    // Baseline -> trigger is judged strictly: the popup's plateau starts at
    // the trigger, which the lenient step to the burst joins to the rest.
    let a = analyze(&frames, &p);
    assert_eq!(a.events.len(), 1, "{}", a.summary_text());
    assert_eq!(a.events[0].first_frame, 1, "{}", a.summary_text());
    assert!(a.events[0].onset);
    // The lenient step is that one only: with one lead frame it is the
    // baseline -> trigger step, which then joins, and trigger -> burst is
    // strict and breaks the plateau (from the burst on, what is left).
    let one = Params {
      lead_frames: 1,
      ..p.clone()
    };
    let a = analyze(&frames, &one);
    assert_eq!(a.events.len(), 1, "{}", a.summary_text());
    assert_eq!(a.events[0].first_frame, 2, "{}", a.summary_text());
  }
}
