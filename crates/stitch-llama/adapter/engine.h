/* A chat engine over llama.cpp's server core (tools/server's
 * `server-context` library), in process, with no HTTP (design §2.36).
 *
 * The seam is the server's chat completions route, called directly; its
 * OpenAI JSON and SSE stay inside engine.cpp. Across this C boundary go
 * Stitch's own shapes: the load parameters and the request as JSON of
 * this file's schema, images as bytes, and typed events back. Every C++
 * exception is caught here: a function fails with an error string
 * instead (free it with se_string_free). */
#ifndef STITCH_ENGINE_H
#define STITCH_ENGINE_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct se_engine se_engine;

/* Loading progress, 0 to 1, of a stage ("text_model", "mmproj_model"). */
typedef void (*se_progress_fn)(void * user, const char * stage, float progress);

/* Loads a model. `params_json` (Stitch's schema, see engine.cpp's
 * `params_from`): model, mmproj, context, gpu_layers, mmproj_gpu,
 * flash_attention, cache_type_k, cache_type_v, overrides, image_max_tokens,
 * template, batch, ubatch, threads, fit, margin_mib, cache_ram_mib,
 * checkpoints, checkpoint_min_step, swa_full, thinking, adapters
 * ([{name, kind: "lora" | "ablation", path, scale, layers: [first, last]}]:
 * steering adapters a request names, loaded with the model, none applied
 * until named), drafter ({path, n_max, p_min, gpu_layers: "all" | N,
 * sampling: "greedy" | "probabilistic"}: a DFlash draft model for
 * speculative decoding, left out when it would cost the model GPU layers).
 * NULL and `*error` set on failure. */
se_engine * se_engine_load(const char * params_json, se_progress_fn progress, void * user, char ** error);

/* What was loaded, as JSON: n_ctx, n_ctx_train, vision, model,
 * template_caps, thinking_off (how a request turns thinking off with this
 * template: "template", "effort_none", "lowest_effort" or "never"),
 * thinking_off_effort (the level "lowest_effort" uses), n_embd, adapters
 * ([{name, kind}]), drafter ("" none asked, "on", or "left out: <why>").
 * Free with se_string_free. */
char * se_engine_info(se_engine * engine);

/* How a chat template (Jinja source) turns thinking off, without a model,
 * as JSON: thinking_off, thinking_off_effort, effort_levels. NULL and
 * `*error` set when it does not parse. Free with se_string_free. */
char * se_template_thinking(const char * tmpl, char ** error);

/* Event kinds of a chat. */
enum se_event_kind {
    SE_TEXT = 1,        /* a: the text */
    SE_REASONING = 2,   /* a: the reasoning text */
    SE_TOOL_START = 3,  /* index; a: the call's id; b: the tool's name */
    SE_TOOL_ARGS = 4,   /* index; a: a piece of its JSON arguments */
    SE_PROGRESS = 5,    /* a: the prompt's progress as JSON {total, cache, processed} */
    SE_DONE = 6,        /* a: the final message as JSON {content, reasoning,
                           tool_calls: [{id, name, arguments}], finish,
                           logprobs: [{id, logprob, top: [{id, logprob}]}]},
                           b: usage as JSON {prompt, cached, completion, timings} */
};

typedef void (*se_event_fn)(void * user, int kind, int index, const char * a, size_t a_len, const char * b, size_t b_len);

/* Polled while waiting: true stops the generation. */
typedef bool (*se_stop_fn)(void * user);

/* Runs one chat request, streaming its events, until it is done (0), is
 * stopped (1) or fails (-1, `*error` set). `request_json` (Stitch's
 * schema, see engine.cpp's `body_from`): messages, tools, tool_choice,
 * max_tokens, reasoning_effort, thinking, sampling, adapter (a loaded
 * adapter's name; absent: none, the stock model), logprobs (how many top
 * log-probabilities per generated token the final message carries, at
 * most 20); an image part names
 * an index into `blobs`. Only one chat runs at a time on an engine (the
 * caller sees to it). */
int se_engine_chat(se_engine * engine, const char * request_json, const uint8_t * const * blobs, const size_t * blob_lens,
                   size_t n_blobs, se_event_fn on_event, se_stop_fn should_stop, void * user, char ** error);

/* Stops the engine's loop (waiting for a decode under way) and frees the
 * model. */
void se_engine_free(se_engine * engine);

void se_string_free(char * s);

/* For tests: parses SSE text as a chat's stream is read (throwing at
 * piece `throw_at_chunk` when >= 0). 0 a whole answer, -1 not. */
/* For tests: the unified-memory margins, per GPU (see engine.cpp). */
void se_test_unified_margins(size_t margin, size_t avail, const int * types, const size_t * frees, size_t n,
                             size_t * out, size_t n_out);

int se_test_parse_sse(const char * text, size_t len, int throw_at_chunk, char ** error);

#ifdef __cplusplus
}
#endif

#endif
