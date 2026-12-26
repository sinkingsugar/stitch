use super::{Result, Stitch, StitchError};
use std::sync::Arc;
use stitch_node::mobile::{self, files};
use tokio::sync::mpsc;
#[derive(uniffi::Record)]
pub struct HostRequest {
  pub model: String,
  pub instructions: String,
  pub prompt: String,
  pub images: Vec<Vec<u8>>,
  pub max_tokens: u32,
}
#[derive(uniffi::Object)]
pub struct HostStream {
  send: mpsc::Sender<String>,
}
#[uniffi::export]
impl HostStream {
  pub fn delta(&self, text: String) -> bool {
    self.send.blocking_send(text).is_ok()
  }
  pub fn cancelled(&self) -> bool {
    self.send.is_closed()
  }
}
#[uniffi::export(with_foreign)]
pub trait HostInference: Send + Sync {
  fn unavailable(&self) -> Option<String>;
  fn generate(&self, request: HostRequest, stream: Arc<HostStream>) -> Option<String>;
}
#[uniffi::export(with_foreign)]
pub trait HostTokenizer: Send + Sync {
  fn context_window(&self) -> u32;
  fn count_tokens(&self, instructions: String, prompt: String) -> u32;
}
struct Lent(Arc<dyn HostInference>, bool, Option<Arc<dyn HostTokenizer>>);
impl mobile::Host for Lent {
  fn context_window(&self) -> u32 {
    self.2.as_ref().map_or(4096, |t| t.context_window())
  }
  fn count_tokens(&self, instructions: &str, prompt: &str) -> Option<u32> {
    self
      .2
      .as_ref()
      .map(|t| t.count_tokens(instructions.into(), prompt.into()))
  }
  fn vision(&self) -> bool {
    self.1
  }
  fn unavailable(&self) -> Option<String> {
    self.0.unavailable()
  }
  fn generate(
    &self,
    r: stitch_providers::Request,
    send: mpsc::Sender<String>,
  ) -> std::result::Result<(), String> {
    let request = HostRequest {
      prompt: mobile::prompt(&r),
      images: r
        .messages
        .into_iter()
        .flat_map(|m| m.content)
        .filter_map(|c| match c {
          stitch_providers::Content::Image { data, .. } => Some(data),
          _ => None,
        })
        .collect(),
      model: r.model,
      instructions: r.system.unwrap_or_default(),
      max_tokens: r.max_tokens,
    };
    match self.0.generate(request, Arc::new(HostStream { send })) {
      Some(e) => Err(e),
      None => Ok(()),
    }
  }
}
#[derive(uniffi::Record)]
pub struct LocalModelInfo {
  pub name: String,
  pub bytes: u64,
  pub projector_bytes: u64,
  pub vision: bool,
  pub audio: bool,
  pub context: u32,
  pub requested_context: u32,
  pub error: Option<String>,
  pub quarantined: bool,
}
#[derive(uniffi::Record)]
pub struct LocalModelEstimate {
  pub context: u32,
  pub training_context: u32,
  pub weights_bytes: u64,
  pub projector_bytes: u64,
  pub kv_bytes: u64,
  pub safety_bytes: u64,
  pub required_bytes: u64,
  pub available_bytes: u64,
  pub fits: bool,
}
impl From<files::Estimate> for LocalModelEstimate {
  fn from(e: files::Estimate) -> Self {
    Self {
      context: e.context,
      training_context: e.training_context,
      weights_bytes: e.weights_bytes,
      projector_bytes: e.projector_bytes,
      kv_bytes: e.kv_bytes,
      safety_bytes: e.safety_bytes,
      required_bytes: e.required_bytes,
      available_bytes: e.available_bytes,
      fits: e.fits,
    }
  }
}
#[uniffi::export]
impl Stitch {
  pub fn set_host_inference_with_tokenizer(
    &self,
    host: Arc<dyn HostInference>,
    tokenizer: Arc<dyn HostTokenizer>,
    images: bool,
  ) {
    mobile::install(&self.data, Arc::new(Lent(host, images, Some(tokenizer))))
  }
  pub async fn estimate_local_model(
    self: Arc<Self>,
    file: String,
    mmproj: Option<String>,
    context: u32,
  ) -> Result<LocalModelEstimate> {
    self
      .blocking(move |s| files::estimate(&s.data, &file, mmproj.as_deref(), context))
      .await?
      .map(Into::into)
      .map_err(StitchError::of)
  }
  pub async fn estimate_installed_local_model(
    self: Arc<Self>,
    name: String,
    context: u32,
  ) -> Result<LocalModelEstimate> {
    self
      .blocking(move |s| files::estimate_installed(&s.data, &name, context))
      .await?
      .map(Into::into)
      .map_err(StitchError::of)
  }
  pub async fn set_local_model_context(self: Arc<Self>, name: String, context: u32) -> Result<()> {
    self.unload_local_models().await?;
    self
      .blocking(move |s| files::set_context(&s.data, &name, context))
      .await?
      .map_err(StitchError::of)
  }
  pub fn set_host_inference(&self, host: Arc<dyn HostInference>) {
    mobile::install(&self.data, Arc::new(Lent(host, false, None)))
  }
  pub fn set_host_inference_with_images(&self, host: Arc<dyn HostInference>) {
    mobile::install(&self.data, Arc::new(Lent(host, true, None)))
  }
  pub async fn local_models(self: Arc<Self>) -> Result<Vec<LocalModelInfo>> {
    self
      .blocking(|s| {
        files::list(&s.data)
          .into_iter()
          .map(|m| LocalModelInfo {
            name: m.name,
            bytes: m.bytes,
            projector_bytes: m.projector_bytes,
            vision: m.vision,
            audio: m.audio,
            context: m.context,
            requested_context: m.requested_context,
            error: m.error,
            quarantined: m.quarantined,
          })
          .collect()
      })
      .await
  }
  pub async fn register_local_model(
    self: Arc<Self>,
    name: String,
    file: String,
    context: u32,
  ) -> Result<()> {
    self
      .blocking(move |s| files::register(&s.data, &name, &file, context))
      .await?
      .map_err(StitchError::of)
  }
  pub async fn register_local_model_pair(
    self: Arc<Self>,
    name: String,
    file: String,
    mmproj: Option<String>,
    context: u32,
  ) -> Result<()> {
    self
      .blocking(move |s| files::register_pair(&s.data, &name, &file, mmproj.as_deref(), context))
      .await?
      .map_err(StitchError::of)
  }
  pub async fn unload_local_models(&self) -> Result<()> {
    let data = self.data.clone();
    self
      .rt
      .spawn(async move { stitch_node::local::shutdown(&data).await })
      .await
      .map_err(StitchError::of)
  }
  pub async fn remove_local_model(self: Arc<Self>, name: String) -> Result<()> {
    self.unload_local_models().await?;
    self
      .blocking(move |s| files::remove(&s.data, &name))
      .await?
      .map_err(StitchError::of)
  }
  pub async fn retry_local_model(self: Arc<Self>, name: String) -> Result<()> {
    self
      .blocking(move |s| files::retry(&s.data, &name))
      .await?
      .map_err(StitchError::of)
  }
}
