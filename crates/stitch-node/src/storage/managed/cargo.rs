//! Opt-in local Cargo shell adapter. Workspace strings are opaque keys, never
//! paths the node is asked to read or write. Only allocation payloads are granted.
use super::*;

fn find_or_create(
  s: &Shared,
  thread: &RecordId,
  workspace: &str,
  shared: bool,
) -> Result<(String, Directory)> {
  if workspace.len() != 64 || !workspace.bytes().all(|b| b.is_ascii_hexdigit()) {
    return Err("invalid workspace key".into());
  }
  authorize(s, &Caller::Thread(thread.clone()), thread.as_str())?;
  transaction(&s.data, |db| {
    let index = s.state().index.lock().expect("index lock");
    let current = resolve(&index, thread)?;
    for (id, a) in db.iter() {
      if let Some(d) = &a.managed
        && d.cargo_workspace.as_deref() == Some(workspace)
        && d.cargo_shared == shared
        && (shared || resolve(&index, &a.owner.parse()?)? == current)
      {
        if d.operation.is_some() || d.deletion.is_some() || d.reclaimed {
          return Err("workspace storage held".into());
        }
        d.open(&s.data)?;
        return Ok((id.clone(), d.clone()));
      }
    }
    drop(index);
    let domain = if shared {
      "unconfined"
    } else {
      thread.as_str()
    };
    let id = format!(
      "cargo-{}",
      &blake3::hash(format!("{domain}:{workspace}").as_bytes()).to_hex()[..24]
    );
    if db.contains_key(&id) {
      return Err("allocation ID collision".into());
    }
    let mut d = Directory::create(
      &s.data,
      Some("Rebuild intermediates with Cargo in this workspace".into()),
    )?;
    d.cargo_workspace = Some(workspace.into());
    d.cargo_shared = shared;
    db.insert(
      id.clone(),
      Allocation {
        owner: thread.to_string(),
        bytes: 0,
        revision: 0,
        activity: Activity::Unknown,
        decision: Decision::Pending,
        review: None,
        managed: Some(d.clone()),
      },
    );
    Ok((id, d))
  })
}

// A sandbox's write grants are fixed at creation. Predict the workspace from
// the session's start directory, and require Cargo itself to agree at execution.
fn initial_workspace(cwd: &Path) -> Option<String> {
  let cwd = cwd.canonicalize().ok()?;
  let mut nearest = None;
  for p in cwd.ancestors() {
    let manifest = p.join("Cargo.toml");
    if manifest.is_file() {
      nearest.get_or_insert(p);
      let file = File::from(
        at::open(
          &manifest,
          OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
          Mode::empty(),
        )
        .ok()?,
      );
      if !file.metadata().ok()?.is_file() {
        return None;
      }
      let mut text = String::new();
      file.take(1024 * 1024 + 1).read_to_string(&mut text).ok()?;
      if text.len() > 1024 * 1024 {
        return None;
      }
      if toml::from_str::<toml::Table>(&text)
        .ok()?
        .contains_key("workspace")
      {
        nearest = Some(p);
        break;
      }
    }
    if p.join(".git").exists() {
      break;
    }
  }
  Some(
    blake3::hash(nearest?.as_os_str().as_encoded_bytes())
      .to_hex()
      .to_string(),
  )
}

pub(crate) fn prepare_shell(
  s: &Shared,
  thread: &RecordId,
  cfg: &mut stitch_shell::Config,
) -> Result<()> {
  if s.embedded.is_some()
    || crate::apps::threads::owner_of(s, thread).is_some()
    || authorize(s, &Caller::Thread(thread.clone()), thread.as_str()).is_err()
  {
    return Ok(());
  }
  let exe = std::env::current_exe()?;
  if exe.file_name() != Some(std::ffi::OsStr::new("stitch")) {
    return Ok(());
  }
  let Some(path) = cfg
    .env
    .iter()
    .rev()
    .find(|(k, _)| k == "PATH")
    .map(|(_, v)| v.clone())
  else {
    return Ok(());
  };
  let data = s.data.canonicalize()?;
  let shim = data.join(format!(
    "cargo-shim-{}",
    &blake3::hash(exe.as_os_str().as_encoded_bytes()).to_hex()[..16]
  ));
  if !shim.exists() {
    match fs::DirBuilder::new().mode(0o700).create(&shim) {
      Ok(()) => (),
      Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
      Err(e) => return Err(e.into()),
    }
  }
  if !shim.symlink_metadata()?.is_dir() {
    return Err("invalid shim directory".into());
  }
  let cargo = shim.join("cargo");
  match std::os::unix::fs::symlink(&exe, &cargo) {
    Ok(()) => (),
    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && fs::read_link(&cargo)? == exe => (),
    Err(e) => return Err(e.into()),
  }
  let scope = if let Some(sandbox) = &mut cfg.sandbox {
    let Some(workspace) = initial_workspace(&cfg.cwd) else {
      return Ok(());
    };
    let (_, dir) = find_or_create(s, thread, &workspace, false)?;
    sandbox.writable.push(data.join(dir.name).join("payload"));
    workspace
  } else {
    "dynamic".to_owned()
  };
  let mut paths = vec![shim];
  paths.extend(std::env::split_paths(&path));
  let path = std::env::join_paths(paths)?
    .into_string()
    .map_err(|_| "non-UTF8 shell path")?;
  cfg
    .env
    .retain(|(k, _)| !matches!(k.as_str(), "PATH" | "STITCH_CARGO_SCOPE"));
  cfg.env.push(("PATH".into(), path));
  cfg.env.push(("STITCH_CARGO_SCOPE".into(), scope));
  Ok(())
}

pub(super) fn start(
  s: &Shared,
  thread: &RecordId,
  workspace: &str,
  shared: bool,
) -> Result<Option<(Run, Value)>> {
  let settings = s
    .config
    .shell
    .as_ref()
    .filter(|x| x.managed_cargo == Some(true))
    .ok_or("managed Cargo disabled")?;
  if s.embedded.is_some() || crate::apps::threads::owner_of(s, thread).is_some() {
    return Err("not a local shell".into());
  }
  // Only fully unconfined, unrestricted callers can share. A process
  // inside a sandbox cannot opt itself in by forging a scope variable.
  let shared = shared && settings.approval.as_deref() == Some("allow");
  let (id, mut dir) = find_or_create(s, thread, workspace, shared)?;
  let Ok(busy) = Busy::claim(s, &id) else {
    return Ok(None);
  };
  let path = s.data.canonicalize()?.join(&dir.name).join("payload");
  let token = transaction(&s.data, |db| {
    let a = db.get_mut(&id).ok_or("allocation disappeared")?;
    if a.managed.as_ref() != Some(&dir) {
      return Err("workspace changed".into());
    }
    dir.open(&s.data)?;
    a.set_activity(Activity::Leased, None)?;
    dir.receipt = None;
    dir.archive_required = None;
    dir.measured = None;
    a.managed = Some(dir.clone());
    Ok(a.revision)
  })?;
  Ok(Some((
    Run {
      id: id.clone(),
      token,
      dir,
      busy,
      ask_below: settings.cargo_ask_below,
    },
    json!({"id":id,"path":path}),
  )))
}
