//! The Linux shell plugin's files (design §2.32): an external plugin,
//! fetched with consent. Nothing is downloaded until the user installs it
//! (the app's Settings, as memory's model: `install`, `uninstall`,
//! `installed`); the files are `plugin.toml`'s, each checked against its
//! size and SHA-256, into `<data>/plugins/linux-guest/<version>/`.
//!
//! A download resumes where it stopped (a `.partial` beside, continued
//! with a Range request) and is tried again a few times; a file whose hash
//! is wrong is dropped and fetched again once.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;

/// The plugin as pinned (`plugin.toml`).
#[derive(Clone, Debug, Deserialize)]
pub struct Manifest {
  pub name: String,
  pub version: String,
  /// What it is, for the consent dialog.
  pub summary: String,
  #[serde(rename = "source")]
  pub sources: Vec<Source>,
  #[serde(rename = "file")]
  pub files: Vec<File>,
}

/// A project the plugin is made of: where its source is, its license.
#[derive(Clone, Debug, Deserialize)]
pub struct Source {
  pub name: String,
  pub about: String,
  pub url: String,
  pub license: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct File {
  pub name: String,
  pub url: String,
  pub size: u64,
  pub sha256: String,
  pub unpack: String,
  #[serde(default)]
  pub unpacked_size: Option<u64>,
  #[serde(default)]
  pub unpacked_sha256: Option<String>,
}

impl Manifest {
  /// What it downloads, in bytes.
  pub fn download_size(&self) -> u64 {
    self.files.iter().map(|f| f.size).sum()
  }
}

/// The pinned manifest.
pub fn manifest() -> &'static Manifest {
  static M: std::sync::OnceLock<Manifest> = std::sync::OnceLock::new();
  M.get_or_init(|| toml::from_str(include_str!("plugin.toml")).expect("plugin.toml"))
}

/// Where its files are: the SDK's browser files, and the tool image.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Assets {
  pub sdk: PathBuf,
  pub image: PathBuf,
}

impl Assets {
  /// A directory laid out as `just guest-assets` writes it (`sdk/` and one
  /// `*.erofs`), or as an install does (`sdk/`, `image.erofs`).
  pub fn in_dir(dir: &Path) -> Option<Assets> {
    let sdk = dir.join("sdk");
    if !sdk.join("web.mjs").is_file() {
      return None;
    }
    let image = dir.join("image.erofs");
    let image = if image.is_file() {
      image
    } else {
      std::fs::read_dir(dir)
        .ok()?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|e| e == "erofs") && p.is_file())?
    };
    Some(Assets { sdk, image })
  }
}

fn plugin_dir(data: &Path) -> PathBuf {
  data.join("plugins").join("linux-guest")
}

fn version_dir(data: &Path) -> PathBuf {
  plugin_dir(data).join(&manifest().version)
}

const INSTALLED: &str = "installed.toml";

/// The installed copy, when the pinned version is installed.
pub fn installed_assets(data: &Path) -> Option<Assets> {
  let dir = version_dir(data);
  if !dir.join(INSTALLED).is_file() {
    return None;
  }
  Assets::in_dir(&dir)
}

/// Whether the plugin is installed (the pinned version).
pub fn installed(data: &Path) -> bool {
  installed_assets(data).is_some()
}

/// Its size on disk once installed.
pub fn installed_size() -> u64 {
  manifest()
    .files
    .iter()
    .map(|f| f.unpacked_size.unwrap_or(f.size * 3))
    .sum()
}

fn err(what: impl std::fmt::Display) -> crate::Error {
  crate::Error::Config(format!("the Linux shell plugin: {what}"))
}

fn sha256_of(path: &Path) -> std::io::Result<String> {
  let mut f = std::fs::File::open(path)?;
  let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
  let mut buf = vec![0u8; 1 << 20];
  loop {
    let n = f.read(&mut buf)?;
    if n == 0 {
      break;
    }
    ctx.update(&buf[..n]);
  }
  Ok(
    ctx
      .finish()
      .as_ref()
      .iter()
      .map(|b| format!("{b:02x}"))
      .collect(),
  )
}

/// Downloads `file` into `partial`, resuming what is there; progress as
/// bytes of the file.
async fn fetch(
  http: &reqwest::Client,
  file: &File,
  partial: &Path,
  progress: &mut (dyn FnMut(&str, u64, u64) + Send),
) -> Result<(), String> {
  let mut have = std::fs::metadata(partial).map(|m| m.len()).unwrap_or(0);
  if have > file.size {
    let _ = std::fs::remove_file(partial);
    have = 0;
  }
  if have == file.size {
    return Ok(());
  }
  let mut req = http.get(&file.url);
  if have > 0 {
    req = req.header("Range", format!("bytes={have}-"));
  }
  let mut resp = req.send().await.map_err(|e| e.to_string())?;
  let status = resp.status().as_u16();
  let mut out = match status {
    206 if have > 0 => std::fs::OpenOptions::new()
      .append(true)
      .open(partial)
      .map_err(|e| e.to_string())?,
    200 => {
      have = 0;
      std::fs::File::create(partial).map_err(|e| e.to_string())?
    }
    s => return Err(format!("{}: HTTP {s}", file.url)),
  };
  progress(&file.name, have, file.size);
  while let Some(chunk) = resp.chunk().await.map_err(|e| e.to_string())? {
    out.write_all(&chunk).map_err(|e| e.to_string())?;
    have += chunk.len() as u64;
    if have > file.size {
      return Err(format!("{}: longer than its {} bytes", file.url, file.size));
    }
    progress(&file.name, have, file.size);
  }
  out.flush().map_err(|e| e.to_string())?;
  if have != file.size {
    return Err(format!(
      "{}: cut off at {have} of {} bytes",
      file.url, file.size
    ));
  }
  Ok(())
}

/// Unpacks a checked download into `dir`.
fn unpack(file: &File, from: &Path, dir: &Path) -> Result<(), String> {
  let gz = flate2::read::GzDecoder::new(std::fs::File::open(from).map_err(|e| e.to_string())?);
  match file.unpack.as_str() {
    "npm" => {
      let sdk = dir.join("sdk");
      let _ = std::fs::remove_dir_all(&sdk);
      let mut archive = tar::Archive::new(gz);
      for entry in archive.entries().map_err(|e| e.to_string())? {
        let mut entry = entry.map_err(|e| e.to_string())?;
        if !entry.header().entry_type().is_file() {
          continue;
        }
        let path = entry.path().map_err(|e| e.to_string())?.into_owned();
        let Ok(rel) = path.strip_prefix("package/dist") else {
          continue;
        };
        let name = rel.to_string_lossy();
        // The browser's files only.
        if name.ends_with(".d.mts")
          || matches!(
            name.as_ref(),
            "node.mjs" | "cli.mjs" | "_chunks/node.mjs" | "_chunks/cli-imports.mjs"
          )
        {
          continue;
        }
        if rel
          .components()
          .any(|c| !matches!(c, std::path::Component::Normal(_)))
        {
          return Err(format!(
            "{}: an entry outside it: {}",
            file.url,
            path.display()
          ));
        }
        let to = sdk.join(rel);
        if let Some(p) = to.parent() {
          std::fs::create_dir_all(p).map_err(|e| e.to_string())?;
        }
        let mut out = std::fs::File::create(&to).map_err(|e| e.to_string())?;
        std::io::copy(&mut entry, &mut out).map_err(|e| e.to_string())?;
      }
      if !sdk.join("web.mjs").is_file() {
        return Err(format!("{}: no dist/web.mjs in it", file.url));
      }
      Ok(())
    }
    "gzip" => {
      let to = dir.join(format!("{}.erofs", file.name));
      let tmp = to.with_extension("unpacking");
      let mut out = std::fs::File::create(&tmp).map_err(|e| e.to_string())?;
      let mut gz = gz;
      std::io::copy(&mut gz, &mut out).map_err(|e| e.to_string())?;
      out.sync_all().map_err(|e| e.to_string())?;
      if let Some(want) = &file.unpacked_sha256 {
        let got = sha256_of(&tmp).map_err(|e| e.to_string())?;
        if &got != want {
          let _ = std::fs::remove_file(&tmp);
          return Err(format!(
            "{}: unpacked, sha256 {got}, pinned {want}",
            file.url
          ));
        }
      }
      std::fs::rename(&tmp, &to).map_err(|e| e.to_string())
    }
    other => Err(format!("{}: unpack `{other}`?", file.url)),
  }
}

/// Downloads and installs the plugin (the user agreed to it): each file
/// fetched (resumed, tried again), checked, unpacked; older versions
/// removed. `progress(file, got, total)` as each one downloads.
pub async fn install(
  data: &Path,
  progress: impl FnMut(&str, u64, u64) + Send,
) -> crate::Result<Assets> {
  install_with(data, None, progress).await
}

/// Installs the plugin from a directory holding its pinned files as they
/// download (each named as its URL's last part: `just guest-assets`'
/// output has them), each checked against its size and SHA-256 as a
/// download is; nothing is fetched.
pub async fn install_from(
  data: &Path,
  from: &Path,
  progress: impl FnMut(&str, u64, u64) + Send,
) -> crate::Result<Assets> {
  install_with(data, Some(from), progress).await
}

/// A pinned file's name as it downloads (its URL's last part).
pub fn file_name(file: &File) -> &str {
  file.url.rsplit('/').next().unwrap_or(&file.name)
}

async fn install_with(
  data: &Path,
  from: Option<&Path>,
  mut progress: impl FnMut(&str, u64, u64) + Send,
) -> crate::Result<Assets> {
  if let Some(a) = installed_assets(data) {
    return Ok(a);
  }
  let m = manifest();
  let dir = version_dir(data);
  let downloads = plugin_dir(data).join("download");
  std::fs::create_dir_all(&dir).map_err(crate::Error::io(dir.display()))?;
  std::fs::create_dir_all(&downloads).map_err(crate::Error::io(downloads.display()))?;
  let http = crate::web::http_client();
  for file in &m.files {
    if let Some(from) = from {
      let local = from.join(file_name(file));
      let size = std::fs::metadata(&local)
        .map_err(|e| err(format!("{}: {e}", local.display())))?
        .len();
      if size != file.size {
        return Err(err(format!(
          "{}: {size} bytes, pinned {}",
          local.display(),
          file.size
        )));
      }
      progress(&file.name, 0, file.size);
      let p = local.clone();
      let got = tokio::task::spawn_blocking(move || sha256_of(&p))
        .await
        .map_err(err)?
        .map_err(err)?;
      if got != file.sha256 {
        return Err(err(format!(
          "{}: sha256 {got}, pinned {}",
          local.display(),
          file.sha256
        )));
      }
      progress(&file.name, file.size, file.size);
      let (f, d) = (file.clone(), dir.clone());
      tokio::task::spawn_blocking(move || unpack(&f, &local, &d))
        .await
        .map_err(err)?
        .map_err(err)?;
      continue;
    }
    let partial = downloads.join(format!("{}-{}.partial", file.name, &file.sha256[..16]));
    let mut last = String::new();
    let mut ok = false;
    let mut refetched = false;
    for attempt in 0..5u32 {
      if attempt > 0 {
        tokio::time::sleep(Duration::from_secs(u64::from(attempt).min(4))).await;
      }
      match fetch(&http, file, &partial, &mut progress).await {
        Ok(()) => {}
        Err(e) => {
          last = e;
          continue;
        }
      }
      let p = partial.clone();
      let got = tokio::task::spawn_blocking(move || sha256_of(&p))
        .await
        .map_err(err)?
        .map_err(err)?;
      if got == file.sha256 {
        ok = true;
        break;
      }
      let _ = std::fs::remove_file(&partial);
      last = format!("{}: sha256 {got}, pinned {}", file.url, file.sha256);
      if refetched {
        break;
      }
      refetched = true;
    }
    if !ok {
      return Err(err(last));
    }
    let (f, p, d) = (file.clone(), partial.clone(), dir.clone());
    tokio::task::spawn_blocking(move || unpack(&f, &p, &d))
      .await
      .map_err(err)?
      .map_err(err)?;
  }
  std::fs::write(dir.join(INSTALLED), format!("version = {:?}\n", m.version))
    .map_err(crate::Error::io(dir.display()))?;
  let _ = std::fs::remove_dir_all(&downloads);
  // Older versions go.
  if let Ok(rd) = std::fs::read_dir(plugin_dir(data)) {
    for e in rd.filter_map(Result::ok) {
      if e.path() != dir {
        let _ = std::fs::remove_dir_all(e.path());
      }
    }
  }
  installed_assets(data).ok_or_else(|| err("installed, but its files are not all there"))
}

/// Removes the plugin's files (every version, and partial downloads).
pub fn uninstall(data: &Path) -> crate::Result<()> {
  let dir = plugin_dir(data);
  match std::fs::remove_dir_all(&dir) {
    Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(crate::Error::io(dir.display())(e)),
    _ => Ok(()),
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn the_manifest_pins_every_file_and_says_where_from() {
    let m = manifest();
    assert!(!m.summary.is_empty());
    assert!(m.sources.iter().any(|s| s.license.contains("GPL-2.0")));
    assert!(m.sources.iter().any(|s| s.license.contains("MIT")));
    for f in &m.files {
      assert!(f.url.starts_with("https://"), "{}", f.url);
      assert_eq!(f.sha256.len(), 64);
      assert!(f.size > 0);
    }
    assert!(m.files.iter().any(|f| f.unpack == "npm"));
    assert!(m.files.iter().any(|f| f.unpack == "gzip"));
  }

  /// A server of a file that cuts off once, then serves Range requests.
  async fn flaky(body: Vec<u8>) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
      let mut first = true;
      loop {
        let Ok((mut s, _)) = l.accept().await else {
          return;
        };
        let mut req = vec![0u8; 4096];
        let n = s.read(&mut req).await.unwrap_or(0);
        let req = String::from_utf8_lossy(&req[..n]).to_lowercase();
        let from = req
          .lines()
          .find_map(|l| l.strip_prefix("range: bytes="))
          .and_then(|r| r.trim_end_matches('-').trim().parse::<usize>().ok());
        let (status, part) = match from {
          Some(f) => ("206 Partial Content", &body[f..]),
          None => ("200 OK", &body[..]),
        };
        let head = format!(
          "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
          part.len()
        );
        let _ = s.write_all(head.as_bytes()).await;
        if first {
          // Half of it, then the connection drops.
          first = false;
          let _ = s.write_all(&part[..part.len() / 2]).await;
        } else {
          let _ = s.write_all(part).await;
        }
      }
    });
    format!("http://{addr}/f")
  }

  #[tokio::test]
  async fn a_cut_download_resumes_with_a_range() {
    let body: Vec<u8> = (0..100_000u32).map(|i| (i % 251) as u8).collect();
    let url = flaky(body.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let partial = dir.path().join("f.partial");
    let file = File {
      name: "f".into(),
      url,
      size: body.len() as u64,
      sha256: String::new(),
      unpack: "gzip".into(),
      unpacked_size: None,
      unpacked_sha256: None,
    };
    let http = crate::web::http_client();
    let mut seen = Vec::new();
    let mut progress = |_: &str, got: u64, _: u64| seen.push(got);
    assert!(fetch(&http, &file, &partial, &mut progress).await.is_err());
    let half = std::fs::metadata(&partial).unwrap().len();
    assert_eq!(half, body.len() as u64 / 2);
    fetch(&http, &file, &partial, &mut progress).await.unwrap();
    assert_eq!(std::fs::read(&partial).unwrap(), body);
    // The second started where the first stopped.
    assert!(seen.contains(&half));
    assert_eq!(seen.last(), Some(&(body.len() as u64)));
  }

  /// From `just guest-assets`' output (the pinned downloads beside its
  /// build), checked as downloads are; skipped without it.
  #[tokio::test]
  async fn it_installs_from_a_directory_of_its_pinned_files() {
    let Some(from) = std::env::var_os("STITCH_GUEST_ASSETS")
      .map(PathBuf::from)
      .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache/stitch/guest")))
      .filter(|d| {
        manifest()
          .files
          .iter()
          .all(|f| d.join(file_name(f)).is_file())
      })
    else {
      eprintln!("no pinned plugin files (run `just guest-assets`): skipped");
      return;
    };
    let data = tempfile::tempdir().unwrap();
    // A file that is not the pinned one is refused.
    let bad = tempfile::tempdir().unwrap();
    for f in &manifest().files {
      std::fs::write(bad.path().join(file_name(f)), b"not it").unwrap();
    }
    let e = install_from(data.path(), bad.path(), |_, _, _| {})
      .await
      .unwrap_err();
    assert!(e.to_string().contains("pinned"), "{e}");
    assert!(!installed(data.path()));
    let started = std::time::Instant::now();
    let a = install_from(data.path(), &from, |_, _, _| {})
      .await
      .unwrap();
    eprintln!(
      "installed from {} in {} ms",
      from.display(),
      started.elapsed().as_millis()
    );
    assert!(installed(data.path()));
    assert!(a.sdk.join("web.mjs").is_file() && a.image.is_file());
    uninstall(data.path()).unwrap();
    assert!(!installed(data.path()));
  }

  #[test]
  fn a_recipe_s_output_is_assets_too() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(Assets::in_dir(dir.path()), None);
    std::fs::create_dir_all(dir.path().join("sdk")).unwrap();
    std::fs::write(dir.path().join("sdk/web.mjs"), "").unwrap();
    std::fs::write(dir.path().join("alpine-x.erofs"), "").unwrap();
    assert_eq!(
      Assets::in_dir(dir.path()),
      Some(Assets {
        sdk: dir.path().join("sdk"),
        image: dir.path().join("alpine-x.erofs"),
      })
    );
    let data = tempfile::tempdir().unwrap();
    assert!(!installed(data.path()));
    uninstall(data.path()).unwrap();
  }
}
