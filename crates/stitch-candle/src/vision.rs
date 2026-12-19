//! The vision tower: llama.cpp's `gemma4v` (tools/mtmd/models/gemma4v.cpp)
//! with mtmd's preprocessing (`dyn_size`: aligned to 48 px, 70 to
//! `IMAGE_MAX_TOKENS` tokens, Pillow's bicubic).

use candle_core::quantized::QMatMul;
use candle_core::{Device, Tensor};

use crate::gguf::{Loader, Reader, Weights};
use crate::nn::{attention, mm, rms, rope_tables};
use crate::{Error, Result};

/// As stitch-llama: images scaled to this long side first.
pub const IMAGE_SIDE: u32 = 768;
/// As stitch-llama (`image_max_tokens`).
pub const IMAGE_MAX_TOKENS: usize = 256;
const IMAGE_MIN_TOKENS: usize = 70;

struct Layer {
  ln1: Tensor,
  ln2: Tensor,
  q: QMatMul,
  k: QMatMul,
  v: QMatMul,
  o: QMatMul,
  q_norm: Tensor,
  k_norm: Tensor,
  attn_post_norm: Tensor,
  ffn_post_norm: Tensor,
  gate: QMatMul,
  up: QMatMul,
  down: QMatMul,
}

pub struct VisionModel {
  patch: Tensor,
  pos_x: Tensor,
  pos_y: Tensor,
  layers: Vec<Layer>,
  proj: QMatMul,
  n_embd: usize,
  n_head: usize,
  patch_size: usize,
  merge: usize,
  eps: f32,
  rope_theta: f32,
  device: Device,
}

impl VisionModel {
  pub fn load(
    content: &candle_core::quantized::gguf_file::Content,
    reader: &mut Reader,
    device: &Device,
    weights: Weights,
  ) -> Result<VisionModel> {
    let mut l = Loader {
      content,
      reader,
      device,
      weights,
    };
    let kind = content
      .metadata
      .get("clip.vision.projector_type")
      .and_then(|v| v.to_string().ok())
      .cloned()
      .unwrap_or_default();
    if kind != "gemma4v" {
      return Err(Error::Load(format!("projector {kind}, not gemma4v")));
    }
    let n_layer = l.u32("clip.vision.block_count")? as usize;
    let n_embd = l.u32("clip.vision.embedding_length")? as usize;
    let n_head = l.u32("clip.vision.attention.head_count")? as usize;
    let patch_size = l.u32("clip.vision.patch_size")? as usize;
    let eps = l.f32_key("clip.vision.attention.layer_norm_epsilon")?;
    // [768, 3, 16, 16] -> [768, 768] for patches flattened (c, y, x).
    let patch = l.f32("v.patch_embd.weight")?.reshape((n_embd, ()))?;
    // [2, 10240, 768]: the x table, then the y table.
    let pos = l.f32("v.position_embd.weight")?;
    let pos_x = pos.get(0)?;
    let pos_y = pos.get(1)?;
    let mut layers = Vec::with_capacity(n_layer);
    for i in 0..n_layer {
      let t = |n: &str| format!("v.blk.{i}.{n}.weight");
      for n in [
        "attn_q", "attn_k", "attn_v", "attn_out", "ffn_gate", "ffn_up", "ffn_down",
      ] {
        if l.has(&format!("v.blk.{i}.{n}.input_max")) {
          return Err(Error::Load("clamped vision linears are not ported".into()));
        }
      }
      layers.push(Layer {
        ln1: l.f32(&t("ln1"))?,
        ln2: l.f32(&t("ln2"))?,
        q: l.linear(&t("attn_q"))?,
        k: l.linear(&t("attn_k"))?,
        v: l.linear(&t("attn_v"))?,
        o: l.linear(&t("attn_out"))?,
        q_norm: l.f32(&t("attn_q_norm"))?,
        k_norm: l.f32(&t("attn_k_norm"))?,
        attn_post_norm: l.f32(&t("attn_post_norm"))?,
        ffn_post_norm: l.f32(&t("ffn_post_norm"))?,
        gate: l.linear(&t("ffn_gate"))?,
        up: l.linear(&t("ffn_up"))?,
        down: l.linear(&t("ffn_down"))?,
      });
    }
    if l.has("v.std_bias") || l.has("v.std_scale") {
      return Err(Error::Load("std_bias/std_scale are not ported".into()));
    }
    let proj = l.linear("mm.input_projection.weight")?;
    Ok(VisionModel {
      patch,
      pos_x,
      pos_y,
      layers,
      proj,
      n_embd,
      n_head,
      patch_size,
      merge: 3,
      eps,
      rope_theta: 100.0,
      device: device.clone(),
    })
  }

  /// The image's rows in the text model's input space, `[tokens, 512]`.
  pub fn encode(&self, img: &image::RgbImage) -> Result<Tensor> {
    let align = self.patch_size * self.merge;
    let area = align * align;
    let (w, h) = target_size(
      img.width() as usize,
      img.height() as usize,
      align,
      IMAGE_MIN_TOKENS * area,
      IMAGE_MAX_TOKENS * area,
    );
    let rgb = resize_bicubic(
      img.as_raw(),
      img.width() as usize,
      img.height() as usize,
      w,
      h,
    );
    // Planar, [0, 1] then 2x - 1.
    let mut planar = vec![0f32; 3 * w * h];
    for (i, px) in rgb.chunks_exact(3).enumerate() {
      for c in 0..3 {
        planar[c * w * h + i] = px[c] as f32 / 255.0 * 2.0 - 1.0;
      }
    }
    let ps = self.patch_size;
    let (pw, ph) = (w / ps, h / ps);
    let n = pw * ph;
    let x = Tensor::from_vec(planar, (3, ph, ps, pw, ps), &self.device)?
      .permute((1, 3, 0, 2, 4))?
      .contiguous()?
      .reshape((n, 3 * ps * ps))?;
    let mut x = x.matmul(&self.patch.t()?)?; // [n, 768]
    let px: Vec<u32> = (0..n).map(|i| (i % pw) as u32).collect();
    let py: Vec<u32> = (0..n).map(|i| (i / pw) as u32).collect();
    let pxt = Tensor::new(px.as_slice(), &self.device)?;
    let pyt = Tensor::new(py.as_slice(), &self.device)?;
    x = ((x + self.pos_x.index_select(&pxt, 0)?)? + self.pos_y.index_select(&pyt, 0)?)?;

    let d = self.n_embd / self.n_head;
    let (cos_x, sin_x) = rope_tables(&px, d / 2, self.rope_theta, &self.device)?;
    let (cos_y, sin_y) = rope_tables(&py, d / 2, self.rope_theta, &self.device)?;
    let rope2d = |t: &Tensor| -> Result<Tensor> {
      // t: [h, n, d]; first half by x, second by y (NEOX within each).
      let a = t.narrow(2, 0, d / 2)?.contiguous()?.unsqueeze(0)?;
      let b = t.narrow(2, d / 2, d / 2)?.contiguous()?.unsqueeze(0)?;
      let a = candle_nn::rotary_emb::rope(&a, &cos_x, &sin_x)?;
      let b = candle_nn::rotary_emb::rope(&b, &cos_y, &sin_y)?;
      Ok(Tensor::cat(&[a, b], 3)?.squeeze(0)?)
    };

    for layer in &self.layers {
      let cur = rms(&x, Some(&layer.ln1), self.eps)?;
      let q = mm(&layer.q, &cur)?.reshape((n, self.n_head, d))?;
      let k = mm(&layer.k, &cur)?.reshape((n, self.n_head, d))?;
      let v = mm(&layer.v, &cur)?.reshape((n, self.n_head, d))?;
      let q = rms(&q, Some(&layer.q_norm), self.eps)?.transpose(0, 1)?;
      let k = rms(&k, Some(&layer.k_norm), self.eps)?.transpose(0, 1)?;
      let v = rms(&v, None, self.eps)?.transpose(0, 1)?.contiguous()?;
      let q = rope2d(&q)?;
      let k = rope2d(&k)?;
      let a = attention(&q, &k, &v, 1.0, None, 1024)?;
      let cur = mm(&layer.o, &a)?;
      let cur = rms(&cur, Some(&layer.attn_post_norm), self.eps)?;
      x = (cur + &x)?;
      let cur = rms(&x, Some(&layer.ln2), self.eps)?;
      let g = mm(&layer.gate, &cur)?.gelu()?;
      let u = mm(&layer.up, &cur)?;
      let cur = mm(&layer.down, &(g * u)?)?;
      let cur = rms(&cur, Some(&layer.ffn_post_norm), self.eps)?;
      x = (x + cur)?;
    }

    // 3x3 average pooling over the patch grid, scaled by sqrt(n_embd).
    let m = self.merge;
    let pooled = x
      .reshape((ph / m, m, pw / m, m, self.n_embd))?
      .mean(3)?
      .mean(1)?
      .reshape(((ph / m) * (pw / m), self.n_embd))?;
    let pooled = (pooled * (self.n_embd as f64).sqrt())?;
    let pooled = rms(&pooled, None, self.eps)?;
    mm(&self.proj, &pooled)
  }
}

/// An image's pixels as the projector gets them in stitch-llama: decoded
/// (PNG, JPEG, GIF's first frame, BMP), RGB, scaled down to `IMAGE_SIDE` on
/// its long side (CatmullRom) when larger.
pub fn fit_image(bytes: &[u8]) -> Option<image::RgbImage> {
  let img = image::load_from_memory(bytes).ok()?;
  let (w, h) = (img.width(), img.height());
  if w == 0 || h == 0 {
    return None;
  }
  let img = if w.max(h) > IMAGE_SIDE {
    img.resize(
      IMAGE_SIDE,
      IMAGE_SIDE,
      image::imageops::FilterType::CatmullRom,
    )
  } else {
    img
  };
  Some(img.into_rgb8())
}

/// mtmd's `calc_size_preserved_ratio` (round to `align`, then bounded in
/// pixels).
pub fn target_size(
  width: usize,
  height: usize,
  align: usize,
  min_px: usize,
  max_px: usize,
) -> (usize, usize) {
  let f = align as f32;
  let round = |x: f32| ((x / f).round() as usize) * align;
  let ceil = |x: f32| ((x / f).ceil() as usize) * align;
  let floor = |x: f32| ((x / f).floor() as usize) * align;
  let (wf, hf) = (width as f32, height as f32);
  let mut w = align.max(round(wf));
  let mut h = align.max(round(hf));
  if w * h > max_px {
    let beta = (hf * wf / max_px as f32).sqrt();
    h = align.max(floor(hf / beta));
    w = align.max(floor(wf / beta));
  } else if w * h < min_px {
    let beta = (min_px as f32 / (hf * wf)).sqrt();
    h = ceil(hf * beta);
    w = ceil(wf * beta);
  }
  (w, h)
}

/// Pillow's bicubic resampling (a = -0.5, separable, 22-bit fixed point),
/// as mtmd's `resize_pillow`.
pub fn resize_bicubic(src: &[u8], sw: usize, sh: usize, tw: usize, th: usize) -> Vec<u8> {
  const PREC: u32 = 22;
  fn filter(x: f64) -> f64 {
    let x = x.abs();
    let a = -0.5;
    if x < 1.0 {
      ((a + 2.0) * x - (a + 3.0)) * x * x + 1.0
    } else if x < 2.0 {
      (((x - 5.0) * x + 8.0) * x - 4.0) * a
    } else {
      0.0
    }
  }
  fn weights(insize: usize, outsize: usize) -> (usize, Vec<(usize, usize)>, Vec<i32>) {
    let scale = insize as f64 / outsize as f64;
    let filterscale = scale.max(1.0);
    let support = 2.0 * filterscale;
    let ksize = support.ceil() as usize * 2 + 1;
    let mut bounds = Vec::with_capacity(outsize);
    let mut kk = vec![0i32; outsize * ksize];
    for xx in 0..outsize {
      let center = (xx as f64 + 0.5) * scale;
      let ss = 1.0 / filterscale;
      let xmin = ((center - support + 0.5) as i64).max(0) as usize;
      let xmax = ((center + support + 0.5) as i64).min(insize as i64) as usize - xmin;
      let mut w = vec![0f64; xmax];
      let mut ww = 0.0;
      for (x, wx) in w.iter_mut().enumerate() {
        *wx = filter((x as f64 + xmin as f64 - center + 0.5) * ss);
        ww += *wx;
      }
      for (x, wx) in w.iter().enumerate() {
        let v = if ww != 0.0 { wx / ww } else { *wx };
        let r = v * (1u64 << PREC) as f64 + if v < 0.0 { -0.5 } else { 0.5 };
        kk[xx * ksize + x] = r as i32;
      }
      bounds.push((xmin, xmax));
    }
    (ksize, bounds, kk)
  }
  let clip = |v: i32| (v >> PREC).clamp(0, 255) as u8;
  let mut cur = src.to_vec();
  let mut cw = sw;
  if tw != sw {
    let (ks, b, k) = weights(sw, tw);
    let mut out = vec![0u8; tw * sh * 3];
    for y in 0..sh {
      for (xx, &(xmin, xcnt)) in b.iter().enumerate() {
        let mut s = [1i32 << (PREC - 1); 3];
        for x in 0..xcnt {
          let p = (y * cw + xmin + x) * 3;
          let w = k[xx * ks + x];
          for c in 0..3 {
            s[c] = s[c].wrapping_add(cur[p + c] as i32 * w);
          }
        }
        for c in 0..3 {
          out[(y * tw + xx) * 3 + c] = clip(s[c]);
        }
      }
    }
    cur = out;
    cw = tw;
  }
  if th != sh {
    let (ks, b, k) = weights(sh, th);
    let row = cw * 3;
    let mut out = vec![0u8; row * th];
    let mut acc = vec![0i32; row];
    for (yy, &(ymin, ycnt)) in b.iter().enumerate() {
      acc.iter_mut().for_each(|a| *a = 1 << (PREC - 1));
      for y in 0..ycnt {
        let w = k[yy * ks + y];
        let r = &cur[(ymin + y) * row..(ymin + y + 1) * row];
        for (a, &p) in acc.iter_mut().zip(r) {
          *a = a.wrapping_add(p as i32 * w);
        }
      }
      for (o, &a) in out[yy * row..(yy + 1) * row].iter_mut().zip(&acc) {
        *o = clip(a);
      }
    }
    cur = out;
  }
  cur
}
