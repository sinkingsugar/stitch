//! PATH adapter. Cargo, not the node, resolves the actual workspace in the
//! calling shell's cwd, environment and sandbox. Never parse shell input.
use super::*;
use serde_json::{Value, json};
use std::os::unix::process::CommandExt;
use std::{
  env,
  ffi::OsString,
  path::{Path, PathBuf},
  process::{Command, ExitCode},
};

fn override_in(dir: &Path) -> bool {
  ["config", "config.toml"].iter().any(|name| {
    let path = dir.join(name);
    match std::fs::read_to_string(path) {
      Ok(text) => toml::from_str::<toml::Table>(&text).map_or(true, |t| {
        t.get("include").is_some_and(|inc| {
          !inc.as_array().is_some_and(|items| {
            items.iter().all(|item| {
              item.get("optional").and_then(toml::Value::as_bool) == Some(true)
                && item
                  .get("path")
                  .and_then(toml::Value::as_str)
                  .is_some_and(|p| matches!(dir.join(p).try_exists(), Ok(false)))
            })
          })
        }) || t
          .get("build")
          .is_some_and(|b| b.get("target-dir").is_some() || b.get("build-dir").is_some())
          || t.get("env").is_some_and(|v| {
            v.get("CARGO_BUILD_BUILD_DIR").is_some() || v.get("CARGO_TARGET_DIR").is_some()
          })
      }),
      Err(e) => e.kind() != std::io::ErrorKind::NotFound,
    }
  })
}
fn eligible(args: &[OsString]) -> bool {
  matches!(
    args.first().and_then(|a| a.to_str()),
    Some("build" | "check" | "test")
  ) && !args.iter().take_while(|a| *a != "--").any(|a| {
    let a = a.to_string_lossy();
    [
      "--config",
      "--target-dir",
      "--build-dir",
      "--manifest-path",
      "--help",
      "-h",
      "-Z",
      "-C",
    ]
    .iter()
    .any(|p| a.starts_with(p))
  })
}
fn workspace(cargo: &Path, path: &OsString, args: &[OsString]) -> Option<String> {
  if !eligible(args)
    || [
      "CARGO_BUILD_BUILD_DIR",
      "CARGO_TARGET_DIR",
      "CARGO_BUILD_TARGET_DIR",
    ]
    .iter()
    .any(|k| env::var_os(k).is_some())
  {
    return None;
  }
  let cwd = env::current_dir().ok()?;
  let home = env::var_os("CARGO_HOME")
    .map(PathBuf::from)
    .or_else(|| env::var_os("HOME").map(|h| PathBuf::from(h).join(".cargo")))?;
  if override_in(&home) || cwd.ancestors().any(|p| override_in(&p.join(".cargo"))) {
    return None;
  }
  let found = Command::new(cargo)
    .env("PATH", path)
    .args(["locate-project", "--workspace", "--message-format", "plain"])
    .output()
    .ok()?;
  if !found.status.success() {
    return None;
  }
  let manifest = String::from_utf8(found.stdout).ok()?;
  let root = Path::new(manifest.trim_end())
    .parent()?
    .canonicalize()
    .ok()?;
  Some(
    blake3::hash(root.as_os_str().as_encoded_bytes())
      .to_hex()
      .to_string(),
  )
}
pub(crate) fn main() -> Result<ExitCode> {
  let args = env::args_os().skip(1).collect::<Vec<_>>();
  let exe = env::current_exe()?.canonicalize()?;
  let paths = env::split_paths(&env::var_os("PATH").ok_or("missing PATH")?)
    .filter(|p| p.join("cargo").canonicalize().ok().as_ref() != Some(&exe))
    .collect::<Vec<_>>();
  let path = env::join_paths(&paths)?;
  let cargo = paths
    .iter()
    .map(|p| p.join("cargo"))
    .find(|p| p.is_file())
    .ok_or("no real cargo on PATH")?;
  let mut cmd = Command::new(&cargo);
  cmd
    .args(&args)
    .env("PATH", &path)
    .env_remove("STITCH_CARGO_SCOPE");
  let scope = env::var("STITCH_CARGO_SCOPE").unwrap_or_default();
  let Some(key) = workspace(&cargo, &path, &args).filter(|k| scope == "dynamic" || scope == *k)
  else {
    return Err(cmd.exec().into());
  };
  let data = PathBuf::from(env::var_os("STITCH_DATA").ok_or("missing node data")?);
  let rt = crate::runtime()?;
  let mut client = rt.block_on(Client::connect(&data))?;
  let mut rpc = |value: Value| -> Result<Value> {
    let Reply::Lines(lines) = rt.block_on(client.request(&Request::Storage {
      input: value.to_string(),
    }))?
    else {
      return Err("unexpected storage reply".into());
    };
    Ok(serde_json::from_str(
      lines.first().ok_or("empty storage reply")?,
    )?)
  };
  let start = rpc(json!({"action":"cargo","workspace":key}))?;
  let dir = start["path"].as_str().ok_or("missing build directory")?;
  let status = rt.block_on(foreground(cmd.env("CARGO_BUILD_BUILD_DIR", dir)))?;
  rpc(json!({"action":"complete"}))?;
  Ok(ExitCode::from(status.code().unwrap_or(1) as u8))
}

#[cfg(test)]
mod tests {
  use super::*;
  #[test]
  fn overrides_are_passthrough() {
    for args in [
      "run",
      "clean",
      "build --target-dir foo",
      "test --config=x",
      "check --manifest-path other",
      "+beta build",
    ] {
      assert!(!eligible(
        &args
          .split_whitespace()
          .map(OsString::from)
          .collect::<Vec<_>>()
      ));
    }
    assert!(eligible(&["test".into(), "--".into(), "--config".into()]));
    let d = tempfile::tempdir().unwrap();
    std::fs::write(d.path().join("config.toml"), "[build]\nbuild-dir='mine'").unwrap();
    assert!(override_in(d.path()));
  }
}
