// A chat engine over llama.cpp's server core, in process, with no HTTP
// (design §2.36; engine.h says what crosses the C boundary).
//
// What this file does that llama-server's own startup does elsewhere:
//  - `common_params` is built from Stitch's typed parameters, never from
//    `common_params_parse` (which reads LLAMA_ARG_* variables and calls
//    exit()); what the parser and server_run() normalise is set here
//    explicitly (one slot, the CPU parameters, the padded tensor overrides
//    the fit needs, `preserve_reasoning`);
//  - `common_init()` is not called: it would replace the process's llama
//    logger, which the memory encoder's is; the stream session manager is
//    not started (it only serves requests naming a conversation);
//  - media go as `data:` URIs only and `media_path` stays empty, so the
//    server never reads a file or fetches a URL for a request.
// The chat completions route is called directly; its SSE is read here and
// checked (a finish reason, no error, no truncation) before the final
// message is given.

#include "engine.h"

#include "chat.h"
#include "common.h"
#include "server-common.h"
#include "server-context.h"
#include "server-http.h"

#include <atomic>
#include <cstring>
#include <exception>
#include <list>
#include <map>
#include <memory>
#include <sstream>
#include <string>
#include <thread>
#include <vector>

namespace {

char * dup_string(const std::string & s) {
    char * out = static_cast<char *>(malloc(s.size() + 1));
    if (out) {
        memcpy(out, s.data(), s.size());
        out[s.size()] = 0;
    }
    return out;
}

void set_error(char ** error, const std::string & message) {
    if (error) {
        *error = dup_string(message);
    }
}

std::string base64(const uint8_t * data, size_t len) {
    static const char * chars = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    std::string out;
    out.reserve((len + 2) / 3 * 4);
    size_t i = 0;
    for (; i + 2 < len; i += 3) {
        uint32_t v = (data[i] << 16) | (data[i + 1] << 8) | data[i + 2];
        out.push_back(chars[(v >> 18) & 63]);
        out.push_back(chars[(v >> 12) & 63]);
        out.push_back(chars[(v >> 6) & 63]);
        out.push_back(chars[v & 63]);
    }
    if (i < len) {
        uint32_t v = data[i] << 16;
        if (i + 1 < len) {
            v |= data[i + 1] << 8;
        }
        out.push_back(chars[(v >> 18) & 63]);
        out.push_back(chars[(v >> 12) & 63]);
        out.push_back(i + 1 < len ? chars[(v >> 6) & 63] : '=');
        out.push_back('=');
    }
    return out;
}

ggml_type cache_type(const std::string & name) {
    static const std::map<std::string, ggml_type> types = {
        {"f32", GGML_TYPE_F32},   {"f16", GGML_TYPE_F16},   {"bf16", GGML_TYPE_BF16},     {"q8_0", GGML_TYPE_Q8_0},
        {"q4_0", GGML_TYPE_Q4_0}, {"q4_1", GGML_TYPE_Q4_1}, {"iq4_nl", GGML_TYPE_IQ4_NL}, {"q5_0", GGML_TYPE_Q5_0},
        {"q5_1", GGML_TYPE_Q5_1},
    };
    auto it = types.find(name);
    if (it == types.end()) {
        throw std::invalid_argument("unknown KV cache type `" + name + "`");
    }
    return it->second;
}

template <typename T> T get_or(const common_json & j, const char * key, T def) {
    return j.contains(key) && !j.at(key).is_null() ? j.at(key).get<T>() : def;
}

}  // namespace

struct se_engine {
    common_params params;
    std::list<std::string> patterns;  // the override patterns params points into
    server_context ctx;
    std::unique_ptr<server_routes> routes;
    std::thread loop;
    bool running = false;

    ~se_engine() {
        if (running) {
            ctx.terminate();
        }
        if (loop.joinable()) {
            loop.join();
        }
        routes.reset();
    }
};

namespace {

// Unified memory: each GPU's fit margin grows by how much its own free
// figure exceeds what the OS says is free. The fit's margins are indexed by
// the model's devices (the GPUs, in order), not by every backend (the
// CPU's among them).
void unified_margins(size_t margin, size_t avail, const int * types, const size_t * frees, size_t n, size_t * out,
                     size_t n_out) {
    size_t gpu = 0;
    for (size_t i = 0; i < n && gpu < n_out; ++i) {
        if (types[i] != GGML_BACKEND_DEVICE_TYPE_GPU && types[i] != GGML_BACKEND_DEVICE_TYPE_IGPU) {
            continue;
        }
        if (frees[i] > avail) {
            out[gpu] = margin + (frees[i] - avail);
        }
        gpu++;
    }
}

// Stitch's load parameters (Rust: stitch_llama::engine::Params) as
// llama-server's.
void params_from(const common_json & j, se_engine & e) {
    common_params & p = e.params;
    p.model.path = j.at("model").get<std::string>();
    p.mmproj.path = get_or<std::string>(j, "mmproj", "");
    p.mmproj_use_gpu = get_or<bool>(j, "mmproj_gpu", true);
    p.n_ctx = get_or<int>(j, "context", 16384);
    p.n_batch = get_or<int>(j, "batch", 512);
    p.n_ubatch = get_or<int>(j, "ubatch", 512);
    // One slot: one generation at a time (server_run() would make `auto` 4).
    p.n_parallel = 1;
    p.kv_unified = false;
    p.ctx_shift = false;  // never drop the middle of a conversation silently
    p.swa_full = get_or<bool>(j, "swa_full", false);
    p.warmup = true;
    p.use_jinja = true;
    p.chat_template = get_or<std::string>(j, "template", "");
    p.image_max_tokens = get_or<int>(j, "image_max_tokens", -1);
    p.cache_ram_mib = get_or<int>(j, "cache_ram_mib", 0);
    p.n_ctx_checkpoints = get_or<int>(j, "checkpoints", 4);
    p.checkpoint_min_step = get_or<int>(j, "checkpoint_min_step", p.checkpoint_min_step);
    p.sleep_idle_seconds = -1;
    p.reasoning_format = COMMON_REASONING_FORMAT_DEEPSEEK;
    if (j.contains("thinking") && !j.at("thinking").is_null()) {
        p.enable_reasoning = j.at("thinking").get<bool>() ? 1 : 0;
    }
    const std::string fa = get_or<std::string>(j, "flash_attention", "auto");
    p.flash_attn_type = fa == "on"    ? LLAMA_FLASH_ATTN_TYPE_ENABLED
                        : fa == "off" ? LLAMA_FLASH_ATTN_TYPE_DISABLED
                                      : LLAMA_FLASH_ATTN_TYPE_AUTO;
    p.cache_type_k = cache_type(get_or<std::string>(j, "cache_type_k", "f16"));
    p.cache_type_v = cache_type(get_or<std::string>(j, "cache_type_v", "f16"));

    // Placement: fitted only when nothing is pinned (common_fit_params
    // throws on pinned layers or overrides); pinned, it is loaded as asked.
    const auto layers = j.contains("gpu_layers") ? j.at("gpu_layers") : common_json();
    bool pinned = false;
    if (layers.is_number_integer()) {
        p.n_gpu_layers = layers.get<int>();
        pinned = true;
    } else if (layers.is_string() && layers.get<std::string>() == "all") {
        p.n_gpu_layers = -2;
        pinned = true;
    } else {
        p.n_gpu_layers = -1;
    }
    if (j.contains("overrides")) {
        std::map<std::string, ggml_backend_buffer_type_t> bufts;
        for (size_t i = 0; i < ggml_backend_dev_count(); ++i) {
            auto * buft = ggml_backend_dev_buffer_type(ggml_backend_dev_get(i));
            if (buft) {
                bufts[ggml_backend_buft_name(buft)] = buft;
            }
        }
        const auto & list = j.at("overrides");
        for (size_t i = 0; i < list.size(); i++) {
            const std::string o = list.at(i).get<std::string>();
            const auto eq = o.rfind('=');
            if (eq == std::string::npos || bufts.find(o.substr(eq + 1)) == bufts.end()) {
                throw std::invalid_argument("override `" + o + "`: expected <tensor pattern>=<buffer type>");
            }
            e.patterns.push_back(o.substr(0, eq));
            p.tensor_buft_overrides.push_back({e.patterns.back().c_str(), bufts.at(o.substr(eq + 1))});
            pinned = true;
        }
    }
    p.fit_params = get_or<bool>(j, "fit", true) && !pinned;
    // The window promised before the load is the least the fit may give.
    p.fit_params_min_ctx = p.n_ctx;
    const size_t margin = (size_t) get_or<int64_t>(j, "margin_mib", 1536) * 1024 * 1024;
    p.fit_params_target = std::vector<size_t>(llama_max_devices(), margin);
    // Unified memory (Apple): a GPU's free memory as Metal reports it
    // counts only this process's buffers; its budget is also what the OS
    // says is free, so the margin grows by the difference.
    if (j.contains("unified_budget_mib") && !j.at("unified_budget_mib").is_null()) {
        const size_t avail = (size_t) j.at("unified_budget_mib").get<int64_t>() * 1024 * 1024;
        std::vector<int> types;
        std::vector<size_t> frees;
        for (size_t i = 0; i < ggml_backend_dev_count(); ++i) {
            ggml_backend_dev_t dev = ggml_backend_dev_get(i);
            size_t free = 0, total = 0;
            ggml_backend_dev_memory(dev, &free, &total);
            types.push_back((int) ggml_backend_dev_type(dev));
            frees.push_back(free);
        }
        unified_margins(margin, avail, types.data(), frees.data(), types.size(), p.fit_params_target.data(),
                        p.fit_params_target.size());
    }
    // The fit wants the overrides padded to their maximum (arg.cpp does it).
    while (p.tensor_buft_overrides.size() < llama_max_tensor_buft_overrides()) {
        p.tensor_buft_overrides.push_back({nullptr, nullptr});
    }

    const int threads = get_or<int>(j, "threads", -1);
    p.cpuparams.n_threads = threads;
    postprocess_cpu_params(p.cpuparams, nullptr);
    postprocess_cpu_params(p.cpuparams_batch, &p.cpuparams);

    if (!p.chat_template.empty() && !common_chat_verify_template(p.chat_template, true)) {
        throw std::invalid_argument("the manifest's chat template does not parse");
    }
    if (!p.default_template_kwargs.count("preserve_reasoning")) {
        p.default_template_kwargs["preserve_reasoning"] = "true";
    }
    p.model_alias.insert(p.model.get_name());
}

// Stitch's request as the route's OpenAI Chat Completions body.
std::string body_from(const common_json & r, const uint8_t * const * blobs, const size_t * lens, size_t n_blobs) {
    common_json body = common_json::object();
    body["stream"] = true;
    body["return_progress"] = true;
    body["stream_options"] = common_json{{"include_usage", true}};
    common_json messages = common_json::array();
    const auto & in = r.at("messages");
    for (size_t i = 0; i < in.size(); i++) {
        const auto & m = in.at(i);
        common_json out = common_json::object();
        out["role"] = m.at("role").get<std::string>();
        common_json parts = common_json::array();
        bool media = false;
        std::string text;
        if (m.contains("content")) {
            const auto & content = m.at("content");
            for (size_t k = 0; k < content.size(); k++) {
                const auto & c = content.at(k);
                const std::string type = c.at("type").get<std::string>();
                if (type == "text") {
                    parts.push_back(common_json{{"type", "text"}, {"text", c.at("text").get<std::string>()}});
                    text += c.at("text").get<std::string>();
                } else if (type == "image") {
                    const size_t b = c.at("blob").get<size_t>();
                    if (b >= n_blobs) {
                        throw std::invalid_argument("an image names a missing attachment");
                    }
                    // data: URIs only: the server must never read a path or a URL.
                    const std::string url = "data:" + c.at("media_type").get<std::string>() + ";base64," + base64(blobs[b], lens[b]);
                    parts.push_back(common_json{{"type", "image_url"}, {"image_url", common_json{{"url", url}}}});
                    media = true;
                } else {
                    throw std::invalid_argument("unknown content part `" + type + "`");
                }
            }
        }
        if (media) {
            out["content"] = parts;
        } else {
            out["content"] = text;
        }
        if (m.contains("reasoning") && !m.at("reasoning").is_null()) {
            out["reasoning_content"] = m.at("reasoning").get<std::string>();
        }
        if (m.contains("tool_calls")) {
            common_json calls = common_json::array();
            const auto & tc = m.at("tool_calls");
            for (size_t k = 0; k < tc.size(); k++) {
                const auto & c = tc.at(k);
                calls.push_back(common_json{
                    {"id", c.at("id").get<std::string>()},
                    {"type", "function"},
                    {"function", common_json{{"name", c.at("name").get<std::string>()},
                                             {"arguments", c.at("arguments").get<std::string>()}}},
                });
            }
            if (!calls.empty()) {
                out["tool_calls"] = calls;
            }
        }
        if (m.contains("tool_call_id") && !m.at("tool_call_id").is_null()) {
            out["tool_call_id"] = m.at("tool_call_id").get<std::string>();
        }
        messages.push_back(out);
    }
    body["messages"] = messages;
    if (r.contains("tools") && !r.at("tools").empty()) {
        common_json tools = common_json::array();
        const auto & t = r.at("tools");
        for (size_t i = 0; i < t.size(); i++) {
            tools.push_back(common_json{
                {"type", "function"},
                {"function", common_json{{"name", t.at(i).at("name")},
                                         {"description", t.at(i).at("description")},
                                         {"parameters", t.at(i).at("parameters")}}},
            });
        }
        body["tools"] = tools;
        if (r.contains("tool_choice") && !r.at("tool_choice").is_null()) {
            body["tool_choice"] = r.at("tool_choice");
        }
    }
    if (r.contains("max_tokens") && !r.at("max_tokens").is_null()) {
        body["max_tokens"] = r.at("max_tokens");
    }
    if (r.contains("reasoning_effort") && !r.at("reasoning_effort").is_null()) {
        body["reasoning_effort"] = r.at("reasoning_effort");
    }
    if (r.contains("thinking") && !r.at("thinking").is_null()) {
        // A JSON boolean: the server reads the kwarg's JSON text, and a
        // string ("true") is refused as one.
        body["chat_template_kwargs"] = common_json{{"enable_thinking", r.at("thinking").get<bool>()}};
    }
    if (r.contains("sampling")) {
        const auto & s = r.at("sampling");
        for (const char * k : {"temperature", "top_p", "top_k", "min_p", "seed", "repeat_penalty", "presence_penalty"}) {
            if (s.contains(k) && !s.at(k).is_null()) {
                body[k] = s.at(k);
            }
        }
    }
    return body.dump();
}

// The streamed answer, checked as it comes.
struct stream_state {
    se_event_fn on_event;
    void * user;
    std::string content;
    std::string reasoning;
    struct call {
        std::string id, name, arguments;
    };
    std::vector<call> calls;
    std::string finish;
    common_json usage;
    common_json timings;
    std::string error;
    bool done = false;  // [DONE] seen

    void emit(int kind, int index, const std::string & a, const std::string & b = "") {
        on_event(user, kind, index, a.data(), a.size(), b.data(), b.size());
    }

    // One `data:` payload.
    void chunk(const std::string & data) {
        if (data == "[DONE]") {
            done = true;
            return;
        }
        common_json j = common_json::parse_no_throw(data);
        if (j.is_discarded() || !j.is_object()) {
            throw std::runtime_error("the engine streamed a malformed chunk");
        }
        if (j.contains("error")) {
            error = j.at("error").contains("message") ? j.at("error").at("message").get<std::string>() : j.at("error").dump();
            return;
        }
        if (j.contains("prompt_progress")) {
            emit(SE_PROGRESS, 0, j.at("prompt_progress").dump());
        }
        if (j.contains("usage") && !j.at("usage").is_null()) {
            usage = j.at("usage");
        }
        if (j.contains("timings")) {
            timings = j.at("timings");
        }
        if (!j.contains("choices") || j.at("choices").empty()) {
            return;
        }
        const auto & choice = j.at("choices").at(0);
        if (choice.contains("finish_reason") && !choice.at("finish_reason").is_null()) {
            finish = choice.at("finish_reason").get<std::string>();
        }
        if (!choice.contains("delta")) {
            return;
        }
        const auto & d = choice.at("delta");
        if (d.contains("reasoning_content") && d.at("reasoning_content").is_string()) {
            const std::string t = d.at("reasoning_content").get<std::string>();
            reasoning += t;
            emit(SE_REASONING, 0, t);
        }
        if (d.contains("content") && d.at("content").is_string()) {
            const std::string t = d.at("content").get<std::string>();
            content += t;
            emit(SE_TEXT, 0, t);
        }
        if (d.contains("tool_calls")) {
            const auto & tc = d.at("tool_calls");
            for (size_t i = 0; i < tc.size(); i++) {
                const auto & c = tc.at(i);
                const size_t index = get_or<size_t>(c, "index", calls.size());
                if (index > calls.size() || index > 256) {
                    throw std::runtime_error("the engine streamed a tool call out of order");
                }
                if (index == calls.size()) {
                    calls.push_back({});
                }
                auto & call = calls[index];
                const common_json fn = c.contains("function") ? c.at("function") : common_json::object();
                if (c.contains("id") && c.at("id").is_string() && call.id.empty()) {
                    call.id = c.at("id").get<std::string>();
                }
                if (fn.contains("name") && fn.at("name").is_string() && call.name.empty()) {
                    call.name = fn.at("name").get<std::string>();
                    emit(SE_TOOL_START, (int) index, call.id, call.name);
                }
                if (fn.contains("arguments") && fn.at("arguments").is_string()) {
                    const std::string a = fn.at("arguments").get<std::string>();
                    call.arguments += a;
                    emit(SE_TOOL_ARGS, (int) index, a);
                }
            }
        }
    }

    // Why a stream that ended is not a whole answer: an error, data left
    // unterminated, no finish reason, no [DONE]. Empty when it is.
    std::string check(const std::string & pending) const {
        if (!error.empty()) {
            return error;
        }
        if (pending.find_first_not_of(" \r\n") != std::string::npos) {
            return "the engine's answer ended in the middle of a chunk (cut off)";
        }
        if (finish.empty()) {
            return "the engine's answer ended without a finish reason (cut off)";
        }
        if (!done) {
            return "the engine's answer ended without its end marker (cut off)";
        }
        return "";
    }

    // SSE text: `data: …` lines (and `error: …`), events apart.
    void feed(const std::string & text, std::string & pending) {
        pending += text;
        size_t start = 0;
        while (true) {
            const size_t nl = pending.find('\n', start);
            if (nl == std::string::npos) {
                break;
            }
            std::string line = pending.substr(start, nl - start);
            start = nl + 1;
            if (!line.empty() && line.back() == '\r') {
                line.pop_back();
            }
            if (line.rfind("data: ", 0) == 0) {
                chunk(line.substr(6));
            } else if (line.rfind("error: ", 0) == 0) {
                common_json e = common_json::parse_no_throw(line.substr(7));
                error = !e.is_discarded() && e.contains("message") ? e.at("message").get<std::string>() : line.substr(7);
            }
        }
        pending.erase(0, start);
    }
};

}  // namespace

extern "C" {

se_engine * se_engine_load(const char * params_json, se_progress_fn progress, void * user, char ** error) {
    std::unique_ptr<se_engine> e;
    try {
        e = std::make_unique<se_engine>();
        params_from(common_json::parse(params_json), *e);
        e->routes = std::make_unique<server_routes>(e->params, e->ctx);
        if (progress) {
            e->ctx.set_state_callback([progress, user](server_state state, common_json payload) {
                if (state != SERVER_STATE_LOADING) {
                    return;
                }
                try {
                    const std::string stage = get_or<std::string>(payload, "current", "");
                    progress(user, stage.c_str(), get_or<float>(payload, "value", 0.0f));
                } catch (...) {
                }
            });
        }
        // The progress callback points into the caller's stack: it is
        // dropped once the load returns, however it returns.
        struct clear_callback {
            se_engine * e;
            ~clear_callback() { e->ctx.set_state_callback([](server_state, common_json) {}); }
        } clear{e.get()};
        if (!e->ctx.load_model(e->params)) {
            set_error(error, "the model did not load (see the engine's log for why: its file, its architecture, or memory)");
            return nullptr;
        }
        e->routes->update_meta(e->ctx);
        se_engine * raw = e.get();
        e->running = true;
        e->loop = std::thread([raw]() { raw->ctx.start_loop(); });
        return e.release();
    } catch (const std::exception & ex) {
        set_error(error, ex.what());
    } catch (...) {
        set_error(error, "unknown error loading the model");
    }
    return nullptr;
}

char * se_engine_info(se_engine * e) {
    try {
        const auto meta = e->ctx.get_meta();
        common_json j = {
            {"n_ctx", meta.slot_n_ctx},
            {"n_ctx_train", meta.model_n_ctx_train},
            {"vision", meta.has_inp_image},
            {"model", meta.model_name},
            {"template_caps", meta.chat_template_caps},
        };
        return dup_string(j.dump());
    } catch (...) {
        return nullptr;
    }
}

int se_engine_chat(se_engine * e, const char * request_json, const uint8_t * const * blobs, const size_t * blob_lens,
                   size_t n_blobs, se_event_fn on_event, se_stop_fn should_stop, void * user, char ** error) {
    try {
        const std::string body = body_from(common_json::parse(request_json), blobs, blob_lens, n_blobs);
        std::atomic<bool> stopped{false};
        std::function<bool()> stop = [&]() {
            if (!stopped.load() && should_stop && should_stop(user)) {
                stopped.store(true);
            }
            return stopped.load();
        };
        server_http_req req{{}, {}, "/v1/chat/completions", "", body, {}, stop};
        server_http_res_ptr res = e->routes->post_chat_completions(req);
        // The response is completed however this ends (a throw included),
        // so its slot is never left held.
        struct complete {
            server_http_res * r;
            ~complete() {
                try {
                    r->on_complete();
                } catch (...) {
                }
            }
        } completed{res.get()};
        stream_state st{on_event, user};
        if (!res->is_stream()) {
            // An error answered before streaming: the body says why.
            common_json j = common_json::parse_no_throw(res->data);
            std::string why = res->data;
            if (!j.is_discarded() && j.contains("error") && j.at("error").contains("message")) {
                why = j.at("error").at("message").get<std::string>();
            }
            set_error(error, why);
            return -1;
        }
        std::string pending, piece;
        while (true) {
            piece.clear();
            const bool more = res->next(piece);
            if (!piece.empty()) {
                st.feed(piece, pending);
            }
            if (!more || !st.error.empty()) {
                break;
            }
        }
        if (stopped.load()) {
            return 1;
        }
        const std::string why = st.check(pending);
        if (!why.empty()) {
            set_error(error, why);
            return -1;
        }
        common_json calls = common_json::array();
        for (const auto & c : st.calls) {
            calls.push_back(common_json{{"id", c.id}, {"name", c.name}, {"arguments", c.arguments}});
        }
        common_json message = {
            {"content", st.content},
            {"reasoning", st.reasoning},
            {"tool_calls", calls},
            {"finish", st.finish},
        };
        common_json usage = {
            {"prompt", get_or<int64_t>(st.usage, "prompt_tokens", 0)},
            {"completion", get_or<int64_t>(st.usage, "completion_tokens", 0)},
            {"cached", get_or<int64_t>(st.timings, "cache_n", 0)},
            {"timings", st.timings},
        };
        const std::string a = message.dump(), b = usage.dump();
        on_event(user, SE_DONE, 0, a.data(), a.size(), b.data(), b.size());
        return 0;
    } catch (const std::exception & ex) {
        set_error(error, ex.what());
    } catch (...) {
        set_error(error, "unknown error in the chat");
    }
    return -1;
}

void se_engine_free(se_engine * e) {
    try {
        delete e;
    } catch (...) {
    }
}

void se_test_unified_margins(size_t margin, size_t avail, const int * types, const size_t * frees, size_t n,
                             size_t * out, size_t n_out) {
    unified_margins(margin, avail, types, frees, n, out, n_out);
}

int se_test_parse_sse(const char * text, size_t len, int throw_at_chunk, char ** error) {
    // Parses SSE text as a chat's stream is (in pieces of 7 bytes, as a
    // stream may arrive), for tests: 0 a whole answer, -1 not (`*error`).
    try {
        int seen = 0;
        se_event_fn noop = [](void *, int, int, const char *, size_t, const char *, size_t) {};
        stream_state st{noop, nullptr};
        std::string pending;
        const std::string all(text, len);
        for (size_t i = 0; i < all.size(); i += 7) {
            if (throw_at_chunk >= 0 && seen++ == throw_at_chunk) {
                throw std::runtime_error("a feed that throws");
            }
            st.feed(all.substr(i, 7), pending);
        }
        const std::string why = st.check(pending);
        if (!why.empty()) {
            set_error(error, why);
            return -1;
        }
        return 0;
    } catch (const std::exception & ex) {
        set_error(error, ex.what());
    }
    return -1;
}

void se_string_free(char * s) {
    free(s);
}

}  // extern "C"
