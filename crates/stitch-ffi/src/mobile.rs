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
struct Lent(Arc<dyn HostInference>, bool);
impl mobile::Host for Lent {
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
  pub error: Option<String>,
  pub quarantined: bool,
}
#[uniffi::export]
impl Stitch {
  pub fn set_host_inference(&self, host: Arc<dyn HostInference>) {
    mobile::install(&self.data, Arc::new(Lent(host, false)))
  }
  pub fn set_host_inference_with_images(&self, host: Arc<dyn HostInference>) {
    mobile::install(&self.data, Arc::new(Lent(host, true)))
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
