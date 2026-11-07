// GGUF model access: hyperparameters from metadata and validated loading of
// a chosen subset of tensors into a backend buffer. Works on slice GGUFs that
// carry the full metadata but only some tensors.
#pragma once

#include <cstdint>
#include <cstdio>
#include <memory>
#include <optional>
#include <stdexcept>
#include <string>
#include <vector>

#include "ggml-backend.h"
#include "ggml.h"
#include "gguf.h"
#include "protocol.hpp"

namespace cs {

// Error carrying the protocol error code to report.
class Failure : public std::runtime_error {
public:
    Failure(proto::ErrorCode c, const std::string& m) : std::runtime_error(m), code(c) {}
    proto::ErrorCode code;
};

[[noreturn]] void fail(proto::ErrorCode code, const std::string& message);

enum class Arch { Llama, Qwen2 };

struct HParams {
    std::string arch_name;
    Arch arch = Arch::Llama;
    uint32_t n_layer = 0;
    uint32_t n_embd = 0;
    uint32_t n_head = 0;
    uint32_t n_head_kv = 0;
    uint32_t n_ff = 0;
    uint32_t n_vocab = 0;
    uint32_t n_ctx_train = 0;
    uint32_t head_dim = 0;  // key_length == value_length == n_rot
    float rms_eps = 0.0f;
    float kq_scale = 0.0f;

    // RoPE, resolved the way llama.cpp resolves them for this arch.
    int rope_type = 0;  // GGML_ROPE_TYPE_NORMAL / GGML_ROPE_TYPE_NEOX
    float rope_freq_base = 10000.0f;
    float rope_freq_scale = 1.0f;
    float rope_ext_factor = 0.0f;
    float rope_attn_factor = 1.0f;
    float rope_beta_fast = 32.0f;
    float rope_beta_slow = 1.0f;
    uint32_t rope_n_ctx_orig = 0;

    uint32_t n_embd_q() const { return head_dim * n_head; }
    uint32_t n_embd_kv() const { return head_dim * n_head_kv; }
};

// Read-only view of one GGUF file (metadata in memory, tensor data read on
// demand with pread).
class GgufFile {
public:
    static std::unique_ptr<GgufFile> open(const std::string& path);
    ~GgufFile();
    GgufFile(const GgufFile&) = delete;
    GgufFile& operator=(const GgufFile&) = delete;

    const std::string& path() const { return path_; }
    gguf_context* ctx() const { return ctx_; }

    std::optional<uint64_t> get_uint(const std::string& key) const;
    std::optional<int64_t> get_int(const std::string& key) const;
    std::optional<double> get_float(const std::string& key) const;
    std::optional<std::string> get_str(const std::string& key) const;
    // Scalar integer, or an integer array whose elements are all equal.
    std::optional<uint64_t> get_uint_uniform(const std::string& key) const;
    std::optional<size_t> get_arr_len(const std::string& key) const;

    int64_t find_tensor(const std::string& name) const;
    // Reads n raw bytes of tensor `tid` starting at byte `offset` within it.
    void read_tensor(int64_t tid, void* dst, size_t n, size_t offset = 0) const;

private:
    GgufFile() = default;
    std::string path_;
    gguf_context* ctx_ = nullptr;
    std::FILE* fp_ = nullptr;
    uint64_t file_size_ = 0;
    uint64_t data_offset_ = 0;
};

HParams read_hparams(const GgufFile& f);

enum class TensorKind {
    Matrix,   // used as src0 of ggml_mul_mat: any type with a CPU dot kernel
    Rows,     // used with ggml_get_rows (and possibly mul_mat): needs to_float
    Vector,   // 1-D, converted to F32 on load
};

// Owns a ggml context of weight tensors and the backend buffer holding them.
class WeightStore {
public:
    WeightStore(ggml_backend_buffer_type_t buft, size_t max_tensors);
    ~WeightStore();
    WeightStore(const WeightStore&) = delete;
    WeightStore& operator=(const WeightStore&) = delete;

    // Declares a tensor to load. `ne` is the expected shape (ggml order).
    // Returns nullptr when the tensor is optional and absent. Throws on a
    // shape/type mismatch or a missing required tensor.
    ggml_tensor* add(const GgufFile& f, const std::string& name, std::vector<int64_t> ne,
                     TensorKind kind, bool required);
    // Allocates the backend buffer and reads every declared tensor.
    void load(const GgufFile& f);
    uint64_t bytes() const { return bytes_; }

private:
    struct Pending {
        ggml_tensor* t;
        int64_t tid;
        ggml_type file_type;
    };
    ggml_backend_buffer_type_t buft_;
    ggml_context* ctx_ = nullptr;
    ggml_backend_buffer_t buf_ = nullptr;
    std::vector<Pending> pending_;
    uint64_t bytes_ = 0;
};

}  // namespace cs
