// Engine pipe protocol v1 (docs/engine-ipc.md): frame header and payload
// codec. Pure: no I/O, no allocation beyond the returned values, no
// third-party dependencies. Every function here is safe on arbitrary bytes.
#pragma once

#include <array>
#include <cstddef>
#include <cstdint>
#include <span>
#include <string>
#include <string_view>
#include <variant>
#include <vector>

namespace cs::proto {

inline constexpr uint32_t kMagic = 0x31455343;  // "CSE1" little-endian
inline constexpr uint16_t kVersion = 1;
inline constexpr size_t kHeaderSize = 24;
inline constexpr uint32_t kDefaultMaxFrame = 268435456;  // 256 MiB
inline constexpr uint32_t kMinMaxFrame = 4096;
inline constexpr uint32_t kMaxStr = 1u << 20;  // 1 MiB
inline constexpr uint32_t kMaxBatchEntries = 64;  // FORWARD_BATCH entries

enum class MsgType : uint16_t {
    Hello = 1,
    HelloOk = 2,
    Load = 3,
    LoadOk = 4,
    Tokenize = 5,
    Tokens = 6,
    Detokenize = 7,
    Text = 8,
    Embed = 9,
    Tensor = 10,
    OpenSession = 11,
    Ok = 12,
    Forward = 13,
    Logits = 15,
    LogitsOk = 16,
    CloseSession = 17,
    Stats = 19,
    StatsOk = 20,
    Shutdown = 21,
    ForwardBatch = 23,
    TensorBatch = 24,
    OpenSessionRange = 25,
    Error = 255,
};

enum class ErrorCode : uint32_t {
    BadFrame = 1,
    BadState = 2,
    BadArg = 3,
    NotSupported = 4,
    Budget = 5,
    Internal = 6,
    Io = 7,
};

const char* error_code_name(ErrorCode c);

// ---------------------------------------------------------------- header --

struct Header {
    uint16_t version = 0;
    uint16_t type = 0;
    uint64_t request_id = 0;
    uint32_t payload_len = 0;
    uint32_t reserved = 0;
};

enum class HeaderStatus { Ok, BadMagic, BadVersion, BadReserved, TooLong };

// Decodes the 24 header bytes. `out` is filled even when the status is not
// Ok (so the BAD_FRAME reply can echo the request id).
HeaderStatus parse_header(std::span<const uint8_t, kHeaderSize> bytes, uint32_t max_frame,
                          Header& out);
const char* header_status_message(HeaderStatus s);

// ---------------------------------------------------------------- values --

using SessionId = std::array<uint8_t, 16>;

enum class DType : uint8_t { F32 = 0, F16 = 1 };

inline size_t dtype_size(DType d) { return d == DType::F32 ? 4 : 2; }

// A tensor payload. `data` points into the request payload (little-endian
// f32 or f16 elements, n_tokens * n_embd of them, row-major).
struct TensorView {
    DType dtype = DType::F32;
    uint32_t n_tokens = 0;
    uint32_t n_embd = 0;
    std::span<const uint8_t> data;

    size_t n_elements() const { return size_t(n_tokens) * n_embd; }
    // Converts element i to float (handles f16 and unaligned storage).
    float get(size_t i) const;
    void to_f32(float* dst) const;
};

// ------------------------------------------------------------- requests --

struct HelloReq {};
struct LoadReq {
    uint8_t mode = 0;  // 0 head, 1 blocks
    uint32_t layer_start = 0;
    uint32_t layer_end = 0;
    uint32_t n_ctx_max = 0;
    uint32_t n_threads = 0;
    uint32_t max_sessions = 0;
    uint64_t kv_budget_bytes = 0;
    std::string model_path;
};
struct TokenizeReq {
    bool add_bos = false;
    bool parse_special = false;
    std::string_view text;
};
struct DetokenizeReq {
    std::vector<int32_t> tokens;
};
struct EmbedReq {
    std::vector<int32_t> tokens;
};
struct OpenSessionReq {
    SessionId session{};
    uint32_t n_ctx = 0;
};
// OPEN_SESSION for model layers [layer_start, layer_end) of the loaded ones.
struct OpenSessionRangeReq {
    SessionId session{};
    uint32_t n_ctx = 0;
    uint32_t layer_start = 0;
    uint32_t layer_end = 0;
};
struct ForwardReq {
    SessionId session{};
    uint32_t pos = 0;
    TensorView tensor;
};
struct ForwardBatchReq {
    std::vector<ForwardReq> entries;  // 1..kMaxBatchEntries
};
struct LogitsReq {
    bool only_last = false;
    TensorView tensor;
};
struct CloseSessionReq {
    SessionId session{};
};
struct StatsReq {};
struct ShutdownReq {};

using Request = std::variant<HelloReq, LoadReq, TokenizeReq, DetokenizeReq, EmbedReq,
                             OpenSessionReq, OpenSessionRangeReq, ForwardReq, ForwardBatchReq, LogitsReq, CloseSessionReq, StatsReq,
                             ShutdownReq>;

struct ParseError {
    ErrorCode code = ErrorCode::BadArg;
    std::string message;
};

using ParseResult = std::variant<Request, ParseError>;

// Decodes a request payload. Unknown or engine->host types yield
// NOT_SUPPORTED; malformed payloads yield BAD_ARG. Payload views returned
// (TokenizeReq::text, TensorView::data) alias `payload`.
ParseResult parse_request(uint16_t type, std::span<const uint8_t> payload);

// Strict UTF-8 validation (no overlongs, no surrogates, <= U+10FFFF).
bool valid_utf8(std::string_view s);

// IEEE half <-> float, round-to-nearest-even.
float f16_to_f32(uint16_t h);
uint16_t f32_to_f16(float f);
inline bool f16_is_finite(uint16_t h) { return (h & 0x7C00u) != 0x7C00u; }

// ------------------------------------------------------------- responses --

// Builds one response frame in place: header first (length patched by
// finish()), then payload fields.
class FrameWriter {
public:
    FrameWriter(MsgType type, uint64_t request_id);
    void u8(uint8_t v);
    void u16(uint16_t v);
    void u32(uint32_t v);
    void i32(int32_t v);
    void u64(uint64_t v);
    void str(std::string_view s);
    void bytes(std::span<const uint8_t> b);
    void raw(const void* p, size_t n);
    void f32_array(const float* p, size_t n);
    void reserve(size_t payload_bytes);
    size_t payload_size() const { return buf_.size() - kHeaderSize; }
    // Patches payload_len and returns the frame.
    std::vector<uint8_t> finish() &&;

private:
    std::vector<uint8_t> buf_;
};

struct LoadOkInfo {
    std::string arch;
    uint32_t n_layer = 0, n_embd = 0, n_head = 0, n_head_kv = 0, n_ff = 0, n_vocab = 0,
             n_ctx_train = 0;
    int32_t bos = -1, eos = -1;
    uint64_t weights_bytes = 0;
};

std::vector<uint8_t> encode_error(uint64_t request_id, ErrorCode code, std::string_view message);
std::vector<uint8_t> encode_ok(uint64_t request_id);
std::vector<uint8_t> encode_hello_ok(uint64_t request_id, std::string_view engine_version,
                                     std::string_view llama_version,
                                     std::span<const std::string> backends);
std::vector<uint8_t> encode_load_ok(uint64_t request_id, const LoadOkInfo& info);
std::vector<uint8_t> encode_tokens(uint64_t request_id, std::span<const int32_t> tokens);
std::vector<uint8_t> encode_text(uint64_t request_id, std::string_view text);
// Rows of n_embd floats; written as `dtype` (f16 conversion RNE).
std::vector<uint8_t> encode_tensor(uint64_t request_id, DType dtype, uint32_t n_tokens,
                                   uint32_t n_embd, const float* data);
std::vector<uint8_t> encode_logits_ok(uint64_t request_id, uint32_t n_rows, uint32_t n_vocab,
                                      const float* data);
// One TENSOR_BATCH entry: an error (code != 0) or rows of n_embd floats.
struct BatchResult {
    ErrorCode code{};  // value 0 = ok
    std::string message;
    DType dtype = DType::F32;
    uint32_t n_tokens = 0;
    uint32_t n_embd = 0;
    std::vector<float> data;
    bool ok() const { return static_cast<uint32_t>(code) == 0; }
};
// Error messages (ERROR, TENSOR_BATCH entries) are cut to this many bytes.
inline constexpr size_t kMaxErrorMessage = 1024;
std::vector<uint8_t> encode_tensor_batch(uint64_t request_id, std::span<const BatchResult> results);
std::vector<uint8_t> encode_stats_ok(uint64_t request_id, uint32_t sessions,
                                     uint64_t kv_bytes_used, uint64_t kv_bytes_budget,
                                     uint64_t requests_served);

// Payload sizes, for checking the max-frame limit before computing.
inline uint64_t tensor_payload_size(DType d, uint64_t n_tokens, uint64_t n_embd) {
    return 12 + n_tokens * n_embd * dtype_size(d);
}
inline uint64_t logits_payload_size(uint64_t n_rows, uint64_t n_vocab) {
    return 8 + n_rows * n_vocab * 4;
}

}  // namespace cs::proto
