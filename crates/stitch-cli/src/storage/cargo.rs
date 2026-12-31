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
    Some(
      "build" | "check" | "test" | "clippy" | "run" | "doc" | "bench" | "b" | "c" | "t" | "r" | "d"
    )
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
  // Only pre-launch failures may fall back. Never replay a command, even
  // if accounting fails after a successful run or the node is upgraded.
  let lease = (|| -> Result<_> {
    let data = PathBuf::from(env::var_os("STITCH_DATA").ok_or("missing node data")?);
    let rt = crate::runtime()?;
    let (client, dir) = rt.block_on(async {
      let mut client =
        tokio::time::timeout(std::time::Duration::from_secs(5), Client::connect(&data)).await??;
      let start = std::time::Instant::now();
      loop {
        let response = tokio::time::timeout(
          std::time::Duration::from_secs(5),
          rpc(&mut client, json!({"action":"cargo","workspace":key})),
        )
        .await??;
        if response["busy"] != true {
          return Ok::<_, Box<dyn std::error::Error>>((
            client,
            response["path"]
              .as_str()
              .ok_or("missing build directory")?
              .to_owned(),
          ));
        }
        if start.elapsed().as_secs() >= 120 {
          return Err("workspace busy for two minutes".into());
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
      }
    })?;
    Ok((rt, client, dir))
  })();
  let (rt, mut client, dir) = match lease {
    Ok(x) => x,
    Err(e) => {
      eprintln!("stitch: managed build unavailable ({e}); using ordinary Cargo");
      return Err(cmd.exec().into());
    }
  };
  // Only this invocation gets the build directory. A test, build script or
  // `cargo run` program launching Cargo needs its own lock and output tree.
  let config = format!("build.build-dir={}", toml::Value::String(dir));
  let mut managed = Command::new(&cargo);
  managed
    .arg(&args[0])
    .arg("--config")
    .arg(config)
    .args(&args[1..])
    .env("PATH", &path)
    .env_remove("STITCH_CARGO_SCOPE");
  let (status, quiet) = rt.block_on(in_job(&mut managed))?;
  if quiet {
    if let Err(e) = rt.block_on(async {
      tokio::time::timeout(
        std::time::Duration::from_secs(30),
        rpc(&mut client, json!({"action":"complete"})),
      )
      .await?
    }) {
      eprintln!("stitch: Cargo accounting not acknowledged: {e}");
    }
  } else {
    eprintln!("stitch: uncertain Cargo exit; storage remains protected");
  }
  use std::os::unix::process::ExitStatusExt;
  Ok(ExitCode::from(
    status
      .code()
      .unwrap_or_else(|| 128 + status.signal().unwrap_or(1)) as u8,
  ))
}
async fn rpc(client: &mut Client, value: Value) -> Result<Value> {
  let Reply::Lines(lines) = client
    .request(&Request::Storage {
      input: value.to_string(),
    })
    .await?
  else {
    return Err("unexpected storage reply".into());
  };
  Ok(serde_json::from_str(
    lines.first().ok_or("empty storage reply")?,
  )?)
}
// Do not make a new process group: PTY job control and job_stop must reach
// Cargo, rustc and tests, not only the wrapper. Keep the survivor witness.
#[allow(unsafe_code)]
async fn in_job(cmd: &mut Command) -> Result<(std::process::ExitStatus, bool)> {
  use std::{
    io::Read,
    os::{fd::AsRawFd, unix::net::UnixStream},
  };
  let (mut probe, guard) = UnixStream::pair()?;
  probe.set_nonblocking(true)?;
  let fd = guard.as_raw_fd();
  // SAFETY: fcntl is async-signal-safe. The guard stays open through spawn.
  unsafe {
    cmd.pre_exec(move || {
      if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
        return Err(std::io::Error::last_os_error());
      }
      Ok(())
    });
  }
  // Catch, never ignore: exec resets caught dispositions to default. All
  // three signals reach the job directly; do not resend to its process group.
  use tokio::signal::unix::{SignalKind, signal};
  let mut int = signal(SignalKind::interrupt())?;
  let mut term = signal(SignalKind::terminate())?;
  let mut hup = signal(SignalKind::hangup())?;
  let mut child = cmd.spawn()?;
  drop(guard);
  let status = loop {
    if let Some(status) = child.try_wait()? {
      break status;
    }
    tokio::select! {
      _=int.recv()=>{},_=term.recv()=>{},_=hup.recv()=>{},
      _=tokio::time::sleep(std::time::Duration::from_millis(40))=>{},
    }
  };
  let quiet = status.code().is_some() && matches!(probe.read(&mut [0]), Ok(0));
  Ok((status, quiet))
}

#[cfg(test)]
mod tests {
  use super::*;
  #[tokio::test]
  async fn child_inherits_job_group_status_and_survivor_witness() {
    let (status, quiet) = in_job(Command::new("/bin/sh").args([
      "-c",
      r#"test "$(ps -o pgid= -p $$)" = "$(ps -o pgid= -p $PPID)" || exit 99; exit 42"#,
    ]))
    .await
    .unwrap();
    assert!(quiet);
    assert_eq!(status.code(), Some(42));
    let (status, quiet) =
      in_job(Command::new("/bin/sh").args(["-c", "sleep 1 </dev/null >/dev/null 2>&1 & exit 17"]))
        .await
        .unwrap();
    assert!(!quiet);
    assert_eq!(status.code(), Some(17));
  }
  #[test]
  #[allow(unsafe_code)]
  fn job_signal_waits_for_child_cleanup_then_rebuilds() {
    // Run the wrapper in its own new group, never signal the test runner.
    if let Some(root) = env::var_os("STITCH_TEST_WRAPPER_GROUP") {
      let rt = crate::runtime().unwrap();
      let (status, quiet) = rt
        .block_on(in_job(Command::new("/bin/sh").current_dir(root).args([
          "-c",
          "trap 'sleep 0.1; touch cleaned; exit 23' INT TERM HUP; touch ready; sleep 4",
        ])))
        .unwrap();
      assert_eq!(status.code(), Some(23));
      assert!(quiet);
      assert!(
        rt.block_on(in_job(Command::new("/bin/sh").args(["-c", "exit 0"])))
          .unwrap()
          .0
          .success()
      );
      return;
    }
    for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
      let dir = tempfile::tempdir().unwrap();
      let mut wrapper = Command::new(env::current_exe().unwrap())
        .args([
          "--exact",
          "storage::cargo::tests::job_signal_waits_for_child_cleanup_then_rebuilds",
        ])
        .env("STITCH_TEST_WRAPPER_GROUP", dir.path())
        .process_group(0)
        .spawn()
        .unwrap();
      for _ in 0..250 {
        if dir.path().join("ready").exists() {
          break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
      }
      assert!(dir.path().join("ready").exists());
      let group = i32::try_from(wrapper.id()).unwrap();
      assert!(group > 1);
      // SAFETY: this is our own unreaped subprocess in a private group.
      assert_eq!(unsafe { libc::kill(-group, sig) }, 0);
      assert!(wrapper.wait().unwrap().success());
      assert!(dir.path().join("cleaned").exists());
    }
  }
  #[test]
  fn overrides_are_passthrough() {
    for sub in ["clippy", "run", "doc", "bench", "b", "c", "t", "r", "d"] {
      assert!(eligible(&[sub.into()]));
    }
    for args in [
      "install",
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
