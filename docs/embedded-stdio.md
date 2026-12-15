# The embedded stdio example: a program's tools for an embedded node

`crates/stitch-node/examples/embedded_stdio.rs` runs an embedded node
(design §2.35) for another program, over the program's pipes: the
program gives the system prompt and the catalog of its tools, says what
the user says, and runs each tool call the model makes, answering with
its result. The node's loop is Stitch's own (`chat::send`, the native
`ToolRunner`: `definitions`, `call`, `admit`, `metered`); the model's
calls reach the program as structured lines, never as text for it to
parse, and its results reach the model as the program wrote them.

It is an example of embedding, and a harness for a program in any
language. A Rust program embeds the node itself (`stitch_node::embedded`)
and implements `ToolRunner` directly.

## Running it

```text
cargo build -p stitch-node --example embedded_stdio      # target/debug/examples/embedded_stdio
embedded_stdio (--mock <script.jsonl> | --gguf <model.gguf>) [--data <dir>]
  [--ctx <tokens>] [--max-tokens <tokens>] [--temperature <t>] [--seed <n>] [--cpu]
```

- `--mock <file>`: a scripted model. One JSON object per line, one per
  model call, in order: `{"text": "…"}`, `{"tool_calls": [{"name": "…",
  "input": {…}}]}` (both may be given), with `input_tokens` and
  `output_tokens` (default 0). Past its end it says "(the mock's script is
  over)".
- `--gguf <file>`: a chat model run in this process with llama.cpp
  (`stitch_llama::Generator`), from that file alone (an absolute path;
  nothing is downloaded, no server is started). The prompt is ChatML with
  Hermes-style tools, thinking off: Qwen 2.5 and Qwen 3's format.
  `<tool_call>{"name", "arguments"}</tool_call>` blocks in its answer are
  its calls (an answer that is one such object without the tags is one
  too, when it names a listed tool). `--ctx` (default 8192) is its
  context, `--max-tokens` (1024) the longest answer, `--temperature` 0
  (the default) samples greedily, `--cpu` keeps it off the GPU (and CUDA
  uninitialized).
- `--data <dir>`: where the node keeps its records (absolute; a directory
  of the program's). Without it, a temporary directory removed at the end.

Nothing else is read: no `STITCH_DATA`, no key, configuration,
instructions or skills, no environment variable but `HOME` (unused) and,
with `--cpu`, `CUDA_VISIBLE_DEVICES` set empty. The process opens no
listener and no network socket (the async runtime's own socket pair
aside). With the GPU, NVIDIA's driver adds an abstract Unix socket of its
own (`@cuda-uvmfd-…`) and its JIT cache in `~/.nv`; `--cpu` has neither.

## The protocol

One JSON object per line each way, UTF-8, `\n`-terminated. The program
writes to the example's stdin and reads its stdout; stderr is a log for
people. Every line out has `type`, `seq` (0, 1, 2… in order) and `t_ms`
(milliseconds since the start).

### In (the program to the example)

1. **`init`**, first and once:

   ```json
   {"type": "init",
    "system": "You are the wisp. …",
    "tools": [{"name": "observe", "description": "…", "input_schema": {"type": "object", "properties": {}}}],
    "budget": {"max_steps": 12, "max_tokens": 40000, "max_usd": 0.05,
               "max_seconds": 300, "max_tool_calls": 30},
    "tool_timeout_secs": 120}
   ```

   `system` is the model's whole system prompt: nothing is added to it
   (no Stitch prompt, no machine or user facts). `tools` is the catalog
   as the model gets it (`input_schema` a JSON Schema; default `{"type":
   "object"}`). Every `budget` entry is optional: `max_steps` counts model
   calls in one turn; `max_tokens` (input plus output), `max_usd` (where
   the model's price is known), `max_seconds` (since the first turn
   began) and `max_tool_calls` count over the session. A tool call left
   unanswered `tool_timeout_secs` (default 120) fails.

2. **`user`**: `{"type": "user", "text": "Find somewhere to sit."}` starts
   a turn; the turns of a session are one conversation. One runs at a
   time; one sent meanwhile waits its turn.

3. **`tool_result`**, once for each `tool_call`:
   `{"type": "tool_result", "id": "call_1_0", "ok": true, "output": "…"}`.
   A string `output` is given to the model as it is, byte for byte (send
   JSON as the JSON text you want it to read); any other value as compact
   JSON. `ok: false` (default `true`) marks it failed: the model is told it
   failed, with `output` as the reason.

4. **`end`**: `{"type": "end"}`, or the end of input. Calls still waiting
   fail, and so does any made after; the turn running finishes, then the
   session.

### Out (the example to the program)

| `type` | When | Fields |
|---|---|---|
| `ready` | after `init`, once the model is loaded | `model` (`local/<name>`), `tools` (names) |
| `turn_start` | a turn begins | `turn` (1, 2…), `text` |
| `assistant` | each model call's answer | `turn`, `step` (1… in the turn), `text`, `tool_calls` (`[{id, name, input}]`) |
| `model_call` | after each model call | `turn`, `step`, `model`, `input_tokens` (the whole prompt), `output_tokens`, `cache_read_tokens`, `cache_write_tokens`, `usd` (`null` when not priced: always for a local model) |
| `tool_call` | the model calls a tool: answer it | `turn`, `id`, `name`, `input` |
| `tool_result` | what the model got for a call | `turn`, `id`, `name`, `ok`, `output` (as the model reads it) |
| `budget_stop` | a budget refused the next model call | `turn`, `reason` (`max_tokens: 1210 tokens`) |
| `turn_end` | the turn is over | `turn`, `text` (the last answer), `stop` (`end_turn`, `max_tokens`, …, or `error` with `error`), `steps`, `tool_calls`, `failed_tool_calls`, `input_tokens`, `output_tokens`, `usd`, `stopped` (the budget's reason, or `null`) |
| `end` | the session is over (then the process exits 0) | `turns`, `model_calls`, `tool_calls`, `failed_tool_calls`, `input_tokens`, `output_tokens`, `usd` |
| `error` | a line it could not take, or a failure (a fatal one exits 1) | `message` |

The lines out are the session's transcript, in order: a scorer keeps
them whole (`seq`, `t_ms`). The tool calls are never relayed through
the model's text: they come out as `tool_call` lines only, ids paired
with their results.

### A session

```text
> {"type":"init","system":"You are the wisp.","tools":[{"name":"observe",…},{"name":"invoke",…}],"budget":{"max_steps":8}}
< {"type":"ready","model":"local/mock","tools":["observe","invoke"],"seq":0,"t_ms":30}
> {"type":"user","text":"Dim the lights."}
< {"type":"turn_start","turn":1,"text":"Dim the lights.","seq":1,…}
< {"type":"assistant","turn":1,"step":1,"text":"","tool_calls":[{"id":"call_1_0","name":"observe","input":{}}],…}
< {"type":"model_call","turn":1,"step":1,"model":"mock","input_tokens":120,"output_tokens":15,…,"usd":null,…}
< {"type":"tool_call","turn":1,"id":"call_1_0","name":"observe","input":{},…}
> {"type":"tool_result","id":"call_1_0","output":"{\"objects\":[{\"id\":\"lamp-1\"}]}"}
< {"type":"tool_result","turn":1,"id":"call_1_0","name":"observe","ok":true,"output":"{\"objects\":[{\"id\":\"lamp-1\"}]}",…}
< … (more steps)
< {"type":"turn_end","turn":1,"text":"Dimmed lamp-1 to 30%.","stop":"end_turn","steps":3,"tool_calls":2,…}
> {"type":"end"}
< {"type":"end","turns":1,"model_calls":3,"tool_calls":2,…}
```

Tests: `crates/stitch-node/tests/embedded_stdio.rs` (the mock, end to
end: verbatim results, usage, a budget's stop, no listener, nothing
written outside the session; with `STITCH_TEST_GGUF=<model.gguf>`, an
ignored test runs a local model the same way).
