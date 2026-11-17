// Blocks mode: transformer layers [layer_start, layer_end) of a LLaMA-family
// model as a ggml graph, with a per-session f16 KV cache.
#pragma once

#include <cstdint>
#include <functional>
#include <map>
#include <memory>
#include <string>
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
    // Most sessions in one batched graph. FORWARD_BATCH entries beyond it
    // (or beyond kUbatch rows) go into further graphs.
    static constexpr uint32_t kMaxGraphEntries = 16;

    BlocksModel(const GgufFile& f, const HParams& hp, uint32_t layer_start, uint32_t layer_end,
                const BlocksLimits& limits, Compute& compute);
    ~BlocksModel();
    BlocksModel(const BlocksModel&) = delete;
    BlocksModel& operator=(const BlocksModel&) = delete;

    uint64_t weights_bytes() const { return weights_.bytes(); }
    // KV bytes of a session of `n_layers` layers (default: every loaded one).
    uint64_t kv_bytes_for(uint32_t n_ctx) const;
    uint64_t kv_bytes_for(uint32_t n_ctx, uint32_t n_layers) const;
    uint64_t kv_bytes_used() const { return kv_used_; }
    uint32_t n_sessions() const { return static_cast<uint32_t>(sessions_.size()); }
    const BlocksLimits& limits() const { return limits_; }

    void open_session(const proto::SessionId& id, uint32_t n_ctx);
    // A session over model layers [layer_start, layer_end) only, which must
    // lie inside the loaded range. Its FORWARDs run just those layers and
    // its KV cache holds just those layers, so one loaded slice can serve
    // routes that hand over at different layers.
    void open_session(const proto::SessionId& id, uint32_t n_ctx, uint32_t layer_start,
                      uint32_t layer_end);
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

    // One FORWARD_BATCH entry. `in`/`out` as for forward(). On return
    // `code` is 0 (success) or the proto::ErrorCode of this entry's failure,
    // with `message`.
    struct BatchItem {
        proto::SessionId id{};
        uint32_t pos = 0;
        const float* in = nullptr;
        uint32_t n_tokens = 0;
        float* out = nullptr;
        std::function<void()> validate;
        uint32_t code = 0;
        std::string message;
    };

    // Runs every item whose `code` is 0, rows of different sessions in one
    // graph (each with its own KV view and causal mask) where they fit.
    // Every item succeeds or fails on its own with forward()'s semantics,
    // including the rollback: a failed item leaves its session exactly as
    // before. Session ids must be distinct.
    void forward_batch(std::vector<BatchItem>& items);

    static size_t graph_nodes_for(uint32_t n_layers) {
        return (64u + 24u * kMaxGraphEntries) * n_layers + 256u;
    }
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
        // Local layers [first, first + k.size()) of layers_.
        uint32_t first = 0;
        ggml_context* ctx = nullptr;
        ggml_backend_buffer_t buf = nullptr;
        std::vector<ggml_tensor*> k, v;  // per layer of the session
        ~Session();
    };

    Session& get(const proto::SessionId& id);
    // KV cells [lo, hi) of every local layer, as raw bytes (K rows, then the
    // matching slice of each transposed V row).
    std::vector<uint8_t> save_cells(const Session& s, uint32_t lo, uint32_t hi) const;
    void load_cells(Session& s, uint32_t lo, uint32_t hi, const std::vector<uint8_t>& b) const;
    void zero_cells(Session& s, uint32_t lo, uint32_t hi) const;
    void run_ubatch(Session& s, uint32_t pos, const float* in, uint32_t n, float* out);
    // FORWARD's argument checks (BAD_ARG / BUDGET).
    void check_step(const Session& s, uint32_t pos, uint32_t n_tokens) const;
    struct Pending {
        BatchItem* item = nullptr;
        Session* s = nullptr;
        uint32_t old_len = 0, end = 0, keep_hi = 0;
        std::vector<uint8_t> saved;
    };
    void run_group(std::vector<Pending>& group);
    void rollback(Pending& p) const;
    // One graph over several sessions' rows (sum of rows <= kUbatch).
    void run_graph(std::vector<Pending>& group);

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
