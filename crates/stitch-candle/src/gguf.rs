//! Reading the GGUF files: metadata, and tensors as candle wants them.

use std::fs::File;
use std::io::BufReader;
use std::path::Path;

use candle_core::quantized::gguf_file::Content;
use candle_core::quantized::{QMatMul, QTensor};
use candle_core::{DType, Device, Tensor};

use crate::{Error, Result};

pub type Reader = BufReader<File>;

pub fn open(path: &Path) -> Result<(Content, Reader)> {
  let file = File::open(path).map_err(|e| Error::Load(format!("{}: {e}", path.display())))?;
  let mut r = BufReader::new(file);
  let content =
    Content::read(&mut r).map_err(|e| Error::Load(format!("{}: {e}", path.display())))?;
  Ok((content, r))
}

pub struct Loader<'a> {
  pub content: &'a Content,
  pub reader: &'a mut Reader,
  pub device: &'a Device,
  pub weights: Weights,
}

/// How the linear layers' Q8_0 weights are used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Weights {
  /// Q8_0 kernels (activations quantized to 8 bits as well).
  Quantized,
  /// Dequantized to f32 at load: llama.cpp's results to its own CPU/GPU
  /// noise, ~4 bytes a weight.
  F32,
  /// Dequantized to f16, activations in f16.
  F16,
}

impl Loader<'_> {
  pub fn has(&self, name: &str) -> bool {
    self.content.tensor_infos.contains_key(name)
  }

  pub fn qtensor(&mut self, name: &str) -> Result<QTensor> {
    self
      .content
      .tensor(self.reader, name, self.device)
      .map_err(|e| Error::Load(format!("{name}: {e}")))
  }

  /// A weight for `x @ w^T`: kept quantized, or dequantized once at load.
  pub fn linear(&mut self, name: &str) -> Result<QMatMul> {
    let q = self.qtensor(name)?;
    Ok(match self.weights {
      Weights::Quantized => QMatMul::from_qtensor(q)?,
      Weights::F32 => QMatMul::Tensor(q.dequantize(self.device)?),
      Weights::F16 => QMatMul::TensorF16(q.dequantize_f16(self.device)?),
    })
  }

  /// A tensor dequantized to f32 on the device.
  pub fn f32(&mut self, name: &str) -> Result<Tensor> {
    let q = self.qtensor(name)?;
    Ok(q.dequantize(self.device)?.to_dtype(DType::F32)?)
  }

  pub fn u32(&self, key: &str) -> Result<u32> {
    self
      .content
      .metadata
      .get(key)
      .ok_or_else(|| Error::Load(format!("no {key}")))?
      .to_u32()
      .map_err(Error::from)
  }

  pub fn f32_key(&self, key: &str) -> Result<f32> {
    self
      .content
      .metadata
      .get(key)
      .ok_or_else(|| Error::Load(format!("no {key}")))?
      .to_f32()
      .map_err(Error::from)
  }

  pub fn array(&self, key: &str) -> Result<&Vec<candle_core::quantized::gguf_file::Value>> {
    self
      .content
      .metadata
      .get(key)
      .ok_or_else(|| Error::Load(format!("no {key}")))?
      .to_vec()
      .map_err(Error::from)
  }
}
