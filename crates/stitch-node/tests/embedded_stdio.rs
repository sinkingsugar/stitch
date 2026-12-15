//! The embedded stdio example (`examples/embedded_stdio.rs`,
//! docs/embedded-stdio.md) end to end, with its scripted mock: the
//! catalog and prompt in, tool calls out, results back verbatim, usage
//! and budgets, in a process with nothing of the user's (a clean
//! environment, decoy keys, a home of its own) and no socket.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};

use serde_json::{Value, json};

fn example() -> PathBuf {
  // target/<profile>/deps/<test> → target/<profile>/examples/embedded_stdio
  let exe = std::env::current_exe().unwrap();
  let p = exe
    .parent()
    .and_then(Path::parent)
    .unwrap()
    .join("examples/embedded_stdio");
  assert!(
    p.exists(),
    "{} not built (cargo test builds it)",
    p.display()
  );
  p
}

struct Run {
  child: Child,
  input: ChildStdin,
  output: std::io::Lines<BufReader<std::process::ChildStdout>>,
}

impl Run {
  fn start(dir: &Path, script: &[Value]) -> Run {
    let s = dir.join("script.jsonl");
    std::fs::write(
      &s,
      script.iter().map(|l| format!("{l}\n")).collect::<String>(),
    )
    .unwrap();
    Run::with(dir, &["--mock".to_owned(), s.display().to_string()])
  }

  fn with(dir: &Path, args: &[String]) -> Run {
    let home = dir.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let mut child = Command::new(example())
      .args(args)
      .env_clear()
      .env("HOME", &home)
      .env("PATH", "/usr/bin:/bin")
      .env("STITCH_DATA", dir.join("decoy"))
      .env("ANTHROPIC_API_KEY", "sk-decoy")
      .env("OPENAI_API_KEY", "sk-decoy")
      .stdin(Stdio::piped())
      .stdout(Stdio::piped())
      .stderr(Stdio::inherit())
      .spawn()
      .unwrap();
    let input = child.stdin.take().unwrap();
    let output = BufReader::new(child.stdout.take().unwrap()).lines();
    Run {
      child,
      input,
      output,
    }
  }

  fn send(&mut self, v: Value) {
    writeln!(self.input, "{v}").unwrap();
    self.input.flush().unwrap();
  }

  fn next(&mut self) -> Value {
    let l = self.output.next().expect("a line").unwrap();
    serde_json::from_str(&l).unwrap_or_else(|e| panic!("{e}: {l}"))
  }

  /// Lines until one of `kind`, that one last.
  fn until(&mut self, kind: &str) -> Vec<Value> {
    let mut out = Vec::new();
    loop {
      let v = self.next();
      let done = v["type"] == kind;
      out.push(v);
      if done {
        return out;
      }
    }
  }
}

fn init(budget: Value) -> Value {
  json!({"type": "init", "system": "You are the wisp.",
    "tools": [
      {"name": "observe", "description": "What is near.", "input_schema": {"type": "object"}},
      {"name": "invoke", "description": "Run an action.", "input_schema": {"type": "object",
        "properties": {"id": {"type": "string"}, "action": {"type": "string"}}}}
    ],
    "budget": budget})
}

#[test]
fn a_program_runs_the_models_tool_calls_over_stdio() {
  let tmp = tempfile::tempdir().unwrap();
  let dir = std::fs::canonicalize(tmp.path()).unwrap();
  let mut r = Run::start(
    &dir,
    &[
      json!({"tool_calls": [{"name": "observe", "input": {}}], "input_tokens": 120, "output_tokens": 15}),
      json!({"tool_calls": [{"name": "invoke", "input": {"id": "lamp-1", "action": "dim"}}], "input_tokens": 180, "output_tokens": 20}),
      json!({"text": "Dimmed.", "input_tokens": 230, "output_tokens": 9}),
    ],
  );
  r.send(init(json!({"max_steps": 8})));
  let ready = r.next();
  assert_eq!(ready["type"], "ready");
  assert_eq!(ready["tools"], json!(["observe", "invoke"]));
  r.send(json!({"type": "user", "text": "Dim the lights."}));
  let lines = r.until("tool_call");
  assert_eq!(lines[0]["type"], "turn_start");
  let call = lines.last().unwrap().clone();
  assert_eq!(call["name"], "observe");

  // Waiting on the program: no network socket and no listener (the one
  // socket pair is the async runtime's own signal pipe).
  #[cfg(target_os = "linux")]
  {
    let fds = std::fs::read_dir(format!("/proc/{}/fd", r.child.id())).unwrap();
    let inodes: Vec<String> = fds
      .filter_map(|e| std::fs::read_link(e.ok()?.path()).ok())
      .filter_map(|l| {
        let l = l.to_string_lossy().into_owned();
        Some(l.strip_prefix("socket:[")?.strip_suffix(']')?.to_owned())
      })
      .collect();
    for i in &inodes {
      for net in ["tcp", "tcp6", "udp", "udp6"] {
        let t = std::fs::read_to_string(format!("/proc/net/{net}")).unwrap_or_default();
        assert!(
          !t.lines().any(|l| l.split_whitespace().nth(9) == Some(i)),
          "an {net} socket"
        );
      }
      let unix = std::fs::read_to_string("/proc/net/unix").unwrap();
      let row = unix
        .lines()
        .find(|l| l.split_whitespace().nth(6) == Some(i))
        .unwrap_or_else(|| panic!("socket {i} is not a Unix one"));
      let f: Vec<&str> = row.split_whitespace().collect();
      assert_ne!(f[3], "00010000", "a listening socket: {row}");
      assert!(f.len() < 8, "a named socket: {row}");
    }
  }

  // A result as the program wrote it, spaces and key order kept.
  let verbatim = "{\"objects\": [{\"id\":\"lamp-1\", \"z\":2,\"a\":1}]}";
  r.send(json!({"type": "tool_result", "id": call["id"], "output": verbatim}));
  let lines = r.until("tool_call");
  let echoed = lines.iter().find(|l| l["type"] == "tool_result").unwrap();
  assert_eq!(echoed["output"], verbatim);
  assert_eq!(echoed["ok"], true);
  let used = lines.iter().find(|l| l["type"] == "model_call").unwrap();
  assert_eq!(
    (
      used["input_tokens"].as_u64(),
      used["output_tokens"].as_u64()
    ),
    (Some(180), Some(20))
  );
  let call = lines.last().unwrap().clone();
  assert_eq!(call["input"], json!({"id": "lamp-1", "action": "dim"}));
  // Any other JSON value is given as compact JSON; a failure as one.
  r.send(
    json!({"type": "tool_result", "id": call["id"], "ok": false, "output": {"error": "busy"}}),
  );
  let lines = r.until("turn_end");
  let end = lines.last().unwrap();
  assert_eq!(end["text"], "Dimmed.");
  assert_eq!(end["stop"], "end_turn");
  assert_eq!(end["steps"], 3);
  assert_eq!(end["tool_calls"], 2);
  assert_eq!(end["failed_tool_calls"], 1);
  assert_eq!(end["input_tokens"], 530);
  assert_eq!(end["output_tokens"], 44);
  let assistant: Vec<&Value> = lines.iter().filter(|l| l["type"] == "assistant").collect();
  assert_eq!(assistant.last().unwrap()["text"], "Dimmed.");

  r.send(json!({"type": "end"}));
  let bye = r.until("end");
  assert_eq!(bye.last().unwrap()["model_calls"], 3);
  assert!(r.child.wait().unwrap().success());
  // Nothing went to the home directory, nor where STITCH_DATA points.
  assert_eq!(std::fs::read_dir(dir.join("home")).unwrap().count(), 0);
  assert!(!dir.join("decoy").exists());
}

#[test]
fn a_budget_stops_the_turn() {
  let tmp = tempfile::tempdir().unwrap();
  let dir = std::fs::canonicalize(tmp.path()).unwrap();
  let mut r = Run::start(
    &dir,
    &[
      json!({"tool_calls": [{"name": "observe", "input": {}}], "input_tokens": 600, "output_tokens": 10}),
      json!({"tool_calls": [{"name": "observe", "input": {}}], "input_tokens": 600, "output_tokens": 10}),
      json!({"text": "never said"}),
    ],
  );
  r.send(init(json!({"max_tokens": 500})));
  r.next();
  r.send(json!({"type": "user", "text": "Look around."}));
  let call = r.until("tool_call").pop().unwrap();
  r.send(json!({"type": "tool_result", "id": call["id"], "output": "{}"}));
  let lines = r.until("turn_end");
  assert!(
    lines.iter().any(|l| l["type"] == "budget_stop"),
    "{lines:?}"
  );
  let end = lines.last().unwrap();
  assert!(
    end["stopped"]
      .as_str()
      .is_some_and(|s| s.starts_with("max_tokens")),
    "{end}"
  );
  assert_eq!(end["steps"], 1);
  r.send(json!({"type": "end"}));
  r.until("end");
  assert!(r.child.wait().unwrap().success());
}

/// A local GGUF chat model (`STITCH_TEST_GGUF`, an absolute path; e.g. a
/// Qwen3 0.6B), on the CPU: its calls come out as `tool_call` lines and
/// the session ends. Whether it does the task is the model's affair.
#[test]
#[ignore = "needs a GGUF chat model: STITCH_TEST_GGUF=<model.gguf>"]
fn a_local_model_calls_the_programs_tools() {
  let gguf = std::env::var("STITCH_TEST_GGUF").expect("STITCH_TEST_GGUF");
  let tmp = tempfile::tempdir().unwrap();
  let dir = std::fs::canonicalize(tmp.path()).unwrap();
  let mut r = Run::with(
    &dir,
    &[
      "--gguf".into(),
      gguf,
      "--cpu".into(),
      "--max-tokens".into(),
      "256".into(),
    ],
  );
  r.send(init(json!({"max_steps": 6, "max_tool_calls": 6})));
  assert_eq!(r.next()["type"], "ready");
  r.send(json!({"type": "user", "text": "Look around and dim the lamp."}));
  let mut calls = 0;
  loop {
    let v = r.next();
    match v["type"].as_str() {
      Some("tool_call") => {
        calls += 1;
        let out = match v["name"].as_str() {
          Some("observe") => r#"{"objects":[{"id":"lamp-1","actions":["dim"]}]}"#,
          _ => r#"{"ok":true}"#,
        };
        r.send(json!({"type": "tool_result", "id": v["id"], "output": out}));
      }
      Some("turn_end") => {
        assert!(v["input_tokens"].as_u64().unwrap() > 0, "{v}");
        break;
      }
      _ => {}
    }
  }
  assert!(calls > 0, "the model called no tool");
  r.send(json!({"type": "end"}));
  r.until("end");
  assert!(r.child.wait().unwrap().success());
}
