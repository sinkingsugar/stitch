// The server-context adapter, as thin as it can be: llama.cpp's own
// server core (its slot loop, prompt cache and checkpoints, mtmd, chat
// templates, streaming tool-call and reasoning parsing) driven in process
// with no HTTP: a request is OpenAI Chat Completions JSON handed to the
// route handler, the response its SSE chunks pulled from a generator.
//
//   spike-server <request.json> -- <llama-server style model args>
//
// Runs: a cold load; the request (stream); the same request again (the
// prompt cache); the request cancelled after a few chunks; the request
// once more (state after a cancel: the same text at temperature 0);
// then terminate and unload. Prints timings and checks as JSON lines.
#include "arg.h"
#include "common.h"
#include "log.h"
#include "server-context.h"
#include "server-http.h"
#include "server-stream.h"

#include <atomic>
#include <chrono>
#include <cstdio>
#include <cstring>
#include <dirent.h>
#include <fstream>
#include <sstream>
#include <string>
#include <sys/stat.h>
#include <thread>
#include <unistd.h>
#include <vector>

using clk = std::chrono::steady_clock;

static double ms_since(clk::time_point t) {
    return std::chrono::duration<double, std::milli>(clk::now() - t).count();
}

// Sockets this process holds (an HTTP server would hold a listener).
static int sockets() {
    int n = 0;
#ifdef __linux__
    DIR * d = opendir("/proc/self/fd");
    if (!d) {
        return -1;
    }
    while (dirent * e = readdir(d)) {
        char link[256] = {0};
        std::string p = std::string("/proc/self/fd/") + e->d_name;
        ssize_t k = readlink(p.c_str(), link, sizeof(link) - 1);
        if (k > 0 && strncmp(link, "socket:", 7) == 0) {
            n++;
        }
    }
    closedir(d);
#endif
    return n;
}

struct run_result {
    std::string content;
    std::string reasoning;
    std::string tools;
    std::string tool_text; // names and arguments, without the generated IDs
    int chunks = 0;
    double first_ms = -1;
    double total_ms = 0;
    double cancel_ms = -1;
    std::string timings;
    std::string error;
};

// One request through the chat completions route, streamed.
static run_result run(server_routes & routes, const std::string & body, int cancel_after) {
    run_result r;
    std::atomic<bool> stop{false};
    std::function<bool()> should_stop = [&]() { return stop.load(); };
    server_http_req req{{}, {}, "/v1/chat/completions", "", body, {}, should_stop};
    auto t0 = clk::now();
    clk::time_point t_cancel;
    server_http_res_ptr res;
    try {
        res = routes.post_chat_completions(req);
    } catch (const std::exception & e) {
        r.error = e.what();
        return r;
    }
    if (!res->is_stream()) {
        r.error = res->data;
        return r;
    }
    std::string chunk;
    while (true) {
        chunk.clear();
        bool more = res->next(chunk);
        if (!chunk.empty()) {
            if (r.first_ms < 0) {
                r.first_ms = ms_since(t0);
            }
            r.chunks++;
            std::istringstream lines(chunk);
            std::string line;
            while (std::getline(lines, line)) {
                if (line.rfind("data: ", 0) != 0 || line == "data: [DONE]") {
                    continue;
                }
                auto j = json::parse_no_throw(line.substr(6));
                if (j.is_discarded()) {
                    continue;
                }
                if (j.contains("error")) {
                    r.error = j["error"].dump();
                }
                if (j.contains("timings")) {
                    r.timings = j["timings"].dump();
                }
                if (!j.contains("choices") || j["choices"].empty()) {
                    continue;
                }
                auto & d = j["choices"][0]["delta"];
                if (d.contains("content") && d["content"].is_string()) {
                    r.content += std::string(d["content"]);
                }
                if (d.contains("reasoning_content") && d["reasoning_content"].is_string()) {
                    r.reasoning += std::string(d["reasoning_content"]);
                }
                if (d.contains("tool_calls")) {
                    r.tools += d["tool_calls"].dump();
                    for (size_t i = 0; i < d["tool_calls"].size(); i++) {
                        auto & fn = d["tool_calls"][i]["function"];
                        if (fn.contains("name")) {
                            r.tool_text += std::string(fn["name"]);
                        }
                        if (fn.contains("arguments")) {
                            r.tool_text += std::string(fn["arguments"]);
                        }
                    }
                }
            }
            if (cancel_after > 0 && r.chunks == cancel_after && !stop.load()) {
                stop.store(true);
                t_cancel = clk::now();
            }
        }
        if (!more) {
            break;
        }
    }
    if (stop.load()) {
        r.cancel_ms = ms_since(t_cancel);
    }
    res->on_complete();
    r.total_ms = ms_since(t0);
    return r;
}

static void report(const char * what, const run_result & r) {
    json j = {
        {"run", what},           {"chunks", r.chunks},      {"first_ms", r.first_ms},
        {"total_ms", r.total_ms}, {"cancel_ms", r.cancel_ms}, {"error", r.error},
        {"content", r.content.substr(0, 400)}, {"reasoning_chars", r.reasoning.size()},
        {"tool_calls", r.tools.substr(0, 600)},
        {"timings", r.timings.empty() ? json() : json::parse(r.timings)},
    };
    printf("%s\n", j.dump().c_str());
    fflush(stdout);
}

int main(int argc, char ** argv) {
    if (argc < 3 || strcmp(argv[2], "--") != 0) {
        fprintf(stderr, "usage: %s <request.json> -- <model args>\n", argv[0]);
        return 2;
    }
    std::ifstream f(argv[1]);
    std::stringstream ss;
    ss << f.rdbuf();
    std::string body = ss.str();

    // llama-server's own argument parser: a manifest's flags are its flags.
    std::vector<char *> args = {argv[0]};
    for (int i = 3; i < argc; i++) {
        args.push_back(argv[i]);
    }
    common_params params;
    common_init();
    server_stream_session_manager_start();
    if (!common_params_parse((int) args.size(), args.data(), params, LLAMA_EXAMPLE_SERVER)) {
        return 2;
    }
    // server.cpp's server_run() resolves `auto` (-1) before load_model();
    // left at -1 the context asks for n_seq_max = -1 and the load runs
    // away with the host's memory (seen: 44 GB, then the OOM killer). One
    // slot: one generation at a time.
    if (params.n_parallel < 0) {
        params.n_parallel = 1;
    }
    llama_backend_init();

    printf("{\"sockets_before\": %d}\n", sockets());
    auto t0 = clk::now();
    {
        server_context ctx;
        server_routes routes(params, ctx);
        if (!ctx.load_model(params)) {
            printf("{\"load\": \"failed\", \"ms\": %.0f}\n", ms_since(t0));
            return 1;
        }
        routes.update_meta(ctx);
        printf("{\"load_ms\": %.0f, \"sockets_after_load\": %d}\n", ms_since(t0), sockets());
        std::thread loop([&]() { ctx.start_loop(); });

        auto a = run(routes, body, 0);
        report("cold", a);
        // Compared with the run after the cancel: both read the same
        // cached prefix (the cold run's prompt is evaluated in other
        // batches, so its numerics, and at temperature 0 its text, may
        // differ slightly: llama.cpp is not batch-invariant).
        auto b = run(routes, body, 0);
        report("again (prompt cache)", b);
        report("cancelled after 5 chunks", run(routes, body, 5));
        auto d = run(routes, body, 0);
        report("after cancel", d);
        printf("{\"same_after_cancel\": %s, \"sockets_end\": %d}\n",
               (b.content == d.content && b.reasoning == d.reasoning && b.tool_text == d.tool_text) ? "true" : "false",
               sockets());

        auto t1 = clk::now();
        ctx.terminate();
        loop.join();
        printf("{\"terminate_ms\": %.0f}\n", ms_since(t1));
    }
    server_stream_session_manager_stop();
    llama_backend_free();
    printf("{\"unloaded\": true}\n");
    return 0;
}
