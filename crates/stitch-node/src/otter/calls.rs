//! `Tool.Call`: Otter code calling the thread's tools (design §2.17).
//!
//! - **The shard** takes the arguments (a table, or none) as its input and
//!   the tool's name as its parameter, and outputs the tool's text result.
//!   A failed call fails the shard with what the tool said, so `Maybe`
//!   catches it. Images it returns go on with `otter_run`'s result
//!   ([`MAX_IMAGES`], the latest), the String noting them.
//! - **Dispatch:** `otter_run` inserts a [`ToolCalls`] service into its
//!   mesh: the sending end of a channel. The shard sends each call on it
//!   and waits for the answer; `otter_run`'s own call, still running in
//!   the thread's tool dispatcher, serves the channel ([`serve`]) by
//!   calling the dispatcher, so each call is the thread's own: its tool
//!   and skill sets, its approver, its rules. Where no service is (a
//!   skill's tool, a schedule's check), the shard fails: no tools there.
//! - **Approvals stay per tool:** `otter_run` never asks because of
//!   `Tool.Call` (its approval reads the effects compiled against
//!   [`APPROVAL_CATALOG`]'s `Tool.Call`, which has none); each call asks
//!   as its tool does when the model calls it, the question marked as
//!   coming from a script ([`SCRIPT`]).
//! - **Refused:** `otter_run` itself and what weaves threads or wakes
//!   later ([`REFUSED`]).
//! - **Stopping:** a call the script stops waiting for (cancelled, out of
//!   time) closes its answer's channel, and the call is dropped, as an
//!   interrupted call of the model's is; `otter_run`'s own call dropped
//!   drops them all. A call still waiting on the user's approval when the
//!   run runs out of time is named in the run's error ([`Waiting`]): the
//!   question cannot outlast the run, so the model learns to call the
//!   tool directly, where it waits for the user.

use std::future::Future;
use std::sync::Arc;

use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use otter_core::args::Args;
use otter_core::compose::ComposeCtx;
use otter_core::describe::{
  Forms, InputDesc, OutputDesc, ParamDecl, Params, Requirement, ShardDesc, Targets, TypeName,
};
use otter_core::instance::LeafCtx;
use otter_core::shards::Operand;
use otter_core::shards::async_shard::{AsyncShard, async_type};
use otter_core::signature::{Effects, Lifetime};
use otter_core::{Composed, Error, Result, ShardType, Type, Var};
use otter_io::IoTask;
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

use crate::tools::{BoxFuture, ToolImage, ToolOutcome};

/// The shard's name.
pub(crate) const NAME: &str = "Tool.Call";

/// Tools a script may not call: `otter_run` (no recursion), and those that
/// weave threads or wake this one later: their work outlives the script
/// and belongs to the model's own turn.
pub(crate) const REFUSED: [&str; 10] = [
  "otter_run",
  "spawn",
  "self_improve",
  "send",
  "wait",
  "cancel",
  "wake_at",
  "schedule",
  "subscribe",
  "transfer",
];

/// Tools a script may not call because they wait on the user far longer
/// than `otter_run` may run (a handoff waits up to 30 minutes): called
/// directly, they keep their own wait, approval and cancellation.
pub(crate) const DIRECT_ONLY: [&str; 2] = ["desktop_handoff", "phone_handoff"];

/// Images a script's calls return, passed on with `otter_run`'s result at
/// most: the latest kept, a note for the rest.
pub(crate) const MAX_IMAGES: usize = 8;

/// The images a script's calls returned, for `otter_run`'s result: the
/// latest [`MAX_IMAGES`], and how many were left out.
#[derive(Debug, Default)]
pub(crate) struct Images {
  pub kept: std::collections::VecDeque<ToolImage>,
  pub dropped: usize,
}

/// [`Images`], filled by the calls a run serves.
pub(crate) type Passed = Arc<std::sync::Mutex<Images>>;

impl Images {
  /// Keeps `images`, the oldest left out past the cap.
  fn add(&mut self, images: Vec<ToolImage>) {
    for i in images {
      self.kept.push_back(i);
      if self.kept.len() > MAX_IMAGES {
        self.kept.pop_front();
        self.dropped += 1;
      }
    }
  }

  /// Puts the kept images on `out` (`otter_run`'s outcome), with a note
  /// when some were left out.
  pub(crate) fn pass_on(self, out: &mut ToolOutcome) {
    if self.dropped > 0 {
      out.output.push_str(&format!(
        "\n[{} earlier image{} from Tool.Call left out: otter_run passes on at most {MAX_IMAGES} \
         images, the latest; capture again, or split the work over several runs, to see more]",
        self.dropped,
        if self.dropped == 1 { "" } else { "s" },
      ));
    }
    out.images.extend(self.kept);
  }
}

tokio::task_local! {
  /// Set while a script's call runs: questions it asks say so
  /// (`ApprovalRequest::new`), and the tools waiting on one are kept.
  pub(crate) static SCRIPT: Waiting;
}

/// The tools of one `otter_run` whose calls wait on the user's approval:
/// a name stays when its wait is dropped unanswered (the run out of
/// time), so the run's error can say why it took so long.
pub(crate) type Waiting = Arc<std::sync::Mutex<Vec<String>>>;

/// What a question asked by a script's call starts with.
pub(crate) const FROM_SCRIPT: &str = "[from otter_run, Tool.Call] ";

/// Whether the current task runs a script's call.
pub(crate) fn in_script() -> bool {
  SCRIPT.try_with(|_| ()).is_ok()
}

/// The script run whose call the current task runs: the same for its calls,
/// another for another run's.
#[cfg(not(any(target_os = "ios", target_os = "visionos")))]
pub(crate) fn run() -> Option<Arc<dyn std::any::Any + Send + Sync>> {
  SCRIPT.try_with(|w| w.clone() as _).ok()
}

/// Runs `asking` (a call's wait on the user's approval), its tool kept in
/// the script's [`Waiting`] until answered, when it runs a script's call.
pub(crate) async fn awaiting_approval<T>(name: &str, asking: impl Future<Output = T>) -> T {
  let Ok(waiting) = SCRIPT.try_with(Arc::clone) else {
    return asking.await;
  };
  waiting.lock().unwrap().push(name.to_owned());
  let answer = asking.await;
  let mut w = waiting.lock().unwrap();
  if let Some(i) = w.iter().position(|n| n == name) {
    w.remove(i);
  }
  answer
}

/// What an `otter_run` out of time adds when calls of its script were
/// still waiting on the user's approval.
pub(crate) fn still_waiting(waiting: &Waiting) -> Option<String> {
  let mut names = waiting.lock().unwrap().clone();
  names.sort();
  names.dedup();
  if names.is_empty() {
    return None;
  }
  let list = names.join(", ");
  let verb = if names.len() == 1 { "was" } else { "were" };
  Some(format!(
    "{list} {verb} still waiting for the user's approval (the question is withdrawn): a script's \
     Tool.Call cannot wait past otter_run's time limit. Call {list} directly, where its approval \
     waits for the user, or have it allowed (`[otter] allow`)."
  ))
}

/// One call a script makes.
pub(crate) struct Call {
  pub name: String,
  pub input: Value,
  /// The tool's text, or why it failed.
  pub reply: oneshot::Sender<std::result::Result<String, String>>,
}

/// The mesh service through which `Tool.Call` reaches the thread's tools.
pub(crate) struct ToolCalls {
  pub(super) tx: mpsc::UnboundedSender<Call>,
}

impl ToolCalls {
  /// The service, and the calls it receives, for [`serve`].
  pub(crate) fn new() -> (Arc<ToolCalls>, mpsc::UnboundedReceiver<Call>) {
    let (tx, rx) = mpsc::unbounded_channel();
    (Arc::new(ToolCalls { tx }), rx)
  }
}

/// Calls a tool of the thread by name, as the model would.
pub(crate) type Dispatch<'a> =
  dyn Fn(String, Value) -> BoxFuture<'a, ToolOutcome> + Send + Sync + 'a;

/// Runs `work` (the script of `thread`) while serving its calls through
/// `dispatch`: several at once when the script makes them so. When `work`
/// ends, calls still in flight are dropped. Those waiting on the user's
/// approval when dropped stay in `waiting`; the images calls return go to
/// `passed`, for `otter_run`'s result.
pub(crate) async fn serve<T>(
  thread: &str,
  work: impl Future<Output = T>,
  mut calls: mpsc::UnboundedReceiver<Call>,
  dispatch: &Dispatch<'_>,
  waiting: &Waiting,
  passed: &Passed,
) -> T {
  let mut work = std::pin::pin!(work);
  let mut inflight = FuturesUnordered::new();
  loop {
    tokio::select! {
      done = &mut work => return done,
      Some(call) = calls.recv() => {
        inflight.push(answer(thread, call, dispatch, waiting.clone(), passed.clone()));
      }
      Some(()) = inflight.next(), if !inflight.is_empty() => {}
    }
  }
}

/// One call: refused, or run with its questions marked, until the script
/// stops waiting for it.
async fn answer(
  thread: &str,
  call: Call,
  dispatch: &Dispatch<'_>,
  waiting: Waiting,
  passed: Passed,
) {
  let Call {
    name,
    input,
    mut reply,
  } = call;
  if let Some(why) = refused(&name) {
    let _ = reply.send(Err(why));
    return;
  }
  let mut out = tokio::select! {
    out = SCRIPT.scope(waiting, dispatch(name.clone(), input)) => out,
    () = reply.closed() => return,
  };
  // What it spent counts with `otter_run`'s own call (`tools::spending`).
  if let Some(s) = out.spent.take() {
    crate::tools::also_spent(s);
  }
  // Its images go on with `otter_run`'s result (at most `MAX_IMAGES`).
  let images = std::mem::take(&mut out.images);
  let shown = images.len();
  passed.lock().unwrap().add(images);
  if let Some(w) = dropped(thread, &name, &out) {
    eprintln!("{w}");
  }
  let _ = reply.send(text_of(&name, out, shown));
}

/// Why a script may not call `name`, if it may not.
fn refused(name: &str) -> Option<String> {
  if REFUSED.contains(&name) {
    return Some(format!(
      "{name} cannot be called from a script (Tool.Call): call it directly. A script may call \
       any other tool the thread has, but not otter_run, nor spawn, self_improve, send, wait, \
       cancel, wake_at, schedule or subscribe"
    ));
  }
  if DIRECT_ONLY.contains(&name) {
    return Some(format!(
      "{name} cannot be called from a script (Tool.Call): it waits for the user (up to 30 \
       minutes), longer than otter_run may run. Call {name} directly, by name, so it can wait \
       for the user: it is in your tool list once you read its skill with read_skill"
    ));
  }
  None
}

/// The node log's warning when a script's call of `name` loses images of
/// its result: those it made for the reply (`generate_image`), which
/// `otter_run` does not pass on, as it does the others (design §2.17).
fn dropped(thread: &str, name: &str, out: &ToolOutcome) -> Option<String> {
  let images = out.generated.len();
  (images > 0).then(|| {
    format!(
      "otter: warning: thread {thread}: Tool.Call({name}) in otter_run dropped {images} \
       image{} of its result (the script got a note)",
      if images == 1 { "" } else { "s" }
    )
  })
}

/// What the script gets of an outcome: its text, without the note that
/// the user approved it, a note for the `passed` images that go on with
/// `otter_run`'s result, and one for those it cannot have.
fn text_of(name: &str, out: ToolOutcome, passed: usize) -> std::result::Result<String, String> {
  let mut text = out
    .output
    .strip_prefix("(approved by the user)\n")
    .map(str::to_owned)
    .unwrap_or(out.output);
  if passed > 0 {
    text.push_str(&format!(
      "\n[{passed} image{} passed on with otter_run's result]",
      if passed == 1 { "" } else { "s" },
    ));
  }
  let images = out.images.len() + out.generated.len();
  if images > 0 {
    text.push_str(&format!(
      "\n[{images} image{} not shown: call {name} directly to see {}]",
      if images == 1 { "" } else { "s" },
      if images == 1 { "it" } else { "them" }
    ));
  }
  if out.ok { Ok(text) } else { Err(text) }
}

static PARAMS: &[ParamDecl] = &[ParamDecl {
  name: "tool",
  help: "The tool's name, as the model's tool list or a skill gives it (`youtube_video`, \
         `shell_run`, `github__get_issue`): a literal, or a String variable.",
  forms: Forms::LITERAL.or(Forms::VARIABLE),
  types: &[TypeName::String],
  requirement: Requirement::Required,
  ty: None,
}];

const SUMMARY: &str = "Calls one of the thread's tools (any tool the model can call: built-in, \
  MCP, a skill's, lazy ones too) with its input as the arguments, and outputs the tool's text \
  result.";

const HELP: &str = "`{video: \"dQw4w9WgXcQ\"} | Tool.Call(\"youtube_video\")`: the input is \
  the tool's arguments, a table as its schema says (none for no arguments); the output is what \
  the tool returned, as a String (JSON results are text: `FromJson` reads them). A failed call \
  fails the shard with the tool's message, so `Maybe` catches it. Each call is approved as \
  the tool is when the model calls it (the rules, yolo, `[otter] allow`, \"always\" answers, \
  read-only threads), the question saying it comes from otter_run; otter_run itself never \
  asks because of Tool.Call. Images a tool returns go on with otter_run's result (at most 8 a \
  run, the latest), the String noting them. Not callable: otter_run, spawn, self_improve, send, \
  wait, cancel, wake_at, schedule, subscribe, and desktop_handoff and phone_handoff (they wait for the user \
  longer than a run lasts: call them directly). Only in otter_run: elsewhere (a \
  skill's tool, a schedule's check) it fails, there being no tools there. Calls on several \
  wires run at once.";

const fn desc(effects: Effects) -> ShardDesc {
  ShardDesc {
    name: NAME,
    version: 1,
    summary: SUMMARY,
    help: HELP,
    params: Params::Declared(PARAMS),
    input: InputDesc::Types(&[TypeName::Table, TypeName::None]),
    output: OutputDesc::Fixed(TypeName::String),
    targets: Targets::NativeOnly,
    aliases: &[],
    effects,
    lifetime: Lifetime::Stateless,
  }
}

/// `Tool.Call`. `APPROVING`: the form `otter_run`'s approval compiles
/// against, with no effects of its own, since each call is approved as its
/// tool is; never run.
struct ToolCall<const APPROVING: bool>;

impl<const APPROVING: bool> AsyncShard for ToolCall<APPROVING> {
  type Compiled = Operand;
  type Op = IoTask;
  const DESC: ShardDesc = desc(if APPROVING {
    Effects::NONE
  } else {
    Effects::IO_WAIT
  });

  fn compose(args: &Args, ctx: &mut ComposeCtx<'_>) -> Result<Composed<Operand>> {
    let (tool, _) = Operand::compose_arg(args, "tool", NAME, ctx)?;
    Ok(Composed {
      compiled: tool,
      output: Type::string(),
    })
  }

  fn start(tool: &Operand, ctx: &mut impl LeafCtx, input: &Var) -> Result<IoTask> {
    let Some(name) = tool.get(ctx).as_str().map(str::to_owned) else {
      return Err(Error::Activation(format!("{NAME}: tool is not a String")));
    };
    let Some(calls) = ctx.services().get_arc::<ToolCalls>() else {
      return Err(Error::Activation(format!(
        "{NAME}({name}): no tools here: Tool.Call works in otter_run, which calls the thread's \
         tools; a skill's tool or a schedule's check has none"
      )));
    };
    let input = match input {
      Var::None => Value::Object(Default::default()),
      v => {
        let text = otter_core::json::write(v)
          .map_err(|e| Error::Activation(format!("{NAME}({name}): the arguments: {e}")))?;
        serde_json::from_str(&text)
          .map_err(|e| Error::Activation(format!("{NAME}({name}): the arguments: {e}")))?
      }
    };
    Ok(otter_io::runtime::spawn(move |cancel| async move {
      let (reply, answer) = oneshot::channel();
      calls
        .tx
        .send(Call {
          name: name.clone(),
          input,
          reply,
        })
        .map_err(|_| format!("{NAME}({name}): the tools are gone (otter_run ended)"))?;
      tokio::select! {
        a = answer => match a {
          Ok(Ok(text)) => Ok(Var::string(text.as_str())),
          Ok(Err(why)) => Err(format!("{name}: {why}")),
          Err(_) => Err(format!("{NAME}({name}): the call was dropped")),
        },
        () = cancel.cancelled() => Err(format!("{NAME}({name}): cancelled")),
      }
    }))
  }
}

static TOOL_CALL: ShardType = async_type::<ToolCall<false>>();
static TOOL_CALL_APPROVING: ShardType = async_type::<ToolCall<true>>();

/// The shard as scripts run it.
pub(crate) static CATALOG: &[&ShardType] = &[&TOOL_CALL, &super::decide::DECIDE];

/// The shard as `otter_run`'s approval compiles it: no effects of its own.
pub(crate) static APPROVAL_CATALOG: &[&ShardType] =
  &[&TOOL_CALL_APPROVING, &super::decide::DECIDE_APPROVING];

#[cfg(test)]
mod tests {
  use super::*;

  fn image(n: usize) -> ToolImage {
    ToolImage {
      path: format!("/x{n}.png").into(),
      label: None,
      media_type: "image/png".into(),
    }
  }

  #[test]
  fn a_script_gets_the_text_without_the_approval_note_and_a_note_for_images() {
    let out = ToolOutcome::ok("(approved by the user)\nseen");
    // Its images passed on with otter_run's result.
    assert_eq!(
      text_of("view_file", out.clone(), 1),
      Ok("seen\n[1 image passed on with otter_run's result]".into())
    );
    let mut failed = out.clone();
    failed.ok = false;
    assert_eq!(
      text_of("view_file", failed, 2),
      Err("seen\n[2 images passed on with otter_run's result]".into())
    );
    assert_eq!(
      text_of("x", ToolOutcome::ok("plain"), 0),
      Ok("plain".into())
    );
    // Images made for the reply are not passed on: a note, and the node's
    // log says so, naming the thread and the tool.
    let mut made = ToolOutcome::ok("made");
    made.generated.push(stitch_records::Attachment {
      hash: stitch_records::BlobHash::of(b"png"),
      media_type: "image/png".into(),
      name: None,
      bytes: 3,
    });
    assert_eq!(
      text_of("generate_image", made.clone(), 0),
      Ok("made\n[1 image not shown: call generate_image directly to see it]".into())
    );
    assert_eq!(
      dropped("t1", "generate_image", &made).as_deref(),
      Some(
        "otter: warning: thread t1: Tool.Call(generate_image) in otter_run dropped 1 image \
         of its result (the script got a note)"
      )
    );
    let mut shot = ToolOutcome::ok("seen");
    shot.images.push(image(0));
    assert_eq!(dropped("t1", "browser_screenshot", &shot), None);
    assert_eq!(dropped("t1", "x", &ToolOutcome::ok("plain")), None);
  }

  #[test]
  fn images_are_capped_to_the_latest_with_a_note() {
    let mut kept = Images::default();
    kept.add(vec![image(1), image(2)]);
    let mut out = ToolOutcome::ok("root: 1");
    std::mem::take(&mut kept).pass_on(&mut out);
    assert_eq!(out.output, "root: 1");
    assert_eq!(out.images, vec![image(1), image(2)]);
    for n in 0..MAX_IMAGES + 3 {
      kept.add(vec![image(n)]);
    }
    assert_eq!(kept.dropped, 3);
    let mut out = ToolOutcome::ok("root: 1");
    kept.pass_on(&mut out);
    assert_eq!(
      out.images,
      (3..MAX_IMAGES + 3).map(image).collect::<Vec<_>>()
    );
    assert_eq!(
      out.output,
      format!(
        "root: 1\n[3 earlier images from Tool.Call left out: otter_run passes on at most \
         {MAX_IMAGES} images, the latest; capture again, or split the work over several runs, \
         to see more]"
      )
    );
  }

  #[test]
  fn handoffs_are_refused_with_how_to_call_them() {
    let why = refused("desktop_handoff").unwrap();
    assert!(
      why.contains("Call desktop_handoff directly") && why.contains("read_skill"),
      "{why}"
    );
    assert!(refused("spawn").unwrap().contains("call it directly"));
    assert_eq!(refused("desktop_capture"), None);
    assert_eq!(refused("browser_handoff"), None);
  }

  /// `serve`: an image-returning call's images reach `passed` (capped),
  /// and a refused call never reaches the dispatcher.
  #[tokio::test]
  async fn serve_passes_images_on_and_never_dispatches_a_handoff() {
    let (calls, rx) = ToolCalls::new();
    let seen: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
    let kept = seen.clone();
    let dispatch = move |n: String, i: Value| -> BoxFuture<'static, ToolOutcome> {
      kept.lock().unwrap().push(n);
      Box::pin(async move {
        let k = i["n"].as_u64().unwrap_or(0) as usize;
        let mut o = ToolOutcome::ok(format!("shot {k}"));
        o.images.push(image(k));
        o
      })
    };
    let passed = Passed::default();
    let work = async {
      let mut got = Vec::new();
      for (name, n) in std::iter::once(("desktop_handoff", 0))
        .chain((1..=MAX_IMAGES + 1).map(|n| ("desktop_capture", n)))
      {
        let (reply, answer) = oneshot::channel();
        calls
          .tx
          .send(Call {
            name: name.into(),
            input: serde_json::json!({"n": n}),
            reply,
          })
          .unwrap();
        got.push(answer.await.unwrap());
      }
      got
    };
    let got = serve("t", work, rx, &dispatch, &Default::default(), &passed).await;
    assert!(
      got[0].as_ref().is_err_and(|e| e.contains("directly")),
      "{got:?}"
    );
    assert_eq!(
      got[1],
      Ok("shot 1\n[1 image passed on with otter_run's result]".into())
    );
    assert!(!seen.lock().unwrap().iter().any(|n| n == "desktop_handoff"));
    let p = std::mem::take(&mut *passed.lock().unwrap());
    assert_eq!(p.dropped, 1);
    assert_eq!(
      p.kept.into_iter().collect::<Vec<_>>(),
      (2..=MAX_IMAGES + 1).map(image).collect::<Vec<_>>()
    );
  }
}
