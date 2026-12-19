// What the memory embedder links today (stitch-llama's lib.rs and
// generate.rs): the baseline both chat cores are measured against.
#include "llama.h"
#include "mtmd.h"
#include "mtmd-helper.h"

#include <cstdio>

int main(int argc, char ** argv) {
    if (argc < 2) {
        return 0;
    }
    llama_backend_init();
    llama_model * model = llama_model_load_from_file(argv[1], llama_model_default_params());
    if (!model) {
        return 1;
    }
    llama_context * ctx = llama_init_from_model(model, llama_context_default_params());
    const llama_vocab * vocab = llama_model_get_vocab(model);
    llama_token toks[64];
    int n = llama_tokenize(vocab, "hello", 5, toks, 64, true, true);
    llama_batch b = llama_batch_get_one(toks, n);
    llama_decode(ctx, b);
    const float * e = llama_get_embeddings_seq(ctx, 0);
    llama_sampler * s = llama_sampler_chain_init(llama_sampler_chain_default_params());
    llama_sampler_chain_add(s, llama_sampler_init_top_k(40));
    llama_sampler_chain_add(s, llama_sampler_init_top_p(0.9f, 1));
    llama_sampler_chain_add(s, llama_sampler_init_temp(0.7f));
    llama_sampler_chain_add(s, llama_sampler_init_dist(1));
    llama_token t = llama_sampler_sample(s, ctx, -1);
    char piece[64];
    llama_token_to_piece(vocab, t, piece, 64, 0, true);
    if (argc > 2) {
        mtmd_context * m = mtmd_init_from_file(argv[2], model, mtmd_context_params_default());
        mtmd_input_chunks * chunks = mtmd_input_chunks_init();
        mtmd_input_text text = {"<__media__>", true, true};
        mtmd_bitmap * bmp = mtmd_bitmap_init(1, 1, (const unsigned char *) "\0\0\0");
        const mtmd_bitmap * bmps[] = {bmp};
        mtmd_tokenize(m, chunks, &text, bmps, 1);
        for (size_t i = 0; i < mtmd_input_chunks_size(chunks); i++) {
            mtmd_encode_chunk(m, mtmd_input_chunks_get(chunks, i));
        }
        printf("%p\n", (void *) mtmd_get_output_embd(m));
        mtmd_bitmap_free(bmp);
        mtmd_input_chunks_free(chunks);
        mtmd_free(m);
    }
    printf("%p %d\n", (const void *) e, t);
    llama_sampler_free(s);
    llama_free(ctx);
    llama_model_free(model);
    return 0;
}
