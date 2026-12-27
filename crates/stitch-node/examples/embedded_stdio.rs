//! An embedded node (design §2.35) driven by another program over stdio:
//! the program gives the system prompt and its tools' catalog, says what
//! the user says, and runs each tool call the model makes, answering with
//! its result. One JSON object per line each way; the protocol is in
//! `docs/embedded-stdio.md`.
//!
//! ```text
//! embedded_stdio (--mock <script.jsonl> | --gguf <model.gguf>) [--data <dir>]
//!   [--ctx <tokens>] [--max-tokens <tokens>] [--temperature <t>] [--seed <n>] [--cpu]
//! ```
//!
//! The node opens no socket nor listener, reads no key, configuration or
//! instructions from anywhere, and asks only the model named here: a
//! scripted mock, or a GGUF chat model run in this process (llama.cpp,
//! offline: the file given, nothing downloaded). Without `--data` its
//! records go to a temporary directory removed at the end.

use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use stitch_node::api::{Reply, Request};
use stitch_node::embedded::{Options, Services, Supplied};
use stitch_node::tools::{BoxFuture, ToolOutcome, ToolRunner};
use stitch_providers::{
  Content, Event, External, Message, Provider, Response, Role, StopReason, ToolDef, Usage,
};
use stitch_records::RecordId;
use tokio::io::AsyncBufReadExt;
use tokio::sync::oneshot;

/// What stops a session's model calls and tool calls (`init.budget`).
#[derive(Clone, Debug, Default)]
struct Budget {
  /// Model calls in one turn.
  max_steps: Option<u64>,
  /// Input and output tokens over the session.
  max_tokens: Option<u64>,
  /// Money over the session, where the model's price is known.
  max_usd: Option<f64>,
  /// Seconds since the session's first turn began.
  max_seconds: Option<f64>,
  /// Tool calls over the session.
  max_tool_calls: Option<u64>,
}

impl Budget {
  fn from(v: &Value) -> Budget {
    let u = |k: &str| v.get(k).and_then(Value::as_u64);
    let f = |k: &str| v.get(k).and_then(Value::as_f64);
    Budget {
      max_steps: u("max_steps"),
      max_tokens: u("max_tokens"),
      max_usd: f("max_usd"),
      max_seconds: f("max_seconds"),
      max_tool_calls: u("max_tool_calls"),
    }
  }
}

/// The session: its output, its counts, the tool calls waiting for the
/// program's answer.
struct Session {
  out: Mutex<std::io::Stdout>,
  seq: AtomicU64,
  started: Instant,
  tools: Vec<ToolDef>,
  budget: Budget,
  tool_timeout: Duration,
  state: Mutex<Counts>,
  waiting: Mutex<HashMap<String, oneshot::Sender<(bool, String)>>>,
  /// The program ended its input: tool calls fail at once.
  closed: std::sync::atomic::AtomicBool,
}

#[derive(Default)]
struct Counts {
  turn: u64,
  step: u64,
  first_turn: Option<Instant>,
  model_calls: u64,
  input_tokens: u64,
  output_tokens: u64,
  usd: f64,
  priced: bool,
  tool_calls: u64,
  failed_tool_calls: u64,
  turn_tool_calls: u64,
  turn_failed: u64,
  turn_in: u64,
  turn_out: u64,
  turn_usd: Option<f64>,
  last_text: String,
  stopped: Option<String>,
}

impl Session {
  /// One line out: `type`, the fields, `seq` and `t_ms`.
  fn emit(&self, kind: &str, mut fields: Value) {
    let obj = fields.as_object_mut().expect("an object");
    obj.insert("type".into(), kind.into());
    obj.insert("seq".into(), self.seq.fetch_add(1, Ordering::SeqCst).into());
    obj.insert(
      "t_ms".into(),
      (self.started.elapsed().as_millis() as u64).into(),
    );
    let mut out = self.out.lock().unwrap();
    let _ = writeln!(out, "{fields}");
    let _ = out.flush();
  }

  /// Why the next model call must not be made, if it must not.
  fn over_budget(&self) -> Option<String> {
    let c = self.state.lock().unwrap();
    let b = &self.budget;
    if let Some(m) = b.max_steps
      && c.step >= m
    {
      return Some(format!("max_steps: {} model calls this turn", c.step));
    }
    if let Some(m) = b.max_tokens
      && c.input_tokens + c.output_tokens >= m
    {
      return Some(format!(
        "max_tokens: {} tokens",
        c.input_tokens + c.output_tokens
      ));
    }
    if let Some(m) = b.max_usd
      && c.usd >= m
    {
      return Some(format!("max_usd: {:.6} USD", c.usd));
    }
    if let (Some(m), Some(t)) = (b.max_seconds, c.first_turn)
      && t.elapsed().as_secs_f64() >= m
    {
      return Some(format!("max_seconds: {:.1} s", t.elapsed().as_secs_f64()));
    }
    if let Some(m) = b.max_tool_calls
      && c.tool_calls >= m
    {
      return Some(format!("max_tool_calls: {} tool calls", c.tool_calls));
    }
    None
  }
}

/// The program's tools, as the node's loop calls them.
struct StdioTools(Arc<Session>);

impl ToolRunner for StdioTools {
  fn definitions(&self) -> Vec<ToolDef> {
    self.0.tools.clone()
  }

  fn call<'a>(
    &'a self,
    _thread: &'a RecordId,
    call: &'a str,
    name: &'a str,
    input: &'a Value,
  ) -> BoxFuture<'a, ToolOutcome> {
    Box::pin(async move {
      let s = &self.0;
      let turn = {
        let mut c = s.state.lock().unwrap();
        if let Some(m) = s.budget.max_tool_calls
          && c.tool_calls >= m
        {
          drop(c);
          let why = format!("budget: max_tool_calls ({m}) reached; the call was not made");
          return ToolOutcome::err(why);
        }
        c.tool_calls += 1;
        c.turn_tool_calls += 1;
        c.turn
      };
      let (tx, rx) = oneshot::channel();
      {
        let mut waiting = s.waiting.lock().unwrap();
        if s.closed.load(Ordering::SeqCst) {
          drop(tx);
        } else {
          waiting.insert(call.to_owned(), tx);
        }
      }
      s.emit(
        "tool_call",
        json!({"turn": turn, "id": call, "name": name, "input": input}),
      );
      let (ok, output) = match tokio::time::timeout(s.tool_timeout, rx).await {
        Ok(Ok(r)) => r,
        Ok(Err(_)) => (false, "the program ended before answering".to_owned()),
        Err(_) => {
          s.waiting.lock().unwrap().remove(call);
          (
            false,
            format!("no result within {} s", s.tool_timeout.as_secs_f64()),
          )
        }
      };
      if !ok {
        let mut c = s.state.lock().unwrap();
        c.failed_tool_calls += 1;
        c.turn_failed += 1;
      }
      s.emit(
        "tool_result",
        json!({"turn": turn, "id": call, "name": name, "ok": ok, "output": output}),
      );
      if ok {
        ToolOutcome::ok(output)
      } else {
        ToolOutcome::err(output)
      }
    })
  }

  fn admit<'a>(&'a self, _thread: &'a RecordId) -> BoxFuture<'a, Option<String>> {
    Box::pin(async move {
      let why = self.0.over_budget()?;
      let turn = {
        let mut c = self.0.state.lock().unwrap();
        c.stopped.get_or_insert_with(|| why.clone());
        c.turn
      };
      self
        .0
        .emit("budget_stop", json!({"turn": turn, "reason": why}));
      Some(format!("budget: {why}"))
    })
  }

  fn metered(&self, _thread: &RecordId, model: &str, usage: &Usage, usd: Option<f64>) {
    let (turn, step) = {
      let mut c = self.0.state.lock().unwrap();
      c.model_calls += 1;
      let input = usage.input_tokens + usage.cache_read_tokens + usage.cache_write_tokens;
      c.input_tokens += input;
      c.output_tokens += usage.output_tokens;
      c.turn_in += input;
      c.turn_out += usage.output_tokens;
      if let Some(u) = usd {
        c.usd += u;
        c.priced = true;
        c.turn_usd = Some(c.turn_usd.unwrap_or(0.0) + u);
      }
      (c.turn, c.step)
    };
    self.0.emit(
      "model_call",
      json!({
        "turn": turn, "step": step, "model": model,
        "input_tokens": usage.input_tokens + usage.cache_read_tokens + usage.cache_write_tokens,
        "output_tokens": usage.output_tokens,
        "cache_read_tokens": usage.cache_read_tokens,
        "cache_write_tokens": usage.cache_write_tokens,
        "usd": usd,
      }),
    );
  }
}

/// The model, whichever it is, with each of its answers written out.
#[derive(Debug)]
struct Recorded {
  inner: Model,
  session: Arc<Session>,
  name: String,
}

#[derive(Debug)]
enum Model {
  Mock(Mutex<std::collections::VecDeque<Value>>),
  Gguf {
    generator: Arc<Mutex<stitch_llama::Generator>>,
    max_tokens: u32,
    context: u64,
  },
}

impl std::fmt::Debug for Session {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.write_str("Session")
  }
}

impl External for Recorded {
  fn kind(&self) -> &'static str {
    "local"
  }
  fn label(&self) -> String {
    "a model in this process".into()
  }
  fn is_subscription(&self) -> bool {
    false
  }
  fn has_key(&self) -> bool {
    true
  }
  fn metered(&self) -> bool {
    false
  }
  fn models(&self) -> stitch_providers::BoxFuture<'_, stitch_providers::Result<Vec<String>>> {
    let name = self.name.clone();
    Box::pin(async move { Ok(vec![name]) })
  }
  fn context_window<'a>(
    &'a self,
    _model: &'a str,
  ) -> stitch_providers::BoxFuture<'a, stitch_providers::Result<Option<u64>>> {
    let w = match &self.inner {
      Model::Mock(_) => 200_000,
      Model::Gguf { context, .. } => *context,
    };
    Box::pin(async move { Ok(Some(w)) })
  }
  fn stream<'a>(
    &'a self,
    request: &'a stitch_providers::Request,
    on_event: &'a mut (dyn FnMut(Event) + Send),
  ) -> stitch_providers::BoxFuture<'a, stitch_providers::Result<Response>> {
    Box::pin(async move {
      let (turn, step) = {
        let mut c = self.session.state.lock().unwrap();
        c.step += 1;
        (c.turn, c.step)
      };
      let r = match &self.inner {
        Model::Mock(script) => {
          let next = script.lock().unwrap().pop_front();
          mock_response(&self.name, next, step)
        }
        Model::Gguf {
          generator,
          max_tokens,
          ..
        } => {
          let prompt = chatml(request);
          let (g, max) = (generator.clone(), *max_tokens);
          let made = tokio::task::spawn_blocking(move || {
            g.lock().unwrap().generate(&prompt, max, &["<|im_end|>"])
          })
          .await
          .map_err(|e| local_error(e.to_string()))?
          .map_err(|e| local_error(e.to_string()))?;
          let names: Vec<&str> = request.tools.iter().map(|t| t.name.as_str()).collect();
          parsed(&self.name, &made, step, &names)
        }
      };
      let calls: Vec<Value> = r
        .content
        .iter()
        .filter_map(|c| match c {
          Content::ToolCall { id, name, input } => {
            Some(json!({"id": id, "name": name, "input": input}))
          }
          _ => None,
        })
        .collect();
      let text = r.text();
      if !text.is_empty() {
        on_event(Event::Text(text.clone()));
      }
      self.session.state.lock().unwrap().last_text = text.clone();
      self.session.emit(
        "assistant",
        json!({"turn": turn, "step": step, "text": text, "tool_calls": calls}),
      );
      Ok(r)
    })
  }
}

fn local_error(message: String) -> stitch_providers::Error {
  stitch_providers::Error::Protocol {
    provider: "local",
    message,
  }
}

/// The mock's next answer: `{"text"}`, `{"tool_calls": [{"name",
/// "input"}]}`, both, and `input_tokens`/`output_tokens` (default 0).
fn mock_response(model: &str, line: Option<Value>, step: u64) -> Response {
  let line = line.unwrap_or_else(|| json!({"text": "(the mock's script is over)"}));
  let mut content = Vec::new();
  if let Some(t) = line.get("text").and_then(Value::as_str) {
    content.push(Content::Text(t.to_owned()));
  }
  for (i, c) in line
    .get("tool_calls")
    .and_then(Value::as_array)
    .into_iter()
    .flatten()
    .enumerate()
  {
    content.push(Content::ToolCall {
      id: format!("call_{step}_{i}"),
      name: c["name"].as_str().unwrap_or_default().to_owned(),
      input: c.get("input").cloned().unwrap_or_else(|| json!({})),
    });
  }
  let calls = content
    .iter()
    .any(|c| matches!(c, Content::ToolCall { .. }));
  Response {
    model: model.to_owned(),
    content,
    native: None,
    stop: if calls {
      StopReason::ToolUse
    } else {
      StopReason::EndTurn
    },
    usage: Usage {
      input_tokens: line["input_tokens"].as_u64().unwrap_or(0),
      output_tokens: line["output_tokens"].as_u64().unwrap_or(0),
      ..Usage::default()
    },
    cost: None,
  }
}

/// The conversation in ChatML with Hermes-style tools: the format of Qwen
/// 2.5 and 3 (and others) for function calling. Thinking is off.
fn chatml(r: &stitch_providers::Request) -> String {
  let mut p = String::from("<|im_start|>system\n");
  if let Some(s) = &r.system {
    p.push_str(s);
  }
  if !r.tools.is_empty() {
    p.push_str(
      "\n\n# Tools\n\nYou may call one or more functions to assist with the user query.\n\n\
       You are provided with function signatures within <tools></tools> XML tags:\n<tools>",
    );
    for t in &r.tools {
      p.push('\n');
      p.push_str(
        &json!({"type": "function", "function": {
          "name": t.name, "description": t.description, "parameters": t.input_schema}})
        .to_string(),
      );
    }
    p.push_str(
      "\n</tools>\n\nFor each function call, return a json object with function name and \
       arguments within <tool_call></tool_call> XML tags:\n<tool_call>\n{\"name\": \
       <function-name>, \"arguments\": <args-json-object>}\n</tool_call>",
    );
  }
  p.push_str("<|im_end|>\n");
  for m in &r.messages {
    let results: Vec<&String> = m
      .content
      .iter()
      .filter_map(|c| match c {
        Content::ToolResult { output, .. } => Some(output),
        _ => None,
      })
      .collect();
    match m.role {
      Role::User => {
        p.push_str("<|im_start|>user\n");
        let mut parts = Vec::new();
        for r in &results {
          parts.push(format!("<tool_response>\n{r}\n</tool_response>"));
        }
        parts.extend(texts(m));
        p.push_str(&parts.join("\n"));
        p.push_str("<|im_end|>\n");
      }
      Role::Assistant => {
        p.push_str("<|im_start|>assistant\n");
        let mut parts = texts(m);
        for c in &m.content {
          if let Content::ToolCall { name, input, .. } = c {
            parts.push(format!(
              "<tool_call>\n{}\n</tool_call>",
              json!({"name": name, "arguments": input})
            ));
          }
        }
        p.push_str(&parts.join("\n"));
        p.push_str("<|im_end|>\n");
      }
    }
  }
  p.push_str("<|im_start|>assistant\n<think>\n\n</think>\n\n");
  p
}

fn texts(m: &Message) -> Vec<String> {
  m.content
    .iter()
    .filter_map(|c| match c {
      Content::Text(t) | Content::Developer(t) => Some(t.clone()),
      _ => None,
    })
    .collect()
}

/// A generation read back: `<tool_call>` blocks become calls, the rest
/// (thinking left out) the text.
/// A whole answer that is one call written without its tags (small models
/// do: `{"name": "observe", "arguments": {}}`, perhaps in a code fence) is
/// a call too, when it names one of the request's tools.
fn parsed(model: &str, g: &stitch_llama::Generated, step: u64, tools: &[&str]) -> Response {
  let mut text = g.text.clone();
  while let (Some(a), Some(b)) = (text.find("<think>"), text.find("</think>")) {
    if b < a {
      break;
    }
    text.replace_range(a..b + "</think>".len(), "");
  }
  let mut content = Vec::new();
  let mut rest = String::new();
  let mut cursor = text.as_str();
  let mut i = 0;
  while let Some(a) = cursor.find("<tool_call>") {
    rest.push_str(&cursor[..a]);
    let after = &cursor[a + "<tool_call>".len()..];
    let (body, next) = match after.find("</tool_call>") {
      Some(b) => (&after[..b], &after[b + "</tool_call>".len()..]),
      None => (after, ""),
    };
    match serde_json::from_str::<Value>(body.trim()) {
      Ok(v) if v["name"].is_string() => {
        let input = match &v["arguments"] {
          Value::String(s) => serde_json::from_str(s).unwrap_or_else(|_| json!({})),
          Value::Null => json!({}),
          a => a.clone(),
        };
        content.push(Content::ToolCall {
          id: format!("call_{step}_{i}"),
          name: v["name"].as_str().unwrap_or_default().to_owned(),
          input,
        });
        i += 1;
      }
      // Not a call the model could have meant: kept as what it said.
      _ => rest.push_str(&format!("<tool_call>{body}</tool_call>")),
    }
    cursor = next;
  }
  rest.push_str(cursor);
  let mut rest = rest.trim().to_owned();
  if i == 0 {
    let bare = rest
      .trim_start_matches("```json")
      .trim_start_matches("```")
      .trim_end_matches("```")
      .trim();
    if let Ok(v) = serde_json::from_str::<Value>(bare)
      && let Some(name) = v["name"].as_str().filter(|n| tools.contains(n))
      && v
        .as_object()
        .is_some_and(|o| o.keys().all(|k| k == "name" || k == "arguments"))
    {
      let input = match &v["arguments"] {
        Value::String(s) => serde_json::from_str(s).unwrap_or_else(|_| json!({})),
        Value::Null => json!({}),
        a => a.clone(),
      };
      content.push(Content::ToolCall {
        id: format!("call_{step}_0"),
        name: name.to_owned(),
        input,
      });
      i = 1;
      rest.clear();
    }
  }
  if !rest.is_empty() {
    content.insert(0, Content::Text(rest.to_owned()));
  }
  let calls = i > 0;
  Response {
    model: model.to_owned(),
    content,
    native: None,
    stop: match (calls, g.ended) {
      (true, _) => StopReason::ToolUse,
      (false, stitch_llama::Ended::Length) => StopReason::MaxTokens,
      _ => StopReason::EndTurn,
    },
    usage: Usage {
      input_tokens: g.prompt_tokens,
      output_tokens: g.completion_tokens,
      ..Usage::default()
    },
    cost: None,
  }
}

fn chat(text: &str, thread: Option<&str>) -> Request {
  Request::Chat {
    thread: thread.map(str::to_owned),
    text: text.into(),
    attachments: Vec::new(),
    model: None,
    repo: None,
    cwd: None,
    global: true,
    env: Vec::new(),
    tools: Vec::new(),
    skills: Vec::new(),
    place: None,
    memory: None,
    end_user: None,
    node: None,
    spoken: false,
    scopes: Vec::new(),
    ttl_secs: None,
  }
}

struct Args {
  mock: Option<PathBuf>,
  gguf: Option<PathBuf>,
  data: Option<PathBuf>,
  ctx: u32,
  max_tokens: u32,
  temperature: f32,
  seed: u32,
  gpu: bool,
}

fn args() -> Result<Args, String> {
  let mut a = Args {
    mock: None,
    gguf: None,
    data: None,
    ctx: 8192,
    max_tokens: 1024,
    temperature: 0.0,
    seed: 0,
    gpu: true,
  };
  let mut it = std::env::args().skip(1);
  while let Some(k) = it.next() {
    let mut v = || it.next().ok_or(format!("{k} takes a value"));
    match k.as_str() {
      "--mock" => a.mock = Some(v()?.into()),
      "--gguf" => a.gguf = Some(v()?.into()),
      "--data" => a.data = Some(v()?.into()),
      "--ctx" => a.ctx = v()?.parse().map_err(|_| "--ctx: a number")?,
      "--max-tokens" => a.max_tokens = v()?.parse().map_err(|_| "--max-tokens: a number")?,
      "--temperature" => a.temperature = v()?.parse().map_err(|_| "--temperature: a number")?,
      "--seed" => a.seed = v()?.parse().map_err(|_| "--seed: a number")?,
      "--cpu" => a.gpu = false,
      other => return Err(format!("unknown argument {other}")),
    }
  }
  if a.mock.is_some() == a.gguf.is_some() {
    return Err("give one of --mock <script.jsonl> and --gguf <model.gguf>".into());
  }
  Ok(a)
}

#[allow(unsafe_code)]
fn main() {
  let a = match args() {
    Ok(a) => a,
    Err(e) => {
      eprintln!("embedded_stdio: {e}");
      std::process::exit(2);
    }
  };
  if !a.gpu {
    // No GPU: CUDA not even initialized (its driver otherwise opens a
    // socket of its own, `@cuda-uvmfd-…`, whatever the model uses).
    // SAFETY: before any other thread starts.
    unsafe { std::env::set_var("CUDA_VISIBLE_DEVICES", "") };
  }
  let rt = tokio::runtime::Builder::new_multi_thread()
    .enable_all()
    .build()
    .expect("a runtime");
  if let Err(e) = rt.block_on(run(a)) {
    let line = json!({"type": "error", "message": e});
    println!("{line}");
    std::process::exit(1);
  }
}

async fn run(a: Args) -> Result<(), String> {
  let mut lines = tokio::io::BufReader::new(tokio::io::stdin()).lines();
  let next = async |lines: &mut tokio::io::Lines<_>| -> Result<Option<Value>, String> {
    loop {
      match lines.next_line().await.map_err(|e| e.to_string())? {
        None => return Ok(None),
        Some(l) if l.trim().is_empty() => continue,
        Some(l) => {
          return serde_json::from_str::<Value>(&l)
            .map(Some)
            .map_err(|e| format!("a line that is not JSON ({e}): {l}"));
        }
      }
    }
  };
  // The first line: the prompt and the catalog.
  let init = next(&mut lines)
    .await?
    .ok_or("no init line before the end of input")?;
  if init["type"] != "init" {
    return Err("the first line is {\"type\": \"init\", …}".into());
  }
  let system = init["system"]
    .as_str()
    .ok_or("init.system: the system prompt, a string")?
    .to_owned();
  let tools: Vec<ToolDef> = init["tools"]
    .as_array()
    .ok_or("init.tools: an array of {name, description, input_schema}")?
    .iter()
    .map(|t| {
      Ok(ToolDef {
        name: t["name"]
          .as_str()
          .ok_or("a tool without a name")?
          .to_owned(),
        description: t["description"].as_str().unwrap_or_default().to_owned(),
        input_schema: t
          .get("input_schema")
          .cloned()
          .unwrap_or_else(|| json!({"type": "object"})),
      })
    })
    .collect::<Result<_, String>>()?;
  let session = Arc::new(Session {
    out: Mutex::new(std::io::stdout()),
    seq: AtomicU64::new(0),
    started: Instant::now(),
    tools,
    budget: Budget::from(&init["budget"]),
    tool_timeout: Duration::from_secs_f64(init["tool_timeout_secs"].as_f64().unwrap_or(120.0)),
    state: Mutex::default(),
    waiting: Mutex::default(),
    closed: Default::default(),
  });

  let (inner, name) = match (&a.mock, &a.gguf) {
    (Some(script), _) => {
      let text = std::fs::read_to_string(script).map_err(|e| format!("--mock: {e}"))?;
      let lines = text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).map_err(|e| format!("--mock: {e}: {l}")))
        .collect::<Result<_, String>>()?;
      (Model::Mock(Mutex::new(lines)), "mock".to_owned())
    }
    (None, Some(file)) => {
      if !file.is_absolute() {
        return Err("--gguf: the model's absolute path".into());
      }
      let opts = stitch_llama::GenerateOptions {
        context: a.ctx,
        gpu: a.gpu,
        temperature: a.temperature,
        seed: a.seed,
      };
      let path = file.clone();
      let g = tokio::task::spawn_blocking(move || stitch_llama::Generator::load(&path, &opts))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
      let name = file
        .file_stem()
        .map(|s| s.to_string_lossy().to_lowercase())
        .unwrap_or_else(|| "gguf".into());
      (
        Model::Gguf {
          generator: Arc::new(Mutex::new(g)),
          max_tokens: a.max_tokens,
          context: u64::from(a.ctx),
        },
        name,
      )
    }
    _ => unreachable!(),
  };
  let provider = Provider::External(Arc::new(Recorded {
    inner,
    session: session.clone(),
    name: name.clone(),
  }));

  let temp = tempfile::tempdir().map_err(|e| e.to_string())?;
  let data = match &a.data {
    Some(d) => d.clone(),
    None => temp.path().join("stitch"),
  };
  let node = stitch_node::embedded::start(Options {
    data,
    node: "embedded".into(),
    provider: Supplied::new("local", provider, &name),
    tools: Arc::new(StdioTools(session.clone())),
    system,
    services: Services::default(),
  })
  .await
  .map_err(|e| e.to_string())?;
  let mut client = node.client().await.map_err(|e| e.to_string())?;
  session.emit(
    "ready",
    json!({
      "model": format!("local/{name}"),
      "tools": session.tools.iter().map(|t| t.name.clone()).collect::<Vec<_>>(),
    }),
  );

  // Turns run one at a time; tool results are read meanwhile.
  let (turns_tx, mut turns_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
  let reader = {
    let s = session.clone();
    tokio::spawn(async move {
      loop {
        let line = match next(&mut lines).await {
          Ok(Some(l)) => l,
          Ok(None) => break,
          Err(e) => {
            s.emit("error", json!({"message": e}));
            continue;
          }
        };
        match line["type"].as_str() {
          Some("user") => match line["text"].as_str() {
            Some(t) => {
              let _ = turns_tx.send(t.to_owned());
            }
            None => s.emit("error", json!({"message": "user.text: a string"})),
          },
          Some("tool_result") => {
            let id = line["id"].as_str().unwrap_or_default();
            let ok = line["ok"].as_bool().unwrap_or(true);
            // A string verbatim; any other value as compact JSON.
            let output = match &line["output"] {
              Value::String(s) => s.clone(),
              v => v.to_string(),
            };
            match s.waiting.lock().unwrap().remove(id) {
              Some(tx) => {
                let _ = tx.send((ok, output));
              }
              None => s.emit(
                "error",
                json!({"message": format!("no tool call {id} waits for a result")}),
              ),
            }
          }
          Some("end") => break,
          _ => s.emit("error", json!({"message": format!("unknown line: {line}")})),
        }
      }
      // The end of input: what waits is answered as failed, and what
      // comes after fails at once.
      let mut waiting = s.waiting.lock().unwrap();
      s.closed.store(true, Ordering::SeqCst);
      for (_, tx) in waiting.drain() {
        let _ = tx.send((false, "the program ended its input".to_owned()));
      }
    })
  };

  let mut thread: Option<String> = None;
  while let Some(text) = turns_rx.recv().await {
    let turn = {
      let mut c = session.state.lock().unwrap();
      c.turn += 1;
      c.step = 0;
      c.turn_tool_calls = 0;
      c.turn_failed = 0;
      c.turn_in = 0;
      c.turn_out = 0;
      c.turn_usd = None;
      c.last_text.clear();
      c.stopped = None;
      c.first_turn.get_or_insert_with(Instant::now);
      c.turn
    };
    session.emit("turn_start", json!({"turn": turn, "text": text}));
    let done = client.chat(&chat(&text, thread.as_deref()), |_| None).await;
    let mut end = {
      let c = session.state.lock().unwrap();
      json!({
        "turn": turn,
        "text": c.last_text,
        "steps": c.step,
        "tool_calls": c.turn_tool_calls,
        "failed_tool_calls": c.turn_failed,
        "input_tokens": c.turn_in,
        "output_tokens": c.turn_out,
        "usd": c.turn_usd,
        "stopped": c.stopped,
      })
    };
    match done {
      Ok(Reply::ChatDone {
        thread: t, stop, ..
      }) => {
        thread = Some(t);
        end["stop"] = stop.into();
      }
      Ok(other) => end["stop"] = format!("unexpected reply: {other:?}").into(),
      Err(e) => {
        end["stop"] = "error".into();
        end["error"] = e.to_string().into();
      }
    }
    session.emit("turn_end", end);
  }
  let _ = reader.await;
  let totals = {
    let c = session.state.lock().unwrap();
    json!({
      "turns": c.turn,
      "model_calls": c.model_calls,
      "tool_calls": c.tool_calls,
      "failed_tool_calls": c.failed_tool_calls,
      "input_tokens": c.input_tokens,
      "output_tokens": c.output_tokens,
      "usd": if c.priced { Some(c.usd) } else { None },
    })
  };
  node.stop().await.map_err(|e| e.to_string())?;
  session.emit("end", totals);
  drop(temp);
  Ok(())
}
