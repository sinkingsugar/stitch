use super::{Cli, Client, Reply, Request, Result};
pub(super) mod cargo;
#[cfg(test)]
mod tests;

#[derive(clap::Subcommand, serde::Serialize)]
#[serde(tag = "action", rename_all = "lowercase")]
pub(super) enum Action {
  /// User only: adopt an orphaned allocation for recovery, not automatic reuse.
  Adopt {
    id: String,
    #[arg(long)]
    owner: String,
    #[arg(long)]
    revision: u64,
    #[arg(long, required = true)]
    attest_idle: bool,
  },
  /// Interactive local user only: reclaim disposable trees or one verified archived file.
  Reclaim { id: String },
  /// User only: waive this revision's archive hold for an unsupported linked tree. Does not delete.
  #[serde(rename = "clear_archive_hold")]
  ClearArchiveHold {
    id: String,
    #[arg(long)]
    revision: u64,
    #[arg(long, required = true)]
    accept_no_archive: bool,
  },
  /// User only: verify a new copy below an existing absolute mounted root.
  Archive {
    id: String,
    #[arg(long)]
    root: std::path::PathBuf,
  },
  /// User only: verify and restore the current receipt into a new absolute directory.
  Restore {
    id: String,
    #[arg(long)]
    to: std::path::PathBuf,
  },
  /// User only: recover a disconnected lease or interrupted operation after checking all users.
  Recover {
    id: String,
    #[arg(long)]
    revision: u64,
    #[arg(long, required = true)]
    attest_idle: bool,
  },
  /// Run a cooperative foreground command with a real, private STITCH_STORAGE_DIR.
  Run {
    id: String,
    #[arg(long)]
    owner: String,
    /// Attest the command never detaches work or hands the directory to another service.
    #[arg(long, required = true)]
    foreground_only: bool,
    /// Opt in to one automatic owner review if free bytes after exit are below this.
    #[arg(long)]
    ask_below: Option<u64>,
    /// Creation only: allow interactive reclamation of reproducible output trees.
    #[arg(long, requires = "rebuild")]
    disposable: bool,
    /// Human-readable rebuild instructions. Never executed.
    #[arg(long, requires = "disposable")]
    rebuild: Option<String>,
    #[arg(last=true, required=true, num_args=1..)]
    command: Vec<String>,
  },
  /// Declare an opaque allocation, initially protected (unknown activity).
  Register {
    id: String,
    #[arg(long)]
    owner: String,
    #[arg(long)]
    bytes: u64,
  },
  /// Acquire an exclusive, non-expiring lease. Prints the token needed by idle.
  Lease { id: String },
  /// Attest all use has stopped. Supply the lease token except after registration.
  Idle {
    id: String,
    #[arg(long)]
    token: Option<u64>,
    #[arg(long)]
    bytes: Option<u64>,
  },
  /// Rank declared allocations; never publishes events. Simulate a byte shortfall.
  Plan {
    #[arg(long, default_value_t = 0)]
    pressure_bytes: u64,
  },
  /// User only: ask one subscribed owner (can wake it and spend its budget).
  Ask {
    id: String,
    #[arg(long, default_value_t = 0)]
    pressure_bytes: u64,
  },
}

// Only the foreground wrapper can acknowledge completion. The inherited socket
// catches ordinary descendants even after setsid; the group catches those that
// close extra descriptors. Neither proves containment for daemonizing programs.
#[allow(unsafe_code)]
async fn foreground(command: &mut std::process::Command) -> Result<std::process::ExitStatus> {
  use std::io::Read;
  use std::os::fd::AsRawFd;
  use std::os::unix::{net::UnixStream, process::CommandExt};
  let (mut probe, guard) = UnixStream::pair()?;
  probe.set_nonblocking(true)?;
  let fd = guard.as_raw_fd();
  command.process_group(0);
  // SAFETY: only async-signal-safe fcntl in the child, guard alive through spawn.
  unsafe {
    command.pre_exec(move || {
      if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
        return Err(std::io::Error::last_os_error());
      }
      Ok(())
    });
  }
  use tokio::signal::unix::{SignalKind, signal};
  let mut interrupt = signal(SignalKind::interrupt())?;
  let mut terminate = signal(SignalKind::terminate())?;
  let mut child = command.spawn()?;
  drop(guard);
  let group = i32::try_from(child.id())?;
  let mut interrupted = false;
  let status = loop {
    if let Some(status) = child.try_wait()? {
      break status;
    }
    let sig = tokio::select! {
      _=interrupt.recv()=>libc::SIGINT,
      _=terminate.recv()=>libc::SIGTERM,
      _=tokio::time::sleep(std::time::Duration::from_millis(50))=>continue,
    };
    interrupted = true;
    // SAFETY: the unreaped child pins its group ID. Never signal our own group.
    if group > 1 {
      unsafe {
        libc::kill(-group, sig);
      }
    }
  };
  // SAFETY: signal zero probes the child's private process group, sends nothing.
  if interrupted
    || status.code().is_none()
    || !matches!(probe.read(&mut [0]), Ok(0))
    || group <= 1
    || unsafe { libc::kill(-group, 0) } != -1
    || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
  {
    return Err("uncertain exit or surviving descendants: storage remains leased".into());
  }
  Ok(status)
}

pub(super) fn run(cli: &Cli, action: &Action) -> Result<()> {
  if let Action::Reclaim { id } = action {
    use std::io::IsTerminal;
    if !std::io::stdin().is_terminal() || !std::io::stderr().is_terminal() {
      return Err("reclaim requires an interactive terminal".into());
    }
    let rt = super::runtime()?;
    let mut client = rt.block_on(Client::connect(&super::data_dir(cli)?))?;
    let mut rpc = |value: serde_json::Value| -> Result<String> {
      let Reply::Lines(lines) = rt.block_on(client.request(&Request::Storage {
        input: value.to_string(),
      }))?
      else {
        return Err("unexpected reply".into());
      };
      Ok(lines.join("\n"))
    };
    let preview = rpc(serde_json::json!({"action":"reclaim","id":id}))?;
    eprintln!(
      "{preview}\nPermanently delete the listed local contents. Rebuild text is data, never a command to run. Confirm all users have stopped by typing the challenge exactly:"
    );
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    println!(
      "{}",
      rpc(serde_json::json!({"action":"confirm","answer":answer.trim_end()}))?
    );
    return Ok(());
  }
  if let Action::Run {
    id,
    owner,
    foreground_only: true,
    ask_below,
    disposable,
    rebuild,
    command,
  } = action
  {
    let dir = super::data_dir(cli)?;
    let rt = super::runtime()?;
    let mut client = rt.block_on(Client::connect(&dir))?;
    let mut rpc = |value: serde_json::Value| -> Result<serde_json::Value> {
      let reply = rt.block_on(client.request(&Request::Storage {
        input: value.to_string(),
      }))?;
      let Reply::Lines(lines) = reply else {
        return Err("unexpected storage reply".into());
      };
      Ok(serde_json::from_str(
        lines.first().ok_or("empty storage reply")?,
      )?)
    };
    let start = rpc(
      serde_json::json!({"action":"start","id":id,"owner":owner,"ask_below":ask_below,"disposable":disposable,"rebuild":rebuild}),
    )?;
    let path = start["path"].as_str().ok_or("missing managed directory")?;
    let status = rt.block_on(foreground(
      std::process::Command::new(&command[0])
        .args(&command[1..])
        .env("STITCH_STORAGE_DIR", path),
    ))?;
    let report = rpc(serde_json::json!({"action":"complete"}))?;
    eprintln!("storage: {report}");
    if !status.success() {
      return Err(format!("managed command: {status}").into());
    }
    return Ok(());
  }
  let request = Request::Storage {
    input: serde_json::to_string(action)?,
  };
  let dir = super::data_dir(cli)?;
  let reply =
    super::runtime()?.block_on(async { Client::connect(&dir).await?.request(&request).await })?;
  let Reply::Lines(lines) = reply else {
    return Err("unexpected storage reply".into());
  };
  let value: serde_json::Value = serde_json::from_str(lines.first().ok_or("empty storage reply")?)?;
  println!("{}", serde_json::to_string_pretty(&value)?);
  Ok(())
}
