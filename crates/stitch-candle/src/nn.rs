//! The few building blocks the three towers share.

use candle_core::quantized::QMatMul;
use candle_core::{D, DType, Device, Module, Tensor};

use crate::Result;

/// RMS norm over the last dimension, times `w` when given (ggml_rms_norm,
/// then ggml_mul: the GGUF's Gemma norm weights already carry their +1).
pub fn rms(x: &Tensor, w: Option<&Tensor>, eps: f32) -> Result<Tensor> {
  let x = x.contiguous()?;
  match w {
    Some(w) => Ok(candle_nn::ops::rms_norm(&x, w, eps)?),
    None => {
      let ones = Tensor::ones(x.dim(D::Minus1)?, x.dtype(), x.device())?;
      Ok(candle_nn::ops::rms_norm(&x, &ones, eps)?)
    }
  }
}

pub fn mm(w: &QMatMul, x: &Tensor) -> Result<Tensor> {
  Ok(w.forward(x)?)
}

/// NEOX rotary tables: cos and sin, `[positions, dims / 2]`, as ggml_rope
/// computes them (theta = p * base^(-2i/dims)).
pub fn rope_tables(
  positions: &[u32],
  dims: usize,
  base: f32,
  device: &Device,
) -> Result<(Tensor, Tensor)> {
  let half = dims / 2;
  let theta_scale = base.powf(-2.0 / dims as f32);
  let mut cos = Vec::with_capacity(positions.len() * half);
  let mut sin = Vec::with_capacity(positions.len() * half);
  for &p in positions {
    let mut theta = p as f32;
    for _ in 0..half {
      cos.push(theta.cos());
      sin.push(theta.sin());
      theta *= theta_scale;
    }
  }
  let shape = (positions.len(), half);
  Ok((
    Tensor::from_vec(cos, shape, device)?,
    Tensor::from_vec(sin, shape, device)?,
  ))
}

/// Non-causal attention, `q: [h, t, d]`, `k, v: [h_kv, t, d]`, scaled by
/// `scale`; within a symmetric window of `|i - j| <= half_window` when
/// given. Queries go in blocks of `block` so the scores stay
/// `[h, block, keys]` however long the input. Returns `[t, h * d]`.
pub fn attention(
  q: &Tensor,
  k: &Tensor,
  v: &Tensor,
  scale: f64,
  half_window: Option<usize>,
  block: usize,
) -> Result<Tensor> {
  let (h, t, d) = q.dims3()?;
  let h_kv = k.dim(0)?;
  let (k, v) = if h_kv != h {
    let rep = h / h_kv;
    let rk = k
      .unsqueeze(1)?
      .expand((h_kv, rep, t, d))?
      .reshape((h, t, d))?;
    let rv = v
      .unsqueeze(1)?
      .expand((h_kv, rep, t, d))?
      .reshape((h, t, d))?;
    (rk, rv)
  } else {
    (k.clone(), v.clone())
  };
  let kt = k.transpose(1, 2)?.contiguous()?; // [h, d, t]
  let mut outs = Vec::new();
  let mut s = 0;
  while s < t {
    let e = (s + block).min(t);
    let (ks, ke) = match half_window {
      Some(w) => (s.saturating_sub(w), (e - 1 + w + 1).min(t)),
      None => (0, t),
    };
    // Contiguous blocks: CUDA's matmul takes no strided views.
    let qb = q.narrow(1, s, e - s)?.contiguous()?;
    let kb = kt.narrow(2, ks, ke - ks)?.contiguous()?;
    let vb = v.narrow(1, ks, ke - ks)?;
    let mut scores = qb.matmul(&kb)?;
    if scale != 1.0 {
      scores = (scores * scale)?;
    }
    if let Some(w) = half_window {
      // Masked where |i - j| > w; only when some pair in the block is.
      let needs = (e - 1) - ks > w || (ke - 1) - s > w;
      if needs {
        let mut m = vec![0f32; (e - s) * (ke - ks)];
        for i in s..e {
          for j in ks..ke {
            if i.abs_diff(j) > w {
              m[(i - s) * (ke - ks) + (j - ks)] = f32::NEG_INFINITY;
            }
          }
        }
        let m = Tensor::from_vec(m, (1, e - s, ke - ks), q.device())?.to_dtype(scores.dtype())?;
        scores = scores.broadcast_add(&m)?;
      }
    }
    let p = candle_nn::ops::softmax_last_dim(&scores)?;
    outs.push(p.matmul(&vb.contiguous()?)?);
    s = e;
  }
  let o = Tensor::cat(&outs, 1)?; // [h, t, d]
  Ok(o.transpose(0, 1)?.reshape((t, h * d))?)
}

pub fn f32_vec(t: &Tensor) -> Result<Vec<f32>> {
  Ok(t.to_dtype(DType::F32)?.flatten_all()?.to_vec1::<f32>()?)
}
