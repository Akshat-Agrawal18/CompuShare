#include "blocks.hpp"

#include <algorithm>
#include <cmath>
#include <cstring>
#include <limits>
#include <new>

#include "log.hpp"

namespace cs {

using proto::ErrorCode;

namespace {
std::string blk(uint32_t il, const char* name) {
    return "blk." + std::to_string(il) + "." + name;
}

ggml_tensor* add_bias(ggml_context* ctx, ggml_tensor* x, ggml_tensor* b) {
    return b == nullptr ? x : ggml_add(ctx, x, b);
}
}  // namespace

BlocksModel::Session::~Session() {
    if (buf != nullptr) ggml_backend_buffer_free(buf);
    if (ctx != nullptr) ggml_free(ctx);
}

BlocksModel::BlocksModel(const GgufFile& f, const HParams& hp, uint32_t layer_start,
                         uint32_t layer_end, const BlocksLimits& limits, Compute& compute)
    : hp_(hp),
      layer_start_(layer_start),
      layer_end_(layer_end),
      limits_(limits),
      compute_(compute),
      weights_(compute.weight_buffer_type(), tensors_for(layer_end - layer_start)) {
    const int64_t E = hp_.n_embd;
    const int64_t Q = hp_.n_embd_q();
    const int64_t KV = hp_.n_embd_kv();
    const int64_t F = hp_.n_ff;
    using K = TensorKind;

    rope_freqs_ = weights_.add(f, "rope_freqs.weight", {hp_.head_dim / 2}, K::Vector, false);

    layers_.resize(layer_end_ - layer_start_);
    for (uint32_t il = layer_start_; il < layer_end_; ++il) {
        Layer& L = layers_[il - layer_start_];
        L.attn_norm = weights_.add(f, blk(il, "attn_norm.weight"), {E}, K::Vector, true);
        L.wqkv = weights_.add(f, blk(il, "attn_qkv.weight"), {E, Q + 2 * KV}, K::Matrix, false);
        if (L.wqkv != nullptr) {
            L.bqkv = weights_.add(f, blk(il, "attn_qkv.bias"), {Q + 2 * KV}, K::Vector, false);
        } else {
            L.wq = weights_.add(f, blk(il, "attn_q.weight"), {E, Q}, K::Matrix, true);
            L.wk = weights_.add(f, blk(il, "attn_k.weight"), {E, KV}, K::Matrix, true);
            L.wv = weights_.add(f, blk(il, "attn_v.weight"), {E, KV}, K::Matrix, true);
        }
        if (L.bqkv == nullptr) {
            L.bq = weights_.add(f, blk(il, "attn_q.bias"), {Q}, K::Vector, false);
            L.bk = weights_.add(f, blk(il, "attn_k.bias"), {KV}, K::Vector, false);
            L.bv = weights_.add(f, blk(il, "attn_v.bias"), {KV}, K::Vector, false);
        }
        L.wo = weights_.add(f, blk(il, "attn_output.weight"), {Q, E}, K::Matrix, true);
        L.bo = weights_.add(f, blk(il, "attn_output.bias"), {E}, K::Vector, false);
        L.ffn_norm = weights_.add(f, blk(il, "ffn_norm.weight"), {E}, K::Vector, true);
        L.gate = weights_.add(f, blk(il, "ffn_gate.weight"), {E, F}, K::Matrix, true);
        L.up = weights_.add(f, blk(il, "ffn_up.weight"), {E, F}, K::Matrix, true);
        L.down = weights_.add(f, blk(il, "ffn_down.weight"), {F, E}, K::Matrix, true);
        L.gate_b = weights_.add(f, blk(il, "ffn_gate.bias"), {F}, K::Vector, false);
        L.up_b = weights_.add(f, blk(il, "ffn_up.bias"), {F}, K::Vector, false);
        L.down_b = weights_.add(f, blk(il, "ffn_down.bias"), {E}, K::Vector, false);
    }
    weights_.load(f);
}

BlocksModel::~BlocksModel() = default;

uint64_t BlocksModel::kv_bytes_for(uint32_t n_ctx) const {
    return kv_bytes_for(n_ctx, static_cast<uint32_t>(layers_.size()));
}

uint64_t BlocksModel::kv_bytes_for(uint32_t n_ctx, uint32_t n_layers) const {
    const uint64_t row = ggml_row_size(GGML_TYPE_F16, hp_.n_embd_kv());
    return uint64_t(n_layers) * 2u * row * n_ctx;
}

void BlocksModel::open_session(const proto::SessionId& id, uint32_t n_ctx) {
    open_session(id, n_ctx, layer_start_, layer_end_);
}

void BlocksModel::open_session(const proto::SessionId& id, uint32_t n_ctx, uint32_t layer_start,
                               uint32_t layer_end) {
    if (layer_start >= layer_end || layer_start < layer_start_ || layer_end > layer_end_) {
        fail(ErrorCode::BadArg, "session layers [" + std::to_string(layer_start) + ", " +
                                    std::to_string(layer_end) + ") outside the loaded [" +
                                    std::to_string(layer_start_) + ", " +
                                    std::to_string(layer_end_) + ")");
    }
    const uint32_t n_layers = layer_end - layer_start;
    if (sessions_.count(id) != 0) fail(ErrorCode::BadState, "session already exists");
    if (n_ctx == 0 || n_ctx > limits_.n_ctx_max) {
        fail(ErrorCode::BadArg, "n_ctx " + std::to_string(n_ctx) + " outside [1, " +
                                    std::to_string(limits_.n_ctx_max) + "]");
    }
    if (sessions_.size() >= limits_.max_sessions) {
        fail(ErrorCode::Budget, "max_sessions (" + std::to_string(limits_.max_sessions) +
                                    ") reached");
    }
    const uint64_t need = kv_bytes_for(n_ctx, n_layers);
    if (need > limits_.kv_budget_bytes || kv_used_ > limits_.kv_budget_bytes - need) {
        fail(ErrorCode::Budget, "KV budget exceeded: need " + std::to_string(need) +
                                    " bytes, " +
                                    std::to_string(limits_.kv_budget_bytes - kv_used_) +
                                    " available");
    }

    auto s = std::make_unique<Session>();
    s->n_ctx = n_ctx;
    s->bytes = need;
    s->first = layer_start - layer_start_;
    ggml_init_params p{};
    p.mem_size = ggml_tensor_overhead() * (2 * size_t(n_layers) + 1);
    p.no_alloc = true;
    s->ctx = ggml_init(p);
    if (s->ctx == nullptr) fail(ErrorCode::Internal, "ggml_init failed");
    for (uint32_t i = 0; i < n_layers; ++i) {
        s->k.push_back(ggml_new_tensor_2d(s->ctx, GGML_TYPE_F16, hp_.n_embd_kv(), n_ctx));
        // V is stored transposed: one row of n_ctx positions per channel.
        s->v.push_back(ggml_new_tensor_2d(s->ctx, GGML_TYPE_F16, n_ctx, hp_.n_embd_kv()));
    }
    s->buf = ggml_backend_alloc_ctx_tensors_from_buft(s->ctx, compute_.kv_buffer_type());
    if (s->buf == nullptr) fail(ErrorCode::Budget, "cannot allocate KV cache memory");
    ggml_backend_buffer_set_usage(s->buf, GGML_BACKEND_BUFFER_USAGE_COMPUTE);
    ggml_backend_buffer_clear(s->buf, 0);
    kv_used_ += need;
    sessions_.emplace(id, std::move(s));
}

void BlocksModel::close_session(const proto::SessionId& id) {
    auto it = sessions_.find(id);
    if (it == sessions_.end()) fail(ErrorCode::BadState, "unknown session");
    kv_used_ -= it->second->bytes;
    sessions_.erase(it);
}

BlocksModel::Session& BlocksModel::get(const proto::SessionId& id) {
    auto it = sessions_.find(id);
    if (it == sessions_.end()) fail(ErrorCode::BadState, "unknown session");
    return *it->second;
}

uint32_t BlocksModel::session_length(const proto::SessionId& id) const {
    auto it = sessions_.find(id);
    if (it == sessions_.end()) fail(ErrorCode::BadState, "unknown session");
    return it->second->len;
}

void BlocksModel::forward(const proto::SessionId& id, uint32_t pos, const float* in,
                          uint32_t n_tokens, float* out, const std::function<void()>& validate) {
    Session& s = get(id);
    check_step(s, pos, n_tokens);
    const uint32_t old_len = s.len;
    const uint32_t end = pos + n_tokens;
    // Cells this step overwrites that hold accepted data (pos < len means
    // the caller is regenerating from pos).
    const uint32_t keep_hi = std::min(old_len, end);
    std::vector<uint8_t> saved;
    if (pos < keep_hi) saved = save_cells(s, pos, keep_hi);
    try {
        s.len = pos;  // truncate (no-op when pos == len)
        const size_t E = hp_.n_embd;
        for (uint32_t off = 0; off < n_tokens; off += kUbatch) {
            const uint32_t n = std::min(kUbatch, n_tokens - off);
            run_ubatch(s, pos + off, in + size_t(off) * E, n, out + size_t(off) * E);
            s.len = pos + off + n;
        }
        if (validate) validate();
    } catch (...) {
        // Roll back. Cells past the old length are zeroed rather than left
        // with this step's values: attention reads padded KV views (kKvPad)
        // with those cells masked, and a rejected step may have left
        // non-finite values there, which would turn 0 * inf into NaN.
        if (pos < keep_hi) load_cells(s, pos, keep_hi, saved);
        if (std::max(pos, old_len) < end) zero_cells(s, std::max(pos, old_len), end);
        s.len = old_len;
        throw;
    }
}

void BlocksModel::check_step(const Session& s, uint32_t pos, uint32_t n_tokens) const {
    if (pos > s.len) {
        fail(ErrorCode::BadArg, "pos " + std::to_string(pos) + " > session length " +
                                    std::to_string(s.len));
    }
    if (n_tokens == 0 || uint64_t(pos) + n_tokens > s.n_ctx) {
        fail(ErrorCode::Budget, "pos + n_tokens = " + std::to_string(uint64_t(pos) + n_tokens) +
                                    " exceeds session n_ctx " + std::to_string(s.n_ctx));
    }
}

namespace {
// Records the exception being handled as a batch item's error.
void record_failure(BlocksModel::BatchItem& it) {
    try {
        throw;
    } catch (const Failure& f) {
        it.code = static_cast<uint32_t>(f.code);
        it.message = f.what();
    } catch (const std::bad_alloc&) {
        it.code = static_cast<uint32_t>(ErrorCode::Budget);
        it.message = "out of memory";
    } catch (const std::exception& e) {
        it.code = static_cast<uint32_t>(ErrorCode::Internal);
        it.message = e.what();
    } catch (...) {
        it.code = static_cast<uint32_t>(ErrorCode::Internal);
        it.message = "unknown failure";
    }
}
}  // namespace

void BlocksModel::forward_batch(std::vector<BatchItem>& items) {
    std::vector<Pending> group;
    uint32_t rows = 0;
    const auto flush = [&] {
        if (!group.empty()) run_group(group);
        group.clear();
        rows = 0;
    };
    for (BatchItem& it : items) {
        if (it.code != 0) continue;
        try {
            Session& s = get(it.id);
            check_step(s, it.pos, it.n_tokens);
            if (it.n_tokens > kUbatch) {
                // Longer than one graph: chunked like a FORWARD of its own.
                flush();
                forward(it.id, it.pos, it.in, it.n_tokens, it.out, it.validate);
                continue;
            }
            // One graph runs one set of layers for all its rows.
            const bool same_layers = group.empty() || (group[0].s->first == s.first &&
                                                       group[0].s->k.size() == s.k.size());
            if (rows + it.n_tokens > kUbatch || group.size() >= kMaxGraphEntries || !same_layers)
                flush();
            Pending p;
            p.item = &it;
            p.s = &s;
            group.push_back(std::move(p));
            rows += it.n_tokens;
        } catch (...) {
            record_failure(it);
        }
    }
    flush();
}

void BlocksModel::rollback(Pending& p) const {
    // As in forward(): restore overwritten cells, zero the new ones.
    const uint32_t pos = p.item->pos;
    if (pos < p.keep_hi) load_cells(*p.s, pos, p.keep_hi, p.saved);
    if (std::max(pos, p.old_len) < p.end) zero_cells(*p.s, std::max(pos, p.old_len), p.end);
    p.s->len = p.old_len;
}

void BlocksModel::run_group(std::vector<Pending>& group) {
    try {
        for (Pending& p : group) {
            p.old_len = p.s->len;
            p.end = p.item->pos + p.item->n_tokens;
            p.keep_hi = std::min(p.old_len, p.end);
            if (p.item->pos < p.keep_hi) p.saved = save_cells(*p.s, p.item->pos, p.keep_hi);
        }
    } catch (...) {
        // Nothing was written yet.
        for (Pending& p : group) record_failure(*p.item);
        return;
    }
    try {
        for (Pending& p : group) p.s->len = p.item->pos;  // truncate
        if (group.size() == 1) {
            // Exactly FORWARD's graph.
            Pending& p = group[0];
            run_ubatch(*p.s, p.item->pos, p.item->in, p.item->n_tokens, p.item->out);
        } else {
            run_graph(group);
        }
        for (Pending& p : group) p.s->len = p.end;
    } catch (...) {
        for (Pending& p : group) {
            rollback(p);
            record_failure(*p.item);
        }
        return;
    }
    for (Pending& p : group) {
        if (!p.item->validate) continue;
        try {
            p.item->validate();
        } catch (...) {
            rollback(p);
            record_failure(*p.item);
        }
    }
}

std::vector<uint8_t> BlocksModel::save_cells(const Session& s, uint32_t lo, uint32_t hi) const {
    const size_t k_row = ggml_row_size(GGML_TYPE_F16, hp_.n_embd_kv());
    const size_t f16 = ggml_type_size(GGML_TYPE_F16);
    const size_t n = hi - lo;
    const size_t channels = hp_.n_embd_kv();
    std::vector<uint8_t> b(s.k.size() * (k_row * n + channels * f16 * n));
    size_t at = 0;
    for (size_t li = 0; li < s.k.size(); ++li) {
        ggml_backend_tensor_get(s.k[li], b.data() + at, k_row * lo, k_row * n);
        at += k_row * n;
        for (size_t c = 0; c < channels; ++c) {
            ggml_backend_tensor_get(s.v[li], b.data() + at, s.v[li]->nb[1] * c + f16 * lo, f16 * n);
            at += f16 * n;
        }
    }
    return b;
}

void BlocksModel::load_cells(Session& s, uint32_t lo, uint32_t hi,
                             const std::vector<uint8_t>& b) const {
    const size_t k_row = ggml_row_size(GGML_TYPE_F16, hp_.n_embd_kv());
    const size_t f16 = ggml_type_size(GGML_TYPE_F16);
    const size_t n = hi - lo;
    const size_t channels = hp_.n_embd_kv();
    size_t at = 0;
    for (size_t li = 0; li < s.k.size(); ++li) {
        ggml_backend_tensor_set(s.k[li], b.data() + at, k_row * lo, k_row * n);
        at += k_row * n;
        for (size_t c = 0; c < channels; ++c) {
            ggml_backend_tensor_set(s.v[li], b.data() + at, s.v[li]->nb[1] * c + f16 * lo, f16 * n);
            at += f16 * n;
        }
    }
}

void BlocksModel::zero_cells(Session& s, uint32_t lo, uint32_t hi) const {
    const size_t k_row = ggml_row_size(GGML_TYPE_F16, hp_.n_embd_kv());
    const size_t f16 = ggml_type_size(GGML_TYPE_F16);
    const size_t n = hi - lo;
    const size_t channels = hp_.n_embd_kv();
    for (size_t li = 0; li < s.k.size(); ++li) {
        ggml_backend_tensor_memset(s.k[li], 0, k_row * lo, k_row * n);
        for (size_t c = 0; c < channels; ++c) {
            ggml_backend_tensor_memset(s.v[li], 0, s.v[li]->nb[1] * c + f16 * lo, f16 * n);
        }
    }
}

void BlocksModel::run_ubatch(Session& s, uint32_t pos, const float* in, uint32_t n, float* out) {
    const int64_t E = hp_.n_embd;
    const int64_t D = hp_.head_dim;
    const int64_t H = hp_.n_head;
    const int64_t HKV = hp_.n_head_kv;
    const int64_t Q = hp_.n_embd_q();
    const int64_t KV = hp_.n_embd_kv();
    const uint32_t used = pos + n;
    const int64_t n_kv =
        std::min<int64_t>(s.n_ctx, std::max<uint32_t>(kKvPad, (used + kKvPad - 1) / kKvPad * kKvPad));
    const size_t f16 = ggml_type_size(GGML_TYPE_F16);

    Compute::Graph g = compute_.begin_graph();
    struct GraphGuard {
        Compute& c;
        Compute::Graph& g;
        ~GraphGuard() { c.end_graph(g); }
    } guard{compute_, g};
    ggml_context* ctx = g.ctx;

    ggml_tensor* x_in = ggml_new_tensor_2d(ctx, GGML_TYPE_F32, E, n);
    ggml_set_name(x_in, "x_in");
    ggml_set_input(x_in);
    ggml_tensor* inp_pos = ggml_new_tensor_1d(ctx, GGML_TYPE_I32, n);
    ggml_set_name(inp_pos, "pos");
    ggml_set_input(inp_pos);
    ggml_tensor* mask = ggml_new_tensor_2d(ctx, GGML_TYPE_F32, n_kv, n);
    ggml_set_name(mask, "kq_mask");
    ggml_set_input(mask);

    ggml_tensor* x = x_in;
    for (size_t si = 0; si < s.k.size(); ++si) {
        const Layer& L = layers_[s.first + si];
        ggml_tensor* kc = s.k[si];
        ggml_tensor* vc = s.v[si];

        ggml_tensor* cur = ggml_mul(ctx, ggml_rms_norm(ctx, x, hp_.rms_eps), L.attn_norm);

        ggml_tensor *q = nullptr, *k = nullptr, *v = nullptr;
        if (L.wqkv != nullptr) {
            ggml_tensor* qkv = add_bias(ctx, ggml_mul_mat(ctx, L.wqkv, cur), L.bqkv);
            q = ggml_cont(ctx, ggml_view_2d(ctx, qkv, Q, n, qkv->nb[1], 0));
            k = ggml_cont(ctx, ggml_view_2d(ctx, qkv, KV, n, qkv->nb[1], ggml_row_size(qkv->type, Q)));
            v = ggml_cont(ctx, ggml_view_2d(ctx, qkv, KV, n, qkv->nb[1], ggml_row_size(qkv->type, Q + KV)));
            q = add_bias(ctx, q, L.bq);
            k = add_bias(ctx, k, L.bk);
            v = add_bias(ctx, v, L.bv);
        } else {
            q = add_bias(ctx, ggml_mul_mat(ctx, L.wq, cur), L.bq);
            k = add_bias(ctx, ggml_mul_mat(ctx, L.wk, cur), L.bk);
            v = add_bias(ctx, ggml_mul_mat(ctx, L.wv, cur), L.bv);
        }
        q = ggml_reshape_3d(ctx, q, D, H, n);
        k = ggml_reshape_3d(ctx, k, D, HKV, n);

        q = ggml_rope_ext(ctx, q, inp_pos, rope_freqs_, static_cast<int>(D), hp_.rope_type,
                          static_cast<int>(hp_.rope_n_ctx_orig), hp_.rope_freq_base,
                          hp_.rope_freq_scale, hp_.rope_ext_factor, hp_.rope_attn_factor,
                          hp_.rope_beta_fast, hp_.rope_beta_slow);
        k = ggml_rope_ext(ctx, k, inp_pos, rope_freqs_, static_cast<int>(D), hp_.rope_type,
                          static_cast<int>(hp_.rope_n_ctx_orig), hp_.rope_freq_base,
                          hp_.rope_freq_scale, hp_.rope_ext_factor, hp_.rope_attn_factor,
                          hp_.rope_beta_fast, hp_.rope_beta_slow);

        // Append this ubatch to the cache. The copies are expanded into the
        // graph before the attention reads, which fixes their order.
        ggml_tensor* k_dst = ggml_view_1d(ctx, kc, n * KV, ggml_row_size(kc->type, KV) * pos);
        ggml_build_forward_expand(g.gf, ggml_cpy(ctx, k, k_dst));
        ggml_tensor* v_dst = ggml_view_2d(ctx, vc, n, KV, vc->nb[1], f16 * pos);
        ggml_build_forward_expand(
            g.gf, ggml_cpy(ctx, ggml_transpose(ctx, ggml_reshape_2d(ctx, v, KV, n)), v_dst));

        // Attention over cache positions [0, n_kv).
        ggml_tensor* kview = ggml_view_3d(ctx, kc, D, HKV, n_kv, ggml_row_size(kc->type, D),
                                          kc->nb[1], 0);
        ggml_tensor* vview = ggml_view_3d(ctx, vc, n_kv, D, HKV, vc->nb[1], vc->nb[1] * D, 0);

        ggml_tensor* qp = ggml_permute(ctx, q, 0, 2, 1, 3);      // [D, n, H]
        ggml_tensor* kp = ggml_permute(ctx, kview, 0, 2, 1, 3);  // [D, n_kv, HKV]
        ggml_tensor* kq = ggml_mul_mat(ctx, kp, qp);             // [n_kv, n, H]
        ggml_prec_set_acc(kq, GGML_PREC_F32);
        kq = ggml_soft_max_ext(ctx, kq, mask, hp_.kq_scale, 0.0f);
        ggml_tensor* kqv = ggml_mul_mat(ctx, vview, kq);           // [D, n, H]
        ggml_tensor* o = ggml_permute(ctx, kqv, 0, 2, 1, 3);       // [D, H, n]
        o = ggml_cont_2d(ctx, o, Q, n);
        o = add_bias(ctx, ggml_mul_mat(ctx, L.wo, o), L.bo);
        ggml_tensor* x2 = ggml_add(ctx, o, x);

        cur = ggml_mul(ctx, ggml_rms_norm(ctx, x2, hp_.rms_eps), L.ffn_norm);
        ggml_tensor* gt = add_bias(ctx, ggml_mul_mat(ctx, L.gate, cur), L.gate_b);
        ggml_tensor* up = add_bias(ctx, ggml_mul_mat(ctx, L.up, cur), L.up_b);
        ggml_tensor* h = ggml_mul(ctx, ggml_silu(ctx, gt), up);
        ggml_tensor* d = add_bias(ctx, ggml_mul_mat(ctx, L.down, h), L.down_b);
        x = ggml_add(ctx, d, x2);
    }
    ggml_set_name(x, "x_out");
    ggml_set_output(x);
    ggml_build_forward_expand(g.gf, x);

    pos_.resize(n);
    for (uint32_t i = 0; i < n; ++i) pos_[i] = static_cast<int32_t>(pos + i);
    mask_.assign(size_t(n_kv) * n, 0.0f);
    const float ninf = -std::numeric_limits<float>::infinity();
    for (uint32_t i = 0; i < n; ++i) {
        float* row = mask_.data() + size_t(i) * n_kv;
        for (int64_t j = int64_t(pos) + i + 1; j < n_kv; ++j) row[j] = ninf;
    }

    compute_.run(g, [&] {
        ggml_backend_tensor_set(x_in, in, 0, size_t(E) * n * sizeof(float));
        ggml_backend_tensor_set(inp_pos, pos_.data(), 0, pos_.size() * sizeof(int32_t));
        ggml_backend_tensor_set(mask, mask_.data(), 0, mask_.size() * sizeof(float));
    });
    ggml_backend_tensor_get(x, out, 0, size_t(E) * n * sizeof(float));
}

void BlocksModel::run_graph(std::vector<Pending>& group) {
    const int64_t E = hp_.n_embd;
    const int64_t D = hp_.head_dim;
    const int64_t H = hp_.n_head;
    const int64_t HKV = hp_.n_head_kv;
    const int64_t Q = hp_.n_embd_q();
    const int64_t KV = hp_.n_embd_kv();
    const size_t f16 = ggml_type_size(GGML_TYPE_F16);

    struct Part {
        Session* s;
        uint32_t pos, n, off;
        int64_t n_kv;
        ggml_tensor* mask;
        Pending* p;
    };
    // Rows of multi-row entries first, then the single-row ones (see mm).
    std::vector<Part> parts;
    uint32_t total = 0, n_multi = 0;
    for (Pending& p : group) {
        if (p.item->n_tokens > 1) n_multi += p.item->n_tokens;
    }
    uint32_t off_multi = 0, off_single = n_multi;
    for (Pending& p : group) {
        const uint32_t pos = p.item->pos, n = p.item->n_tokens, used = pos + n;
        const int64_t n_kv = std::min<int64_t>(
            p.s->n_ctx, std::max<uint32_t>(kKvPad, (used + kKvPad - 1) / kKvPad * kKvPad));
        uint32_t& off = n > 1 ? off_multi : off_single;
        parts.push_back(Part{p.s, pos, n, off, n_kv, nullptr, &p});
        off += n;
        total += n;
    }
    // In row order: the attention outputs are concatenated in this order.
    std::stable_sort(parts.begin(), parts.end(),
                     [](const Part& a, const Part& b) { return a.off < b.off; });
    const uint32_t n_single = total - n_multi;

    Compute::Graph g = compute_.begin_graph();
    struct GraphGuard {
        Compute& c;
        Compute::Graph& g;
        ~GraphGuard() { c.end_graph(g); }
    } guard{compute_, g};
    ggml_context* ctx = g.ctx;

    ggml_tensor* x_in = ggml_new_tensor_2d(ctx, GGML_TYPE_F32, E, total);
    ggml_set_input(x_in);
    ggml_tensor* inp_pos = ggml_new_tensor_1d(ctx, GGML_TYPE_I32, total);
    ggml_set_input(inp_pos);
    for (Part& p : parts) {
        p.mask = ggml_new_tensor_2d(ctx, GGML_TYPE_F32, p.n_kv, p.n);
        ggml_set_input(p.mask);
    }

    // Weight matmul over all rows. ggml's CPU backend uses a different
    // kernel for a single row (the vec_dot path) than for several (tinyBLAS
    // when src1 is contiguous), and the two round differently. So that every
    // entry gets exactly the result its own FORWARD would, the single-row
    // entries' rows go through a strided (non-contiguous) copy, which takes
    // the vec_dot path, and the multi-row entries' rows stay contiguous.
    const auto mm = [&](ggml_tensor* w, ggml_tensor* in) -> ggml_tensor* {
        if (n_single == 0) return ggml_mul_mat(ctx, w, in);
        const int64_t K = in->ne[0];
        ggml_tensor* pad = ggml_new_tensor_2d(ctx, GGML_TYPE_F32, K + 16, n_single);
        ggml_set_input(pad);  // allocated by the graph; only the view is written and read
        ggml_tensor* dst = ggml_view_2d(ctx, pad, K, n_single, pad->nb[1], 0);
        ggml_tensor* src = ggml_view_2d(ctx, in, K, n_single, in->nb[1], in->nb[1] * n_multi);
        ggml_tensor* strided = ggml_cpy(ctx, src, dst);
        ggml_tensor* singles = ggml_mul_mat(ctx, w, strided);
        if (n_multi == 0) return singles;
        ggml_tensor* multi =
            ggml_mul_mat(ctx, w, ggml_view_2d(ctx, in, K, n_multi, in->nb[1], 0));
        return ggml_concat(ctx, multi, singles, 1);
    };

    // Row-wise work (norms, projections, RoPE, FFN) runs once over all
    // rows; attention runs per session over its own cache.
    // Every session in a group covers the same layers (see forward_batch).
    const uint32_t first = parts[0].s->first;
    const size_t n_sess_layers = parts[0].s->k.size();
    ggml_tensor* x = x_in;
    for (size_t li = 0; li < n_sess_layers; ++li) {
        const Layer& L = layers_[first + li];
        ggml_tensor* cur = ggml_mul(ctx, ggml_rms_norm(ctx, x, hp_.rms_eps), L.attn_norm);

        ggml_tensor *q = nullptr, *k = nullptr, *v = nullptr;
        if (L.wqkv != nullptr) {
            ggml_tensor* qkv = add_bias(ctx, mm(L.wqkv, cur), L.bqkv);
            q = ggml_cont(ctx, ggml_view_2d(ctx, qkv, Q, total, qkv->nb[1], 0));
            k = ggml_cont(ctx, ggml_view_2d(ctx, qkv, KV, total, qkv->nb[1], ggml_row_size(qkv->type, Q)));
            v = ggml_cont(ctx, ggml_view_2d(ctx, qkv, KV, total, qkv->nb[1], ggml_row_size(qkv->type, Q + KV)));
            q = add_bias(ctx, q, L.bq);
            k = add_bias(ctx, k, L.bk);
            v = add_bias(ctx, v, L.bv);
        } else {
            q = add_bias(ctx, mm(L.wq, cur), L.bq);
            k = add_bias(ctx, mm(L.wk, cur), L.bk);
            v = add_bias(ctx, mm(L.wv, cur), L.bv);
        }
        q = ggml_reshape_3d(ctx, q, D, H, total);
        k = ggml_reshape_3d(ctx, k, D, HKV, total);
        v = ggml_reshape_2d(ctx, v, KV, total);

        q = ggml_rope_ext(ctx, q, inp_pos, rope_freqs_, static_cast<int>(D), hp_.rope_type,
                          static_cast<int>(hp_.rope_n_ctx_orig), hp_.rope_freq_base,
                          hp_.rope_freq_scale, hp_.rope_ext_factor, hp_.rope_attn_factor,
                          hp_.rope_beta_fast, hp_.rope_beta_slow);
        k = ggml_rope_ext(ctx, k, inp_pos, rope_freqs_, static_cast<int>(D), hp_.rope_type,
                          static_cast<int>(hp_.rope_n_ctx_orig), hp_.rope_freq_base,
                          hp_.rope_freq_scale, hp_.rope_ext_factor, hp_.rope_attn_factor,
                          hp_.rope_beta_fast, hp_.rope_beta_slow);

        ggml_tensor* o_all = nullptr;
        for (const Part& p : parts) {
            ggml_tensor* kc = p.s->k[li];
            ggml_tensor* vc = p.s->v[li];
            const int64_t n = p.n;
            ggml_tensor* qi = ggml_view_3d(ctx, q, D, H, n, q->nb[1], q->nb[2], q->nb[2] * p.off);
            ggml_tensor* ki = ggml_view_3d(ctx, k, D, HKV, n, k->nb[1], k->nb[2], k->nb[2] * p.off);
            ggml_tensor* vi = ggml_view_2d(ctx, v, KV, n, v->nb[1], v->nb[1] * p.off);

            ggml_tensor* k_dst = ggml_view_1d(ctx, kc, n * KV, ggml_row_size(kc->type, KV) * p.pos);
            ggml_build_forward_expand(g.gf, ggml_cpy(ctx, ki, k_dst));
            ggml_tensor* v_dst = ggml_view_2d(ctx, vc, n, KV, vc->nb[1], f16 * p.pos);
            ggml_build_forward_expand(g.gf, ggml_cpy(ctx, ggml_transpose(ctx, vi), v_dst));

            ggml_tensor* kview = ggml_view_3d(ctx, kc, D, HKV, p.n_kv, ggml_row_size(kc->type, D),
                                              kc->nb[1], 0);
            ggml_tensor* vview = ggml_view_3d(ctx, vc, p.n_kv, D, HKV, vc->nb[1], vc->nb[1] * D, 0);
            ggml_tensor* qp = ggml_permute(ctx, qi, 0, 2, 1, 3);
            ggml_tensor* kp = ggml_permute(ctx, kview, 0, 2, 1, 3);
            ggml_tensor* kq = ggml_mul_mat(ctx, kp, qp);
            ggml_prec_set_acc(kq, GGML_PREC_F32);
            kq = ggml_soft_max_ext(ctx, kq, p.mask, hp_.kq_scale, 0.0f);
            ggml_tensor* kqv = ggml_mul_mat(ctx, vview, kq);
            ggml_tensor* o = ggml_cont_2d(ctx, ggml_permute(ctx, kqv, 0, 2, 1, 3), Q, n);
            o_all = o_all == nullptr ? o : ggml_concat(ctx, o_all, o, 1);
        }
        ggml_tensor* o = add_bias(ctx, mm(L.wo, o_all), L.bo);
        ggml_tensor* x2 = ggml_add(ctx, o, x);

        cur = ggml_mul(ctx, ggml_rms_norm(ctx, x2, hp_.rms_eps), L.ffn_norm);
        ggml_tensor* gt = add_bias(ctx, mm(L.gate, cur), L.gate_b);
        ggml_tensor* up = add_bias(ctx, mm(L.up, cur), L.up_b);
        ggml_tensor* h = ggml_mul(ctx, ggml_silu(ctx, gt), up);
        ggml_tensor* d = add_bias(ctx, mm(L.down, h), L.down_b);
        x = ggml_add(ctx, d, x2);
    }
    ggml_set_output(x);
    ggml_build_forward_expand(g.gf, x);

    std::vector<float> in(size_t(E) * total);
    std::vector<int32_t> pos(total);
    std::vector<std::vector<float>> masks(parts.size());
    const float ninf = -std::numeric_limits<float>::infinity();
    for (size_t pi = 0; pi < parts.size(); ++pi) {
        const Part& p = parts[pi];
        std::memcpy(in.data() + size_t(p.off) * E, p.p->item->in, size_t(p.n) * E * sizeof(float));
        for (uint32_t i = 0; i < p.n; ++i) pos[p.off + i] = static_cast<int32_t>(p.pos + i);
        masks[pi].assign(size_t(p.n_kv) * p.n, 0.0f);
        for (uint32_t i = 0; i < p.n; ++i) {
            float* row = masks[pi].data() + size_t(i) * p.n_kv;
            for (int64_t j = int64_t(p.pos) + i + 1; j < p.n_kv; ++j) row[j] = ninf;
        }
    }
    compute_.run(g, [&] {
        ggml_backend_tensor_set(x_in, in.data(), 0, in.size() * sizeof(float));
        ggml_backend_tensor_set(inp_pos, pos.data(), 0, pos.size() * sizeof(int32_t));
        for (size_t pi = 0; pi < parts.size(); ++pi) {
            ggml_backend_tensor_set(parts[pi].mask, masks[pi].data(), 0, masks[pi].size() * sizeof(float));
        }
    });
    std::vector<float> out(size_t(E) * total);
    ggml_backend_tensor_get(x, out.data(), 0, out.size() * sizeof(float));
    for (size_t pi = 0; pi < parts.size(); ++pi) {
        const Part& p = parts[pi];
        std::memcpy(p.p->item->out, out.data() + size_t(p.off) * E, size_t(p.n) * E * sizeof(float));
    }
}

}  // namespace cs
