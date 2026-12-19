//! The text model: llama.cpp's `gemma-embedding2` graph
//! (src/models/gemma-embedding2.cpp), non-causal, mean-pooled, projected
//! to 768 and normalized.

use candle_core::quantized::{QMatMul, QTensor};
use candle_core::{Device, Tensor};

use crate::gguf::{Loader, Reader, Weights};
use crate::nn::{attention, f32_vec, mm, rms, rope_tables};
use crate::{Error, Input, Result, normalize};

const ARCH: &str = "gemma-embedding2";

/// Experiment switches (environment), for matching llama.cpp's rounding.
fn exp(name: &str) -> bool {
  std::env::var_os(name).is_some_and(|v| v != "0")
}

struct Layer {
  swa: bool,
  n_head: usize,
  n_head_kv: usize,
  head_dim: usize,
  attn_norm: Tensor,
  wq: QMatMul,
  wk: QMatMul,
  wv: QMatMul,
  wo: QMatMul,
  q_norm: Tensor,
  k_norm: Tensor,
  attn_post_norm: Tensor,
  ffn_norm: Tensor,
  ffn_gate: QMatMul,
  ffn_up: QMatMul,
  ffn_down: QMatMul,
  ffn_post_norm: Tensor,
  inp_gate: QMatMul,
  proj: QMatMul,
  post_norm: Tensor,
  out_scale: Tensor,
}

pub struct TextModel {
  tok_embd: QTensor,
  per_layer_model_proj: Tensor,
  per_layer_proj_norm: Tensor,
  output_norm: Tensor,
  output: QMatMul,
  layers: Vec<Layer>,
  n_embd: usize,
  n_embd_per_layer: usize,
  pub n_embd_out: usize,
  eps: f32,
  half_window: usize,
  rope_base: f32,
  rope_base_swa: f32,
  device: Device,
  /// Query block of the attention (bounds the scores' memory).
  pub attn_block: usize,
}

impl TextModel {
  pub fn load(
    content: &candle_core::quantized::gguf_file::Content,
    reader: &mut Reader,
    device: &Device,
    weights: Weights,
  ) -> Result<TextModel> {
    let arch = content
      .metadata
      .get("general.architecture")
      .and_then(|v| v.to_string().ok())
      .cloned()
      .unwrap_or_default();
    if arch != ARCH {
      return Err(Error::Load(format!("architecture {arch}, not {ARCH}")));
    }
    let mut l = Loader {
      content,
      reader,
      device,
      weights,
    };
    let key = |k: &str| format!("{ARCH}.{k}");
    let n_layer = l.u32(&key("block_count"))? as usize;
    let n_embd = l.u32(&key("embedding_length"))? as usize;
    let n_embd_per_layer = l.u32(&key("embedding_length_per_layer_input"))? as usize;
    let n_embd_out = l.u32(&key("embedding_length_out"))? as usize;
    let n_head = l.u32(&key("attention.head_count"))? as usize;
    let head_dim = l.u32(&key("attention.key_length"))? as usize;
    let head_dim_swa = l.u32(&key("attention.key_length_swa"))? as usize;
    let eps = l.f32_key(&key("attention.layer_norm_rms_epsilon"))?;
    let window = l.u32(&key("attention.sliding_window"))? as usize;
    let rope_base = l.f32_key(&key("rope.freq_base"))?;
    let rope_base_swa = l.f32_key(&key("rope.freq_base_swa"))?;
    let kv: Vec<usize> = l
      .array(&key("attention.head_count_kv"))?
      .iter()
      .map(|v| {
        v.to_u32()
          .map(|x| x as usize)
          .or_else(|_| v.to_i32().map(|x| x as usize))
      })
      .collect::<std::result::Result<_, _>>()?;
    let swa: Vec<bool> = l
      .array(&key("attention.sliding_window_pattern"))?
      .iter()
      .map(|v| v.to_bool())
      .collect::<std::result::Result<_, _>>()?;

    let tok_embd = l.qtensor("token_embd.weight")?;
    let per_layer_model_proj = l.f32("per_layer_model_proj.weight")?;
    let per_layer_proj_norm = l.f32("per_layer_proj_norm.weight")?;
    let output_norm = l.f32("output_norm.weight")?;
    let output = l.linear("output.weight")?;
    let mut layers = Vec::with_capacity(n_layer);
    for i in 0..n_layer {
      let t = |n: &str| format!("blk.{i}.{n}.weight");
      layers.push(Layer {
        swa: swa[i],
        n_head,
        n_head_kv: kv[i],
        head_dim: if swa[i] { head_dim_swa } else { head_dim },
        attn_norm: l.f32(&t("attn_norm"))?,
        wq: l.linear(&t("attn_q"))?,
        wk: l.linear(&t("attn_k"))?,
        wv: l.linear(&t("attn_v"))?,
        wo: l.linear(&t("attn_output"))?,
        q_norm: l.f32(&t("attn_q_norm"))?,
        k_norm: l.f32(&t("attn_k_norm"))?,
        attn_post_norm: l.f32(&t("post_attention_norm"))?,
        ffn_norm: l.f32(&t("ffn_norm"))?,
        ffn_gate: l.linear(&t("ffn_gate"))?,
        ffn_up: l.linear(&t("ffn_up"))?,
        ffn_down: l.linear(&t("ffn_down"))?,
        ffn_post_norm: l.f32(&t("post_ffw_norm"))?,
        inp_gate: l.linear(&t("inp_gate"))?,
        proj: l.linear(&t("proj"))?,
        post_norm: l.f32(&t("post_norm"))?,
        out_scale: l.f32(&t("layer_output_scale"))?,
      });
    }
    Ok(TextModel {
      tok_embd,
      per_layer_model_proj,
      per_layer_proj_norm,
      output_norm,
      output,
      layers,
      n_embd,
      n_embd_per_layer,
      n_embd_out,
      eps,
      half_window: window / 2,
      rope_base,
      rope_base_swa,
      device: device.clone(),
      attn_block: 1024,
    })
  }

  /// The input rows: token embeddings scaled by sqrt(n_embd), projector
  /// rows as they are.
  fn inputs(&self, inputs: &[Input<'_>]) -> Result<Tensor> {
    let mut parts = Vec::new();
    for i in inputs {
      match i {
        Input::Tokens(t) if t.is_empty() => {}
        Input::Tokens(t) => {
          let ids = Tensor::new(*t, &self.device)?;
          let e = self.tok_embd.embedding(&ids)?;
          parts.push((e * (self.n_embd as f64).sqrt())?);
        }
        Input::Embeddings(e) => parts.push(e.to_device(&self.device)?),
      }
    }
    if parts.is_empty() {
      return Err(Error::Empty);
    }
    Ok(Tensor::cat(&parts, 0)?)
  }

  /// The pooled, normalized embedding of one sequence.
  pub fn embed(&self, inputs: &[Input<'_>]) -> Result<Vec<f32>> {
    let x = self.inputs(inputs)?;
    let h = self.forward(&x)?;
    // Mean over the positions; the output projection is linear, so pooled
    // first (llama.cpp projects per token then pools).
    let pooled = h.mean_keepdim(0)?;
    let out = mm(&self.output, &pooled)?;
    let mut v = f32_vec(&out)?;
    normalize(&mut v);
    if v.iter().any(|x| !x.is_finite()) {
      return Err(Error::Load("the embedding is not finite".into()));
    }
    Ok(v)
  }

  /// The final hidden states, `[t, n_embd]`, after the output norm.
  pub fn forward(&self, x: &Tensor) -> Result<Tensor> {
    let t = x.dim(0)?;
    let positions: Vec<u32> = (0..t as u32).collect();
    let n_layer = self.layers.len();
    // Per-layer inputs: [t, n_layer, n_embd_per_layer].
    // llama.cpp multiplies the BF16 weight with activations rounded to
    // BF16 (CPU); doing so here too brings the vectors closer.
    let xp = if exp("STC_BF16_PLE") {
      x.to_dtype(candle_core::DType::BF16)?
        .to_dtype(candle_core::DType::F32)?
    } else {
      x.clone()
    };
    let per_layer = xp
      .matmul(&self.per_layer_model_proj.t()?)?
      .affine(1.0 / (self.n_embd as f64).sqrt(), 0.0)?
      .reshape((t, n_layer, self.n_embd_per_layer))?;
    let per_layer = rms(&per_layer, Some(&self.per_layer_proj_norm), self.eps)?;

    let mut ropes = std::collections::HashMap::new();
    let mut inp = x.clone();
    for (il, layer) in self.layers.iter().enumerate() {
      let (hd, base) = if layer.swa {
        (layer.head_dim, self.rope_base_swa)
      } else {
        (layer.head_dim, self.rope_base)
      };
      if !ropes.contains_key(&(hd, layer.swa)) {
        ropes.insert(
          (hd, layer.swa),
          rope_tables(&positions, hd, base, &self.device)?,
        );
      }
      let (cos, sin) = &ropes[&(hd, layer.swa)];

      let cur = rms(&inp, Some(&layer.attn_norm), self.eps)?;
      let q = mm(&layer.wq, &cur)?.reshape((t, layer.n_head, hd))?;
      let k = mm(&layer.wk, &cur)?.reshape((t, layer.n_head_kv, hd))?;
      let v = mm(&layer.wv, &cur)?.reshape((t, layer.n_head_kv, hd))?;
      let q = rms(&q, Some(&layer.q_norm), self.eps)?;
      let k = rms(&k, Some(&layer.k_norm), self.eps)?;
      let v = rms(&v, None, self.eps)?;
      // [1, h, t, d] for rope.
      let q = q.transpose(0, 1)?.contiguous()?.unsqueeze(0)?;
      let k = k.transpose(0, 1)?.contiguous()?.unsqueeze(0)?;
      let q = candle_nn::rotary_emb::rope(&q, cos, sin)?.squeeze(0)?;
      let k = candle_nn::rotary_emb::rope(&k, cos, sin)?.squeeze(0)?;
      let v = v.transpose(0, 1)?.contiguous()?;
      let window = layer.swa.then_some(self.half_window);
      let (q, k, v) = if exp("STC_F16_KV") {
        let r = |t: Tensor| -> Result<Tensor> {
          Ok(
            t.to_dtype(candle_core::DType::F16)?
              .to_dtype(candle_core::DType::F32)?,
          )
        };
        (r(q)?, r(k)?, r(v)?)
      } else {
        (q, k, v)
      };
      let a = attention(&q, &k, &v, 1.0, window, self.attn_block)?;
      let cur = mm(&layer.wo, &a)?;
      let cur = rms(&cur, Some(&layer.attn_post_norm), self.eps)?;
      let attn_out = (cur + &inp)?;

      let cur = rms(&attn_out, Some(&layer.ffn_norm), self.eps)?;
      let g = mm(&layer.ffn_gate, &cur)?.gelu()?;
      let u = mm(&layer.ffn_up, &cur)?;
      let cur = mm(&layer.ffn_down, &(g * u)?)?;
      let cur = rms(&cur, Some(&layer.ffn_post_norm), self.eps)?;
      let cur = (cur + attn_out)?;

      // Per-layer embedding.
      let pe_in = cur.clone();
      let g = mm(&layer.inp_gate, &cur)?.gelu()?;
      let this = per_layer.narrow(1, il, 1)?.squeeze(1)?;
      let g = (g * this)?;
      let g = mm(&layer.proj, &g)?;
      let g = rms(&g, Some(&layer.post_norm), self.eps)?;
      let cur = (pe_in + g)?;
      inp = cur.broadcast_mul(&layer.out_scale)?;
    }
    rms(&inp, Some(&self.output_norm), self.eps)
  }
}
