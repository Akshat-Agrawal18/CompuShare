#include "model.hpp"

#include <algorithm>
#include <cmath>
#include <cstring>
#include <limits>

#include "ggml-cpu.h"
#include "log.hpp"

namespace cs {

using proto::ErrorCode;

void fail(ErrorCode code, const std::string& message) { throw Failure(code, message); }

namespace {

int fseek64(std::FILE* f, uint64_t off) {
#if defined(_WIN32)
    return _fseeki64(f, static_cast<__int64>(off), SEEK_SET);
#else
    if (off > static_cast<uint64_t>(std::numeric_limits<off_t>::max())) return -1;
    return fseeko(f, static_cast<off_t>(off), SEEK_SET);
#endif
}

uint64_t file_size_of(std::FILE* f) {
#if defined(_WIN32)
    if (_fseeki64(f, 0, SEEK_END) != 0) return 0;
    const __int64 n = _ftelli64(f);
#else
    if (fseeko(f, 0, SEEK_END) != 0) return 0;
    const off_t n = ftello(f);
#endif
    return n < 0 ? 0 : static_cast<uint64_t>(n);
}

std::string shape_str(const int64_t* ne, int n) {
    std::string s = "[";
    for (int i = 0; i < n; ++i) {
        if (i) s += ", ";
        s += std::to_string(ne[i]);
    }
    return s + "]";
}

}  // namespace

// --------------------------------------------------------------- GgufFile --

std::unique_ptr<GgufFile> GgufFile::open(const std::string& path) {
    std::unique_ptr<GgufFile> f(new GgufFile());
    f->path_ = path;
    f->fp_ = std::fopen(path.c_str(), "rb");
    if (f->fp_ == nullptr) {
        fail(ErrorCode::Io, "cannot open model file '" + path + "': " + std::strerror(errno));
    }
    f->file_size_ = file_size_of(f->fp_);
    if (fseek64(f->fp_, 0) != 0) fail(ErrorCode::Io, "cannot seek model file");

    gguf_init_params params{};
    params.no_alloc = true;
    params.ctx = nullptr;
    f->ctx_ = gguf_init_from_file_ptr(f->fp_, params);
    if (f->ctx_ == nullptr) {
        fail(ErrorCode::Io, "'" + path + "' is not a valid GGUF file");
    }
    f->data_offset_ = gguf_get_data_offset(f->ctx_);
    // Every tensor's data must lie inside the file.
    const int64_t n = gguf_get_n_tensors(f->ctx_);
    for (int64_t i = 0; i < n; ++i) {
        const uint64_t off = f->data_offset_ + gguf_get_tensor_offset(f->ctx_, i);
        const uint64_t sz = gguf_get_tensor_size(f->ctx_, i);
        if (off < f->data_offset_ || sz > f->file_size_ || off > f->file_size_ - sz) {
            fail(ErrorCode::Io, std::string("tensor '") + gguf_get_tensor_name(f->ctx_, i) +
                                    "' data lies outside the file (truncated download?)");
        }
    }
    return f;
}

GgufFile::~GgufFile() {
    if (ctx_ != nullptr) gguf_free(ctx_);
    if (fp_ != nullptr) std::fclose(fp_);
}

std::optional<uint64_t> GgufFile::get_uint(const std::string& key) const {
    const int64_t id = gguf_find_key(ctx_, key.c_str());
    if (id < 0) return std::nullopt;
    switch (gguf_get_kv_type(ctx_, id)) {
        case GGUF_TYPE_UINT8: return gguf_get_val_u8(ctx_, id);
        case GGUF_TYPE_UINT16: return gguf_get_val_u16(ctx_, id);
        case GGUF_TYPE_UINT32: return gguf_get_val_u32(ctx_, id);
        case GGUF_TYPE_UINT64: return gguf_get_val_u64(ctx_, id);
        case GGUF_TYPE_INT8: {
            const auto v = gguf_get_val_i8(ctx_, id);
            if (v < 0) break;
            return static_cast<uint64_t>(v);
        }
        case GGUF_TYPE_INT16: {
            const auto v = gguf_get_val_i16(ctx_, id);
            if (v < 0) break;
            return static_cast<uint64_t>(v);
        }
        case GGUF_TYPE_INT32: {
            const auto v = gguf_get_val_i32(ctx_, id);
            if (v < 0) break;
            return static_cast<uint64_t>(v);
        }
        case GGUF_TYPE_INT64: {
            const auto v = gguf_get_val_i64(ctx_, id);
            if (v < 0) break;
            return static_cast<uint64_t>(v);
        }
        default: break;
    }
    fail(ErrorCode::Io, "metadata key '" + key + "' is not a non-negative integer");
}

std::optional<int64_t> GgufFile::get_int(const std::string& key) const {
    const int64_t id = gguf_find_key(ctx_, key.c_str());
    if (id < 0) return std::nullopt;
    switch (gguf_get_kv_type(ctx_, id)) {
        case GGUF_TYPE_UINT8: return gguf_get_val_u8(ctx_, id);
        case GGUF_TYPE_UINT16: return gguf_get_val_u16(ctx_, id);
        case GGUF_TYPE_UINT32: return gguf_get_val_u32(ctx_, id);
        case GGUF_TYPE_UINT64: {
            const auto v = gguf_get_val_u64(ctx_, id);
            if (v > static_cast<uint64_t>(std::numeric_limits<int64_t>::max())) break;
            return static_cast<int64_t>(v);
        }
        case GGUF_TYPE_INT8: return gguf_get_val_i8(ctx_, id);
        case GGUF_TYPE_INT16: return gguf_get_val_i16(ctx_, id);
        case GGUF_TYPE_INT32: return gguf_get_val_i32(ctx_, id);
        case GGUF_TYPE_INT64: return gguf_get_val_i64(ctx_, id);
        default: break;
    }
    fail(ErrorCode::Io, "metadata key '" + key + "' is not an integer");
}

std::optional<double> GgufFile::get_float(const std::string& key) const {
    const int64_t id = gguf_find_key(ctx_, key.c_str());
    if (id < 0) return std::nullopt;
    switch (gguf_get_kv_type(ctx_, id)) {
        case GGUF_TYPE_FLOAT32: return gguf_get_val_f32(ctx_, id);
        case GGUF_TYPE_FLOAT64: return gguf_get_val_f64(ctx_, id);
        default: break;
    }
    fail(ErrorCode::Io, "metadata key '" + key + "' is not a float");
}

std::optional<std::string> GgufFile::get_str(const std::string& key) const {
    const int64_t id = gguf_find_key(ctx_, key.c_str());
    if (id < 0) return std::nullopt;
    if (gguf_get_kv_type(ctx_, id) != GGUF_TYPE_STRING) {
        fail(ErrorCode::Io, "metadata key '" + key + "' is not a string");
    }
    return std::string(gguf_get_val_str(ctx_, id));
}

std::optional<size_t> GgufFile::get_arr_len(const std::string& key) const {
    const int64_t id = gguf_find_key(ctx_, key.c_str());
    if (id < 0) return std::nullopt;
    if (gguf_get_kv_type(ctx_, id) != GGUF_TYPE_ARRAY) {
        fail(ErrorCode::Io, "metadata key '" + key + "' is not an array");
    }
    return gguf_get_arr_n(ctx_, id);
}

std::optional<uint64_t> GgufFile::get_uint_uniform(const std::string& key) const {
    const int64_t id = gguf_find_key(ctx_, key.c_str());
    if (id < 0) return std::nullopt;
    if (gguf_get_kv_type(ctx_, id) != GGUF_TYPE_ARRAY) return get_uint(key);
    const size_t n = gguf_get_arr_n(ctx_, id);
    const gguf_type t = gguf_get_arr_type(ctx_, id);
    if (n == 0 || (t != GGUF_TYPE_UINT32 && t != GGUF_TYPE_INT32)) {
        fail(ErrorCode::Io, "metadata key '" + key + "' has an unsupported array form");
    }
    const auto* p = static_cast<const uint32_t*>(gguf_get_arr_data(ctx_, id));
    for (size_t i = 1; i < n; ++i) {
        if (p[i] != p[0]) {
            fail(ErrorCode::NotSupported,
                 "per-layer '" + key + "' values differ; heterogeneous layers are not supported");
        }
    }
    if (t == GGUF_TYPE_INT32 && static_cast<int32_t>(p[0]) < 0) {
        fail(ErrorCode::Io, "metadata key '" + key + "' is negative");
    }
    return p[0];
}

int64_t GgufFile::find_tensor(const std::string& name) const {
    return gguf_find_tensor(ctx_, name.c_str());
}

void GgufFile::read_tensor(int64_t tid, void* dst, size_t n, size_t offset) const {
    const uint64_t off = data_offset_ + gguf_get_tensor_offset(ctx_, tid) + offset;
    const size_t size = gguf_get_tensor_size(ctx_, tid);
    if (offset > size || n > size - offset) fail(ErrorCode::Internal, "tensor read out of range");
    if (fseek64(fp_, off) != 0 || std::fread(dst, 1, n, fp_) != n) {
        fail(ErrorCode::Io, std::string("failed to read tensor '") +
                                gguf_get_tensor_name(ctx_, tid) + "' from '" + path_ + "'");
    }
}

// ---------------------------------------------------------------- hparams --

HParams read_hparams(const GgufFile& f) {
    HParams h;
    const auto arch = f.get_str("general.architecture");
    if (!arch) fail(ErrorCode::Io, "missing general.architecture");
    h.arch_name = *arch;
    if (h.arch_name == "llama") {
        h.arch = Arch::Llama;
        h.rope_type = GGML_ROPE_TYPE_NORMAL;
    } else if (h.arch_name == "qwen2") {
        h.arch = Arch::Qwen2;
        h.rope_type = GGML_ROPE_TYPE_NEOX;
    } else {
        fail(ErrorCode::NotSupported, "unsupported architecture '" + h.arch_name +
                                          "' (supported: llama, qwen2)");
    }
    const std::string a = h.arch_name + ".";

    auto req_u32 = [&](const std::string& key, uint64_t lo, uint64_t hi) -> uint32_t {
        const auto v = f.get_uint_uniform(key);
        if (!v) fail(ErrorCode::Io, "missing metadata key '" + key + "'");
        if (*v < lo || *v > hi) {
            fail(ErrorCode::Io, "metadata '" + key + "' = " + std::to_string(*v) +
                                    " out of range [" + std::to_string(lo) + ", " +
                                    std::to_string(hi) + "]");
        }
        return static_cast<uint32_t>(*v);
    };

    if (const auto ne = f.get_uint(a + "expert_count"); ne && *ne > 0) {
        fail(ErrorCode::NotSupported, "mixture-of-experts models are not supported");
    }

    h.n_layer = req_u32(a + "block_count", 1, 4096);
    h.n_embd = req_u32(a + "embedding_length", 1, 1u << 17);
    h.n_head = req_u32(a + "attention.head_count", 1, 4096);
    {
        const auto kv = f.get_uint_uniform(a + "attention.head_count_kv");
        h.n_head_kv = kv ? static_cast<uint32_t>(*kv) : h.n_head;
    }
    if (h.n_head_kv == 0 || h.n_head_kv > h.n_head || h.n_head % h.n_head_kv != 0) {
        fail(ErrorCode::Io, "head_count_kv must divide head_count");
    }
    h.n_ff = req_u32(a + "feed_forward_length", 1, 1u << 20);
    h.n_ctx_train = req_u32(a + "context_length", 1, 1u << 26);

    if (h.n_embd % h.n_head != 0 && !f.get_uint(a + "attention.key_length")) {
        fail(ErrorCode::Io, "embedding_length is not a multiple of head_count");
    }
    {
        const auto kl = f.get_uint(a + "attention.key_length");
        const auto vl = f.get_uint(a + "attention.value_length");
        const uint64_t def = h.n_embd / h.n_head;
        const uint64_t k = kl.value_or(def);
        const uint64_t v = vl.value_or(def);
        if (k != v) fail(ErrorCode::NotSupported, "key_length != value_length is not supported");
        if (k == 0 || k > 1024 || k % 2 != 0) fail(ErrorCode::Io, "invalid attention head size");
        h.head_dim = static_cast<uint32_t>(k);
        const auto rot = f.get_uint(a + "rope.dimension_count");
        if (rot && *rot != k) {
            fail(ErrorCode::NotSupported, "partial rotary embeddings are not supported");
        }
    }

    // Vocabulary size: the tokenizer token list is authoritative.
    if (const auto nt = f.get_arr_len("tokenizer.ggml.tokens")) {
        h.n_vocab = static_cast<uint32_t>(std::min<size_t>(*nt, UINT32_MAX));
    } else if (const auto vs = f.get_uint(a + "vocab_size")) {
        h.n_vocab = static_cast<uint32_t>(*vs);
    }
    if (h.n_vocab == 0 || h.n_vocab > (1u << 24)) fail(ErrorCode::Io, "invalid vocabulary size");

    const auto eps = f.get_float(a + "attention.layer_norm_rms_epsilon");
    if (!eps) fail(ErrorCode::Io, "missing " + a + "attention.layer_norm_rms_epsilon");
    h.rms_eps = static_cast<float>(*eps);
    if (!(h.rms_eps > 0.0f) || !std::isfinite(h.rms_eps)) fail(ErrorCode::Io, "invalid rms eps");

    h.kq_scale = 1.0f / std::sqrt(static_cast<float>(h.head_dim));
    if (h.arch == Arch::Llama) {
        if (const auto s = f.get_float(a + "attention.scale"); s && *s != 0.0) {
            h.kq_scale = static_cast<float>(*s);
        }
    }

    // RoPE: mirrors llama_model::load_hparams + llama_context's cparams.
    h.rope_freq_base = static_cast<float>(f.get_float(a + "rope.freq_base").value_or(10000.0));
    const std::string scaling = f.get_str(a + "rope.scaling.type").value_or("linear");
    if (scaling != "none" && scaling != "linear" && scaling != "yarn") {
        fail(ErrorCode::NotSupported, "rope scaling '" + scaling + "' is not supported");
    }
    double factor = 0.0;
    if (const auto v = f.get_float(a + "rope.scaling.factor")) {
        factor = *v;
    } else if (const auto v2 = f.get_float(a + "rope.scale_linear")) {
        factor = *v2;
    }
    h.rope_freq_scale = factor == 0.0 ? 1.0f : static_cast<float>(1.0 / factor);
    if (scaling == "none") h.rope_freq_scale = 1.0f;
    h.rope_n_ctx_orig = static_cast<uint32_t>(
        f.get_uint(a + "rope.scaling.original_context_length").value_or(h.n_ctx_train));
    if (h.rope_n_ctx_orig == 0) h.rope_n_ctx_orig = h.n_ctx_train;
    h.rope_ext_factor = scaling == "yarn" ? 1.0f : 0.0f;
    h.rope_attn_factor = 1.0f;
    if (h.rope_ext_factor != 0.0f) {
        const float fac = 1.0f / h.rope_freq_scale;
        const float mscale = fac <= 1.0f ? 1.0f : 0.1f * std::log(fac) + 1.0f;
        h.rope_attn_factor = mscale;
        h.rope_attn_factor *= 1.0f / (1.0f + 0.1f * std::log(fac));
    }
    h.rope_attn_factor *=
        static_cast<float>(f.get_float(a + "rope.scaling.attn_factor").value_or(1.0));
    if (!std::isfinite(h.rope_freq_base) || h.rope_freq_base <= 0.0f ||
        !std::isfinite(h.rope_freq_scale) || h.rope_freq_scale <= 0.0f ||
        !std::isfinite(h.rope_attn_factor)) {
        fail(ErrorCode::Io, "invalid rope parameters");
    }
    return h;
}

// ------------------------------------------------------------ WeightStore --

WeightStore::WeightStore(ggml_backend_buffer_type_t buft, size_t max_tensors) : buft_(buft) {
    ggml_init_params p{};
    p.mem_size = ggml_tensor_overhead() * (max_tensors + 1);
    p.mem_buffer = nullptr;
    p.no_alloc = true;
    ctx_ = ggml_init(p);
    if (ctx_ == nullptr) fail(ErrorCode::Internal, "ggml_init failed");
}

WeightStore::~WeightStore() {
    if (buf_ != nullptr) ggml_backend_buffer_free(buf_);
    if (ctx_ != nullptr) ggml_free(ctx_);
}

ggml_tensor* WeightStore::add(const GgufFile& f, const std::string& name,
                              std::vector<int64_t> ne, TensorKind kind, bool required) {
    const int64_t tid = f.find_tensor(name);
    if (tid < 0) {
        if (required) {
            fail(ErrorCode::Io, "tensor '" + name + "' is missing from '" + f.path() +
                                    "' (is this the right slice for the requested range?)");
        }
        return nullptr;
    }
    const ggml_type type = gguf_get_tensor_type(f.ctx(), tid);
    const int64_t* fne = gguf_get_tensor_ne(f.ctx(), tid);
    ne.resize(GGML_MAX_DIMS, 1);
    for (int i = 0; i < GGML_MAX_DIMS; ++i) {
        if (fne[i] != ne[static_cast<size_t>(i)]) {
            fail(ErrorCode::Io, "tensor '" + name + "' has shape " +
                                    shape_str(fne, GGML_MAX_DIMS) + ", expected " +
                                    shape_str(ne.data(), GGML_MAX_DIMS));
        }
    }
    if (static_cast<int>(type) < 0 || type >= GGML_TYPE_COUNT || ggml_type_size(type) == 0 ||
        ggml_blck_size(type) <= 0) {
        fail(ErrorCode::Io, "tensor '" + name + "' has an invalid type");
    }
    const auto* traits = ggml_get_type_traits(type);
    const auto* cpu = ggml_get_type_traits_cpu(type);
    switch (kind) {
        case TensorKind::Matrix:
            if (cpu == nullptr || cpu->vec_dot == nullptr) {
                fail(ErrorCode::NotSupported, "tensor '" + name + "' has type " +
                                                  ggml_type_name(type) +
                                                  " which has no matmul kernel");
            }
            break;
        case TensorKind::Rows:
            if (cpu == nullptr || cpu->vec_dot == nullptr ||
                (type != GGML_TYPE_F32 && traits->to_float == nullptr)) {
                fail(ErrorCode::NotSupported, "tensor '" + name + "' has unsupported type " +
                                                  std::string(ggml_type_name(type)));
            }
            break;
        case TensorKind::Vector:
            if (type != GGML_TYPE_F32 && traits->to_float == nullptr) {
                fail(ErrorCode::NotSupported, "tensor '" + name + "' has unsupported type " +
                                                  std::string(ggml_type_name(type)));
            }
            break;
    }
    if (ne[0] % ggml_blck_size(type) != 0) {
        fail(ErrorCode::Io, "tensor '" + name + "' row size is not a multiple of its block size");
    }

    const ggml_type mem_type = kind == TensorKind::Vector ? GGML_TYPE_F32 : type;
    ggml_tensor* t = ggml_new_tensor(ctx_, mem_type, GGML_MAX_DIMS, ne.data());
    if (t == nullptr) fail(ErrorCode::Internal, "too many tensors");
    ggml_set_name(t, name.c_str());
    pending_.push_back(Pending{t, tid, type});
    bytes_ += ggml_nbytes(t);
    return t;
}

void WeightStore::load(const GgufFile& f) {
    if (pending_.empty()) fail(ErrorCode::Internal, "no tensors to load");
    buf_ = ggml_backend_alloc_ctx_tensors_from_buft(ctx_, buft_);
    if (buf_ == nullptr) {
        fail(ErrorCode::Budget, "cannot allocate " + std::to_string(bytes_) +
                                    " bytes for weights on " + ggml_backend_buft_name(buft_));
    }
    ggml_backend_buffer_set_usage(buf_, GGML_BACKEND_BUFFER_USAGE_WEIGHTS);
    const bool host = ggml_backend_buffer_is_host(buf_);

    constexpr size_t kChunk = size_t(64) << 20;
    std::vector<uint8_t> staging;
    for (const Pending& p : pending_) {
        const size_t file_bytes = gguf_get_tensor_size(f.ctx(), p.tid);
        if (p.t->type != p.file_type) {
            // Vector converted to F32.
            staging.resize(file_bytes);
            f.read_tensor(p.tid, staging.data(), file_bytes);
            std::vector<float> conv(static_cast<size_t>(ggml_nelements(p.t)));
            ggml_get_type_traits(p.file_type)
                ->to_float(staging.data(), conv.data(), ggml_nelements(p.t));
            for (float v : conv) {
                if (!std::isfinite(v)) {
                    fail(ErrorCode::Io, std::string("tensor '") + ggml_get_name(p.t) +
                                            "' contains non-finite values");
                }
            }
            ggml_backend_tensor_set(p.t, conv.data(), 0, conv.size() * sizeof(float));
            continue;
        }
        if (file_bytes != ggml_nbytes(p.t)) fail(ErrorCode::Internal, "tensor size mismatch");
        if (host) {
            f.read_tensor(p.tid, p.t->data, file_bytes);
            continue;
        }
        // Device buffer: stream through a bounded staging buffer.
        staging.resize(std::min(kChunk, file_bytes));
        for (size_t off = 0; off < file_bytes; off += kChunk) {
            const size_t n = std::min(kChunk, file_bytes - off);
            f.read_tensor(p.tid, staging.data(), n, off);
            ggml_backend_tensor_set(p.t, staging.data(), off, n);
        }
    }
    CS_LOG_INFO("loaded %zu tensors, %.1f MiB on %s", pending_.size(),
                static_cast<double>(bytes_) / (1024.0 * 1024.0), ggml_backend_buft_name(buft_));
}

}  // namespace cs
