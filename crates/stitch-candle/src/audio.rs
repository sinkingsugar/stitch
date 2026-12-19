//! The audio encoder: llama.cpp's `gemma4a` Conformer
//! (tools/mtmd/models/gemma4a.cpp, cold start: no streaming state) with
//! mtmd's log-mel preprocessing (`mtmd_audio_preprocessor_gemma4a`).
//!
//! One segment only: mtmd splits audio into 30 s segments, each its own
//! media chunk; longer clips are refused here.

use candle_core::quantized::QMatMul;
use candle_core::{D, DType, Device, Module, Tensor};

use crate::gguf::{Loader, Reader, Weights};
use crate::nn::{mm, rms};
use crate::{Error, Result};

pub const SAMPLE_RATE: usize = 16_000;
const N_FFT: usize = 512;
const WINDOW: usize = 320;
const HOP: usize = 160;
const SEGMENT_SECONDS: usize = 30;
const CHUNK: usize = 12;
const MAX_PAST: usize = 12;
const EPS: f32 = 1e-6;

/// A linear layer with Gemma 4's optional input and output clamps.
struct Linear {
  w: QMatMul,
  clamp: Option<[f32; 4]>,
}

impl Linear {
  fn load(l: &mut Loader<'_>, name: &str) -> Result<Linear> {
    let base = name.trim_end_matches(".weight");
    let scalar = |l: &mut Loader<'_>, s: &str| -> Result<Option<f32>> {
      let n = format!("{base}.{s}");
      if !l.has(&n) {
        return Ok(None);
      }
      Ok(Some(l.f32(&n)?.flatten_all()?.to_vec1::<f32>()?[0]))
    };
    let clamp = match (
      scalar(l, "input_min")?,
      scalar(l, "input_max")?,
      scalar(l, "output_min")?,
      scalar(l, "output_max")?,
    ) {
      (Some(a), Some(b), Some(c), Some(d)) => Some([a, b, c, d]),
      _ => None,
    };
    Ok(Linear {
      w: l.linear(name)?,
      clamp,
    })
  }

  fn forward(&self, x: &Tensor) -> Result<Tensor> {
    match self.clamp {
      None => mm(&self.w, x),
      Some([imin, imax, omin, omax]) => {
        let x = x.clamp(imin, imax)?;
        Ok(self.w.forward(&x)?.clamp(omin, omax)?)
      }
    }
  }
}

struct Layer {
  ffn_norm: Tensor,
  ffn_up: Linear,
  ffn_down: Linear,
  ffn_post_norm: Tensor,
  attn_pre_norm: Tensor,
  q: Linear,
  k: Linear,
  v: Linear,
  o: Linear,
  per_dim_scale: Tensor,
  k_rel: Linear,
  attn_post_norm: Tensor,
  conv_pre_norm: Tensor,
  conv_pw1: Linear,
  conv_dw: Tensor,
  conv_post_norm: Tensor,
  conv_pw2: Linear,
  ffn_norm_1: Tensor,
  ffn_up_1: Linear,
  ffn_down_1: Linear,
  ffn_post_norm_1: Tensor,
  ln2: Tensor,
}

pub struct AudioModel {
  sscp_conv: [Tensor; 2],
  sscp_norm: [Tensor; 2],
  sscp_proj: Linear,
  layers: Vec<Layer>,
  out_proj: Linear,
  out_proj_b: Tensor,
  mm_proj: Linear,
  n_embd: usize,
  n_head: usize,
  mel_filters: Tensor,
  dft: Tensor,
  device: Device,
}

impl AudioModel {
  pub fn load(
    content: &candle_core::quantized::gguf_file::Content,
    reader: &mut Reader,
    device: &Device,
    weights: Weights,
  ) -> Result<AudioModel> {
    let mut l = Loader {
      content,
      reader,
      device,
      weights,
    };
    let kind = content
      .metadata
      .get("clip.audio.projector_type")
      .and_then(|v| v.to_string().ok())
      .cloned()
      .unwrap_or_default();
    if kind != "gemma4a" {
      return Err(Error::Load(format!("audio projector {kind}, not gemma4a")));
    }
    let n_layer = l.u32("clip.audio.block_count")? as usize;
    let n_embd = l.u32("clip.audio.embedding_length")? as usize;
    let n_head = l.u32("clip.audio.attention.head_count")? as usize;
    let n_mel = l.u32("clip.audio.num_mel_bins")? as usize;
    let mut layers = Vec::with_capacity(n_layer);
    for i in 0..n_layer {
      let t = |n: &str| format!("a.blk.{i}.{n}.weight");
      layers.push(Layer {
        ffn_norm: l.f32(&t("ffn_norm"))?,
        ffn_up: Linear::load(&mut l, &t("ffn_up"))?,
        ffn_down: Linear::load(&mut l, &t("ffn_down"))?,
        ffn_post_norm: l.f32(&t("ffn_post_norm"))?,
        attn_pre_norm: l.f32(&t("attn_pre_norm"))?,
        q: Linear::load(&mut l, &t("attn_q"))?,
        k: Linear::load(&mut l, &t("attn_k"))?,
        v: Linear::load(&mut l, &t("attn_v"))?,
        o: Linear::load(&mut l, &t("attn_out"))?,
        per_dim_scale: l.f32(&t("per_dim_scale"))?,
        k_rel: Linear::load(&mut l, &t("attn_k_rel"))?,
        attn_post_norm: l.f32(&t("attn_post_norm"))?,
        // The GGUF swaps the conv module's two norms (llama.cpp loads
        // `conv_norm` as the pre-norm, `norm_conv` after the depthwise conv).
        conv_pre_norm: l.f32(&t("conv_norm"))?,
        conv_pw1: Linear::load(&mut l, &t("conv_pw1"))?,
        conv_dw: l.f32(&t("conv_dw"))?, // [1024, 5]
        conv_post_norm: l.f32(&t("norm_conv"))?,
        conv_pw2: Linear::load(&mut l, &t("conv_pw2"))?,
        ffn_norm_1: l.f32(&t("ffn_norm_1"))?,
        ffn_up_1: Linear::load(&mut l, &t("ffn_up_1"))?,
        ffn_down_1: Linear::load(&mut l, &t("ffn_down_1"))?,
        ffn_post_norm_1: l.f32(&t("ffn_post_norm_1"))?,
        ln2: l.f32(&t("ln2"))?,
      });
    }
    let sscp_conv = [l.f32("a.conv1d.0.weight")?, l.f32("a.conv1d.1.weight")?];
    let sscp_norm = [
      l.f32("a.conv1d.0.norm.weight")?,
      l.f32("a.conv1d.1.norm.weight")?,
    ];
    let sscp_proj = Linear::load(&mut l, "a.input_projection.weight")?;
    let out_proj = Linear::load(&mut l, "a.pre_encode.out.weight")?;
    let out_proj_b = l.f32("a.pre_encode.out.bias")?;
    let mm_proj = Linear::load(&mut l, "mm.a.input_projection.weight")?;

    // Log-mel: a windowed DFT as one matrix (cos rows, then sin rows) and
    // the HTK filterbank, as mtmd builds them.
    let bins = N_FFT / 2 + 1;
    let sin: Vec<f32> = (0..N_FFT)
      .map(|i| ((2.0 * std::f64::consts::PI * i as f64) / N_FFT as f64) as f32)
      .map(f32::sin)
      .collect();
    let cos: Vec<f32> = (0..N_FFT)
      .map(|i| ((2.0 * std::f64::consts::PI * i as f64) / N_FFT as f64) as f32)
      .map(f32::cos)
      .collect();
    let mut window = vec![0f32; N_FFT];
    for (i, w) in window.iter_mut().take(WINDOW).enumerate() {
      *w = 0.5 - 0.5 * ((2.0 * std::f32::consts::PI * i as f32) / WINDOW as f32).cos();
    }
    let mut dft = vec![0f32; 2 * bins * N_FFT];
    for k in 0..bins {
      for j in 0..N_FFT {
        let q = (j * k) % N_FFT;
        dft[k * N_FFT + j] = window[j] * cos[q];
        dft[(k + bins) * N_FFT + j] = window[j] * sin[q];
      }
    }
    let dft = Tensor::from_vec(dft, (2 * bins, N_FFT), device)?;
    let mel_filters = Tensor::from_vec(
      htk_filterbank(n_mel, N_FFT, SAMPLE_RATE),
      (n_mel, bins),
      device,
    )?;
    Ok(AudioModel {
      sscp_conv,
      sscp_norm,
      sscp_proj,
      layers,
      out_proj,
      out_proj_b,
      mm_proj,
      n_embd,
      n_head,
      mel_filters,
      dft,
      device: device.clone(),
    })
  }

  /// Log-mel frames, `[frames, n_mel]`.
  pub fn mel(&self, samples: &[f32]) -> Result<Tensor> {
    let n = samples.len();
    let pad_left = WINDOW / 2;
    let with_left = n + pad_left;
    if with_left < WINDOW + 1 {
      return Err(Error::Audio("too short".into()));
    }
    let frames = (with_left - (WINDOW + 1)) / HOP + 1;
    let needed = (frames - 1) * HOP + N_FFT;
    let total_pad = needed.saturating_sub(n).max(pad_left);
    let mut padded = vec![0f32; total_pad + n];
    padded[pad_left..pad_left + n].copy_from_slice(samples);
    let n_len = ((padded.len() - N_FFT) / HOP + 1).min(frames);
    let mut fr = Vec::with_capacity(n_len * N_FFT);
    for t in 0..n_len {
      fr.extend_from_slice(&padded[t * HOP..t * HOP + N_FFT]);
    }
    let fr = Tensor::from_vec(fr, (n_len, N_FFT), &self.device)?;
    let spec = fr.matmul(&self.dft.t()?)?; // [t, 2 * bins]
    let bins = N_FFT / 2 + 1;
    let sq = spec.sqr()?;
    let mag = (sq.narrow(1, 0, bins)? + sq.narrow(1, bins, bins)?)?.sqrt()?;
    let mel = mag.matmul(&self.mel_filters.t()?)?; // [t, n_mel]
    Ok(mel.clamp(0.001f32, f32::MAX)?.log()?)
  }

  /// The clip's rows in the text model's input space, `[tokens, 512]`.
  pub fn encode(&self, samples: &[f32]) -> Result<Tensor> {
    if samples.len() > SEGMENT_SECONDS * SAMPLE_RATE {
      return Err(Error::Audio(
        "longer than one 30 s segment (not ported)".into(),
      ));
    }
    let mel = self.mel(samples)?; // [T, 128]
    // SSCP: two 3x3 stride-2 convs over (time, freq), padding 1, each with
    // a LayerNorm over channels and ReLU.
    let mut x = mel.unsqueeze(0)?.unsqueeze(0)?; // [1, 1, T, F]
    for i in 0..2 {
      x = x.conv2d(&self.sscp_conv[i], 1, 2, 1, 1)?; // [1, C, T', F']
      let xc = x.permute((0, 2, 3, 1))?.contiguous()?; // channels last
      let mean = xc.mean_keepdim(D::Minus1)?;
      let xc = xc.broadcast_sub(&mean)?;
      let var = xc.sqr()?.mean_keepdim(D::Minus1)?;
      let xc = xc
        .broadcast_div(&(var + EPS as f64)?.sqrt()?)?
        .broadcast_mul(&self.sscp_norm[i])?;
      x = xc.relu()?.permute((0, 3, 1, 2))?;
    }
    let (_, c, t, f) = x.dims4()?;
    // [time, freq * ch], channel fastest.
    let x = x
      .squeeze(0)?
      .permute((1, 2, 0))?
      .contiguous()?
      .reshape((t, f * c))?;
    let mut cur = self.sscp_proj.forward(&x)?;
    let n_pos = t;

    let d_head = self.n_embd / self.n_head;
    let pos = rel_pos_embedding(self.n_embd, &self.device)?; // [MAX_PAST + 1 (d = 0..12), n_embd]
    // The causal local window: key i - d for d in 0..MAX_PAST.
    let mut mask = vec![0f32; n_pos * MAX_PAST];
    for i in 0..n_pos {
      for d in 0..MAX_PAST {
        if d > i {
          mask[i * MAX_PAST + d] = -1e9;
        }
      }
    }
    let mask = Tensor::from_vec(mask, (1, n_pos, MAX_PAST), &self.device)?;
    let q_scale = (1.0 / (d_head as f64).sqrt()) / std::f64::consts::LN_2;
    let k_scale = (1.0 + std::f64::consts::E).ln() / std::f64::consts::LN_2;
    let softcap = 50.0;

    for layer in &self.layers {
      // FFN 1, half step.
      let h = rms(&cur, Some(&layer.ffn_norm), EPS)?;
      let h = layer.ffn_down.forward(&layer.ffn_up.forward(&h)?.silu()?)?;
      let h = rms(&h, Some(&layer.ffn_post_norm), EPS)?;
      let mut res = (cur + (h * 0.5)?)?;

      // Local self-attention with relative positions.
      let h = rms(&res, Some(&layer.attn_pre_norm), EPS)?;
      let q = layer.q.forward(&h)?.reshape((n_pos, self.n_head, d_head))?;
      let k = layer.k.forward(&h)?.reshape((n_pos, self.n_head, d_head))?;
      let v = layer.v.forward(&h)?.reshape((n_pos, self.n_head, d_head))?;
      let q = (q * q_scale)?.broadcast_mul(&layer.per_dim_scale)?;
      let k = (k * k_scale)?;
      let q = q.transpose(0, 1)?.contiguous()?; // [h, t, d]
      let k = k.transpose(0, 1)?.contiguous()?;
      let v = v.transpose(0, 1)?.contiguous()?;
      // Content scores for each distance d: q_i . k_{i-d}.
      let mut ac = Vec::with_capacity(MAX_PAST);
      let mut vs = Vec::with_capacity(MAX_PAST);
      for d in 0..MAX_PAST {
        let ks = shift(&k, d)?;
        ac.push((&q * &ks)?.sum_keepdim(D::Minus1)?); // [h, t, 1]
        vs.push(shift(&v, d)?);
      }
      let ac = Tensor::cat(&ac, 2)?; // [h, t, 12]
      // Position scores: q_i . k_rel(pos(d)).
      let p = layer.k_rel.forward(&pos)?; // [13, n_embd]
      let p = p
        .narrow(0, 0, MAX_PAST)?
        .reshape((MAX_PAST, self.n_head, d_head))?
        .permute((1, 2, 0))?
        .contiguous()?; // [h, d_head, 12]
      let bd = q.matmul(&p)?; // [h, t, 12]
      let scores = (ac + bd)?;
      let scores = ((scores / softcap)?.tanh()? * softcap)?;
      let scores = scores.broadcast_add(&mask)?;
      let attn = candle_nn::ops::softmax_last_dim(&scores)?; // [h, t, 12]
      let mut o = Tensor::zeros((self.n_head, n_pos, d_head), DType::F32, &self.device)?;
      for (d, vd) in vs.iter().enumerate() {
        o = (o + vd.broadcast_mul(&attn.narrow(2, d, 1)?)?)?;
      }
      let o = o.transpose(0, 1)?.reshape((n_pos, self.n_embd))?;
      let o = layer.o.forward(&o)?;
      let o = rms(&o, Some(&layer.attn_post_norm), EPS)?;
      res = (res + o)?;

      // Convolution module: GLU, causal depthwise conv (5), norm, SiLU.
      let h = rms(&res, Some(&layer.conv_pre_norm), EPS)?;
      let h = layer.conv_pw1.forward(&h)?; // [t, 2048]
      let half = h.dim(1)? / 2;
      let h = (h.narrow(1, 0, half)? * candle_nn::ops::sigmoid(&h.narrow(1, half, half)?)?)?;
      let kw = layer.conv_dw.dim(1)?;
      let padded = Tensor::cat(
        &[Tensor::zeros((kw - 1, half), DType::F32, &self.device)?, h],
        0,
      )?;
      let mut c = Tensor::zeros((n_pos, half), DType::F32, &self.device)?;
      for j in 0..kw {
        let w = layer.conv_dw.narrow(1, j, 1)?.squeeze(1)?; // [1024]
        c = (c + padded.narrow(0, j, n_pos)?.broadcast_mul(&w)?)?;
      }
      let c = rms(&c, Some(&layer.conv_post_norm), EPS)?.silu()?;
      let c = layer.conv_pw2.forward(&c)?;
      res = (res + c)?;

      // FFN 2, half step.
      let h = rms(&res, Some(&layer.ffn_norm_1), EPS)?;
      let h = layer
        .ffn_down_1
        .forward(&layer.ffn_up_1.forward(&h)?.silu()?)?;
      let h = rms(&h, Some(&layer.ffn_post_norm_1), EPS)?;
      let res = (res + (h * 0.5)?)?;
      cur = rms(&res, Some(&layer.ln2), EPS)?;
    }
    let cur = self
      .out_proj
      .forward(&cur)?
      .broadcast_add(&self.out_proj_b)?;
    let cur = rms(&cur, None, EPS)?;
    self.mm_proj.forward(&cur)
  }
}

/// `t` shifted right by `d` positions along dim 1 (zeros in front):
/// row i holds row i - d.
fn shift(t: &Tensor, d: usize) -> Result<Tensor> {
  if d == 0 {
    return Ok(t.clone());
  }
  let (h, n, dh) = t.dims3()?;
  if d >= n {
    return Ok(Tensor::zeros((h, n, dh), t.dtype(), t.device())?);
  }
  let z = Tensor::zeros((h, d, dh), t.dtype(), t.device())?;
  Ok(Tensor::cat(&[&z, &t.narrow(1, 0, n - d)?], 1)?)
}

/// Sinusoidal embeddings of distances 0..=MAX_PAST, `[13, n_embd]`
/// (sin in the first half, cos in the second), row d for distance d.
fn rel_pos_embedding(n_embd: usize, device: &Device) -> Result<Tensor> {
  let half = n_embd / 2;
  let inc = 10000f32.ln() / (half.max(2) - 1) as f32;
  let mut v = vec![0f32; (MAX_PAST + 1) * n_embd];
  for d in 0..=MAX_PAST {
    let position = d as f32;
    for i in 0..half {
      let s = position * (-(i as f32) * inc).exp();
      v[d * n_embd + i] = s.sin();
      v[d * n_embd + i + half] = s.cos();
    }
  }
  Ok(Tensor::from_vec(v, (MAX_PAST + 1, n_embd), device)?)
}

/// HTK mel filterbank, no area normalization, 0 Hz to Nyquist, as mtmd's
/// `fill_mel_filterbank_matrix(..., use_htk = true)`: `[n_mel, n_fft/2+1]`.
fn htk_filterbank(n_mel: usize, n_fft: usize, sample_rate: usize) -> Vec<f32> {
  let hz_to_mel = |f: f64| 2595.0 * (1.0 + f / 700.0).log10();
  let mel_to_hz = |m: f64| 700.0 * (10f64.powf(m / 2595.0) - 1.0);
  let (lo, hi) = (hz_to_mel(0.0), hz_to_mel(sample_rate as f64 / 2.0));
  let hz: Vec<f64> = (0..n_mel + 2)
    .map(|i| mel_to_hz(lo + (hi - lo) * (i as f64 / (n_mel + 1) as f64)))
    .collect();
  let bins = n_fft / 2 + 1;
  let step = sample_rate as f64 / n_fft as f64;
  let mut out = vec![0f32; n_mel * bins];
  for m in 0..n_mel {
    let (l, c, r) = (hz[m], hz[m + 1], hz[m + 2]);
    let dl = (c - l).max(1e-30);
    let dr = (r - c).max(1e-30);
    for k in 0..bins {
      let f = k as f64 * step;
      let w = if f >= l && f <= c {
        (f - l) / dl
      } else if f > c && f <= r {
        (r - f) / dr
      } else {
        0.0
      };
      out[m * bins + k] = w as f32;
    }
  }
  out
}
