//! Pluggable external surface providers (`[desktop.providers.<name>]`).
//!
//! A provider is any local program speaking newline-delimited JSON on
//! stdin/stdout, allowing isolated compositors, virtual machines or custom
//! window rigs to expose capturable and interactive surfaces without coupling
//! them into Stitch core.
//!
//! Protocol (one JSON object per line, request -> response):
//! - `{"op":"list"}`
//!   -> `{"targets":[{"id":"...","title":"...","kind":"surface","width":1280,"height":720,"interactive":true}]}`
//! - `{"op":"capture","id":"...","max_width":1280,"quality":72}`
//!   -> `{"width":1280,"height":720,"encoded_width":1280,"encoded_height":720,"codec":"jpeg","data_b64":"..."}`
//! - `{"op":"input","id":"...","event":<ScreenInput JSON>}`
//!   -> `{"ok":true}`
//!
//! Errors return `{"error":"..."}`.

use std::collections::BTreeMap;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use serde_json::{Value, json};
use stitch_net::{ScreenCodec, ScreenInput, ScreenTarget};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;

use super::{CapturedFrame, DesktopProviderConfig};

const RPC_TIMEOUT: Duration = Duration::from_secs(10);

struct ChildConn {
  child: Child,
  stdin: ChildStdin,
  stdout: BufReader<ChildStdout>,
}

impl ChildConn {
  async fn terminate(mut self) {
    let _ = self.child.start_kill();
    let _ = self.child.wait().await;
  }
}

pub(crate) struct ExternalProvider {
  pub name: String,
  config: DesktopProviderConfig,
  conn: Arc<Mutex<Option<ChildConn>>>,
}

impl ExternalProvider {
  pub fn new(name: String, config: DesktopProviderConfig) -> Self {
    Self {
      name,
      config,
      conn: Arc::new(Mutex::new(None)),
    }
  }

  pub fn prefix(&self) -> String {
    format!("ext:{}:", self.name)
  }

  fn spawn(&self) -> Result<ChildConn, String> {
    let Some((prog, args)) = self.config.command.split_first() else {
      return Err(format!(
        "desktop provider {} has an empty command",
        self.name
      ));
    };
    let mut cmd = Command::new(prog);
    cmd
      .args(args)
      .stdin(Stdio::piped())
      .stdout(Stdio::piped())
      .stderr(Stdio::null())
      .kill_on_drop(true);
    for (k, v) in &self.config.env {
      cmd.env(k, v);
    }
    let mut child = cmd
      .spawn()
      .map_err(|e| format!("failed to start desktop provider {}: {e}", self.name))?;
    let stdin = child
      .stdin
      .take()
      .ok_or_else(|| format!("provider {} stdin unavailable", self.name))?;
    let stdout = child
      .stdout
      .take()
      .ok_or_else(|| format!("provider {} stdout unavailable", self.name))?;
    Ok(ChildConn {
      child,
      stdin,
      stdout: BufReader::new(stdout),
    })
  }

  /// Runs a read-only RPC (`list`, `capture`), respawning and retrying once if
  /// the provider child exited.
  async fn rpc_read(&self, req: &Value) -> Result<Value, String> {
    let mut guard = self.conn.lock().await;
    if guard.is_none() {
      *guard = Some(self.spawn()?);
    }
    let res = self
      .rpc_once(guard.as_mut().expect("just spawned"), req)
      .await;
    if res.is_err() {
      // Terminate and reap the failed child before starting a replacement.
      if let Some(conn) = guard.take() {
        conn.terminate().await;
      }
      *guard = Some(self.spawn()?);
      return self.rpc_once(guard.as_mut().expect("respawned"), req).await;
    }
    res
  }

  /// Runs a non-idempotent input RPC once. Never retries after an ambiguous
  /// write/read failure so a click or text submission is never replayed twice.
  async fn rpc_input(&self, req: &Value) -> Result<Value, String> {
    let mut guard = self.conn.lock().await;
    if guard.is_none() {
      *guard = Some(self.spawn()?);
    }
    let res = self
      .rpc_once(guard.as_mut().expect("just spawned"), req)
      .await;
    if res.is_err()
      && let Some(conn) = guard.take()
    {
      conn.terminate().await;
    }
    res
  }

  async fn rpc_once(&self, conn: &mut ChildConn, req: &Value) -> Result<Value, String> {
    let mut line = serde_json::to_string(req).map_err(|e| e.to_string())?;
    line.push('\n');
    tokio::time::timeout(RPC_TIMEOUT, async {
      conn
        .stdin
        .write_all(line.as_bytes())
        .await
        .map_err(|e| format!("provider {} write: {e}", self.name))?;
      conn
        .stdin
        .flush()
        .await
        .map_err(|e| format!("provider {} flush: {e}", self.name))?;
      let mut resp = String::new();
      let n = conn
        .stdout
        .read_line(&mut resp)
        .await
        .map_err(|e| format!("provider {} read: {e}", self.name))?;
      if n == 0 {
        return Err(format!("provider {} closed stdout", self.name));
      }
      let v: Value = serde_json::from_str(resp.trim())
        .map_err(|e| format!("provider {} invalid JSON: {e}", self.name))?;
      if let Some(err) = v.get("error").and_then(Value::as_str) {
        return Err(err.to_owned());
      }
      Ok(v)
    })
    .await
    .map_err(|_| format!("provider {} timed out", self.name))?
  }

  pub async fn list_targets(&self) -> Result<Vec<ScreenTarget>, String> {
    let v = self.rpc_read(&json!({"op": "list"})).await?;
    let arr = v
      .get("targets")
      .and_then(Value::as_array)
      .ok_or_else(|| format!("provider {} missing targets array", self.name))?;
    let prefix = self.prefix();
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
      let id = item
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| "target missing id".to_string())?;
      let title = item
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or(id)
        .to_owned();
      let kind = item
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("surface")
        .to_owned();
      let width = item.get("width").and_then(Value::as_u64).unwrap_or(0) as u32;
      let height = item.get("height").and_then(Value::as_u64).unwrap_or(0) as u32;
      let interactive = item
        .get("interactive")
        .and_then(Value::as_bool)
        .unwrap_or(true);
      out.push(ScreenTarget {
        id: format!("{prefix}{id}"),
        title,
        kind,
        width,
        height,
        interactive,
      });
    }
    Ok(out)
  }

  pub async fn capture(
    &self,
    local_id: &str,
    max_width: u32,
    quality: u8,
  ) -> Result<CapturedFrame, String> {
    let v = self
      .rpc_read(&json!({
        "op": "capture",
        "id": local_id,
        "max_width": max_width,
        "quality": quality,
      }))
      .await?;
    let b64 = v
      .get("data_b64")
      .and_then(Value::as_str)
      .ok_or_else(|| format!("provider {} missing data_b64", self.name))?;
    let data = base64::engine::general_purpose::STANDARD
      .decode(b64)
      .map_err(|e| format!("provider {} invalid base64: {e}", self.name))?;
    let codec = match v.get("codec").and_then(Value::as_str).unwrap_or("jpeg") {
      "png" => ScreenCodec::Png,
      "webp" => ScreenCodec::Webp,
      "h264" => ScreenCodec::H264,
      "hevc" => ScreenCodec::Hevc,
      _ => ScreenCodec::Jpeg,
    };
    let width = v.get("width").and_then(Value::as_u64).unwrap_or(0) as u32;
    let height = v.get("height").and_then(Value::as_u64).unwrap_or(0) as u32;
    let encoded_width = v
      .get("encoded_width")
      .and_then(Value::as_u64)
      .unwrap_or(width as u64) as u32;
    let encoded_height = v
      .get("encoded_height")
      .and_then(Value::as_u64)
      .unwrap_or(height as u64) as u32;
    Ok(CapturedFrame {
      width,
      height,
      encoded_width,
      encoded_height,
      codec,
      data,
    })
  }

  pub async fn send_input(&self, local_id: &str, input: &ScreenInput) -> Result<(), String> {
    let _ = self
      .rpc_input(&json!({
        "op": "input",
        "id": local_id,
        "event": input,
      }))
      .await?;
    Ok(())
  }
}

pub(crate) fn build_providers(
  cfg: &BTreeMap<String, DesktopProviderConfig>,
) -> Vec<Arc<ExternalProvider>> {
  cfg
    .iter()
    .map(|(name, c)| Arc::new(ExternalProvider::new(name.clone(), c.clone())))
    .collect()
}
