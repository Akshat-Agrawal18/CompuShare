#include "head.hpp"

#include <algorithm>
#include <limits>

#include "llama.h"
#include "log.hpp"

namespace cs {

using proto::ErrorCode;

// ----------------------------------------------------------------- Vocab --

Vocab::Vocab(const std::string& path) {
    llama_model_params p = llama_model_default_params();
    p.vocab_only = true;
    p.n_gpu_layers = 0;
    model_ = llama_model_load_from_file(path.c_str(), p);
    if (model_ == nullptr) fail(ErrorCode::Io, "cannot load the tokenizer from '" + path + "'");
    vocab_ = llama_model_get_vocab(model_);
}

Vocab::~Vocab() {
    if (model_ != nullptr) llama_model_free(model_);
}

int32_t Vocab::n_tokens() const { return llama_vocab_n_tokens(vocab_); }
int32_t Vocab::bos() const { return llama_vocab_bos(vocab_); }
int32_t Vocab::eos() const { return llama_vocab_eos(vocab_); }

std::vector<int32_t> Vocab::tokenize(std::string_view text, bool add_bos,
                                     bool parse_special) const {
    if (text.size() > static_cast<size_t>(std::numeric_limits<int32_t>::max() / 2)) {
        fail(ErrorCode::BadArg, "text too long");
    }
    const auto len = static_cast<int32_t>(text.size());
    std::vector<llama_token> out(text.size() + 2);
    int32_t n = llama_tokenize(vocab_, text.data(), len, out.data(),
                               static_cast<int32_t>(out.size()), false, parse_special);
    if (n < 0) {
        out.resize(static_cast<size_t>(-n));
        n = llama_tokenize(vocab_, text.data(), len, out.data(),
                           static_cast<int32_t>(out.size()), false, parse_special);
        if (n < 0) fail(ErrorCode::Internal, "tokenizer failed");
    }
    out.resize(static_cast<size_t>(n));
    if (add_bos && bos() != LLAMA_TOKEN_NULL) out.insert(out.begin(), bos());
    return out;
}

std::string Vocab::detokenize(const std::vector<int32_t>& tokens) const {
    std::string s;
    std::vector<char> buf(256);
    for (int32_t t : tokens) {
        int32_t n = llama_token_to_piece(vocab_, t, buf.data(), static_cast<int32_t>(buf.size()),
                                         0, false);
        if (n < 0) {
            buf.resize(static_cast<size_t>(-n));
            n = llama_token_to_piece(vocab_, t, buf.data(), static_cast<int32_t>(buf.size()), 0,
                                     false);
            if (n < 0) fail(ErrorCode::Internal, "token_to_piece failed");
        }
        s.append(buf.data(), static_cast<size_t>(n));
    }
    return s;
}

// ------------------------------------------------------------- HeadModel --

HeadModel::HeadModel(const GgufFile& f, const HParams& hp, Compute& compute)
    : hp_(hp), compute_(compute), weights_(compute.weight_buffer_type(), 8) {
    const int64_t E = hp_.n_embd;
    const int64_t V = hp_.n_vocab;
    tok_embd_ = weights_.add(f, "token_embd.weight", {E, V}, TensorKind::Rows, true);
    output_norm_ = weights_.add(f, "output_norm.weight", {E}, TensorKind::Vector, true);
    output_ = weights_.add(f, "output.weight", {E, V}, TensorKind::Matrix, false);
    if (output_ == nullptr) output_ = tok_embd_;  // tied embeddings
    output_b_ = weights_.add(f, "output.bias", {V}, TensorKind::Vector, false);
    weights_.load(f);
}

void HeadModel::embed(const std::vector<int32_t>& ids, float* out) {
    const auto n = static_cast<int64_t>(ids.size());
    Compute::Graph g = compute_.begin_graph();
    struct Guard {
        Compute& c;
        Compute::Graph& g;
        ~Guard() { c.end_graph(g); }
    } guard{compute_, g};
    ggml_tensor* idx = ggml_new_tensor_1d(g.ctx, GGML_TYPE_I32, n);
    ggml_set_input(idx);
    ggml_tensor* rows = ggml_get_rows(g.ctx, tok_embd_, idx);
    if (rows->type != GGML_TYPE_F32) rows = ggml_cast(g.ctx, rows, GGML_TYPE_F32);
    ggml_set_output(rows);
    ggml_build_forward_expand(g.gf, rows);
    compute_.run(g, [&] { ggml_backend_tensor_set(idx, ids.data(), 0, ids.size() * 4); });
    ggml_backend_tensor_get(rows, out, 0, size_t(n) * hp_.n_embd * sizeof(float));
}

void HeadModel::logits(const float* in, uint32_t n_rows, float* out) {
    const size_t E = hp_.n_embd;
    const size_t V = hp_.n_vocab;
    // Bound the per-graph output buffer to ~64 MiB.
    const auto chunk = static_cast<uint32_t>(
        std::clamp<size_t>((size_t(64) << 20) / (V * sizeof(float)), 1, 512));
    for (uint32_t off = 0; off < n_rows; off += chunk) {
        const uint32_t n = std::min(chunk, n_rows - off);
        Compute::Graph g = compute_.begin_graph();
        struct Guard {
            Compute& c;
            Compute::Graph& g;
            ~Guard() { c.end_graph(g); }
        } guard{compute_, g};
        ggml_tensor* x = ggml_new_tensor_2d(g.ctx, GGML_TYPE_F32, static_cast<int64_t>(E), n);
        ggml_set_input(x);
        ggml_tensor* cur = ggml_mul(g.ctx, ggml_rms_norm(g.ctx, x, hp_.rms_eps), output_norm_);
        cur = ggml_mul_mat(g.ctx, output_, cur);
        if (output_b_ != nullptr) cur = ggml_add(g.ctx, cur, output_b_);
        ggml_set_output(cur);
        ggml_build_forward_expand(g.gf, cur);
        compute_.run(g, [&] {
            ggml_backend_tensor_set(x, in + size_t(off) * E, 0, size_t(n) * E * sizeof(float));
        });
        ggml_backend_tensor_get(cur, out + size_t(off) * V, 0, size_t(n) * V * sizeof(float));
    }
}

}  // namespace cs
