// cs-test-quantize IN.gguf OUT.gguf TYPE
// Copies a GGUF, quantizing every 2-D F32 weight whose rows fit TYPE's block
// size (e.g. q4_k, q6_k, q4_0). Test helper: gguf-py cannot write K-quants.
#include <cctype>
#include <cstdio>
#include <cstring>
#include <string>
#include <vector>

#include "ggml.h"
#include "gguf.h"

namespace {

// ASCII case-insensitive equality (strcasecmp is POSIX-only; MSVC lacks it).
bool iequals(const char* a, const char* b) {
    for (; *a != '\0' && *b != '\0'; ++a, ++b) {
        if (std::tolower(static_cast<unsigned char>(*a)) !=
            std::tolower(static_cast<unsigned char>(*b))) {
            return false;
        }
    }
    return *a == *b;
}

}  // namespace

int main(int argc, char** argv) {
    if (argc != 4) {
        std::fprintf(stderr, "usage: %s IN.gguf OUT.gguf TYPE\n", argv[0]);
        return 2;
    }
    ggml_type qtype = GGML_TYPE_COUNT;
    for (int t = 0; t < GGML_TYPE_COUNT; ++t) {
        const char* n = ggml_type_name(static_cast<ggml_type>(t));
        if (n != nullptr && iequals(n, argv[3])) qtype = static_cast<ggml_type>(t);
    }
    if (qtype == GGML_TYPE_COUNT) {
        std::fprintf(stderr, "unknown type %s\n", argv[3]);
        return 2;
    }
    ggml_context* data_ctx = nullptr;
    gguf_init_params ip{};
    ip.no_alloc = false;
    ip.ctx = &data_ctx;
    gguf_context* in = gguf_init_from_file(argv[1], ip);
    if (in == nullptr) {
        std::fprintf(stderr, "cannot read %s\n", argv[1]);
        return 1;
    }
    const int64_t n = gguf_get_n_tensors(in);
    size_t total = 0;
    for (int64_t i = 0; i < n; ++i) total += gguf_get_tensor_size(in, i) + 1024;
    ggml_init_params cp{};
    cp.mem_size = total + size_t(n + 1) * ggml_tensor_overhead();
    ggml_context* out_ctx = ggml_init(cp);

    gguf_context* out = gguf_init_empty();
    gguf_set_kv(out, in);
    const int64_t bs = ggml_blck_size(qtype);
    for (int64_t i = 0; i < n; ++i) {
        const char* name = gguf_get_tensor_name(in, i);
        ggml_tensor* src = ggml_get_tensor(data_ctx, name);
        const bool quant = src->type == GGML_TYPE_F32 && ggml_n_dims(src) == 2 && src->ne[0] % bs == 0;
        ggml_tensor* dst = ggml_new_tensor(out_ctx, quant ? qtype : src->type, GGML_MAX_DIMS, src->ne);
        ggml_set_name(dst, name);
        if (quant) {
            ggml_quantize_chunk(qtype, static_cast<const float*>(src->data), dst->data, 0, src->ne[1],
                                src->ne[0], nullptr);
        } else {
            std::memcpy(dst->data, src->data, ggml_nbytes(src));
        }
        gguf_add_tensor(out, dst);
    }
    if (!gguf_write_to_file(out, argv[2], false)) {
        std::fprintf(stderr, "cannot write %s\n", argv[2]);
        return 1;
    }
    gguf_free(out);
    gguf_free(in);
    ggml_free(out_ctx);
    ggml_free(data_ctx);
    return 0;
}
