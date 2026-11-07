// Strongest oracle: head + blocks (split across two stages, via slices where
// available) must reproduce llama.cpp's own llama_decode logits on the same
// GGUF, for a whole prompt and for token-by-token decoding.
//
// Both sides run the same ggml CPU kernels on the same shapes:
//   - the engine is created CPU-only (cstest::Client);
//   - llama.cpp gets no GPU devices, no operator offload and no repacked
//     weight layouts; each test prints the buffers its graph ran on;
//   - sessions have 256 cells, llama.cpp's KV size for n_ctx 128 (it pads
//     n_ctx to 256), so both attend over the same 256-cell KV view (see
//     BlocksModel::kKvPad). With different view lengths ARM CPUs differ by
//     ~1e-3 relative, because ggml's F16 kernels there accumulate in F16;
//   - prompts stay below 32 tokens, from which llama.cpp would hand matrix
//     products to an ACCEL (BLAS / Accelerate) backend.
// Measured on x86-64 and on aarch64 (armv8.2-a+fp16+dotprod+i8mm under
// qemu): every case is bit-identical. The tolerances below are therefore
// margins, per weight type, relative to max|logit|:
//
//   kTolFloat  F32 weights.
//   kTolQuant  F16 / Q8_0 / Q4_0 / K-quants: ggml rounds the activations to
//              F16 / Q8_0 / Q8_K for these dot products, so any one-ulp
//              difference upstream can move an input by a whole rounding
//              step.
//
// The GPU test at the end compares a GPU backend (e.g. Metal) against the CPU
// reference; GPU kernels dequantize weights instead of quantizing
// activations and accumulate in a different order, hence its looser bounds.
#include <cstdio>
#include <set>
#include <string>

#include "llama.h"
#include "test_util.hpp"

using namespace cstest;

namespace {

// Names of the backend buffers that llama.cpp's graph nodes live in ("CPU",
// "MTL0", ...), collected through the scheduler's eval callback.
bool record_buffer(ggml_tensor* t, bool ask, void* user) {
    if (ask && t->buffer != nullptr) {
        static_cast<std::set<std::string>*>(user)->insert(ggml_backend_buffer_name(t->buffer));
    }
    return false;  // never observe values; just record placement
}

struct LlamaRef {
    llama_model* model = nullptr;
    llama_context* ctx = nullptr;
    int n_vocab = 0;
    std::set<std::string> buffers;

    // extra_bufts=false keeps llama.cpp on the same plain ggml CPU kernels the
    // engine uses (no AMX / repacked weight layouts), so results are
    // bit-comparable.
    explicit LlamaRef(const std::string& path, bool extra_bufts = false) {
        llama_model_params mp = llama_model_default_params();
        mp.n_gpu_layers = 0;
        mp.use_extra_bufts = extra_bufts;
        // No GPU devices at all (an empty, null-terminated list), so llama.cpp
        // cannot place weights, KV cache or offloaded ops on Metal/CUDA/...
        static ggml_backend_dev_t no_devices[] = {nullptr};
        mp.devices = no_devices;
        model = llama_model_load_from_file(path.c_str(), mp);
        CHECK_MSG(model != nullptr, path);
        llama_context_params cp = llama_context_default_params();
        cp.n_ctx = 128;
        cp.n_batch = 128;
        cp.n_ubatch = 128;
        cp.n_seq_max = 1;
        cp.n_threads = 2;
        cp.n_threads_batch = 2;
        cp.flash_attn_type = LLAMA_FLASH_ATTN_TYPE_DISABLED;
        cp.op_offload = false;
        cp.cb_eval = record_buffer;
        cp.cb_eval_user_data = &buffers;
        ctx = llama_init_from_model(model, cp);
        CHECK(ctx != nullptr);
        n_vocab = llama_vocab_n_tokens(llama_model_get_vocab(model));
    }
    ~LlamaRef() {
        if (ctx) llama_free(ctx);
        if (model) llama_model_free(model);
    }

    // Decodes `ids` at positions [pos, pos+n); returns logits of every row.
    std::vector<float> decode(const std::vector<int32_t>& ids, int pos) {
        llama_batch b = llama_batch_init(static_cast<int32_t>(ids.size()), 0, 1);
        b.n_tokens = static_cast<int32_t>(ids.size());
        for (size_t i = 0; i < ids.size(); ++i) {
            b.token[i] = ids[i];
            b.pos[i] = pos + static_cast<int>(i);
            b.n_seq_id[i] = 1;
            b.seq_id[i][0] = 0;
            b.logits[i] = 1;
        }
        CHECK(llama_decode(ctx, b) == 0);
        std::vector<float> out;
        for (size_t i = 0; i < ids.size(); ++i) {
            const float* l = llama_get_logits_ith(ctx, static_cast<int32_t>(i));
            out.insert(out.end(), l, l + n_vocab);
        }
        llama_batch_free(b);
        return out;
    }
};

// head + two blocks stages, as three engines would run in a pipeline.
struct Pipeline {
    Client head, s1, s2;
    uint32_t E = 0;
    // llama.cpp pads n_ctx 128 to 256 cells; same here (see header comment).
    static constexpr uint32_t kCells = 256;
    Pipeline(const std::string& base, uint32_t n_layer, bool use_slices, bool cpu_only = true)
        : head(cs::proto::kDefaultMaxFrame, cpu_only),
          s1(cs::proto::kDefaultMaxFrame, cpu_only),
          s2(cs::proto::kDefaultMaxFrame, cpu_only) {
        const uint32_t half = n_layer / 2;
        const std::string full = base + ".gguf";
        head.hello();
        E = head.load(use_slices ? base + ".head.gguf" : full, 0);
        s1.hello();
        s1.load(use_slices ? base + ".blk0-" + std::to_string(half) + ".gguf" : full, 1, 0, half);
        s2.hello();
        s2.load(use_slices ? base + ".blk" + std::to_string(half) + "-" + std::to_string(n_layer) + ".gguf"
                           : full,
                1, half, n_layer);
        s1.open(sid(1), kCells);
        s2.open(sid(1), kCells);
    }
    std::string devices() {
        return std::string(head.engine().uses_gpu() || s1.engine().uses_gpu() ||
                                   s2.engine().uses_gpu()
                               ? "GPU"
                               : "CPU");
    }
    std::vector<float> run(const std::vector<int32_t>& ids, uint32_t pos) {
        auto x = head.embed(ids);
        x = s1.forward(sid(1), pos, x);
        x = s2.forward(sid(1), pos, x);
        return head.logits(x);
    }
};

std::vector<int32_t> prompt(size_t n, uint32_t n_vocab, uint32_t seed) {
    std::vector<int32_t> ids = {1};
    uint32_t s = seed;
    while (ids.size() < n) {
        s = s * 1103515245u + 12345u;
        ids.push_back(static_cast<int32_t>(3 + (s >> 8) % (n_vocab - 3)));
    }
    return ids;
}

void compare(const char* what, const std::vector<float>& ours, const std::vector<float>& ref,
             float tol) {
    const float d = max_abs_diff(ours, ref);
    const float scale = max_abs(ref);
    std::printf("    %-34s max|diff| = %.3g (max|logit| = %.3g)\n", what, static_cast<double>(d),
                static_cast<double>(scale));
    CHECK_MSG(d <= tol * scale, what);
}

// Relative tolerances (|diff| <= tol * max|logit|); see the header comment.
constexpr float kTolFloat = 1e-4f;
constexpr float kTolQuant = 1e-3f;
// GPU backend vs CPU reference. Observed on the macOS-14 CI runner's
// paravirtual Metal device (prompt, prefill and decode, before the KV views
// were aligned): up to 1e-3 relative for F32 weights, 2.3e-3 for F16, and
// 1.7e-2 to 2.5e-2 for quantized weights, where only the CPU side quantizes
// activations. Bounds are about 2x the worst value.
constexpr float kTolGpuFloat = 5e-3f;
constexpr float kTolGpuQuant = 5e-2f;

void check_model(const std::string& name, uint32_t n_layer, bool slices, float tol,
                 bool cpu_only = true) {
    const std::string base = model(name);
    // Whole prompt.
    {
        LlamaRef ref(base + ".gguf");
        Pipeline p(base, n_layer, slices, cpu_only);
        const auto ids = prompt(24, static_cast<uint32_t>(ref.n_vocab), 3);
        const auto ours = p.run(ids, 0);
        const auto theirs = ref.decode(ids, 0);
        std::string bufs;
        for (const auto& b : ref.buffers) bufs += (bufs.empty() ? "" : ",") + b;
        std::printf("    %-34s engine on %s, llama.cpp buffers {%s}\n", name.c_str(),
                    p.devices().c_str(), bufs.c_str());
        compare((name + " prompt").c_str(), ours, theirs, tol);
    }
    // Prefill then token-by-token decode.
    {
        LlamaRef ref(base + ".gguf");
        Pipeline p(base, n_layer, slices, cpu_only);
        const auto ids = prompt(20, static_cast<uint32_t>(ref.n_vocab), 4);
        const std::vector<int32_t> pre(ids.begin(), ids.begin() + 8);
        compare((name + " prefill").c_str(), p.run(pre, 0), ref.decode(pre, 0), tol);
        float worst = 0, scale = 0;
        for (size_t i = 8; i < ids.size(); ++i) {
            const auto a = p.run({ids[i]}, static_cast<uint32_t>(i));
            const auto b = ref.decode({ids[i]}, static_cast<int>(i));
            worst = std::max(worst, max_abs_diff(a, b));
            scale = std::max(scale, max_abs(b));
        }
        std::printf("    %-34s max|diff| = %.3g (max|logit| = %.3g)\n", (name + " decode").c_str(),
                    static_cast<double>(worst), static_cast<double>(scale));
        CHECK_MSG(worst <= tol * scale, name + " decode");
    }
}

}  // namespace

TEST(oracle_tiny_f32) { check_model("tiny-f32", 4, true, kTolFloat); }
TEST(oracle_tiny_f32_full_file) { check_model("tiny-f32", 4, false, kTolFloat); }
TEST(oracle_tiny_q8_0) { check_model("tiny-q8_0", 4, true, kTolQuant); }
TEST(oracle_tiny_f16) { check_model("tiny-f16", 4, false, kTolQuant); }
TEST(oracle_tiny_q4_0) { check_model("tiny-q4_0", 4, false, kTolQuant); }
TEST(oracle_mha_linear_rope) { check_model("tiny-mha-f32", 4, false, kTolFloat); }
TEST(oracle_llama3_rope_freqs_tied) { check_model("tiny-llama3-f32", 4, true, kTolFloat); }
TEST(oracle_yarn) { check_model("tiny-yarn-f32", 4, false, kTolFloat); }
TEST(oracle_qwen2) { check_model("tiny-qwen2-f32", 4, true, kTolFloat); }
TEST(oracle_wide_q4_k) { check_model("wide-q4_k", 2, true, kTolQuant); }
TEST(oracle_wide_q6_k) { check_model("wide-q6_k", 2, false, kTolQuant); }

// The engine on its default device. Where a GPU backend is built in and a
// device is present (Metal on macOS CI) this checks the GPU path against the
// CPU reference; elsewhere it repeats the CPU comparison with the GPU bounds.
TEST(oracle_default_device) {
    const bool gpu = ggml_backend_dev_by_type(GGML_BACKEND_DEVICE_TYPE_GPU) != nullptr;
    std::printf("    default device: %s\n", gpu ? "GPU" : "CPU");
    check_model("tiny-f32", 4, true, kTolGpuFloat, false);
    check_model("tiny-llama3-f32", 4, true, kTolGpuFloat, false);
    check_model("tiny-f16", 4, false, kTolGpuFloat, false);
    check_model("tiny-q8_0", 4, true, kTolGpuQuant, false);
    check_model("wide-q4_k", 2, true, kTolGpuQuant, false);
    check_model("wide-q6_k", 2, false, kTolGpuQuant, false);
}

// llama.cpp with its default CPU weight layouts (repacked / AMX kernels where
// the CPU has them): different kernels, so only approximately equal.
TEST(oracle_default_llama_kernels) {
    for (const char* name : {"tiny-q8_0", "tiny-q4_0", "wide-q4_k"}) {
        const std::string base = model(name);
        LlamaRef ref(base + ".gguf", true);
        Pipeline p(base, name[0] == 'w' ? 2 : 4, false);
        const auto ids = prompt(24, static_cast<uint32_t>(ref.n_vocab), 5);
        compare((std::string(name) + " vs default kernels").c_str(), p.run(ids, 0),
                ref.decode(ids, 0), 5e-2f);
    }
}

int main(int argc, char** argv) {
    llama_backend_init();
    const int rc = cstest::run_all(argc, argv);
    llama_backend_free();
    return rc;
}
