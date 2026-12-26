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
#include "fit.h"
#include "mtmd.h"
#include "speculative.h"
#include "server-http.h"
#include "gguf.h"

#include <unistd.h>

#include <algorithm>
#include <atomic>
#include <cmath>
#include <filesystem>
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

// A steering adapter the model was loaded with (design §2.36, Adapters):
// a LoRA, scaled per request, or a directional ablation, projected out of
// the residual stream after each selected block, in the graph (the control
// vector's projection mode, `llama_set_adapter_cvec_mode`).
struct adapter_def {
    std::string name;
    bool ablation = false;
    float scale = 1.0f;
    // The server's LoRA index: the LoRA itself, or for an ablation its
    // marker (a LoRA with no tensors, which changes nothing but makes the
    // ablation part of the server's cache key: a state computed under one
    // adapter state is never reused under another).
    int lora_id = -1;
    // Ablation: a unit direction per block index (`il`, the block after
    // which it applies), empty where none.
    std::vector<std::vector<float>> dirs;
};

// An ablation as llama_set_adapter_cvec takes it: blocks 1.. in order, each
// n_embd wide (zeros where it has no direction, which the projection
// leaves as they are), and the range of blocks that have one.
struct cvec_data {
    std::vector<float> data;
    int first = -1;
    int last = -1;
};

cvec_data cvec_of(const adapter_def & a, int n_embd) {
    cvec_data c;
    if (a.dirs.size() < 2) {
        return c;
    }
    c.data.assign((a.dirs.size() - 1) * (size_t) n_embd, 0.0f);
    for (size_t il = 1; il < a.dirs.size(); ++il) {
        if (a.dirs[il].empty()) {
            continue;
        }
        std::copy(a.dirs[il].begin(), a.dirs[il].end(), c.data.begin() + (il - 1) * (size_t) n_embd);
        if (c.first < 0) {
            c.first = (int) il;
        }
        c.last = (int) il;
    }
    return c;
}

// How a request turns thinking off with this chat template.
enum class thinking_off_mode {
    TEMPLATE,       // the template honours enable_thinking = false
    EFFORT_NONE,    // it takes reasoning_effort "none"
    LOWEST_EFFORT,  // neither: its lowest effort level is the least thinking
    NEVER,          // it has no way to turn thinking down
};

const char * thinking_off_name(thinking_off_mode m) {
    switch (m) {
        case thinking_off_mode::TEMPLATE: return "template";
        case thinking_off_mode::EFFORT_NONE: return "effort_none";
        case thinking_off_mode::LOWEST_EFFORT: return "lowest_effort";
        default: return "never";
    }
}

}  // namespace

struct se_engine {
    common_params params;
    std::list<std::string> patterns;  // the override patterns params points into
    std::vector<adapter_def> adapters;
    // The ablation the context's control vector projects (an index into
    // `adapters`, -1 none). Changed only while the slot is idle (see
    // `fence`), its vector uploaded only then.
    int ablation = -1;
    // The drafter: "" none asked, "on" loaded, else why it was left out.
    std::string drafter;
    int n_embd = 0;
    thinking_off_mode thinking_off = thinking_off_mode::TEMPLATE;
    std::string lowest_effort;
    std::vector<std::string> effort_levels;
    server_context ctx;
    std::unique_ptr<server_routes> routes;
    std::thread loop;
    bool running = false;
    bool mobile = false;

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

// A GGUF's string value, "" when absent.
std::string gguf_string(const std::string & path, const char * key) {
    gguf_init_params gp = {/*no_alloc*/ true, /*ctx*/ nullptr};
    gguf_context * g = gguf_init_from_file(path.c_str(), gp);
    if (!g) {
        throw std::invalid_argument(path + ": not a GGUF file");
    }
    std::string out;
    const int64_t k = gguf_find_key(g, key);
    if (k >= 0 && gguf_get_kv_type(g, k) == GGUF_TYPE_STRING) {
        out = gguf_get_val_str(g, k);
    }
    gguf_free(g);
    return out;
}

// Reads a control-vector GGUF (llama.cpp's format: `direction.<il>`, F32,
// one dimension) as unit directions by block index, within `layers`
// ([first, last], inclusive; all when absent).
std::vector<std::vector<float>> read_directions(const std::string & path, int first, int last) {
    ggml_context * data = nullptr;
    gguf_init_params gp = {/*no_alloc*/ false, &data};
    gguf_context * g = gguf_init_from_file(path.c_str(), gp);
    if (!g) {
        throw std::invalid_argument(path + ": not a GGUF file");
    }
    struct freer {
        gguf_context * g;
        ggml_context * d;
        ~freer() {
            gguf_free(g);
            if (d) {
                ggml_free(d);
            }
        }
    } f{g, data};
    std::vector<std::vector<float>> dirs;
    int64_t width = -1;
    size_t found = 0;
    for (int64_t i = 0; i < gguf_get_n_tensors(g); ++i) {
        const std::string name = gguf_get_tensor_name(g, i);
        if (name.rfind("direction.", 0) != 0) {
            continue;
        }
        char * end = nullptr;
        const long il = std::strtol(name.c_str() + 10, &end, 10);
        if (end == name.c_str() + 10 || *end != 0 || il < 0 || il > 4096) {
            throw std::invalid_argument(path + ": `" + name + "` is not direction.<block>");
        }
        ggml_tensor * t = ggml_get_tensor(data, name.c_str());
        if (!t || t->type != GGML_TYPE_F32 || ggml_n_dims(t) != 1) {
            throw std::invalid_argument(path + ": `" + name + "` is not a one-dimensional F32 tensor");
        }
        if (width >= 0 && t->ne[0] != width) {
            throw std::invalid_argument(path + ": its directions differ in width");
        }
        width = t->ne[0];
        if ((first >= 0 && il < first) || (last >= 0 && il > last)) {
            continue;
        }
        if (il == 0) {
            // llama.cpp's control vectors start after block 1 (as its own
            // loader says: `direction.0` is no layer it applies after).
            throw std::invalid_argument(path + ": `direction.0`: directions apply from block 1 (`layers` can leave it out)");
        }
        std::vector<float> v((const float *) t->data, (const float *) t->data + t->ne[0]);
        double norm = 0.0;
        for (float x : v) {
            norm += (double) x * x;
        }
        norm = std::sqrt(norm);
        if (!(norm > 1e-12) || !std::isfinite(norm)) {
            throw std::invalid_argument(path + ": `" + name + "` is zero or not finite");
        }
        // Normalised once here: the projection takes a unit vector.
        for (float & x : v) {
            x = (float) (x / norm);
        }
        if (dirs.size() <= (size_t) il) {
            dirs.resize(il + 1);
        }
        dirs[il] = std::move(v);
        found++;
    }
    if (found == 0) {
        throw std::invalid_argument(path + ": no direction.<block> tensor in its layer range");
    }
    return dirs;
}

// A LoRA with no tensors for `arch`, written to a temporary file (read at
// load, then removed): an ablation's marker in the server's cache key.
std::string write_marker(const std::string & arch, const std::string & name) {
    static std::atomic<int> n{0};
    const auto path = std::filesystem::temp_directory_path() /
                      ("stitch-adapter-" + std::to_string((long long) getpid()) + "-" + std::to_string(n++) + ".gguf");
    gguf_context * g = gguf_init_empty();
    gguf_set_val_str(g, "general.architecture", arch.c_str());
    gguf_set_val_str(g, "general.type", "adapter");
    gguf_set_val_str(g, "general.name", name.c_str());
    gguf_set_val_str(g, "adapter.type", "lora");
    gguf_set_val_f32(g, "adapter.lora.alpha", 1.0f);
    const bool ok = gguf_write_to_file(g, path.string().c_str(), false);
    gguf_free(g);
    if (!ok) {
        throw std::runtime_error("could not write an adapter marker to " + path.string());
    }
    return path.string();
}

// The `layers` of an ablation: "a:b" (inclusive block indices), or all.
std::pair<int, int> layer_range(const common_json & a) {
    if (!a.contains("layers") || a.at("layers").is_null()) {
        return {-1, -1};
    }
    const auto & l = a.at("layers");
    return {l.at(0).get<int>(), l.at(1).get<int>()};
}

// The manifest's adapters as LoRAs (scale 0: a request names the one it
// wants) and ablations with their markers.
void adapters_from(const common_json & j, se_engine & e) {
    if (!j.contains("adapters")) {
        return;
    }
    std::string arch;
    const auto & list = j.at("adapters");
    for (size_t i = 0; i < list.size(); i++) {
        const auto & a = list.at(i);
        adapter_def d;
        d.name = a.at("name").get<std::string>();
        d.scale = get_or<float>(a, "scale", 1.0f);
        const std::string kind = a.at("kind").get<std::string>();
        const std::string path = a.at("path").get<std::string>();
        for (const auto & other : e.adapters) {
            if (other.name == d.name) {
                throw std::invalid_argument("two adapters named `" + d.name + "`");
            }
        }
        common_adapter_lora_info info{};
        info.scale = 0.0f;
        info.ptr = nullptr;
        if (kind == "lora") {
            info.path = path;
        } else if (kind == "ablation") {
            d.ablation = true;
            const auto range = layer_range(a);
            d.dirs = read_directions(path, range.first, range.second);
            if (arch.empty()) {
                arch = gguf_string(e.params.model.path, "general.architecture");
            }
            info.path = write_marker(arch, d.name);
        } else {
            throw std::invalid_argument("adapter `" + d.name + "`: kind `" + kind + "` (lora or ablation)");
        }
        d.lora_id = (int) e.params.lora_adapters.size();
        e.params.lora_adapters.push_back(info);
        e.adapters.push_back(std::move(d));
    }
    if (!e.adapters.empty()) {
        // Loaded, not applied: stock until a request names one.
        e.params.lora_init_without_apply = true;
    }
}

// Puts ablation `a` (-1: none) in the context's control vector, projected
// at the adapter's scale; only while no slot is processing (`fence`).
void set_ablation(se_engine & e, int a) {
    llama_context * lctx = e.ctx.get_llama_context();
    if (!lctx) {
        throw std::runtime_error("the engine has no context");
    }
    if (a < 0) {
        llama_set_adapter_cvec(lctx, nullptr, 0, e.n_embd, -1, -1);
    } else {
        const adapter_def & ab = e.adapters[a];
        const cvec_data c = cvec_of(ab, e.n_embd);
        llama_set_adapter_cvec_mode(lctx, LLAMA_CVEC_MODE_PROJECT, ab.scale);
        if (llama_set_adapter_cvec(lctx, c.data.data(), c.data.size(), e.n_embd, c.first, c.last) != 0) {
            throw std::runtime_error("adapter `" + ab.name + "`: llama.cpp refused its control vector");
        }
    }
    e.ablation = a;
}

// A GGUF's u32 value and an array's length, -1 when absent.
int64_t gguf_u32_or_len(const std::string & path, const std::string & key) {
    gguf_init_params gp = {/*no_alloc*/ true, /*ctx*/ nullptr};
    gguf_context * g = gguf_init_from_file(path.c_str(), gp);
    if (!g) {
        throw std::invalid_argument(path + ": not a GGUF file");
    }
    int64_t out = -1;
    const int64_t k = gguf_find_key(g, key.c_str());
    if (k >= 0) {
        const auto type = gguf_get_kv_type(g, k);
        if (type == GGUF_TYPE_UINT32) {
            out = gguf_get_val_u32(g, k);
        } else if (type == GGUF_TYPE_INT32) {
            out = gguf_get_val_i32(g, k);
        } else if (type == GGUF_TYPE_ARRAY) {
            out = (int64_t) gguf_get_arr_n(g, k);
        }
    }
    gguf_free(g);
    return out;
}

// The manifest's drafter (design §2.36, Speculative decoding) as the
// server's speculative settings: a DFlash-family draft model whose type
// llama.cpp reads from its GGUF, drafting up to `n_max` tokens a step that
// the target verifies, so the output is the target's.
void drafter_from(const common_json & j, se_engine & e) {
    if (!j.contains("drafter") || j.at("drafter").is_null()) {
        return;
    }
    const auto & d = j.at("drafter");
    common_params & p = e.params;
    auto & s = p.speculative;
    const std::string path = d.at("path").get<std::string>();
    s.types = common_speculative_types_from_gguf(path);
    if (s.types.empty()) {
        throw std::invalid_argument(path + ": not a drafter this engine runs (a DFlash GGUF)");
    }
    s.draft.mparams.path = path;
    s.draft.n_max = get_or<int>(d, "n_max", 15);
    s.draft.n_min = 0;
    s.draft.p_min = get_or<float>(d, "p_min", 0.0f);
    const std::string sampling = get_or<std::string>(d, "sampling", "greedy");
    if (sampling != "greedy" && sampling != "probabilistic") {
        throw std::invalid_argument("drafter sampling `" + sampling + "`: greedy or probabilistic");
    }
    s.draft.probabilistic = sampling == "probabilistic";
    const auto layers = d.contains("gpu_layers") ? d.at("gpu_layers") : common_json("all");
    if (layers.is_number_integer()) {
        s.draft.n_gpu_layers = layers.get<int>();
    } else if (layers.is_string() && layers.get<std::string>() == "all") {
        s.draft.n_gpu_layers = -2;
    } else {
        throw std::invalid_argument("drafter gpu_layers: `all` or a count");
    }
    s.draft.cpuparams = p.cpuparams;
    s.draft.cpuparams_batch = p.cpuparams_batch;
    e.drafter = "on";
}

// Whether two fitted placements put the target's layers in the same places.
struct placement {
    int32_t n_gpu_layers = 0;
    std::vector<float> split;
    std::vector<std::pair<std::string, ggml_backend_buffer_type_t>> overrides;
    bool fitted = false;
    bool operator==(const placement & o) const {
        return n_gpu_layers == o.n_gpu_layers && split == o.split && overrides == o.overrides && fitted == o.fitted;
    }
};

// The device memory the projector takes, by device, as load_model adds it
// to the fit's margins.
std::vector<size_t> mmproj_device_memory(const common_params & p) {
    std::vector<size_t> out(ggml_backend_dev_count(), 0);
    if (p.mmproj.path.empty()) {
        return out;
    }
    mtmd_context_params mp = mtmd_context_params_default();
    mp.use_gpu = p.mmproj_use_gpu;
    mp.device = p.mmproj_device;
    mp.print_timings = false;
    mp.n_threads = p.cpuparams.n_threads;
    mp.flash_attn_type = p.flash_attn_type;
    mp.warmup = false;
    mp.image_min_tokens = p.image_min_tokens;
    mp.image_max_tokens = p.image_max_tokens;
    mp.batch_max_tokens = p.mtmd_batch_max_tokens;
    mp.media_marker = mtmd_default_marker();
    const auto usage = mtmd_get_memory_usage(p.mmproj.path.c_str(), mp);
    for (const auto & [dev, size] : usage.backend_mem_usage) {
        for (size_t i = 0; i < out.size(); i++) {
            if (ggml_backend_dev_get(i) == dev) {
                out[i] += size;
            }
        }
    }
    return out;
}

// The target's placement as the load's fit makes it, `extra` more kept
// free on the first device.
placement fit_placement(const common_params & base, const std::vector<size_t> & mmproj, size_t extra) {
    common_params q = base;
    q.speculative = common_params_speculative{};
    for (size_t i = 0; i < mmproj.size() && i < q.fit_params_target.size(); i++) {
        q.fit_params_target[i] += mmproj[i];
    }
    if (!q.fit_params_target.empty()) {
        q.fit_params_target[0] += extra;
    }
    auto mparams = common_model_params_to_llama(q);
    auto cparams = common_context_params_to_llama(q);
    const auto status = common_fit_params(q.model.get_paths(), &mparams, &cparams, q.tensor_split,
                                          q.tensor_buft_overrides.data(), q.fit_params_target.data(), q.fit_params_min_ctx,
                                          nullptr, GGML_LOG_LEVEL_ERROR);
    placement out;
    out.fitted = status == COMMON_PARAMS_FIT_STATUS_SUCCESS;
    out.n_gpu_layers = mparams.n_gpu_layers;
    out.split.assign(q.tensor_split, q.tensor_split + llama_max_devices());
    for (const auto & o : q.tensor_buft_overrides) {
        if (o.pattern) {
            out.overrides.emplace_back(o.pattern, o.buft);
        }
    }
    return out;
}

// Pinned placement (no fit): whether the target, the projector and
// `extra` on the first device leave each device its margin. "" when they
// do, else what is short.
std::string pinned_shortfall(common_params p, const std::vector<size_t> & mmproj, size_t extra) {
    p.speculative = common_params_speculative{};
    std::vector<ggml_backend_dev_t> devs;
    uint32_t ngl = 0, nsk = 0, nct = 0, nex = 0;
    auto mparams = common_model_params_to_llama(p);
    auto cparams = common_context_params_to_llama(p);
    const auto mem = common_get_device_memory_data(p.model.get_paths(), &mparams, &cparams, devs, ngl, nsk, nct, nex,
                                                   GGML_LOG_LEVEL_ERROR);
    for (size_t i = 0; i < devs.size(); i++) {
        int64_t need = (int64_t) (mem[i].model + mem[i].context + mem[i].compute);
        for (size_t k = 0; k < mmproj.size(); k++) {
            if (ggml_backend_dev_get(k) == devs[i]) {
                need += (int64_t) mmproj[k];
            }
        }
        if (i == 0) {
            need += (int64_t) extra;
        }
        const int64_t margin = (int64_t) p.fit_params_target[std::min(i, p.fit_params_target.size() - 1)];
        if (need + margin > mem[i].free) {
            return std::to_string((need + margin - mem[i].free) >> 20) + " MiB short on " + ggml_backend_dev_name(devs[i]);
        }
    }
    return "";
}

// What a DFlash drafter takes on the device, from the two GGUFs' headers.
// llama.cpp's fit cannot measure it (a DFlash context needs the target's
// to exist: "failed to measure the memory of the extra model, fitting
// without it"), so it is estimated: its weights (when on the GPU), its
// cache (sliding-window layers hold the window and a batch), its compute
// (a batch through its feed-forward, the drafted block's logits, twice
// over), the target's taps (each tapped layer's input for a batch) and
// 128 MiB of slack. Measured on an RTX 4090 with Muse Glimmer 1.5 30B
// INT4 and its 1.9 GB drafter at an 8k window: 2,250 MiB more with it;
// this gives 2,310.
size_t drafter_estimate(const common_params & p) {
    const std::string & dp = p.speculative.draft.mparams.path;
    gguf_init_params gp = {/*no_alloc*/ true, /*ctx*/ nullptr};
    gguf_context * g = gguf_init_from_file(dp.c_str(), gp);
    if (!g) {
        throw std::invalid_argument(dp + ": not a GGUF file");
    }
    size_t weights = 0;
    for (int64_t i = 0; i < gguf_get_n_tensors(g); i++) {
        weights += gguf_get_tensor_size(g, i);
    }
    gguf_free(g);
    const auto u = [&](const std::string & key, int64_t def) {
        const int64_t v = gguf_u32_or_len(dp, "dflash." + key);
        return v > 0 ? v : def;
    };
    const int64_t n_layer = u("block_count", 8);
    const int64_t n_embd = u("embedding_length", 4096);
    const int64_t n_ff = u("feed_forward_length", 4 * n_embd);
    const int64_t n_kv = u("attention.head_count_kv", 8);
    const int64_t k_len = u("attention.key_length", 128);
    const int64_t v_len = u("attention.value_length", 128);
    const int64_t n_swa = gguf_u32_or_len(dp, "dflash.attention.sliding_window");
    const int64_t taps = u("target_layers", 0);
    const std::string arch = gguf_string(p.model.path, "general.architecture");
    const int64_t n_embd_tgt = std::max<int64_t>(gguf_u32_or_len(p.model.path, arch + ".embedding_length"), 0);
    const int64_t n_vocab = std::max<int64_t>(gguf_u32_or_len(p.model.path, "tokenizer.ggml.tokens"), 0);
    const int64_t batch = std::max(p.n_batch, p.n_ubatch);
    const int64_t ubatch = p.n_ubatch;
    int64_t cells = p.n_ctx;
    if (n_swa > 0 && !p.swa_full) {
        cells = std::min<int64_t>(cells, (n_swa + ubatch + 255) / 256 * 256);
    }
    const bool on_gpu = p.speculative.draft.n_gpu_layers != 0;
    const int64_t kv = on_gpu ? n_layer * n_kv * (k_len + v_len) * 2 * cells : 0;
    const int64_t compute = ubatch * (3 * n_ff + 8 * n_embd) * 4 + 2 * (p.speculative.draft.n_max + 1) * n_vocab * 4 * 2;
    const int64_t tap = taps * n_embd_tgt * batch * 4;
    return (on_gpu ? weights : 0) + (size_t) (kv + compute + tap) + ((size_t) 128 << 20);
}

// A drafter is taken only when it costs the target nothing: with room for
// it, the fit must place the target's layers as it does without it (else
// the drafter, a few times faster at best, would be paid for by layers on
// the CPU, many times slower); pinned, the target and it must fit. Taken,
// its estimate is kept free by the load's own fit (which cannot see it).
// Left out, it is said why (`se_engine::drafter`).
void check_drafter(se_engine & e) {
    common_params & p = e.params;
    if (!p.speculative.has_dft()) {
        return;
    }
    auto drop = [&](const std::string & why) {
        e.drafter = "left out: " + why;
        p.speculative = common_params_speculative{};
    };
    try {
        const size_t need = drafter_estimate(p);
        const auto mmproj = mmproj_device_memory(p);
        const std::string mib = std::to_string(need >> 20) + " MiB";
        if (p.fit_params) {
            const placement without = fit_placement(p, mmproj, 0);
            const placement with = fit_placement(p, mmproj, need);
            if (!(with == without)) {
                // The fit's counts (the loader's, which may count the
                // output layer too); -1: it changed nothing, all of them.
                const auto layers = [](const placement & x) {
                    return x.n_gpu_layers < 0 ? std::string("all") : std::to_string(x.n_gpu_layers);
                };
                drop("it does not fit beside the model (about " + mib + "): with it the fit would put fewer of " +
                     "the model's layers on the GPU (" + layers(with) + " instead of " + layers(without) + ")");
                return;
            }
            if (!p.fit_params_target.empty()) {
                p.fit_params_target[0] += need;
            }
        } else {
            const std::string short_by = pinned_shortfall(p, mmproj, need);
            if (!short_by.empty()) {
                drop("it does not fit beside the pinned placement (about " + mib + ", " + short_by + ")");
            }
        }
    } catch (const std::exception & ex) {
        drop(std::string("its memory could not be measured: ") + ex.what());
    }
}

// Renders a one-message conversation, "" when the template throws.
std::string render_probe(const common_chat_templates * t, bool thinking, const std::string & effort) {
    try {
        common_chat_templates_inputs in;
        common_chat_msg m;
        m.role = "user";
        m.content = "Hello";
        in.messages = {m};
        in.add_generation_prompt = true;
        in.use_jinja = true;
        in.enable_thinking = thinking;
        in.reasoning_format = COMMON_REASONING_FORMAT_DEEPSEEK;
        if (!effort.empty()) {
            in.chat_template_kwargs["reasoning_effort"] = common_json(effort).dump();
        }
        const auto p = common_chat_templates_apply(t, in);
        return p.prompt.str() + "\x01" + p.generation_prompt;
    } catch (...) {
        return "";
    }
}

// How thinking is turned off with this template: whether enable_thinking
// changes what it renders (a template's own claim is not enough: some
// declare thinking and ignore the flag), else its effort levels.
thinking_off_mode probe_thinking(const common_chat_templates * t, const std::vector<std::string> & levels,
                                 std::string & lowest) {
    const std::string on = render_probe(t, true, "");
    const std::string off = render_probe(t, false, "");
    if (!on.empty() && !off.empty() && on != off) {
        return thinking_off_mode::TEMPLATE;
    }
    if (std::find(levels.begin(), levels.end(), "none") != levels.end()) {
        return thinking_off_mode::EFFORT_NONE;
    }
    if (!levels.empty()) {
        lowest = levels.front();  // listed from the least effort up
        return thinking_off_mode::LOWEST_EFFORT;
    }
    return thinking_off_mode::NEVER;
}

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
    e.mobile = j.contains("mobile_context") && !j.at("mobile_context").is_null();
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
    adapters_from(j, e);
    drafter_from(j, e);
}

// Stitch's request as the route's OpenAI Chat Completions body.
std::string body_from(const se_engine & e, const common_json & r, const uint8_t * const * blobs, const size_t * lens,
                      size_t n_blobs) {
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
                } else if (type == "audio") {
                    const size_t b = c.at("blob").get<size_t>();
                    if (b >= n_blobs || !e.ctx.get_meta().has_inp_audio) {
                        throw std::invalid_argument("missing audio or loaded model/projector does not accept audio");
                    }
                    const std::string url = "data:audio/wav;base64," + base64(blobs[b], lens[b]);
                    parts.push_back(common_json{{"type", "input_audio"}, {"input_audio", common_json{{"data", url}, {"format", "wav"}}}});
                    media = true;
                } else if (type == "image") {
                    if (!e.ctx.get_meta().has_inp_image) {
                        throw std::invalid_argument("loaded model/projector does not accept images");
                    }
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
    if (get_or<int>(r, "logprobs", 0) > 0) {
        body["logprobs"] = true;
        body["top_logprobs"] = std::min(get_or<int>(r, "logprobs", 0), 20);
    }
    const std::string effort = get_or<std::string>(r, "reasoning_effort", "");
    const bool off = (r.contains("thinking") && r.at("thinking").is_boolean() && !r.at("thinking").get<bool>()) ||
                     effort == "none" || effort == "off";
    if (off) {
        // Thinking off, as this template can (`probe_thinking`). Where it
        // cannot, the model still thinks (at its least), and its thinking
        // must still be parsed as such: enable_thinking stays as it is.
        switch (e.thinking_off) {
            case thinking_off_mode::TEMPLATE:
                // A JSON boolean: the server reads the kwarg's JSON text,
                // and a string ("true") is refused as one.
                body["chat_template_kwargs"] = common_json{{"enable_thinking", false}};
                if (std::find(e.effort_levels.begin(), e.effort_levels.end(), "none") != e.effort_levels.end()) {
                    body["reasoning_effort"] = "none";
                }
                break;
            case thinking_off_mode::EFFORT_NONE:
                body["chat_template_kwargs"] = common_json{{"enable_thinking", false}};
                body["reasoning_effort"] = "none";
                break;
            case thinking_off_mode::LOWEST_EFFORT:
                body["reasoning_effort"] = e.lowest_effort;
                break;
            case thinking_off_mode::NEVER:
                break;
        }
    } else {
        if (!effort.empty()) {
            body["reasoning_effort"] = effort;
        }
        if (r.contains("thinking") && r.at("thinking").is_boolean()) {
            body["chat_template_kwargs"] = common_json{{"enable_thinking", r.at("thinking").get<bool>()}};
        }
    }
    // A steering adapter by name: a LoRA at its scale, or an ablation's
    // marker (the context's control vector projects; `se_engine_chat` sets which).
    // Every other adapter is at 0, so no adapter is stock.
    const std::string adapter = get_or<std::string>(r, "adapter", "");
    if (!adapter.empty()) {
        const adapter_def * d = nullptr;
        for (const auto & a : e.adapters) {
            if (a.name == adapter) {
                d = &a;
            }
        }
        if (!d) {
            throw std::invalid_argument("no adapter `" + adapter + "` is loaded with this model");
        }
        body["lora"] = common_json::array({common_json{{"id", d->lora_id}, {"scale", d->ablation ? 1.0f : d->scale}}});
    }
    if (r.contains("sampling")) {
        const auto & s = r.at("sampling");
        for (const char * k : {"temperature", "top_p", "top_k", "min_p", "seed", "repeat_penalty", "presence_penalty"}) {
            if (s.contains(k) && !s.at(k).is_null()) {
                body[k] = s.at(k);
            }
        }
    }
    if (e.mobile) {
        // Binary search whole exchanges using the same template, thinking settings
        // and vocabulary as generation. Media markers need an additional reserve.
        const size_t window = std::min(e.params.n_ctx, e.ctx.get_meta().slot_n_ctx);
        const size_t output = std::min(window / 4, get_or<size_t>(body, "max_tokens", 1024));
        body["max_tokens"] = output;
        size_t reserve = output + 64;
        std::vector<size_t> starts;
        for (size_t i = 0; i < in.size(); ++i) {
            if (in.at(i).at("role").get<std::string>() != "user") continue;
            starts.push_back(i);
            const auto & parts = in.at(i).at("content");
            for (size_t k = 0; k < parts.size(); ++k) {
                const auto & part = parts.at(k);
                const auto type = part.at("type").get<std::string>();
                if (type == "image") reserve += std::max(512, e.params.image_max_tokens);
                if (type == "audio") reserve += 32 + (lens[part.at("blob").get<size_t>()] + 999) / 1000;
            }
        }
        size_t lo = 0, hi = starts.size();
        std::string best;
        while (lo < hi) {
            const size_t mid = lo + (hi - lo) / 2;
            auto recent = common_json::array();
            if (messages.at(0).at("role").get<std::string>() == "system") recent.push_back(messages.at(0));
            for (size_t i = starts[mid]; i < messages.size(); ++i) recent.push_back(messages.at(i));
            body["messages"] = recent;
            auto candidate = body.dump();
            server_http_req req{{}, {}, "/apply-template", "", candidate, {}, [] { return false; }};
            auto rendered = e.routes->post_apply_template(req);
            const auto prompt = common_json::parse(rendered->data).at("prompt").get<std::string>();
            if (common_tokenize(e.ctx.get_llama_context(), prompt, true, true).size() + reserve <= window) {
                best = std::move(candidate);
                hi = mid;
            } else {
                lo = mid + 1;
            }
        }
        if (best.empty()) throw std::invalid_argument("Message too long for this on-device model; send a shorter question");
        return best;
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
    common_json logprobs = common_json::array();  // when the request asked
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
        if (choice.contains("logprobs") && choice.at("logprobs").is_object() &&
            choice.at("logprobs").contains("content")) {
            for (const auto & t : choice.at("logprobs").at("content")) {
                common_json top = common_json::array();
                if (t.contains("top_logprobs")) {
                    for (const auto & c : t.at("top_logprobs")) {
                        top.push_back(common_json{{"id", get_or<int>(c, "id", -1)},
                                                  {"logprob", get_or<double>(c, "logprob", 0.0)}});
                    }
                }
                logprobs.push_back(common_json{{"id", get_or<int>(t, "id", -1)},
                                               {"logprob", get_or<double>(t, "logprob", 0.0)},
                                               {"top", top}});
            }
        }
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

// Waits until no slot is processing: a slot is released only between
// decodes (the server declines a cancel while one runs), so after this no
// decode of an earlier request is under way or to come.
void fence(se_engine & e) {
    const auto deadline = std::chrono::steady_clock::now() + std::chrono::seconds(60);
    while (std::chrono::steady_clock::now() < deadline) {
        server_http_req req{{}, {}, "/slots", "", "", {}, []() { return false; }};
        auto res = e.routes->get_slots(req);
        const common_json slots = common_json::parse_no_throw(res->data);
        bool busy = !slots.is_array();
        if (!busy) {
            for (const auto & s : slots) {
                busy = busy || get_or<bool>(s, "is_processing", false);
            }
        }
        if (!busy) {
            return;
        }
        std::this_thread::sleep_for(std::chrono::milliseconds(5));
    }
    throw std::runtime_error("the engine stayed busy with an earlier request");
}

}  // namespace

extern "C" {

se_engine * se_engine_load(const char * params_json, se_progress_fn progress, void * user, char ** error) {
    std::unique_ptr<se_engine> e;
    try {
        e = std::make_unique<se_engine>();
        // Ablation markers are read by the load and removed after it,
        // however it ends.
        struct remove_markers {
            se_engine * e;
            ~remove_markers() {
                for (const auto & a : e->adapters) {
                    if (a.ablation && a.lora_id >= 0 && (size_t) a.lora_id < e->params.lora_adapters.size()) {
                        std::error_code ec;
                        std::filesystem::remove(e->params.lora_adapters[a.lora_id].path, ec);
                    }
                }
            }
        } markers{e.get()};
        params_from(common_json::parse(params_json), *e);
        check_drafter(*e);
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
        if (llama_context * lctx = e->ctx.get_llama_context()) {
            const llama_model * model = llama_get_model(lctx);
            e->n_embd = llama_model_n_embd(model);
            const int n_layer = llama_model_n_layer(model);
            for (const auto & a : e->adapters) {
                if (!a.ablation) {
                    continue;
                }
                if ((int) a.dirs.size() > n_layer) {
                    set_error(error, "adapter `" + a.name + "`: a direction past the model's " + std::to_string(n_layer) + " blocks");
                    return nullptr;
                }
                for (const auto & d : a.dirs) {
                    if (!d.empty() && (int) d.size() != e->n_embd) {
                        set_error(error, "adapter `" + a.name + "`: directions of width " + std::to_string(d.size()) +
                                             ", the model's is " + std::to_string(e->n_embd));
                        return nullptr;
                    }
                }
            }
            // Each ablation put in the control vector once and taken out
            // (its tensors allocated, the vector checked by llama.cpp), so a
            // request finds none refused; stock until a request names one.
            bool any = false;
            for (size_t i = 0; i < e->adapters.size(); ++i) {
                if (e->adapters[i].ablation) {
                    set_ablation(*e, (int) i);
                    any = true;
                }
            }
            if (any) {
                set_ablation(*e, -1);
            }
        }
        {
            const auto meta = e->ctx.get_meta();
            const auto & caps = meta.chat_template_caps;
            if (caps.contains("reasoning_effort_levels")) {
                e->effort_levels = caps.at("reasoning_effort_levels").get<std::vector<std::string>>();
            }
            e->thinking_off = probe_thinking(meta.chat_params.tmpls.get(), e->effort_levels, e->lowest_effort);
        }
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
            {"audio", meta.has_inp_audio},
            {"model", meta.model_name},
            {"template_caps", meta.chat_template_caps},
            {"thinking_off", thinking_off_name(e->thinking_off)},
            {"thinking_off_effort", e->lowest_effort},
            {"n_embd", e->n_embd},
            {"drafter", e->drafter},
        };
        common_json adapters = common_json::array();
        for (const auto & a : e->adapters) {
            adapters.push_back(common_json{{"name", a.name}, {"kind", a.ablation ? "ablation" : "lora"}});
        }
        j["adapters"] = adapters;
        return dup_string(j.dump());
    } catch (...) {
        return nullptr;
    }
}

int se_engine_chat(se_engine * e, const char * request_json, const uint8_t * const * blobs, const size_t * blob_lens,
                   size_t n_blobs, se_event_fn on_event, se_stop_fn should_stop, void * user, char ** error) {
    try {
        const common_json request = common_json::parse(request_json);
        const std::string body = body_from(*e, request, blobs, blob_lens, n_blobs);
        // The ablation this request runs under. It changes only once the
        // slot is idle: a request stopped before (its stream ended, the
        // server's cancel maybe not yet heard) may still be decoding, and
        // must finish under the state its cache entry is keyed by.
        int ablation = -1;
        const std::string adapter = get_or<std::string>(request, "adapter", "");
        for (size_t i = 0; i < e->adapters.size(); ++i) {
            if (e->adapters[i].ablation && e->adapters[i].name == adapter) {
                ablation = (int) i;
            }
        }
        if (ablation != e->ablation) {
            fence(*e);
            set_ablation(*e, ablation);
        }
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
            {"logprobs", st.logprobs},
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

char * se_template_thinking(const char * tmpl, char ** error) {
    try {
        auto t = common_chat_templates_init(nullptr, tmpl);
        const common_json caps = common_chat_templates_get_caps(t.get());
        std::vector<std::string> levels;
        if (caps.contains("reasoning_effort_levels")) {
            levels = caps.at("reasoning_effort_levels").get<std::vector<std::string>>();
        }
        std::string lowest;
        const auto mode = probe_thinking(t.get(), levels, lowest);
        const common_json j = {
            {"thinking_off", thinking_off_name(mode)},
            {"thinking_off_effort", lowest},
            {"effort_levels", levels},
        };
        return dup_string(j.dump());
    } catch (const std::exception & ex) {
        set_error(error, ex.what());
    } catch (...) {
        set_error(error, "the chat template did not parse");
    }
    return nullptr;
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
