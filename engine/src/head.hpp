// Head mode: tokenizer (llama.cpp vocab), token embedding, final norm and
// output projection.
#pragma once

#include <cstdint>
#include <string>
#include <string_view>
#include <vector>

#include "compute.hpp"
#include "model.hpp"

struct llama_model;
struct llama_vocab;

namespace cs {

// Tokenizer loaded with llama.cpp in vocab_only mode (no tensors needed).
class Vocab {
public:
    explicit Vocab(const std::string& path);
    ~Vocab();
    Vocab(const Vocab&) = delete;
    Vocab& operator=(const Vocab&) = delete;

    int32_t n_tokens() const;
    int32_t bos() const;
    int32_t eos() const;
    std::vector<int32_t> tokenize(std::string_view text, bool add_bos, bool parse_special) const;
    // Concatenated token pieces; special/control tokens render as empty.
    std::string detokenize(const std::vector<int32_t>& tokens) const;

private:
    llama_model* model_ = nullptr;
    const llama_vocab* vocab_ = nullptr;
};

class HeadModel {
public:
    HeadModel(const GgufFile& f, const HParams& hp, Compute& compute);
    uint64_t weights_bytes() const { return weights_.bytes(); }
    // out: n * n_embd floats.
    void embed(const std::vector<int32_t>& ids, float* out);
    // in: n_rows * n_embd floats; out: n_rows * n_vocab floats.
    void logits(const float* in, uint32_t n_rows, float* out);

    static constexpr size_t kGraphNodes = 64;

private:
    HParams hp_;
    Compute& compute_;
    WeightStore weights_;
    ggml_tensor* tok_embd_ = nullptr;
    ggml_tensor* output_norm_ = nullptr;
    ggml_tensor* output_ = nullptr;
    ggml_tensor* output_b_ = nullptr;
};

}  // namespace cs
