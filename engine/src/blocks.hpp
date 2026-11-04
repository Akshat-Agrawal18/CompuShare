// Blocks mode: transformer layers [layer_start, layer_end) of a LLaMA-family
// model as a ggml graph, with a per-session f16 KV cache.
#pragma once

#include <cstdint>
#include <functional>
#include <map>
#include <memory>
#include <vector>

#include "compute.hpp"
#include "model.hpp"
#include "protocol.hpp"

namespace cs {

struct BlocksLimits {
    uint32_t n_ctx_max = 0;
    uint32_t max_sessions = 0;
    uint64_t kv_budget_bytes = 0;
};

class BlocksModel {
public:
    // Max tokens per internal graph evaluation; longer FORWARDs are split.
    static constexpr uint32_t kUbatch = 512;
    // Attention runs over the first max(kKvPad, pos + n rounded up to
    // kKvPad) cache cells (at most n_ctx), with the unused ones masked,
    // exactly as llama.cpp pads its KV view. The length matters for results:
    // ggml's F16 kernels on ARM accumulate in F16 in 32-wide steps and
    // finish the remainder in F32, so the same attention computed over a
    // different view length rounds differently (~1e-3 relative). Matching
    // llama.cpp keeps engine output identical to llama.cpp's on every CPU.
    // The cells beyond the session length are zeroed or stale but finite,
    // and get exactly zero weight after the softmax.
    static constexpr uint32_t kKvPad = 256;

    BlocksModel(const GgufFile& f, const HParams& hp, uint32_t layer_start, uint32_t layer_end,
                const BlocksLimits& limits, Compute& compute);
    ~BlocksModel();
    BlocksModel(const BlocksModel&) = delete;
    BlocksModel& operator=(const BlocksModel&) = delete;

    uint64_t weights_bytes() const { return weights_.bytes(); }
    uint64_t kv_bytes_for(uint32_t n_ctx) const;
    uint64_t kv_bytes_used() const { return kv_used_; }
    uint32_t n_sessions() const { return static_cast<uint32_t>(sessions_.size()); }
    const BlocksLimits& limits() const { return limits_; }

    void open_session(const proto::SessionId& id, uint32_t n_ctx);
    void close_session(const proto::SessionId& id);
    uint32_t session_length(const proto::SessionId& id) const;

    // Runs the loaded layers on n_tokens rows starting at position pos.
    // `in` and `out` hold n_tokens * n_embd floats (may not alias).
    // `validate` (if set) checks `out` after the compute and throws to reject
    // it. The step is all-or-nothing: if anything throws, the session's
    // length and every KV cell the step wrote are restored, so the session
    // is exactly as before the call.
    void forward(const proto::SessionId& id, uint32_t pos, const float* in, uint32_t n_tokens,
                 float* out, const std::function<void()>& validate = {});

    static size_t graph_nodes_for(uint32_t n_layers) { return 64u * n_layers + 256u; }
    static size_t tensors_for(uint32_t n_layers) { return 24u * n_layers + 4u; }

private:
    struct Layer {
        ggml_tensor *attn_norm = nullptr, *wq = nullptr, *wk = nullptr, *wv = nullptr,
                    *wqkv = nullptr, *bq = nullptr, *bk = nullptr, *bv = nullptr,
                    *bqkv = nullptr, *wo = nullptr, *bo = nullptr, *ffn_norm = nullptr,
                    *gate = nullptr, *up = nullptr, *down = nullptr, *gate_b = nullptr,
                    *up_b = nullptr, *down_b = nullptr;
    };
    struct Session {
        uint32_t n_ctx = 0;
        uint32_t len = 0;
        uint64_t bytes = 0;
        ggml_context* ctx = nullptr;
        ggml_backend_buffer_t buf = nullptr;
        std::vector<ggml_tensor*> k, v;  // per local layer
        ~Session();
    };

    Session& get(const proto::SessionId& id);
    // KV cells [lo, hi) of every local layer, as raw bytes (K rows, then the
    // matching slice of each transposed V row).
    std::vector<uint8_t> save_cells(const Session& s, uint32_t lo, uint32_t hi) const;
    void load_cells(Session& s, uint32_t lo, uint32_t hi, const std::vector<uint8_t>& b) const;
    void zero_cells(Session& s, uint32_t lo, uint32_t hi) const;
    void run_ubatch(Session& s, uint32_t pos, const float* in, uint32_t n, float* out);

    HParams hp_;
    uint32_t layer_start_, layer_end_;
    BlocksLimits limits_;
    Compute& compute_;
    WeightStore weights_;
    std::vector<Layer> layers_;
    ggml_tensor* rope_freqs_ = nullptr;
    std::map<proto::SessionId, std::unique_ptr<Session>> sessions_;
    uint64_t kv_used_ = 0;
    std::vector<float> mask_;
    std::vector<int32_t> pos_;
};

}  // namespace cs
