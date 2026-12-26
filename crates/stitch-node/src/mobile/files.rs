//! App-owned, single-file GGUFs with optional companion projectors. No caller-supplied absolute paths.
use crate::local::{files_dir, manager};
use std::{
  fs,
  path::{Path, PathBuf},
  sync::Mutex,
};
use stitch_local::{
  Manifest, Platform,
  manifest::{dir, valid_name},
};
static CHANGES: Mutex<()> = Mutex::new(());

pub struct Info {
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
fn regular(p: &Path) -> Result<u64, String> {
  let m = p.symlink_metadata().map_err(|e| e.to_string())?;
  if !m.is_file() {
    return Err("Expected a regular file, not a link or directory".into());
  }
  Ok(m.len())
}
fn root(data: &Path) -> Result<(), String> {
  for p in [dir(data), files_dir(data)] {
    if !p.symlink_metadata().is_ok_and(|m| m.is_dir()) {
      return Err("Expected owned local/files directory".into());
    }
  }
  Ok(())
}
fn owned(data: &Path, file: &str) -> Result<PathBuf, String> {
  let Some(id) = file.strip_suffix(".gguf") else {
    return Err("Expected a .gguf file".into());
  };
  if !valid_name(id) || !id.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
    return Err("Expected a staged GGUF basename".into());
  }
  root(data)?;
  Ok(files_dir(data).join(file))
}
fn manifest(data: &Path, name: &str) -> Result<PathBuf, String> {
  if !valid_name(name) {
    return Err("Invalid local model name".into());
  }
  Ok(dir(data).join(format!("{name}.toml")))
}
fn unique(data: &Path, name: &str, p: &Path) -> Result<(), String> {
  for n in Manifest::names(data) {
    if n == name {
      continue;
    }
    if n.eq_ignore_ascii_case(name) {
      return Err("Name already in use".into());
    }
    let other = Manifest::read(data, &n)?;
    if std::iter::once(&other.model)
      .chain(other.mmproj.iter())
      .any(|q| {
        q.to_string_lossy()
          .eq_ignore_ascii_case(&p.to_string_lossy())
      })
    {
      return Err("File already registered".into());
    }
  }
  Ok(())
}
fn check(m: &Manifest) -> Result<u32, String> {
  let h = m.header()?;
  if h.split_count.unwrap_or(1) != 1
    || h.tensors == 0
    || h.kind.as_deref().is_some_and(|k| k != "model")
    || h
      .architecture
      .as_deref()
      .is_none_or(|a| matches!(a, "" | "clip" | "dflash" | "controlvector"))
  {
    return Err("Expected a single-file GGUF language model".into());
  }
  Ok(m.context_window(Some(&h)))
}
pub fn register(data: &Path, name: &str, file: &str, context: u32) -> Result<(), String> {
  register_pair(data, name, file, None, context)
}
pub fn register_pair(
  data: &Path,
  name: &str,
  file: &str,
  mmproj: Option<&str>,
  context: u32,
) -> Result<(), String> {
  let _guard = CHANGES.lock().unwrap();
  let target = manifest(data, name)?;
  let path = owned(data, file)?;
  regular(&path)?;

  if target.try_exists().map_err(|e| e.to_string())? {
    return Err("Name already in use".into());
  }
  unique(data, name, &path)?;
  let mut text = format!("model = 'files/{file}'\n");
  if context != 0 {
    text.push_str(&format!("context = {context}\n"));
  }
  let mut m = Manifest::parse(&text)?;
  if let Some(projector) = mmproj {
    if file.eq_ignore_ascii_case(projector) {
      return Err("Choose two distinct files".into());
    }
    let p = owned(data, projector)?;
    regular(&p)?;
    unique(data, name, &p)?;
    m.mmproj = Some(p);
    text.push_str(&format!("mmproj = 'files/{projector}'\n"));
  }
  m.model = path;
  check(&m)?;
  m.spec(name, Platform::Mobile)?;
  let mut tmp = tempfile::NamedTempFile::new_in(dir(data)).map_err(|e| e.to_string())?;
  std::io::Write::write_all(&mut tmp, text.as_bytes()).map_err(|e| e.to_string())?;
  tmp.persist_noclobber(target).map_err(|e| e.to_string())?;
  Ok(())
}
pub use stitch_local::memory::Estimate;
fn forecast(m: &Manifest, context: u32) -> Result<Estimate, String> {
  regular(&m.model)?;
  if let Some(p) = &m.mmproj {
    regular(p)?;
  }
  check(m)?;
  m.modalities(Platform::Mobile)?;
  stitch_local::memory::estimate(&m.model, m.mmproj.as_deref(), context)
}
pub fn estimate(
  data: &Path,
  file: &str,
  projector: Option<&str>,
  context: u32,
) -> Result<Estimate, String> {
  let mut m = Manifest::parse("model='staged.gguf'")?;
  m.model = owned(data, file)?;
  m.mmproj = projector.map(|p| owned(data, p)).transpose()?;
  forecast(&m, context)
}
pub fn estimate_installed(data: &Path, name: &str, context: u32) -> Result<Estimate, String> {
  root(data)?;
  regular(&manifest(data, name)?)?;
  forecast(&Manifest::read(data, name)?, context)
}
pub fn set_context(data: &Path, name: &str, context: u32) -> Result<(), String> {
  let _guard = CHANGES.lock().unwrap();
  estimate_installed(data, name, context)?;
  let path = manifest(data, name)?;
  let mut table = fs::read_to_string(&path)
    .map_err(|e| e.to_string())?
    .parse::<toml::Table>()
    .map_err(|e| e.to_string())?;
  if context == 0 {
    table.remove("context");
  } else {
    table.insert("context".into(), toml::Value::Integer(context.into()));
  }
  let text = toml::to_string(&table).map_err(|e| e.to_string())?;
  Manifest::parse(&text)?;
  let mut tmp = tempfile::NamedTempFile::new_in(dir(data)).map_err(|e| e.to_string())?;
  std::io::Write::write_all(&mut tmp, text.as_bytes()).map_err(|e| e.to_string())?;
  tmp.persist(path).map_err(|e| e.to_string())?;
  Ok(())
}
pub fn list(data: &Path) -> Vec<Info> {
  Manifest::names(data)
    .into_iter()
    .map(|name| {
      let mut info = Info {
        name,
        bytes: 0,
        projector_bytes: 0,
        vision: false,
        audio: false,
        context: 0,
        requested_context: 0,
        error: None,
        quarantined: false,
      };
      info.error = (|| -> Result<(), String> {
        let m = Manifest::read(data, &info.name)?;
        info.bytes = regular(&m.model)?;
        if let Some(p) = &m.mmproj {
          info.projector_bytes = regular(p)?;
          info.bytes = info.bytes.saturating_add(info.projector_bytes);
          (info.vision, info.audio) = m.modalities(Platform::HERE)?;
        }
        info.requested_context = m.context.unwrap_or(0);
        info.context = forecast(&m, info.requested_context)?.context;
        info.quarantined = manager(data).quarantined(&m.spec(&info.name, Platform::HERE)?.key);
        Ok(())
      })()
      .err();
      info
    })
    .collect()
}
pub fn retry(data: &Path, name: &str) -> Result<(), String> {
  Manifest::read(data, name)?;
  manager(data).retry(name);
  Ok(())
}
pub fn remove(data: &Path, name: &str) -> Result<(), String> {
  let _guard = CHANGES.lock().unwrap();
  root(data)?;
  let target = manifest(data, name)?;
  regular(&target)?;
  let m = Manifest::read(data, name)?;
  let mut paths = Vec::new();
  for candidate in std::iter::once(&m.model).chain(m.mmproj.iter()) {
    let file = candidate
      .file_name()
      .and_then(|f| f.to_str())
      .ok_or("Missing file name")?;
    let path = owned(data, file)?;
    if &path != candidate {
      return Err("Not an app-owned model".into());
    }
    unique(data, name, &path)?;
    match path.symlink_metadata() {
      Ok(_) => {
        regular(&path)?;
        paths.push(path);
      }
      Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
      Err(e) => return Err(e.to_string()),
    }
  }
  // Validate both before removing either. A failed unlink is retryable.
  for path in paths {
    fs::remove_file(path).map_err(|e| e.to_string())?;
  }
  fs::remove_file(target).map_err(|e| e.to_string())?;
  manager(data).retry(name);
  Ok(())
}
