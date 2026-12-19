//! The audio encoder (`gemma4a`): not ported yet.

use candle_core::{Device, Tensor};

use crate::gguf::Reader;
use crate::{Error, Result};

pub struct AudioModel;

impl AudioModel {
  pub fn load(
    _content: &candle_core::quantized::gguf_file::Content,
    _reader: &mut Reader,
    _device: &Device,
    _weights: crate::Weights,
  ) -> Result<AudioModel> {
    Err(Error::NoAudio)
  }

  pub fn encode(&self, _samples: &[f32]) -> Result<Tensor> {
    Err(Error::NoAudio)
  }
}
