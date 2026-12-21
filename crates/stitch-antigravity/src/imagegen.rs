//! Image generation through Google Antigravity's `agy` CLI (`antigravity/image-generator`):
//! runs a one-shot headless `agy -p` in an isolated scratch directory with a
//! locked-down PreToolUse hook that permits only the built-in `image-generator`
//! subagent and its image tools, then reads back the generated image file(s).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use stitch_providers::images::{
  ASPECT_RATIOS, BACKGROUNDS, Generated, ImageCapabilities, ImageModel, ImageRequest,
};
use stitch_providers::{Error, Result, Usage};
use tokio::process::Command;

use crate::{KIND, Options, errors, hook, random_hex};

/// Model ID (without provider prefix) for Antigravity's built-in image generator.
pub const IMAGE_MODEL: &str = "image-generator";

/// Maximum input reference images accepted by `agy`'s internal image tool.
pub const MAX_INPUT_IMAGES: usize = 3;

/// Time limit for a headless `agy -p` image generation run.
const IMAGE_TIMEOUT: Duration = Duration::from_secs(300);

/// Capabilities of `antigravity/image-generator`.
pub fn image_capabilities() -> ImageCapabilities {
  ImageCapabilities {
    note: "Antigravity quota via agy; generate/edit/transparent/layers; slower, up to 3 input images, no masks/size/upscale/SVG",
    aspect_ratios: ASPECT_RATIOS,
    sizes: &[],
    backgrounds: BACKGROUNDS,
    mask: false,
    tasks: &[],
    max_images: Some(MAX_INPUT_IMAGES),
  }
}

/// Image models advertised by Antigravity.
pub fn image_models() -> Vec<ImageModel> {
  vec![ImageModel {
    id: IMAGE_MODEL.into(),
    capabilities: image_capabilities(),
  }]
}

/// Removes the scratch run directory on drop (return, error, or cancellation).
struct RunDir(PathBuf);

impl Drop for RunDir {
  fn drop(&mut self) {
    let _ = std::fs::remove_dir_all(&self.0);
  }
}

fn protocol(message: impl Into<String>) -> Error {
  Error::Protocol {
    provider: KIND,
    message: message.into(),
  }
}

fn io_error(path: &Path, e: std::io::Error) -> Error {
  protocol(format!("{}: {e}", path.display()))
}

fn now_secs() -> i64 {
  SystemTime::now()
    .duration_since(UNIX_EPOCH)
    .map(|d| d.as_secs() as i64)
    .unwrap_or(0)
}

fn ext_for(media_type: &str) -> &'static str {
  match media_type {
    "image/jpeg" => "jpg",
    "image/webp" => "webp",
    "image/gif" => "gif",
    "image/svg+xml" => "svg",
    _ => "png",
  }
}

fn sniff_media_type(bytes: &[u8], path: &Path) -> Option<&'static str> {
  if bytes.starts_with(b"\x89PNG") {
    Some("image/png")
  } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
    Some("image/jpeg")
  } else if bytes.starts_with(b"GIF8") {
    Some("image/gif")
  } else if bytes.len() > 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
    Some("image/webp")
  } else if path
    .extension()
    .and_then(|e| e.to_str())
    .is_some_and(|e| e.eq_ignore_ascii_case("svg"))
  {
    let head = std::str::from_utf8(&bytes[..bytes.len().min(512)]).ok()?;
    let lower = head.to_ascii_lowercase();
    (lower.contains("<svg") || lower.contains("<?xml")).then_some("image/svg+xml")
  } else {
    None
  }
}

/// Builds the headless prompt sent to `agy -p`.
fn build_prompt(r: &ImageRequest, input_paths: &[PathBuf]) -> String {
  let mut out = String::from(
    "Invoke the `image-generator` subagent immediately with the brief below, wait for its reply, \
     and respond with only the exact absolute file path(s) of the final generated image(s), one \
     per line. Do not invoke any other tool.\n\nBrief:\n",
  );
  out.push_str(&format!("- Prompt: {}\n", r.prompt.trim()));
  if let Some(ratio) = &r.aspect_ratio {
    out.push_str(&format!("- Aspect ratio: {ratio}\n"));
  }
  if let Some(bg) = &r.background {
    match bg.as_str() {
      "transparent" => out.push_str(
        "- Background: transparent (true RGBA PNG with transparent alpha background, no \
         checkerboard or solid backdrop)\n",
      ),
      "opaque" => out.push_str("- Background: opaque (solid background, no transparency)\n"),
      _ => {}
    }
  }
  if !input_paths.is_empty() {
    out.push_str("- Input image(s) to edit or reference (in order):\n");
    for (i, p) in input_paths.iter().enumerate() {
      out.push_str(&format!("  {}. {}\n", i + 1, p.display()));
    }
  }
  out
}

/// Runs `antigravity/image-generator` via headless `agy -p`.
pub(crate) async fn generate(opts: &Options, r: &ImageRequest) -> Result<Generated> {
  if r.model != IMAGE_MODEL {
    return Err(protocol(format!(
      "{} makes no images: use {KIND}/{IMAGE_MODEL}",
      r.model
    )));
  }
  if r.mask.is_some() {
    return Err(protocol(format!(
      "{KIND}/{IMAGE_MODEL} does not support `mask`"
    )));
  }
  if let Some(task) = &r.task {
    return Err(protocol(format!(
      "{KIND}/{IMAGE_MODEL} does not support `task` \"{task}\""
    )));
  }
  if let Some(size) = &r.size {
    return Err(protocol(format!(
      "{KIND}/{IMAGE_MODEL} does not support `size` \"{size}\""
    )));
  }
  if r.images.len() > MAX_INPUT_IMAGES {
    return Err(protocol(format!(
      "{KIND}/{IMAGE_MODEL} accepts at most {MAX_INPUT_IMAGES} input images (got {})",
      r.images.len()
    )));
  }
  if r.prompt.trim().is_empty() {
    return Err(protocol("prompt is required"));
  }

  let run_path = opts
    .dir
    .join("images")
    .join(format!("run-{}", random_hex(8)));
  let _guard = RunDir(run_path.clone());
  let work = run_path.join("work");
  let home = run_path.join("home");
  let cli = home.join(".gemini/antigravity-cli");
  let brain = cli.join("brain");
  let config = home.join(".gemini/config");
  for d in [&work, &cli, &brain, &config] {
    std::fs::create_dir_all(d).map_err(|e| io_error(d, e))?;
  }

  // The sign-in: the token file when agy wrote one, the Keychains on macOS.
  if opts.token.is_file() {
    let token_link = cli.join("antigravity-oauth-token");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&opts.token, &token_link).map_err(|e| io_error(&token_link, e))?;
    #[cfg(not(unix))]
    std::fs::copy(&opts.token, &token_link).map_err(|e| io_error(&token_link, e))?;
  }
  crate::link_keychains(opts, &home)?;

  let settings = serde_json::to_vec_pretty(&json!({"trustedWorkspaces": [&work]}))
    .map_err(|e| protocol(e.to_string()))?;
  std::fs::write(cli.join("settings.json"), settings)
    .map_err(|e| io_error(&cli.join("settings.json"), e))?;

  let hooks = serde_json::to_vec_pretty(&json!({
    "stitch-gate": {
      "PreToolUse": [{
        "matcher": "*",
        "hooks": [{"type": "command", "command": opts.hook, "timeout": 10}]
      }]
    }
  }))
  .map_err(|e| protocol(e.to_string()))?;
  std::fs::write(config.join("hooks.json"), hooks)
    .map_err(|e| io_error(&config.join("hooks.json"), e))?;

  std::fs::write(config.join("mcp_config.json"), b"{}\n")
    .map_err(|e| io_error(&config.join("mcp_config.json"), e))?;

  let mut input_paths = Vec::with_capacity(r.images.len());
  let mut input_set = HashSet::new();
  for (i, (media_type, bytes)) in r.images.iter().enumerate() {
    let ext = ext_for(media_type);
    let path = work.join(format!("input_{}.{ext}", i + 1));
    std::fs::write(&path, bytes).map_err(|e| io_error(&path, e))?;
    let canon = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
    input_set.insert(canon.clone());
    input_paths.push(canon);
  }

  let prompt = build_prompt(r, &input_paths);
  let mut cmd = Command::new(&opts.program);
  cmd
    .args([
      "--effort",
      "low",
      "--dangerously-skip-permissions",
      "--disable-slash-commands",
      "--output-format",
      "stream-json",
      "-p",
      &prompt,
    ])
    .current_dir(&work)
    .env("HOME", &home)
    .env(hook::IMAGE_DIR_ENV, &run_path)
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true);
  for (k, v) in &opts.env {
    cmd.env(k, v);
  }
  let child = cmd
    .spawn()
    .map_err(|e| protocol(format!("could not start {}: {e}", opts.program.display())))?;

  let out = tokio::time::timeout(IMAGE_TIMEOUT, child.wait_with_output())
    .await
    .map_err(|_| protocol(format!("{KIND}/{IMAGE_MODEL} timed out after 5 minutes")))?
    .map_err(|e| protocol(format!("waiting for agy failed: {e}")))?;

  let stdout = String::from_utf8_lossy(&out.stdout);
  let stderr = String::from_utf8_lossy(&out.stderr);
  let parsed = parse_stream(&stdout);

  if let Some(err_text) = &parsed.error {
    if let Some(e) = errors::backend_error(err_text, now_secs()) {
      return Err(e);
    }
    return Err(Error::Api {
      provider: KIND,
      status: 500,
      kind: "image_error".into(),
      message: err_text.clone(),
    });
  }

  if !out.status.success() && parsed.status.as_deref() != Some("SUCCESS") {
    let detail = if !stderr.trim().is_empty() {
      stderr.trim().to_owned()
    } else if !parsed.response.trim().is_empty() {
      parsed.response.trim().to_owned()
    } else {
      format!("agy exited with {}", out.status)
    };
    if let Some(e) = errors::backend_error(&detail, now_secs()) {
      return Err(e);
    }
    return Err(protocol(format!("agy failed: {detail}")));
  }

  if let Some(e) = errors::backend_error(&parsed.response, now_secs()) {
    return Err(e);
  }

  let run_root = std::fs::canonicalize(&run_path).unwrap_or_else(|_| run_path.clone());
  let mut found = extract_paths(&parsed.response, &run_path, &run_root, &input_set);
  if found.is_empty() && parsed.status.as_deref() == Some("SUCCESS") {
    found = fallback_scan(
      &brain,
      parsed.conversation_id.as_deref(),
      &work,
      &run_root,
      &input_set,
    );
  }

  let mut images = Vec::new();
  for path in found {
    if let Ok(bytes) = std::fs::read(&path)
      && let Some(media_type) = sniff_media_type(&bytes, &path)
    {
      images.push((media_type.to_owned(), bytes));
    }
  }

  let text = if images.is_empty() {
    parsed.response.trim().to_owned()
  } else {
    String::new()
  };

  Ok(Generated {
    model: IMAGE_MODEL.into(),
    images,
    text,
    usage: parsed.usage,
  })
}

#[derive(Default)]
struct StreamParsed {
  conversation_id: Option<String>,
  status: Option<String>,
  response: String,
  error: Option<String>,
  usage: Usage,
}

fn parse_stream(stdout: &str) -> StreamParsed {
  let mut out = StreamParsed::default();
  for line in stdout.lines() {
    let line = line.trim();
    if line.is_empty() {
      continue;
    }
    let Ok(v) = serde_json::from_str::<Value>(line) else {
      continue;
    };
    match v.get("event").and_then(Value::as_str) {
      Some("init") => {
        if let Some(id) = v.get("conversation_id").and_then(Value::as_str)
          && !id.is_empty()
        {
          out.conversation_id = Some(id.to_owned());
        }
      }
      Some("result") => {
        if let Some(res) = v.get("result") {
          if let Some(id) = res.get("conversation_id").and_then(Value::as_str)
            && !id.is_empty()
          {
            out.conversation_id = Some(id.to_owned());
          }
          if let Some(st) = res.get("status").and_then(Value::as_str) {
            out.status = Some(st.to_owned());
          }
          if let Some(resp) = res.get("response").and_then(Value::as_str) {
            out.response = resp.to_owned();
          }
          if let Some(err) = res.get("error").and_then(Value::as_str)
            && !err.trim().is_empty()
          {
            out.error = Some(err.trim().to_owned());
          }
          if let Some(u) = res.get("usage") {
            out.usage = Usage {
              input_tokens: u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0),
              output_tokens: u.get("output_tokens").and_then(Value::as_u64).unwrap_or(0),
              cache_read_tokens: u
                .get("cache_read_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0),
              ..Usage::default()
            };
          }
        }
      }
      _ => {}
    }
  }
  out
}

fn is_system_generated(path: &Path) -> bool {
  path
    .components()
    .any(|c| c.as_os_str() == ".system_generated")
}

fn has_image_ext(path: &Path) -> bool {
  path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
    matches!(
      e.to_ascii_lowercase().as_str(),
      "png" | "jpg" | "jpeg" | "webp" | "gif" | "svg"
    )
  })
}

fn accept_candidate(
  raw: &str,
  run_root: &Path,
  input_set: &HashSet<PathBuf>,
  seen: &mut HashSet<PathBuf>,
) -> Option<PathBuf> {
  let trimmed = raw
    .trim()
    .strip_prefix("file://")
    .unwrap_or(raw.trim())
    .trim_end_matches(['.', ',', ';', ':', ')', ']', '`', '"', '\'']);
  let p = Path::new(trimmed);
  if !has_image_ext(p) {
    return None;
  }
  let canon = std::fs::canonicalize(p).ok()?;
  if !canon.is_file()
    || !canon.starts_with(run_root)
    || input_set.contains(&canon)
    || is_system_generated(&canon)
  {
    return None;
  }
  seen.insert(canon.clone()).then_some(canon)
}

/// Extracts valid output image paths mentioned in `response`, in order and
/// deduplicated, confined to `run_root` and excluding inputs and internal logs.
fn extract_paths(
  response: &str,
  run_raw: &Path,
  run_root: &Path,
  input_set: &HashSet<PathBuf>,
) -> Vec<PathBuf> {
  let mut out = Vec::new();
  let mut seen = HashSet::new();
  let mut prefixes = vec![run_root.to_string_lossy().into_owned()];
  let raw_str = run_raw.to_string_lossy().into_owned();
  if raw_str != prefixes[0] {
    prefixes.push(raw_str);
  }
  for prefix in &prefixes {
    if prefix.is_empty() {
      continue;
    }
    let mut start = 0;
    while let Some(rel) = response[start..].find(prefix.as_str()) {
      let at = start + rel;
      let rest = &response[at..];
      let end = rest
        .find(['\n', '\r', '`', '"', '\'', ')', ']', '>', '<'])
        .unwrap_or(rest.len());
      let slice = &rest[..end];
      // First try the whole slice (handles spaces in filenames), then first whitespace token.
      if let Some(p) = accept_candidate(slice, run_root, input_set, &mut seen) {
        out.push(p);
      } else if let Some(tok) = slice.split_whitespace().next()
        && let Some(p) = accept_candidate(tok, run_root, input_set, &mut seen)
      {
        out.push(p);
      }
      start = at + prefix.len();
    }
  }
  out
}

/// Fallback when the outer agent omitted file paths: check direct image files
/// written in `brain/<conversation_id>/`, `work/`, or any subagent folder in `brain/`.
fn fallback_scan(
  brain: &Path,
  conversation_id: Option<&str>,
  work: &Path,
  run_root: &Path,
  input_set: &HashSet<PathBuf>,
) -> Vec<PathBuf> {
  let mut dirs = Vec::new();
  if let Some(id) = conversation_id
    && !id.is_empty()
  {
    dirs.push(brain.join(id));
  }
  dirs.push(work.to_path_buf());
  if let Ok(rd) = std::fs::read_dir(brain) {
    let mut extra: Vec<PathBuf> = rd
      .filter_map(|e| e.ok().map(|e| e.path()))
      .filter(|p| {
        p.is_dir()
          && !p
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with('.'))
          && !dirs.contains(p)
      })
      .collect();
    extra.sort();
    dirs.extend(extra);
  }
  let mut seen = HashSet::new();
  let mut out = Vec::new();
  for dir in dirs {
    let Ok(rd) = std::fs::read_dir(&dir) else {
      continue;
    };
    let mut entries: Vec<PathBuf> = rd
      .filter_map(|e| e.ok().map(|e| e.path()))
      .filter(|p| {
        !p.file_name()
          .and_then(|n| n.to_str())
          .is_some_and(|n| n.starts_with('.'))
      })
      .collect();
    entries.sort();
    for p in entries {
      if let Some(canon) = accept_candidate(&p.to_string_lossy(), run_root, input_set, &mut seen) {
        out.push(canon);
      }
    }
  }
  out
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn extract_paths_deduplicates_and_excludes_inputs_and_system_generated() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let work = root.join("work");
    let brain = root.join("home/.gemini/antigravity-cli/brain/conv1");
    let sys = brain.join(".system_generated/logs/media");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::create_dir_all(&sys).unwrap();

    let input = work.join("input_1.png");
    let out1 = brain.join("leaf_123.png");
    let out2 = brain.join("layer 2.png");
    let media = sys.join("step_2_media_0.png");
    for f in [&input, &out1, &out2, &media] {
      std::fs::write(f, b"\x89PNG\r\n\x1a\n").unwrap();
    }
    let inputs = HashSet::from([input.clone()]);
    let text = format!(
      "Input was `{}`.\nOutput:\n`{}` ([leaf](file://{}))\n{}\nLogged: {}\n",
      input.display(),
      out1.display(),
      out1.display(),
      out2.display(),
      media.display(),
    );
    let found = extract_paths(&text, dir.path(), &root, &inputs);
    assert_eq!(found, vec![out1, out2]);
  }

  #[test]
  fn fallback_scan_ignores_inputs_and_system_generated() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let work = root.join("work");
    let brain = root.join("home/.gemini/antigravity-cli/brain");
    let conv = brain.join("conv1");
    let sys = conv.join(".system_generated");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::create_dir_all(&sys).unwrap();

    let input = work.join("input_1.png");
    let out = conv.join("result_1.png");
    let internal = sys.join("media.png");
    for f in [&input, &out, &internal] {
      std::fs::write(f, b"\x89PNG\r\n\x1a\n").unwrap();
    }
    let inputs = HashSet::from([input]);
    let found = fallback_scan(&brain, Some("conv1"), &work, &root, &inputs);
    assert_eq!(found, vec![out]);
  }
}
