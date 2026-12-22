#include "protocol.hpp"

#include <bit>
#include <cmath>
#include <cstring>
#include <limits>

namespace cs::proto {

static_assert(std::endian::native == std::endian::little,
              "the engine assumes a little-endian host");

const char* error_code_name(ErrorCode c) {
    switch (c) {
        case ErrorCode::BadFrame: return "BAD_FRAME";
        case ErrorCode::BadState: return "BAD_STATE";
        case ErrorCode::BadArg: return "BAD_ARG";
        case ErrorCode::NotSupported: return "NOT_SUPPORTED";
        case ErrorCode::Budget: return "BUDGET";
        case ErrorCode::Internal: return "INTERNAL";
        case ErrorCode::Io: return "IO";
    }
    return "UNKNOWN";
}

namespace {

template <typename T>
T load_le(const uint8_t* p) {
    T v;
    std::memcpy(&v, p, sizeof(T));
    return v;
}

// Bounds-checked little-endian cursor over a payload.
class Reader {
public:
    explicit Reader(std::span<const uint8_t> b) : b_(b) {}
    size_t remaining() const { return b_.size() - off_; }
    bool at_end() const { return off_ == b_.size(); }

    template <typename T>
    bool get(T& out) {
        if (remaining() < sizeof(T)) return false;
        out = load_le<T>(b_.data() + off_);
        off_ += sizeof(T);
        return true;
    }
    bool take(size_t n, std::span<const uint8_t>& out) {
        if (remaining() < n) return false;
        out = b_.subspan(off_, n);
        off_ += n;
        return true;
    }
    // Consumes n bytes; false if truncated or any byte is non-zero.
    bool zeros(size_t n) {
        std::span<const uint8_t> s;
        if (!take(n, s)) return false;
        for (uint8_t c : s)
            if (c != 0) return false;
        return true;
    }

private:
    std::span<const uint8_t> b_;
    size_t off_ = 0;
};

ParseError bad(std::string m) { return ParseError{ErrorCode::BadArg, std::move(m)}; }

bool read_str(Reader& r, uint64_t max_len, std::string_view& out, ParseError& err,
              const char* what) {
    uint32_t len = 0;
    if (!r.get(len)) {
        err = bad(std::string(what) + ": truncated length");
        return false;
    }
    if (len > max_len) {
        err = bad(std::string(what) + ": string too long");
        return false;
    }
    std::span<const uint8_t> s;
    if (!r.take(len, s)) {
        err = bad(std::string(what) + ": truncated string");
        return false;
    }
    out = std::string_view(reinterpret_cast<const char*>(s.data()), s.size());
    if (!valid_utf8(out)) {
        err = bad(std::string(what) + ": invalid UTF-8");
        return false;
    }
    return true;
}

bool read_session(Reader& r, SessionId& out) {
    std::span<const uint8_t> s;
    if (!r.take(out.size(), s)) return false;
    std::memcpy(out.data(), s.data(), out.size());
    return true;
}

// `exact`: the tensor must end at the end of the payload (FORWARD,
// LOGITS); otherwise it is followed by more entries (FORWARD_BATCH).
bool read_tensor(Reader& r, TensorView& t, ParseError& err, bool exact = true) {
    uint8_t dtype = 0;
    if (!r.get(dtype)) {
        err = bad("tensor: truncated header");
        return false;
    }
    if (dtype > 1) {
        err = bad("tensor: unknown dtype " + std::to_string(dtype));
        return false;
    }
    if (r.remaining() < 3) {
        err = bad("tensor: truncated header");
        return false;
    }
    if (!r.zeros(3)) {
        err = bad("tensor: pad must be 0");
        return false;
    }
    if (!r.get(t.n_tokens) || !r.get(t.n_embd)) {
        err = bad("tensor: truncated header");
        return false;
    }
    if (t.n_tokens == 0) {
        err = bad("tensor: n_tokens must be >= 1");
        return false;
    }
    if (t.n_embd == 0) {
        err = bad("tensor: n_embd must be >= 1");
        return false;
    }
    t.dtype = static_cast<DType>(dtype);
    // Bound the element count first: the byte count can wrap 64 bits.
    const uint64_t n_elem = uint64_t(t.n_tokens) * t.n_embd;
    const uint64_t n_bytes = n_elem * dtype_size(t.dtype);
    if (n_elem > r.remaining() / dtype_size(t.dtype) || (exact && n_bytes != r.remaining())) {
        err = bad("tensor: data size does not match n_tokens * n_embd");
        return false;
    }
    std::span<const uint8_t> data;
    r.take(static_cast<size_t>(n_bytes), data);
    t.data = data;
    const size_t n = t.n_elements();
    if (t.dtype == DType::F32) {
        for (size_t i = 0; i < n; ++i) {
            const uint32_t bits = load_le<uint32_t>(data.data() + i * 4);
            if ((bits & 0x7F800000u) == 0x7F800000u) {
                err = bad("tensor: non-finite value at element " + std::to_string(i));
                return false;
            }
        }
    } else {
        for (size_t i = 0; i < n; ++i) {
            if (!f16_is_finite(load_le<uint16_t>(data.data() + i * 2))) {
                err = bad("tensor: non-finite value at element " + std::to_string(i));
                return false;
            }
        }
    }
    return true;
}

bool read_token_list(Reader& r, std::vector<int32_t>& out, ParseError& err) {
    uint32_t n = 0;
    if (!r.get(n)) {
        err = bad("truncated token count");
        return false;
    }
    if (uint64_t(n) * 4 != r.remaining()) {
        err = bad("token count does not match payload size");
        return false;
    }
    out.resize(n);
    for (uint32_t i = 0; i < n; ++i) r.get(out[i]);
    return true;
}

bool read_flag(Reader& r, bool& out) {
    uint8_t v = 0;
    if (!r.get(v) || v > 1) return false;
    out = v == 1;
    return true;
}

}  // namespace

// -------------------------------------------------------------- header --

HeaderStatus parse_header(std::span<const uint8_t, kHeaderSize> b, uint32_t max_frame,
                          Header& out) {
    const uint32_t magic = load_le<uint32_t>(b.data());
    out.version = load_le<uint16_t>(b.data() + 4);
    out.type = load_le<uint16_t>(b.data() + 6);
    out.request_id = load_le<uint64_t>(b.data() + 8);
    out.payload_len = load_le<uint32_t>(b.data() + 16);
    out.reserved = load_le<uint32_t>(b.data() + 20);
    if (magic != kMagic) return HeaderStatus::BadMagic;
    if (out.version != kVersion) return HeaderStatus::BadVersion;
    if (out.reserved != 0) return HeaderStatus::BadReserved;
    if (out.payload_len > max_frame) return HeaderStatus::TooLong;
    return HeaderStatus::Ok;
}

const char* header_status_message(HeaderStatus s) {
    switch (s) {
        case HeaderStatus::Ok: return "ok";
        case HeaderStatus::BadMagic: return "bad magic";
        case HeaderStatus::BadVersion: return "unsupported protocol version";
        case HeaderStatus::BadReserved: return "reserved field must be 0";
        case HeaderStatus::TooLong: return "payload_len exceeds max-frame";
    }
    return "unknown";
}

// ------------------------------------------------------------ requests --

ParseResult parse_request(uint16_t type, std::span<const uint8_t> payload) {
    Reader r(payload);
    ParseError err;
    const auto trailing = []() -> ParseResult { return bad("trailing bytes after payload"); };

    switch (static_cast<MsgType>(type)) {
        case MsgType::Hello:
            if (!r.at_end()) return trailing();
            return Request{HelloReq{}};

        case MsgType::Load: {
            LoadReq q;
            if (!r.get(q.mode)) return bad("LOAD: truncated");
            if (q.mode > 1) return bad("LOAD: mode must be 0 (head) or 1 (blocks)");
            if (r.remaining() < 3) return bad("LOAD: truncated");
            if (!r.zeros(3)) return bad("LOAD: pad must be 0");
            if (!r.get(q.layer_start) || !r.get(q.layer_end) || !r.get(q.n_ctx_max) ||
                !r.get(q.n_threads) || !r.get(q.max_sessions) || !r.get(q.kv_budget_bytes))
                return bad("LOAD: truncated");
            std::string_view path;
            if (!read_str(r, kMaxStr, path, err, "LOAD model_path")) return err;
            if (!r.at_end()) return trailing();
            if (path.empty()) return bad("LOAD: model_path is empty");
            if (path.find('\0') != std::string_view::npos)
                return bad("LOAD: model_path contains NUL");
            q.model_path.assign(path);
            return Request{std::move(q)};
        }

        case MsgType::Tokenize: {
            TokenizeReq q;
            if (!read_flag(r, q.add_bos)) return bad("TOKENIZE: add_bos must be 0 or 1");
            if (!read_flag(r, q.parse_special))
                return bad("TOKENIZE: parse_special must be 0 or 1");
            if (r.remaining() < 2) return bad("TOKENIZE: truncated");
            if (!r.zeros(2)) return bad("TOKENIZE: pad must be 0");
            if (!read_str(r, std::numeric_limits<uint32_t>::max(), q.text, err, "TOKENIZE text"))
                return err;
            if (!r.at_end()) return trailing();
            return Request{q};
        }

        case MsgType::Detokenize: {
            DetokenizeReq q;
            if (!read_token_list(r, q.tokens, err)) return err;
            return Request{std::move(q)};
        }

        case MsgType::Embed: {
            EmbedReq q;
            if (!read_token_list(r, q.tokens, err)) return err;
            if (q.tokens.empty()) return bad("EMBED: n must be >= 1");
            return Request{std::move(q)};
        }

        case MsgType::OpenSession: {
            OpenSessionReq q;
            if (!read_session(r, q.session) || !r.get(q.n_ctx))
                return bad("OPEN_SESSION: truncated");
            if (!r.at_end()) return trailing();
            if (q.n_ctx == 0) return bad("OPEN_SESSION: n_ctx must be >= 1");
            return Request{q};
        }

        case MsgType::OpenSessionRange: {
            OpenSessionRangeReq q;
            if (!read_session(r, q.session) || !r.get(q.n_ctx) || !r.get(q.layer_start) ||
                !r.get(q.layer_end))
                return bad("OPEN_SESSION_RANGE: truncated");
            if (!r.at_end()) return trailing();
            if (q.n_ctx == 0) return bad("OPEN_SESSION_RANGE: n_ctx must be >= 1");
            if (q.layer_start >= q.layer_end)
                return bad("OPEN_SESSION_RANGE: layer_start must be < layer_end");
            return Request{q};
        }

        case MsgType::Forward: {
            ForwardReq q;
            if (!read_session(r, q.session) || !r.get(q.pos)) return bad("FORWARD: truncated");
            if (!read_tensor(r, q.tensor, err)) return err;
            return Request{q};
        }

        case MsgType::ForwardBatch: {
            ForwardBatchReq q;
            uint32_t n = 0;
            if (!r.get(n)) return bad("FORWARD_BATCH: truncated");
            if (n == 0 || n > kMaxBatchEntries) {
                return bad("FORWARD_BATCH: n_entries must be in 1.." +
                           std::to_string(kMaxBatchEntries));
            }
            q.entries.resize(n);
            for (uint32_t i = 0; i < n; ++i) {
                ForwardReq& e = q.entries[i];
                if (!read_session(r, e.session) || !r.get(e.pos))
                    return bad("FORWARD_BATCH: truncated entry " + std::to_string(i));
                if (!read_tensor(r, e.tensor, err, false)) {
                    err.message = "FORWARD_BATCH entry " + std::to_string(i) + ": " + err.message;
                    return err;
                }
            }
            if (!r.at_end()) return trailing();
            return Request{std::move(q)};
        }

        case MsgType::Logits: {
            LogitsReq q;
            if (!read_flag(r, q.only_last)) return bad("LOGITS: only_last must be 0 or 1");
            if (r.remaining() < 3) return bad("LOGITS: truncated");
            if (!r.zeros(3)) return bad("LOGITS: pad must be 0");
            if (!read_tensor(r, q.tensor, err)) return err;
            return Request{q};
        }

        case MsgType::CloseSession: {
            CloseSessionReq q;
            if (!read_session(r, q.session)) return bad("CLOSE_SESSION: truncated");
            if (!r.at_end()) return trailing();
            return Request{q};
        }

        case MsgType::Stats:
            if (!r.at_end()) return trailing();
            return Request{StatsReq{}};

        case MsgType::Shutdown:
            if (!r.at_end()) return trailing();
            return Request{ShutdownReq{}};

        default:
            break;
    }
    return ParseError{ErrorCode::NotSupported, "unknown message type " + std::to_string(type)};
}

// --------------------------------------------------------------- utf-8 --

bool valid_utf8(std::string_view s) {
    const auto* p = reinterpret_cast<const uint8_t*>(s.data());
    const size_t n = s.size();
    size_t i = 0;
    while (i < n) {
        const uint8_t c = p[i];
        if (c < 0x80) {
            ++i;
            continue;
        }
        size_t len = 0;
        uint32_t cp = 0;
        uint32_t min = 0;
        if ((c & 0xE0) == 0xC0) {
            len = 2;
            cp = c & 0x1Fu;
            min = 0x80;
        } else if ((c & 0xF0) == 0xE0) {
            len = 3;
            cp = c & 0x0Fu;
            min = 0x800;
        } else if ((c & 0xF8) == 0xF0) {
            len = 4;
            cp = c & 0x07u;
            min = 0x10000;
        } else {
            return false;
        }
        if (n - i < len) return false;
        for (size_t k = 1; k < len; ++k) {
            const uint8_t cc = p[i + k];
            if ((cc & 0xC0) != 0x80) return false;
            cp = (cp << 6) | (cc & 0x3Fu);
        }
        if (cp < min || cp > 0x10FFFF || (cp >= 0xD800 && cp <= 0xDFFF)) return false;
        i += len;
    }
    return true;
}

// ----------------------------------------------------------------- f16 --

float f16_to_f32(uint16_t h) {
    const uint32_t sign = uint32_t(h & 0x8000u) << 16;
    const uint32_t exp = (h >> 10) & 0x1Fu;
    uint32_t mant = h & 0x3FFu;
    uint32_t bits = 0;
    if (exp == 0) {
        if (mant == 0) {
            bits = sign;
        } else {  // subnormal: normalise
            uint32_t e = 0;
            while ((mant & 0x400u) == 0) {
                mant <<= 1;
                ++e;
            }
            mant &= 0x3FFu;
            bits = sign | ((127u - 15u + 1u - e) << 23) | (mant << 13);
        }
    } else if (exp == 0x1F) {
        bits = sign | 0x7F800000u | (mant << 13);
    } else {
        bits = sign | ((exp + (127u - 15u)) << 23) | (mant << 13);
    }
    return std::bit_cast<float>(bits);
}

uint16_t f32_to_f16(float f) {
    const uint32_t x = std::bit_cast<uint32_t>(f);
    const auto sign = static_cast<uint16_t>((x >> 16) & 0x8000u);
    const uint32_t abs = x & 0x7FFFFFFFu;
    if (abs >= 0x7F800000u) {  // Inf / NaN
        return static_cast<uint16_t>(sign | 0x7C00u | (abs > 0x7F800000u ? 0x200u : 0u));
    }
    if (abs >= 0x477FF000u) {  // rounds to >= 65520 -> Inf
        return static_cast<uint16_t>(sign | 0x7C00u);
    }
    if (abs < 0x38800000u) {  // below 2^-14: half subnormal (unit 2^-24) or zero
        const float scaled = std::bit_cast<float>(abs) * 16777216.0f;  // exact
        const float r = std::nearbyint(scaled);                         // RNE
        return static_cast<uint16_t>(sign | static_cast<uint16_t>(r));
    }
    const uint32_t v = abs - ((127u - 15u) << 23);
    uint32_t h = v >> 13;
    const uint32_t rest = v & 0x1FFFu;
    if (rest > 0x1000u || (rest == 0x1000u && (h & 1u))) ++h;
    return static_cast<uint16_t>(sign | h);
}

float TensorView::get(size_t i) const {
    if (dtype == DType::F32) return load_le<float>(data.data() + i * 4);
    return f16_to_f32(load_le<uint16_t>(data.data() + i * 2));
}

void TensorView::to_f32(float* dst) const {
    const size_t n = n_elements();
    if (dtype == DType::F32) {
        std::memcpy(dst, data.data(), n * 4);
        return;
    }
    for (size_t i = 0; i < n; ++i) dst[i] = f16_to_f32(load_le<uint16_t>(data.data() + i * 2));
}

// ------------------------------------------------------------ responses --

FrameWriter::FrameWriter(MsgType type, uint64_t request_id) {
    buf_.resize(kHeaderSize);
    uint8_t* p = buf_.data();
    const uint32_t magic = kMagic;
    const uint16_t version = kVersion;
    const auto t = static_cast<uint16_t>(type);
    const uint32_t zero = 0;
    std::memcpy(p + 0, &magic, 4);
    std::memcpy(p + 4, &version, 2);
    std::memcpy(p + 6, &t, 2);
    std::memcpy(p + 8, &request_id, 8);
    std::memcpy(p + 16, &zero, 4);
    std::memcpy(p + 20, &zero, 4);
}

void FrameWriter::raw(const void* p, size_t n) {
    if (n == 0) return;
    const auto* b = static_cast<const uint8_t*>(p);
    buf_.insert(buf_.end(), b, b + n);
}
void FrameWriter::u8(uint8_t v) { raw(&v, 1); }
void FrameWriter::u16(uint16_t v) { raw(&v, 2); }
void FrameWriter::u32(uint32_t v) { raw(&v, 4); }
void FrameWriter::i32(int32_t v) { raw(&v, 4); }
void FrameWriter::u64(uint64_t v) { raw(&v, 8); }
void FrameWriter::str(std::string_view s) {
    u32(static_cast<uint32_t>(s.size()));
    raw(s.data(), s.size());
}
void FrameWriter::bytes(std::span<const uint8_t> b) {
    u32(static_cast<uint32_t>(b.size()));
    raw(b.data(), b.size());
}
void FrameWriter::f32_array(const float* p, size_t n) { raw(p, n * sizeof(float)); }
void FrameWriter::reserve(size_t payload_bytes) { buf_.reserve(kHeaderSize + payload_bytes); }

std::vector<uint8_t> FrameWriter::finish() && {
    const auto len = static_cast<uint32_t>(buf_.size() - kHeaderSize);
    std::memcpy(buf_.data() + 16, &len, 4);
    return std::move(buf_);
}

namespace {

// An error message as it goes on the wire: cut to kMaxErrorMessage bytes and,
// if that is not valid UTF-8, with every non-ASCII byte replaced.
std::string wire_message(std::string_view message) {
    std::string m(message.substr(0, kMaxErrorMessage));
    if (!valid_utf8(m)) {
        for (char& c : m)
            if (static_cast<unsigned char>(c) >= 0x80) c = '?';
    }
    return m;
}

}  // namespace

std::vector<uint8_t> encode_error(uint64_t id, ErrorCode code, std::string_view message) {
    FrameWriter w(MsgType::Error, id);
    w.u32(static_cast<uint32_t>(code));
    w.str(wire_message(message));
    return std::move(w).finish();
}

std::vector<uint8_t> encode_ok(uint64_t id) { return FrameWriter(MsgType::Ok, id).finish(); }

std::vector<uint8_t> encode_hello_ok(uint64_t id, std::string_view engine_version,
                                     std::string_view llama_version,
                                     std::span<const std::string> backends) {
    FrameWriter w(MsgType::HelloOk, id);
    w.u16(kVersion);
    w.str(engine_version);
    w.str(llama_version);
    w.u32(static_cast<uint32_t>(backends.size()));
    for (const auto& b : backends) w.str(b);
    return std::move(w).finish();
}

std::vector<uint8_t> encode_load_ok(uint64_t id, const LoadOkInfo& i) {
    FrameWriter w(MsgType::LoadOk, id);
    w.str(i.arch);
    w.u32(i.n_layer);
    w.u32(i.n_embd);
    w.u32(i.n_head);
    w.u32(i.n_head_kv);
    w.u32(i.n_ff);
    w.u32(i.n_vocab);
    w.u32(i.n_ctx_train);
    w.i32(i.bos);
    w.i32(i.eos);
    w.u64(i.weights_bytes);
    return std::move(w).finish();
}

std::vector<uint8_t> encode_tokens(uint64_t id, std::span<const int32_t> tokens) {
    FrameWriter w(MsgType::Tokens, id);
    w.reserve(4 + tokens.size() * 4);
    w.u32(static_cast<uint32_t>(tokens.size()));
    w.raw(tokens.data(), tokens.size() * 4);
    return std::move(w).finish();
}

std::vector<uint8_t> encode_text(uint64_t id, std::string_view text) {
    FrameWriter w(MsgType::Text, id);
    w.reserve(4 + text.size());
    w.u32(static_cast<uint32_t>(text.size()));
    w.raw(text.data(), text.size());
    return std::move(w).finish();
}

std::vector<uint8_t> encode_tensor(uint64_t id, DType dtype, uint32_t n_tokens, uint32_t n_embd,
                                   const float* data) {
    FrameWriter w(MsgType::Tensor, id);
    const size_t n = size_t(n_tokens) * n_embd;
    w.reserve(12 + n * dtype_size(dtype));
    w.u8(static_cast<uint8_t>(dtype));
    w.u8(0);
    w.u8(0);
    w.u8(0);
    w.u32(n_tokens);
    w.u32(n_embd);
    if (dtype == DType::F32) {
        w.f32_array(data, n);
    } else {
        std::vector<uint16_t> h(n);
        for (size_t i = 0; i < n; ++i) h[i] = f32_to_f16(data[i]);
        w.raw(h.data(), n * 2);
    }
    return std::move(w).finish();
}

std::vector<uint8_t> encode_logits_ok(uint64_t id, uint32_t n_rows, uint32_t n_vocab,
                                      const float* data) {
    FrameWriter w(MsgType::LogitsOk, id);
    const size_t n = size_t(n_rows) * n_vocab;
    w.reserve(8 + n * 4);
    w.u32(n_rows);
    w.u32(n_vocab);
    w.f32_array(data, n);
    return std::move(w).finish();
}

std::vector<uint8_t> encode_tensor_batch(uint64_t id, std::span<const BatchResult> results) {
    FrameWriter w(MsgType::TensorBatch, id);
    size_t bytes = 4;
    for (const auto& e : results) bytes += 4 + (e.ok() ? 12 + e.data.size() * dtype_size(e.dtype) : 4 + e.message.size());
    w.reserve(bytes);
    w.u32(static_cast<uint32_t>(results.size()));
    for (const auto& e : results) {
        w.u32(static_cast<uint32_t>(e.code));
        if (!e.ok()) {
            w.str(wire_message(e.message));
            continue;
        }
        w.u8(static_cast<uint8_t>(e.dtype));
        w.u8(0);
        w.u8(0);
        w.u8(0);
        w.u32(e.n_tokens);
        w.u32(e.n_embd);
        if (e.dtype == DType::F32) {
            w.f32_array(e.data.data(), e.data.size());
        } else {
            std::vector<uint16_t> h(e.data.size());
            for (size_t i = 0; i < h.size(); ++i) h[i] = f32_to_f16(e.data[i]);
            w.raw(h.data(), h.size() * 2);
        }
    }
    return std::move(w).finish();
}

std::vector<uint8_t> encode_stats_ok(uint64_t id, uint32_t sessions, uint64_t kv_bytes_used,
                                     uint64_t kv_bytes_budget, uint64_t requests_served) {
    FrameWriter w(MsgType::StatsOk, id);
    w.u32(sessions);
    w.u64(kv_bytes_used);
    w.u64(kv_bytes_budget);
    w.u64(requests_served);
    return std::move(w).finish();
}

}  // namespace cs::proto
