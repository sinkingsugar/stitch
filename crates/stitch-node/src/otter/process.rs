//! Stitch's [`otter_shell::ProcessHost`] and [`otter_shell::ProcessSandbox`]
//! integration for Otter skill tools and `otter_run` (design §2.17).
//!
//! Every Otter mesh that compiles with `otter-shell` gets both services:
//! - [`ProcessSandbox`] holds the thread's OS sandbox policy (derived from
//!   `stitch_shell::Sandbox` when in `sandbox` mode, or read-only for read-only
//!   threads). Scripts can only tighten it (`sandbox:` / `Process.Sandbox`);
//!   widening or disabling fails closed at activation.
//! - [`ProcessHostService`] routes every `Process.Run`, `Process.Shell` and
//!   `Shell.Open` through Stitch's own command rules (`Rules`), hazard guard,
//!   async user `Approver`, fixer environment scrubbing, place `[env]`, and (on
//!   devices that cannot spawn local processes) the Linux guest VM.
//! - Meshes without a [`ProcessConfig`] (event `filter`s, app threads,
//!   embedded/untrusted checks, unconfigured tests) get a fail-closed host
//!   that denies all process and shell execution. Schedule `check`s receive a
//!   non-interactive [`ProcessConfig`] (`approver: None`) using the place's
//!   rules, sandbox, hazard guard and `[env]`.

#[cfg(any(target_os = "macos", test))]
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use otter_io::runtime::CancellationToken;
use otter_shell::{
  BoxFuture, ProcessDecision, ProcessHost, ProcessHostService, ProcessOutput, ProcessRequest,
  ProcessSandbox, SandboxPolicy, ShellDecision, ShellRequest,
};
use stitch_records::RecordId;

use crate::rules::Rules;
use crate::tools::{ApprovalRequest, Approver, GuestSwitch, PlaceEnv};

/// Thread-level policy and runtime hooks for `Process.*` and `Shell.*` shards.
#[derive(Clone)]
pub(crate) struct ProcessConfig {
  pub rules: Rules,
  pub approver: Option<Approver>,
  pub hazard: Option<Arc<crate::hazard::Guard>>,
  pub sandbox: Option<stitch_shell::Sandbox>,
  pub read_only_sandbox: Option<stitch_shell::Sandbox>,
  pub cwd: PathBuf,
  pub place_env: Option<PlaceEnv>,
  pub redact: Option<stitch_shell::Redact>,
  pub guest: Option<Arc<crate::guest::Guest>>,
  pub guest_switch: Option<GuestSwitch>,
  pub guest_work: Option<(PathBuf, bool)>,
  /// False when the thread's tool set disabled the `shell` group or the node's
  /// shell approval mode is `off`.
  pub enabled: bool,
  /// Told before each program starts; its refusal stops it.
  pub starts: Option<Starts>,
}

/// What a program about to start is told to: Otter's are the node's own
/// children, not told apart by their process, so whoever they run for is
/// kept first (`Shared::held_to`).
#[derive(Clone)]
pub(crate) struct Starts(pub Arc<dyn Fn() -> Result<(), String> + Send + Sync>);

impl ProcessConfig {
  fn starting(&self) -> Result<(), String> {
    self.starts.as_ref().map_or(Ok(()), |f| (f.0)())
  }

  /// The guest VM, when available and enabled for this thread.
  fn guest(&self) -> Option<&Arc<crate::guest::Guest>> {
    self
      .guest
      .as_ref()
      .filter(|g| g.available())
      .filter(|_| self.guest_switch.as_ref().is_none_or(|f| (f.0)()))
  }

  /// What the guest mounts at `/work`, creating a thread-owned folder on first
  /// use if configured.
  fn guest_work(&self) -> Result<PathBuf, String> {
    match &self.guest_work {
      None if !stitch_shell::CAN_SPAWN => Ok(self.cwd.clone()),
      None => Err("this turn has no working folder for the Linux guest".into()),
      Some((dir, make)) => {
        if *make && !dir.exists() {
          std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        Ok(dir.clone())
      }
    }
  }

  /// Root [`ProcessSandbox`] for a mesh running under this configuration.
  pub(crate) fn root_sandbox(&self, read_only: bool) -> ProcessSandbox {
    let read_only = read_only || self.rules.is_read_only();
    let sb = if read_only {
      self.read_only_sandbox.as_ref()
    } else {
      self.sandbox.as_ref()
    };
    if let Some(sb) = sb {
      return ProcessSandbox::from_policy(sandbox_policy_from(sb, read_only));
    }
    if read_only && otter_shell::os_sandbox_supported() && crate::tools::sandbox_available() {
      return ProcessSandbox::read_only();
    }
    ProcessSandbox::unconfined()
  }
}

/// Converts a Stitch [`stitch_shell::Sandbox`] into an [`otter_shell::SandboxPolicy`].
///
/// On Linux, Landlock requires every write rule path to exist, so optional
/// caches/files that are absent on disk are skipped (matching the shell
/// helper's behavior).
pub(crate) fn sandbox_policy_from(sb: &stitch_shell::Sandbox, read_only: bool) -> SandboxPolicy {
  let mut writable: Vec<PathBuf> = Vec::new();
  for path in &sb.writable {
    #[cfg(target_os = "linux")]
    if !path.exists() {
      continue;
    }
    // macOS: the profile Otter makes for a process denies reading a
    // hidden path, not writing it nor renaming what holds it. So a
    // directory that holds one is not written by Otter's processes at
    // all (a place that is the home directory): a hidden path could
    // otherwise be moved and read under another name. Lifted once
    // Otter's profile takes the same rules as the shells'
    // (`Sandbox::seatbelt_denies`).
    if cfg!(target_os = "macos") && holds_hidden(sb, path) {
      continue;
    }
    writable.push(path.clone());
  }
  // On macOS, expand existing worktree siblings `<main>-*` into explicit write
  // paths (Linux already lists them in `sb.writable`).
  #[cfg(target_os = "macos")]
  for main in &sb.siblings {
    if let (Some(parent), Some(name)) = (main.parent(), main.file_name().and_then(|n| n.to_str()))
      && let Ok(entries) = std::fs::read_dir(parent)
    {
      let prefix = format!("{name}-");
      for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir()
          && p
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with(&prefix))
        {
          writable.push(p);
        }
      }
    }
  }

  let mut policy: Option<SandboxPolicy> = None;
  if !read_only || !writable.is_empty() {
    for path in &writable {
      match policy.take() {
        None => {
          if let Ok(p) = SandboxPolicy::within(path) {
            policy = Some(p);
          }
        }
        Some(p) => {
          policy = Some(match p.clone().allow_write(path) {
            Ok(updated) => updated,
            Err(_) => p,
          });
        }
      }
    }
  }
  let mut policy = policy.unwrap_or_else(SandboxPolicy::read_only);
  // The node's own secrets too (`Sandbox::masked`). On Linux only those
  // there: Landlock refuses a path not there yet inside a writable
  // directory, and what appears later beside a denied path is not read
  // anyway.
  let masked = sb
    .masked
    .iter()
    .filter(|p| !cfg!(target_os = "linux") || p.symlink_metadata().is_ok());
  // What is masked by its name (`masked_like`), as it is there now:
  // Otter's policy knows paths, no patterns, so a name that appears while
  // one process runs is not kept from that process (the next one's
  // policy has it).
  let like: Vec<PathBuf> = sb
    .masked_like
    .iter()
    .flat_map(|(dir, start, end)| {
      std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(move |e| {
          let n = e.file_name();
          let n = n.to_string_lossy();
          n.len() >= start.len() + end.len()
            && n.starts_with(start.as_str())
            && n.ends_with(end.as_str())
        })
        .map(|e| e.path())
    })
    .collect();
  for denied in sb.unreadable.iter().chain(masked).chain(&like) {
    if let Ok(updated) = policy.clone().deny_read(denied) {
      policy = updated;
    }
  }
  policy
}

/// Whether `dir` holds something the sandbox hides (`unreadable`,
/// `masked`, `masked_like`'s directory), without being hidden itself.
fn holds_hidden(sb: &stitch_shell::Sandbox, dir: &std::path::Path) -> bool {
  let dir = crate::kept::real(dir);
  sb.unreadable
    .iter()
    .chain(&sb.masked)
    .chain(sb.masked_like.iter().map(|(d, _, _)| d))
    .any(|h| {
      let h = crate::kept::real(h);
      h != dir && h.starts_with(&dir)
    })
}

/// Builds `(ProcessSandbox, ProcessHostService)` for an Otter run or tool call.
///
/// When `config` is `None`, fails closed: every `Process.Run`, `Process.Shell`
/// and `Shell.Open` is denied and the sandbox is read-only.
pub(crate) fn services(
  config: Option<&ProcessConfig>,
  thread: Option<&RecordId>,
  read_only: bool,
  session_label: impl Into<String>,
  rt: Option<tokio::runtime::Handle>,
) -> (ProcessSandbox, ProcessHostService) {
  let Some(config) = config else {
    return denied_services("process and shell shards are not available in this context");
  };
  let sandbox = config.root_sandbox(read_only);
  let host = StitchProcessHost {
    config: config.clone(),
    thread: thread.cloned(),
    session_label: session_label.into(),
    rt,
  };
  (sandbox, ProcessHostService::new(host))
}

/// Fail-closed `(ProcessSandbox, ProcessHostService)` that refuses all process
/// and shell execution with `reason`.
pub(crate) fn denied_services(reason: impl Into<String>) -> (ProcessSandbox, ProcessHostService) {
  (
    ProcessSandbox::read_only(),
    ProcessHostService::new(DenyProcessHost(reason.into())),
  )
}

/// Installs fail-closed process services into `target`.
pub(crate) fn install_denied(
  target: &mut otter_core::service::Services,
  reason: impl Into<String>,
) {
  let (sandbox, host) = denied_services(reason);
  target.insert(sandbox);
  target.insert(host);
}

/// Always denies process and shell launches.
struct DenyProcessHost(String);

impl ProcessHost for DenyProcessHost {
  fn prepare_process<'a>(
    &'a self,
    _request: &'a ProcessRequest,
    _cancel: CancellationToken,
  ) -> BoxFuture<'a, Result<ProcessDecision, String>> {
    Box::pin(std::future::ready(Ok(ProcessDecision::Deny(
      self.0.clone(),
    ))))
  }

  fn prepare_shell<'a>(
    &'a self,
    _request: &'a ShellRequest,
    _cancel: CancellationToken,
  ) -> BoxFuture<'a, Result<ShellDecision, String>> {
    Box::pin(std::future::ready(Ok(ShellDecision::Deny(self.0.clone()))))
  }
}

/// Stitch's [`ProcessHost`] implementation for Otter tools and `otter_run`.
struct StitchProcessHost {
  config: ProcessConfig,
  thread: Option<RecordId>,
  session_label: String,
  /// Stitch node's Tokio runtime handle, so approvals, hazard checks and guest
  /// VM calls run on the node's runtime rather than `otter-io`'s separate pool.
  rt: Option<tokio::runtime::Handle>,
}

impl StitchProcessHost {
  /// Runs `fut` on the Stitch node's Tokio runtime when a handle was captured,
  /// aborting the task cleanly if `cancel` fires.
  async fn on_node_rt<T, Fut>(&self, cancel: &CancellationToken, fut: Fut) -> Result<T, String>
  where
    T: Send + 'static,
    Fut: std::future::Future<Output = Result<T, String>> + Send + 'static,
  {
    let Some(rt) = &self.rt else {
      return tokio::select! {
        biased;
        _ = cancel.cancelled() => Err("cancelled".into()),
        res = fut => res,
      };
    };
    let handle = rt.spawn(fut);
    let abort = handle.abort_handle();
    tokio::select! {
      biased;
      _ = cancel.cancelled() => {
        abort.abort();
        Err("cancelled".into())
      }
      res = handle => match res {
        Ok(inner) => inner,
        Err(e) if e.is_cancelled() => Err("cancelled".into()),
        Err(e) => Err(format!("host task failed: {e}")),
      }
    }
  }
}

impl ProcessHost for StitchProcessHost {
  fn prepare_process<'a>(
    &'a self,
    request: &'a ProcessRequest,
    cancel: CancellationToken,
  ) -> BoxFuture<'a, Result<ProcessDecision, String>> {
    let config = self.config.clone();
    let thread = self.thread.clone();
    let session_label = self.session_label.clone();
    let req = request.clone();
    Box::pin(async move {
      self
        .on_node_rt(&cancel, async move {
          authorize_and_prepare_process(&config, thread.as_ref(), &session_label, &req).await
        })
        .await
    })
  }

  fn prepare_shell<'a>(
    &'a self,
    request: &'a ShellRequest,
    cancel: CancellationToken,
  ) -> BoxFuture<'a, Result<ShellDecision, String>> {
    let config = self.config.clone();
    let thread = self.thread.clone();
    let session_label = self.session_label.clone();
    let req = request.clone();
    Box::pin(async move {
      self
        .on_node_rt(&cancel, async move {
          authorize_and_prepare_shell(&config, thread.as_ref(), &session_label, &req).await
        })
        .await
    })
  }
}

async fn authorize_and_prepare_process(
  config: &ProcessConfig,
  thread: Option<&RecordId>,
  session_label: &str,
  req: &ProcessRequest,
) -> Result<ProcessDecision, String> {
  if !config.enabled || config.rules.mode == "off" {
    return Ok(ProcessDecision::Deny(
      "shell execution is disabled for this thread".into(),
    ));
  }

  // On targets that cannot spawn local processes (iOS, visionOS), delegate to
  // the Linux guest VM when installed and enabled.
  if !stitch_shell::CAN_SPAWN {
    return run_in_guest(config, thread, req).await;
  }

  let command = command_line_for_rules(req);
  let sandboxed = req.sandbox.is_some();
  if let Err(reason) = approve_command(
    config,
    thread,
    session_label,
    &command,
    sandboxed,
    Some(req.cwd.clone()),
    false,
  )
  .await
  {
    return Ok(ProcessDecision::Deny(reason));
  }
  config.starting()?;

  // Merge place `[env]`, `STITCH_THREAD`, and fixer env scrubbing when needed.
  let merged_env = build_child_env(config, thread, &req.env, req.clear_env);
  if merged_env == req.env {
    Ok(ProcessDecision::Allow)
  } else {
    Ok(ProcessDecision::Rewrite {
      program: req.program.clone(),
      args: req.args.clone(),
      raw_tail: req.raw_tail.clone(),
      env: Some(merged_env),
      cwd: None,
      apply_builtin_sandbox: true,
    })
  }
}

async fn authorize_and_prepare_shell(
  config: &ProcessConfig,
  thread: Option<&RecordId>,
  session_label: &str,
  req: &ShellRequest,
) -> Result<ShellDecision, String> {
  if !config.enabled || config.rules.mode == "off" {
    return Ok(ShellDecision::Deny(
      "shell execution is disabled for this thread".into(),
    ));
  }
  if !stitch_shell::CAN_SPAWN {
    return Ok(ShellDecision::Deny(
      "interactive Shell.Open sessions are not available on this device (use Process.Run or \
       Process.Shell)"
        .into(),
    ));
  }
  if config.rules.is_read_only() {
    return Ok(ShellDecision::Deny(
      "this thread is read-only: Shell.Open is refused (use Process.Run for read-only commands)"
        .into(),
    ));
  }

  let command = format_command(&req.program, &req.args);
  let sandboxed = req.sandbox.is_some();
  // An interactive PTY shell can execute arbitrary subsequent commands without
  // per-command rule checks, so only yolo (`allow`) runs it unasked; `sandbox`,
  // `ask`, `auto` (through hazard) and `fixer` ask or guard first.
  if let Err(reason) = approve_command(
    config,
    thread,
    session_label,
    &format!("open interactive shell: {command}"),
    sandboxed,
    Some(req.cwd.clone()),
    true,
  )
  .await
  {
    return Ok(ShellDecision::Deny(reason));
  }
  config.starting()?;

  let merged_env = build_child_env(config, thread, &req.env, false);

  // On macOS, `portable-pty` calls `forkpty()`, which crashes children in the
  // multithreaded node process (`nw_settings_child_has_forked` SIGSEGV). Route
  // `Shell.Open` through `stitch_shell::RawPty` (`posix_spawn` + helper +
  // Seatbelt when sandboxed) instead.
  #[cfg(target_os = "macos")]
  {
    let transport = spawn_macos_pty_transport(req, &merged_env).await?;
    Ok(ShellDecision::Transport {
      transport,
      dialect: None,
    })
  }

  #[cfg(not(target_os = "macos"))]
  if merged_env == req.env {
    Ok(ShellDecision::Allow)
  } else {
    Ok(ShellDecision::Rewrite {
      program: req.program.clone(),
      args: req.args.clone(),
      dialect: None,
      env: Some(merged_env),
      cwd: None,
      apply_builtin_sandbox: true,
    })
  }
}

/// `otter_shell::session::ShellTransport` backed by `stitch_shell::RawPty` (no `fork()`).
#[cfg(any(target_os = "macos", test))]
struct RawPtyTransport(stitch_shell::RawPty);

#[cfg(any(target_os = "macos", test))]
impl otter_shell::session::ShellTransport for RawPtyTransport {
  fn read_into(&self, buf: &mut [u8]) -> otter_shell::session::ReadOutcome {
    match self.0.read_into(buf) {
      stitch_shell::RawRead::Data(n) => otter_shell::session::ReadOutcome::Data(n),
      stitch_shell::RawRead::Ended => otter_shell::session::ReadOutcome::Ended,
      stitch_shell::RawRead::Retry => otter_shell::session::ReadOutcome::Retry,
    }
  }

  fn write_all(
    &self,
    data: &[u8],
    cancelled: &dyn Fn() -> bool,
  ) -> Result<(), otter_shell::session::TransportError> {
    self.0.write_all(data, cancelled).map_err(|e| match e {
      stitch_shell::RawWriteError::Closed => otter_shell::session::TransportError::Closed,
      stitch_shell::RawWriteError::Cancelled => otter_shell::session::TransportError::Cancelled,
      stitch_shell::RawWriteError::Other(m) => otter_shell::session::TransportError::Other(m),
    })
  }

  fn resize(&self, rows: u16, cols: u16) -> Result<(), String> {
    self.0.resize(rows, cols).map_err(|e| e.to_string())
  }

  fn close(&self) {
    self.0.close();
  }

  fn poll_interval_ms(&self) -> u64 {
    // `RawPty::read_into` already polls for 50ms.
    0
  }

  fn exit_code(&self) -> Option<i64> {
    self.0.exit_code()
  }
}

#[cfg(target_os = "macos")]
async fn spawn_macos_pty_transport(
  req: &ShellRequest,
  merged_env: &[(String, String)],
) -> Result<Arc<dyn otter_shell::session::ShellTransport>, String> {
  use std::collections::BTreeMap;
  use std::ffi::OsString;

  let (program, args) = match &req.sandbox {
    Some(policy) => wrap_seatbelt(policy, &req.program, &req.args)?,
    None => (req.program.clone(), req.args.clone()),
  };
  let mut env: BTreeMap<OsString, OsString> = std::env::vars_os().collect();
  for (k, v) in merged_env {
    env.insert(OsString::from(k), OsString::from(v));
  }
  let raw = stitch_shell::RawPty::spawn(stitch_shell::RawPtyConfig {
    program: OsString::from(program),
    args: args.into_iter().map(OsString::from).collect(),
    env,
    cwd: req.cwd.clone(),
    rows: req.rows,
    cols: req.cols,
    helper: crate::tools::shell_helper().cloned(),
    sandbox: None,
  })
  .await
  .map_err(|e| e.to_string())?;
  Ok(Arc::new(RawPtyTransport(raw)))
}

#[cfg(any(target_os = "macos", test))]
fn seatbelt_profile(policy: &SandboxPolicy) -> Result<String, String> {
  let escape = |path: &Path| -> Result<String, String> {
    let text = path
      .to_str()
      .ok_or_else(|| format!("sandbox path {} is not valid UTF-8", path.display()))?;
    if text.contains('\0') || text.contains('\n') || text.contains('\r') {
      return Err(format!(
        "sandbox path {text:?} contains control characters unsupported by Seatbelt"
      ));
    }
    let mut escaped = String::with_capacity(text.len());
    for ch in text.chars() {
      match ch {
        '\\' => escaped.push_str("\\\\"),
        '"' => escaped.push_str("\\\""),
        other => escaped.push(other),
      }
    }
    Ok(escaped)
  };
  let mut out = String::from(
    "(version 1)\n\
     (allow default)\n\
     (deny file-write*)\n\
     (allow file-write*\n\
       (literal \"/dev/null\")\n\
       (literal \"/dev/zero\")\n\
       (literal \"/dev/tty\")\n\
       (literal \"/dev/ptmx\")\n\
       (literal \"/dev/dtracehelper\")\n\
       (regex #\"^/dev/ttys[0-9]+$\")\n\
       (regex #\"^/dev/pty[a-z][0-9a-f]$\")\n\
       (regex #\"^/dev/fd/[0-9]+$\"))\n",
  );
  if !policy.is_read_only() {
    for path in &policy.write {
      let escaped = escape(path)?;
      out.push_str(&format!("(allow file-write* (subpath \"{escaped}\"))\n"));
    }
  }
  // As the shells' profile has it (`Sandbox::seatbelt_denies`): neither
  // read nor written, and nothing above renamed away.
  for path in &policy.deny_read {
    escape(path)?;
  }
  out.push_str(
    &stitch_shell::Sandbox {
      unreadable: policy.deny_read.clone(),
      ..Default::default()
    }
    .seatbelt_denies(),
  );
  if !policy.network {
    out.push_str("(deny network*)\n");
  }
  Ok(out)
}

#[cfg(target_os = "macos")]
fn wrap_seatbelt(
  policy: &SandboxPolicy,
  program: &str,
  args: &[String],
) -> Result<(String, Vec<String>), String> {
  const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";
  if !Path::new(SANDBOX_EXEC).is_file() {
    return Err(format!(
      "macOS sandbox enforcement failed: {SANDBOX_EXEC} is not available"
    ));
  }
  let profile = seatbelt_profile(policy)?;
  let mut wrapped = Vec::with_capacity(args.len() + 4);
  wrapped.push("-p".to_string());
  wrapped.push(profile);
  wrapped.push("--".to_string());
  wrapped.push(program.to_string());
  wrapped.extend(args.iter().cloned());
  Ok((SANDBOX_EXEC.to_string(), wrapped))
}

/// Evaluates `Rules`, the hazard guard, read-only refusal and `Approver` for a
/// process or interactive shell launch.
async fn approve_command(
  config: &ProcessConfig,
  thread: Option<&RecordId>,
  session_label: &str,
  command: &str,
  sandboxed: bool,
  cwd: Option<PathBuf>,
  interactive_shell: bool,
) -> Result<(), String> {
  let rules = &config.rules;
  let granted = rules.live.get();
  let read_only = rules.is_read_only();
  let allowed = if interactive_shell {
    !rules.fixer && !read_only && (crate::rules::runs_unasked(&rules.mode) || granted.yolo)
  } else if sandboxed {
    rules.allows_sandboxed(command)
  } else {
    rules.allows(command)
  };
  let fixers = config
    .hazard
    .as_ref()
    .is_some_and(|g| g.role == crate::hazard::Role::Fixers);
  if fixers && allowed && !interactive_shell {
    return Ok(());
  }

  let verdict = match &config.hazard {
    Some(g) if !read_only && !(fixers && g.off()) => {
      g.check(crate::hazard::Action::Shell {
        line: command.to_owned(),
        cwd,
        host: None,
      })
      .await
    }
    _ => None,
  };
  if let Some(v) = &verdict {
    crate::hazard::record(v);
  }
  if fixers
    && !interactive_shell
    && crate::hazard::fixers::clears(verdict.as_ref(), sandboxed, false, rules, command)
  {
    return Ok(());
  }
  if allowed && let Some(v) = verdict.as_ref().filter(|v| v.fails()) {
    return Err(crate::hazard::unavailable(v));
  }
  let guarded = allowed && verdict.as_ref().is_some_and(crate::hazard::Verdict::asks);
  if allowed && !guarded {
    return Ok(());
  }
  if read_only {
    return Err(format!(
      "this thread is read-only: `{command}` is not among what the rules allow, so it is \
       refused, never asked"
    ));
  }
  let stopped = |v: &Option<crate::hazard::Verdict>| {
    v.as_ref()
      .filter(|_| guarded)
      .map(crate::hazard::declined)
      .unwrap_or_default()
  };
  let Some(approver) = &config.approver else {
    return Err(format!(
      "this command needs the user's approval, and nobody is here to give it{}",
      stopped(&verdict)
    ));
  };
  let Some(thread) = thread else {
    return Err("this command needs the user's approval, and there is no thread to ask on".into());
  };
  let grant = if guarded || interactive_shell {
    None
  } else if sandboxed {
    rules.grantable_sandboxed(command)
  } else {
    rules.grantable(command)
  };
  let rules_for_check = rules.clone();
  let line_for_check = command.to_owned();
  let request = ApprovalRequest {
    grant: grant.unwrap_or_default(),
    allowed_now: (!guarded && !interactive_shell).then(
      || -> Arc<dyn Fn() -> bool + Send + Sync> {
        Arc::new(move || {
          if sandboxed {
            rules_for_check.allows_sandboxed(&line_for_check)
          } else {
            rules_for_check.allows(&line_for_check)
          }
        })
      },
    ),
    verdict: verdict.clone(),
    user_only: guarded || (fixers && verdict.is_some()),
    ..ApprovalRequest::new(
      thread.clone(),
      session_label.to_owned(),
      crate::hazard::question(command, verdict.as_ref()),
    )
  };
  let decision = approver(request).await;
  if decision.allow {
    Ok(())
  } else {
    Err(match decision.reason {
      Some(reason) => format!(
        "the user declined this command: {reason}{}",
        stopped(&verdict)
      ),
      None => format!("the user declined this command{}", stopped(&verdict)),
    })
  }
}

/// Runs a one-shot `Process.Run` / `Process.Shell` inside the Linux guest VM
/// on platforms that cannot spawn local processes (iOS, visionOS).
async fn run_in_guest(
  config: &ProcessConfig,
  thread: Option<&RecordId>,
  req: &ProcessRequest,
) -> Result<ProcessDecision, String> {
  let Some(guest) = config.guest() else {
    return Ok(ProcessDecision::Deny(
      "no local process execution on this device: the Linux machine is not installed".into(),
    ));
  };
  let work = config.guest_work()?;
  let start = if req.cwd.starts_with(&work) {
    req.cwd.clone()
  } else {
    work.clone()
  };
  let thread_str = thread.map(|t| t.to_string()).unwrap_or_default();
  let read_only =
    config.rules.is_read_only() || req.sandbox.as_ref().is_some_and(|s| s.is_read_only());
  config.starting()?;
  let target = guest.for_thread(&thread_str)?;
  if guest.per_thread() && read_only && target.mounted_writable() {
    target
      .shutdown(
        "the thread became read-only: its Linux guest started again with its folder read-only",
      )
      .await;
  }
  let max_output = if req.max_output == 0 {
    1024 * 1024
  } else {
    req.max_output
  };
  let (session, _pty) = target
    .open(crate::guest::Open {
      thread: thread_str,
      work,
      start,
      read_only,
      rows: 24,
      cols: 120,
      max_output,
      redact: config.redact.clone(),
    })
    .await?;

  let cmd = guest_command_line(req);
  let wait = stitch_shell::Wait {
    timeout: req.timeout.unwrap_or(Duration::from_secs(120)),
    idle: None,
    screen: None,
  };
  let outcome = session.run(&cmd, wait).await;
  session.close().await;
  let outcome = outcome.map_err(|e| format!("Linux guest: {e}"))?;
  match outcome.status {
    stitch_shell::Status::AtPrompt { exit } => Ok(ProcessDecision::Handled(ProcessOutput::exited(
      i64::from(exit),
      outcome.output.into_bytes(),
      Vec::new(),
    ))),
    stitch_shell::Status::Running { .. } => Err("Linux guest command timed out".into()),
    stitch_shell::Status::Closed => Err(
      outcome
        .ended
        .unwrap_or_else(|| "the Linux guest session ended".into()),
    ),
  }
}

/// Builds the command line executed inside the Linux guest bash session.
fn guest_command_line(req: &ProcessRequest) -> String {
  let mut line = String::new();
  if !req.env.is_empty() {
    for (k, v) in &req.env {
      line.push_str(k);
      line.push('=');
      line.push_str(&shell_quote(v));
      line.push(' ');
    }
  }
  let base = command_line_for_rules(req);
  if req.shard == "Process.Shell" {
    line.push_str("sh -c ");
    line.push_str(&shell_quote(&base));
  } else {
    line.push_str(&base);
  }
  if let Some(stdin) = &req.stdin {
    use base64::Engine;
    let b64 = base64::engine::general_purpose::STANDARD.encode(stdin);
    format!("printf '%s' '{b64}' | base64 -d | ({line})")
  } else {
    line
  }
}

/// Merges place `[env]`, `STITCH_THREAD`, and fixer environment scrubbing into
/// the child's env overrides (`req.env` wins over place env; fixer scrubbing
/// always wins).
fn build_child_env(
  config: &ProcessConfig,
  thread: Option<&RecordId>,
  req_env: &[(String, String)],
  clear_env: bool,
) -> Vec<(String, String)> {
  let mut out: Vec<(String, String)> = Vec::new();
  let set = |env: &mut Vec<(String, String)>, k: String, v: String| {
    env.retain(|(ek, _)| *ek != k);
    env.push((k, v));
  };
  if !clear_env {
    if let Some(place_env) = &config.place_env {
      for (k, v) in (place_env.0)() {
        set(&mut out, k, v);
      }
    }
    if let Some(t) = thread {
      set(&mut out, "STITCH_THREAD".into(), t.to_string());
    }
  }
  for (k, v) in req_env {
    set(&mut out, k.clone(), v.clone());
  }
  if config.rules.fixer {
    crate::fixer::env_added(true, &mut out);
    // Neutralize inherited credential env vars (`otter-shell` inherits host
    // env unless `clear_env`, so setting them empty prevents leaking them).
    for k in crate::fixer::ENV_REMOVED {
      set(&mut out, (*k).to_owned(), String::new());
    }
  }
  out
}

/// Extracts the shell-equivalent command line for [`Rules`] evaluation.
pub(crate) fn command_line_for_rules(req: &ProcessRequest) -> String {
  if req.shard == "Process.Shell"
    && req.raw_tail.is_none()
    && req.args.len() == 2
    && req.args[0] == "-c"
    && is_posix_shell(&req.program)
  {
    return req.args[1].clone();
  }
  let mut line = format_command(&req.program, &req.args);
  if let Some(tail) = &req.raw_tail {
    line.push(' ');
    line.push_str(tail);
  }
  line
}

fn is_posix_shell(program: &str) -> bool {
  let base = program.rsplit(['/', '\\']).next().unwrap_or(program);
  let base = base.strip_suffix(".exe").unwrap_or(base);
  matches!(base, "sh" | "bash" | "dash" | "zsh" | "ksh" | "ash")
}

/// Formats `program` and `args` as a POSIX-quoted command line so [`Rules`]
/// parses each argument faithfully.
pub(crate) fn format_command(program: &str, args: &[String]) -> String {
  let mut out = shell_quote(program);
  for arg in args {
    out.push(' ');
    out.push_str(&shell_quote(arg));
  }
  out
}

fn shell_quote(word: &str) -> String {
  if !word.is_empty()
    && word
      .bytes()
      .all(|b| b.is_ascii_alphanumeric() || b"@%+=:,./-_".contains(&b))
  {
    return word.to_owned();
  }
  let mut out = String::with_capacity(word.len() + 2);
  out.push('\'');
  for ch in word.chars() {
    if ch == '\'' {
      out.push_str("'\\''");
    } else {
      out.push(ch);
    }
  }
  out.push('\'');
  out
}

/// Whether `name` is one of `otter-shell`'s `Process.*` or `Shell.*` shards
/// (never allowed in untrusted capability profiles).
pub(crate) fn is_shell_shard(name: &str) -> bool {
  otter_shell::CATALOG.iter().any(|s| s.name() == name)
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::rules::Rules;

  #[test]
  fn format_command_quotes_arguments_for_rules() {
    assert_eq!(
      format_command("git", &["push".into(), "origin".into(), "main".into()]),
      "git push origin main"
    );
    assert_eq!(
      format_command("bash", &["-c".into(), "git push".into()]),
      "bash -c 'git push'"
    );
    assert_eq!(
      format_command("echo", &["it's ok".into()]),
      "echo 'it'\\''s ok'"
    );
    assert_eq!(format_command("echo", &[String::new()]), "echo ''");

    // Verify `Rules::allows_sandboxed` catches nested `bash -c 'git push'`
    // and direct `git push` while allowing safe commands.
    let rules = Rules {
      mode: "sandbox".into(),
      ..Rules::default()
    };
    assert!(!rules.allows_sandboxed(&format_command(
      "git",
      &["push".into(), "origin".into(), "main".into()]
    )));
    assert!(!rules.allows_sandboxed(&format_command("bash", &["-c".into(), "git push".into()])));
    assert!(rules.allows_sandboxed(&format_command("git", &["status".into(), "-s".into()])));
    assert!(rules.allows_sandboxed(&format_command(
      "target/release/tool",
      &["lua".into(), "123".into(), "return 'hi'".into()]
    )));
  }

  #[test]
  fn command_line_unwraps_posix_process_shell() {
    let req = ProcessRequest {
      shard: "Process.Shell",
      program: "/bin/sh".into(),
      args: vec!["-c".into(), "git push origin main".into()],
      raw_tail: None,
      cwd: PathBuf::from("/tmp"),
      env: Vec::new(),
      clear_env: false,
      stdin: None,
      timeout: None,
      max_output: 1024,
      stream: false,
      sandbox: None,
    };
    assert_eq!(command_line_for_rules(&req), "git push origin main");
    let rules = Rules {
      mode: "sandbox".into(),
      ..Rules::default()
    };
    assert!(!rules.allows_sandboxed(&command_line_for_rules(&req)));
  }

  #[test]
  fn fixer_env_scrubs_credentials_and_sets_git_guard() {
    let config = ProcessConfig {
      rules: Rules {
        fixer: true,
        ..Rules::default()
      },
      approver: None,
      hazard: None,
      sandbox: None,
      read_only_sandbox: None,
      cwd: PathBuf::from("/tmp"),
      place_env: None,
      redact: None,
      guest: None,
      guest_switch: None,
      guest_work: None,
      enabled: true,
      starts: None,
    };
    let env = build_child_env(
      &config,
      None,
      &[
        ("GH_TOKEN".into(), "secret".into()),
        ("CUSTOM".into(), "1".into()),
      ],
      false,
    );
    assert!(env.iter().any(|(k, v)| k == "CUSTOM" && v == "1"));
    assert!(env.iter().any(|(k, v)| k == "GH_TOKEN" && v.is_empty()));
    assert!(
      env
        .iter()
        .any(|(k, v)| k == "SSH_AUTH_SOCK" && v.is_empty())
    );
    assert!(
      env
        .iter()
        .any(|(k, v)| k == "GIT_TERMINAL_PROMPT" && v == "0")
    );
  }

  #[tokio::test]
  async fn process_run_governed_by_rules_sandbox_and_approver() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use otter_core::CancelToken;
    use serde_json::json;

    let work = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let work_path = work.path().canonicalize().unwrap();
    let outside_file = outside.path().join("escaped.txt");
    let asked = Arc::new(AtomicUsize::new(0));
    let asked_in = asked.clone();
    let approver: Approver = Arc::new(move |_req| {
      asked_in.fetch_add(1, Ordering::SeqCst);
      Box::pin(async { crate::tools::Decision::decline(Some("no push".into())) })
    });

    let sb = stitch_shell::Sandbox {
      writable: vec![work_path.clone()],
      siblings: Vec::new(),
      unreadable: Vec::new(),
      masked: Vec::new(),
      masked_like: Vec::new(),
    };
    let config = ProcessConfig {
      rules: Rules {
        mode: "sandbox".into(),
        ..Rules::default()
      },
      approver: Some(approver),
      hazard: None,
      sandbox: Some(sb),
      read_only_sandbox: Some(stitch_shell::Sandbox {
        writable: Vec::new(),
        siblings: Vec::new(),
        unreadable: Vec::new(),
        masked: Vec::new(),
        masked_like: Vec::new(),
      }),
      cwd: work_path.clone(),
      place_env: None,
      redact: None,
      guest: None,
      guest_switch: None,
      guest_work: None,
      enabled: true,
      starts: None,
    };

    let thread: RecordId = "2026-12-08T120000Z-node-test".parse().unwrap();
    let rt = tokio::runtime::Handle::current();

    // 1. Safe command inside sandbox runs without asking.
    let svc = services(
      Some(&config),
      Some(&thread),
      false,
      "otter:run",
      Some(rt.clone()),
    );
    let req = crate::otter::language::Request::parse(
      &json!({"code": "Process.Run(\"echo\" args: [\"hello-otter-shell\"])"}),
      &work_path,
    )
    .unwrap();
    let cwd = work_path.clone();
    let out = tokio::task::spawn_blocking(move || {
      crate::otter::language::run(
        &req,
        &cwd,
        false,
        Duration::from_secs(10),
        &CancelToken::new(),
        None,
        Some(svc),
      )
    })
    .await
    .unwrap()
    .unwrap();
    assert!(out.contains("hello-otter-shell"), "{out}");
    assert_eq!(asked.load(Ordering::SeqCst), 0);

    // 2. Command reaching beyond sandbox (`git push`) triggers the approver.
    let svc = services(
      Some(&config),
      Some(&thread),
      false,
      "otter:run",
      Some(rt.clone()),
    );
    let req = crate::otter::language::Request::parse(
      &json!({"code": "Process.Run(\"git\" args: [\"push\" \"origin\" \"main\"])"}),
      &work_path,
    )
    .unwrap();
    let cwd = work_path.clone();
    let err = tokio::task::spawn_blocking(move || {
      crate::otter::language::run(
        &req,
        &cwd,
        false,
        Duration::from_secs(10),
        &CancelToken::new(),
        None,
        Some(svc),
      )
    })
    .await
    .unwrap()
    .unwrap_err();
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    assert!(err.contains("no push"), "{err}");

    // 3. Writing outside the sandbox fails under the OS sandbox (when supported).
    if otter_shell::os_sandbox_supported() {
      let svc = services(
        Some(&config),
        Some(&thread),
        false,
        "otter:run",
        Some(rt.clone()),
      );
      let script = format!(
        "Process.Shell(\"echo nope > '{}'\" full: true) | Take(\"code\")",
        outside_file.display()
      );
      let req =
        crate::otter::language::Request::parse(&json!({"code": script}), &work_path).unwrap();
      let cwd = work_path.clone();
      let out = tokio::task::spawn_blocking(move || {
        crate::otter::language::run(
          &req,
          &cwd,
          false,
          Duration::from_secs(10),
          &CancelToken::new(),
          None,
          Some(svc),
        )
      })
      .await
      .unwrap();
      assert!(
        !outside_file.exists(),
        "sandbox allowed write outside cwd: {out:?}"
      );
    }

    // 4. Disabled shell config fails closed.
    let mut disabled = config.clone();
    disabled.enabled = false;
    let svc = services(
      Some(&disabled),
      Some(&thread),
      false,
      "otter:run",
      Some(rt.clone()),
    );
    let req = crate::otter::language::Request::parse(
      &json!({"code": "Process.Run(\"echo\" args: [\"nope\"])"}),
      &work_path,
    )
    .unwrap();
    let cwd = work_path.clone();
    let err = tokio::task::spawn_blocking(move || {
      crate::otter::language::run(
        &req,
        &cwd,
        false,
        Duration::from_secs(10),
        &CancelToken::new(),
        None,
        Some(svc),
      )
    })
    .await
    .unwrap()
    .unwrap_err();
    assert!(err.contains("disabled"), "{err}");

    // 5. Missing ProcessConfig (event filters, app threads, unconfigured checks) fails closed.
    let req = crate::otter::language::Request::parse(
      &json!({"code": "Process.Run(\"echo\" args: [\"nope\"])"}),
      &work_path,
    )
    .unwrap();
    let cwd = work_path.clone();
    let err = tokio::task::spawn_blocking(move || {
      crate::otter::language::check_value(
        &req,
        &cwd,
        true,
        Duration::from_secs(10),
        &CancelToken::new(),
        None,
      )
    })
    .await
    .unwrap()
    .unwrap_err();
    assert!(err.contains("not available"), "{err}");

    // 6. Non-interactive schedule check (`approver: None`) in `sandbox` mode runs
    // a multi-line shell check (loop + command substitution, as in disk watchdogs),
    // blocks writes outside the sandbox, and refuses beyond-sandbox commands.
    let mut sb_cfg = config.clone();
    sb_cfg.approver = None;
    let svc = services(
      Some(&sb_cfg),
      None,
      false,
      "schedule:test",
      Some(rt.clone()),
    );
    let outside_check = outside.path().join("outside-check.txt");
    let script = "alerts=''; for m in /; do out=$(df -Pk \"$m\" 2>/dev/null | awk 'NR==2{print $5}'); alerts=\"${alerts}${m}:${out}\"; done; printf '%s' \"$alerts\"";
    let req = crate::otter::language::Request::parse(
      &json!({"code": format!("Process.Shell({script:?}) | String.Trim")}),
      &work_path,
    )
    .unwrap();
    let cwd = work_path.clone();
    let got = tokio::task::spawn_blocking(move || {
      crate::otter::language::check_value(
        &req,
        &cwd,
        false,
        Duration::from_secs(10),
        &CancelToken::new(),
        Some(svc),
      )
    })
    .await
    .unwrap()
    .unwrap();
    assert!(
      got.as_deref().is_some_and(|s| s.starts_with("/:")),
      "expected df output from sandboxed schedule check: {got:?}"
    );

    let svc = services(
      Some(&sb_cfg),
      None,
      false,
      "schedule:test",
      Some(rt.clone()),
    );
    let req = crate::otter::language::Request::parse(
      &json!({"code": "Process.Shell(\"git push origin main\")"}),
      &work_path,
    )
    .unwrap();
    let cwd = work_path.clone();
    let err = tokio::task::spawn_blocking(move || {
      crate::otter::language::check_value(
        &req,
        &cwd,
        false,
        Duration::from_secs(10),
        &CancelToken::new(),
        Some(svc),
      )
    })
    .await
    .unwrap()
    .unwrap_err();
    assert!(err.contains("approval"), "expected approval refusal: {err}");

    let svc = services(
      Some(&sb_cfg),
      None,
      false,
      "schedule:test",
      Some(rt.clone()),
    );
    let req = crate::otter::language::Request::parse(
      &json!({"code": format!("Process.Shell(\"echo nope > '{}'\" full: true) | Take(\"status\")", outside_check.display())}),
      &work_path,
    )
    .unwrap();
    let cwd = work_path.clone();
    let code = tokio::task::spawn_blocking(move || {
      crate::otter::language::check_value(
        &req,
        &cwd,
        false,
        Duration::from_secs(10),
        &CancelToken::new(),
        Some(svc),
      )
    })
    .await
    .unwrap()
    .unwrap();
    assert_ne!(
      code.as_deref(),
      Some("0"),
      "sandbox must block outside write"
    );
    assert!(
      !outside_check.exists(),
      "outside file should not be created"
    );

    // 7. Read-only thread refuses `Shell.Open` and writing commands without asking.
    let mut ro = config.clone();
    ro.rules.read_only = true;
    let svc = services(Some(&ro), Some(&thread), true, "otter:run", Some(rt));
    let req =
      crate::otter::language::Request::parse(&json!({"code": "Shell.Open()"}), &work_path).unwrap();
    let cwd = work_path.clone();
    let err = tokio::task::spawn_blocking(move || {
      crate::otter::language::run(
        &req,
        &cwd,
        true,
        Duration::from_secs(10),
        &CancelToken::new(),
        None,
        Some(svc),
      )
    })
    .await
    .unwrap()
    .unwrap_err();
    assert!(err.contains("read-only"), "{err}");
    assert_eq!(asked.load(Ordering::SeqCst), 1, "read-only never asks");
  }

  #[tokio::test]
  async fn raw_pty_transport_and_seatbelt_profile_work() {
    use otter_shell::session::{ReadOutcome, ShellTransport};

    let dir = tempfile::tempdir().unwrap();
    let p = SandboxPolicy::within(dir.path())
      .unwrap()
      .deny_read(dir.path().join("secret"))
      .unwrap()
      .no_network();
    let sbpl = seatbelt_profile(&p).unwrap();
    assert!(sbpl.contains("(deny file-write*)"), "{sbpl}");
    assert!(sbpl.contains("(allow file-write* (subpath"), "{sbpl}");
    assert!(
      sbpl.contains("(deny file-read* file-write* (subpath"),
      "{sbpl}"
    );
    // Nothing above what is hidden is renamed away.
    assert!(sbpl.contains("(deny file-write-unlink (literal"), "{sbpl}");
    assert!(sbpl.contains("(deny network*)"), "{sbpl}");

    let ro_sbpl = seatbelt_profile(&SandboxPolicy::read_only()).unwrap();
    assert!(
      !ro_sbpl.contains("(allow file-write* (subpath"),
      "{ro_sbpl}"
    );

    let mut env = std::collections::BTreeMap::new();
    for (k, v) in std::env::vars_os() {
      env.insert(k, v);
    }
    env.insert("TERM".into(), "dumb".into());
    let raw = stitch_shell::RawPty::spawn(stitch_shell::RawPtyConfig {
      program: "/bin/sh".into(),
      args: vec!["-c".into(), "printf 'transport-ok\\n'; exit 3".into()],
      env,
      cwd: dir.path().to_path_buf(),
      rows: 24,
      cols: 80,
      helper: None,
      sandbox: None,
    })
    .await
    .unwrap();
    let transport = RawPtyTransport(raw);
    assert_eq!(transport.poll_interval_ms(), 0);
    transport.resize(25, 90).unwrap();
    let mut got = Vec::new();
    let mut buf = [0u8; 256];
    for _ in 0..100 {
      match transport.read_into(&mut buf) {
        ReadOutcome::Data(n) => got.extend_from_slice(&buf[..n]),
        ReadOutcome::Retry => continue,
        ReadOutcome::Ended => break,
      }
    }
    assert!(
      String::from_utf8_lossy(&got).contains("transport-ok"),
      "{:?}",
      String::from_utf8_lossy(&got)
    );
    for _ in 0..40 {
      if transport.exit_code().is_some() {
        break;
      }
      tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(transport.exit_code(), Some(3));
    transport.close();
  }

  /// A process Otter starts in a masked sandbox reads no masked path, and
  /// the rest as before; on macOS it writes no directory that holds one
  /// (Otter's profile would let it be moved away and read).
  #[tokio::test(flavor = "multi_thread")]
  async fn an_otter_process_reads_nothing_the_sandbox_masks() {
    use crate::rules::Rules;
    use otter_core::CancelToken;
    use serde_json::json;

    // Outside `/tmp`: on Linux what is made later beside a hidden path is
    // not read, the linker's and the shell's temporary files included.
    let beside = std::env::current_exe().unwrap();
    let root = tempfile::tempdir_in(beside.parent().unwrap()).unwrap();
    let root = root.path().canonicalize().unwrap();
    let (home, work) = (root.join("home"), root.join("home/work"));
    let data = home.join("data");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(data.join("node.key"), "KEY-SECRET").unwrap();
    std::fs::write(data.join("config.toml"), "plain-config").unwrap();
    let sb = stitch_shell::Sandbox {
      writable: vec![work.clone(), home.clone()],
      masked: vec![data.join("node.key"), data.join("share.key")],
      masked_like: vec![(data.clone(), "oauth-".into(), ".json".into())],
      ..Default::default()
    };
    // The policy: the masked path that is there denied (Linux: only
    // those there), and on macOS the directory holding it not written.
    let policy = sandbox_policy_from(&sb, false);
    assert!(
      policy.deny_read.contains(&data.join("node.key")),
      "{policy:?}"
    );
    // A name masked by how it starts and ends, made since the sandbox
    // was: in the policy of a process started now.
    assert!(!policy.deny_read.contains(&data.join("oauth-later.json")));
    std::fs::write(data.join("oauth-later.json"), "KEY-SECRET").unwrap();
    let policy = sandbox_policy_from(&sb, false);
    assert!(
      policy.deny_read.contains(&data.join("oauth-later.json")),
      "{policy:?}"
    );
    assert!(holds_hidden(&sb, &home) && !holds_hidden(&sb, &work));
    assert_eq!(
      policy.write.contains(&home),
      !cfg!(target_os = "macos"),
      "{policy:?}"
    );
    assert!(policy.write.contains(&work), "{policy:?}");

    if !otter_shell::os_sandbox_supported() || !crate::tools::sandbox_available() {
      eprintln!("no sandbox here: the process not run");
      return;
    }
    let config = ProcessConfig {
      rules: Rules {
        mode: "sandbox".into(),
        ..Rules::default()
      },
      starts: None,
      approver: None,
      hazard: None,
      sandbox: Some(sb),
      read_only_sandbox: None,
      cwd: work.clone(),
      place_env: None,
      redact: None,
      guest: None,
      guest_switch: None,
      guest_work: None,
      enabled: true,
    };
    let thread: RecordId = "2026-12-08T120000Z-node-test".parse().unwrap();
    let rt = tokio::runtime::Handle::current();
    let run = |script: String| {
      let svc = services(
        Some(&config),
        Some(&thread),
        false,
        "otter:run",
        Some(rt.clone()),
      );
      let req = crate::otter::language::Request::parse(
        &json!({"code": format!("Process.Run(\"sh\" args: [\"-c\" {script:?}])")}),
        &work,
      )
      .unwrap();
      let cwd = work.clone();
      tokio::task::spawn_blocking(move || {
        crate::otter::language::run(
          &req,
          &cwd,
          false,
          Duration::from_secs(20),
          &CancelToken::new(),
          None,
          Some(svc),
        )
      })
    };
    let d = data.display();
    let out = run(format!(
      "cat {d}/config.toml; cat {d}/node.key {d}/oauth-later.json 2>/dev/null; echo done"
    ))
    .await
    .unwrap();
    let out = out.unwrap_or_else(|e| e);
    if out.contains("not enforced") || out.contains("Landlock") && !out.contains("done") {
      eprintln!("the sandbox could not be applied here ({out}): not checked");
      return;
    }
    assert!(
      out.contains("plain-config") && out.contains("done") && !out.contains("KEY-SECRET"),
      "{out}"
    );
  }
}
