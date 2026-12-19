// The lean loop's footprint: base plus what our own loop over llama.h,
// mtmd and common would call (templates, the chat session and its diffs,
// the OpenAI message parsers, common_sampler with the tool grammar,
// common_fit, from-parts tokenizing, the mtmd eval helper and partial
// state checkpoints). It runs one greedy step when given a model; its
// purpose is the linked size, not a working engine.
#include "chat.h"
#include "common.h"
#include "fit.h"
#include "json.h"
#include "llama.h"
#include "mtmd-helper.h"
#include "mtmd.h"
#include "sampling.h"

#include <cstdio>
#include <vector>

int main(int argc, char ** argv) {
    if (argc < 2) {
        return 0;
    }
    llama_backend_init();
    llama_model_params mp = llama_model_default_params();
    llama_context_params cp = llama_context_default_params();
    std::vector<float> split(llama_max_devices());
    std::vector<llama_model_tensor_buft_override> ov(llama_max_tensor_buft_overrides());
    std::vector<size_t> margins(llama_max_devices(), 1u << 30);
    common_fit_params({argv[1]}, &mp, &cp, split.data(), ov.data(), margins.data(), 8192, nullptr, GGML_LOG_LEVEL_INFO);
    llama_model * model = llama_model_load_from_file(argv[1], mp);
    if (!model) {
        return 1;
    }
    llama_context * ctx = llama_init_from_model(model, cp);
    const llama_vocab * vocab = llama_model_get_vocab(model);

    auto tmpls = common_chat_templates_init(model, "");
    common_json body = common_json::parse(
        R"({"messages":[{"role":"user","content":"hi"}],"tools":[{"type":"function","function":{"name":"f","parameters":{"type":"object"}}}]})");
    common_chat_templates_inputs in;
    in.messages = common_chat_msgs_parse_oaicompat(body.at("messages"));
    in.tools = common_chat_tools_parse_oaicompat(body.at("tools"));
    common_chat_session session(tmpls.get(), vocab, in);

    common_params_sampling sp;
    session.apply_sampling(sp);
    common_sampler * smpl = common_sampler_init(model, sp);

    mtmd_context * m = argc > 2 ? mtmd_init_from_file(argv[2], model, mtmd_context_params_default()) : nullptr;
    llama_pos n_past = 0;
    if (m) {
        mtmd_input_chunks * chunks = mtmd_input_chunks_init();
        std::string prompt = session.prompt().str();
        mtmd_input_text text = {prompt.c_str(), false, true};
        mtmd_input_part part = {&text, nullptr};
        const mtmd_input_part * parts[] = {&part};
        mtmd_tokenize_from_parts(m, chunks, parts, 1, true);
        mtmd_helper_eval_chunks(m, ctx, chunks, 0, 0, 512, true, &n_past);
        mtmd_input_chunks_free(chunks);
    }
    std::vector<uint8_t> state(llama_state_seq_get_size_ext(ctx, 0, LLAMA_STATE_SEQ_FLAGS_PARTIAL_ONLY));
    llama_state_seq_get_data_ext(ctx, state.data(), state.size(), 0, LLAMA_STATE_SEQ_FLAGS_PARTIAL_ONLY);
    llama_state_seq_set_data_ext(ctx, state.data(), state.size(), 0, LLAMA_STATE_SEQ_FLAGS_PARTIAL_ONLY);

    llama_token t = common_sampler_sample(smpl, ctx, -1);
    common_sampler_accept(smpl, t, true);
    common_chat_msg prev = session.msg();
    std::string piece = common_token_to_piece(ctx, t);
    common_chat_input chunk;
    chunk.append(piece, t);
    const common_chat_msg & now = session.feed(chunk);
    auto diffs = common_chat_msg_diff::compute_diffs(prev, now);
    const common_chat_msg & fin = session.finish();
    printf("%zu %s\n", diffs.size(), fin.to_json_oaicompat().dump().c_str());

    common_sampler_free(smpl);
    if (m) {
        mtmd_free(m);
    }
    llama_free(ctx);
    llama_model_free(model);
    return 0;
}
