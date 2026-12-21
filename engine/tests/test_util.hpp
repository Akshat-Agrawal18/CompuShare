// Tiny self-contained test harness + an in-process protocol client that
// drives cs::Engine with encoded frames (same bytes as the pipe).
#pragma once

#include <cmath>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <functional>
#include <span>
#include <stdexcept>
#include <string>
#include <utility>
#include <vector>

#include "engine.hpp"
#include "log.hpp"
#include "protocol.hpp"

namespace cstest {

struct TestCase {
    const char* name;
    void (*fn)();
};

inline std::vector<TestCase>& registry() {
    static std::vector<TestCase> r;
    return r;
}

struct Registrar {
    Registrar(const char* n, void (*f)()) { registry().push_back({n, f}); }
};

struct CheckFailure : std::runtime_error {
    using std::runtime_error::runtime_error;
};

inline int run_all(int argc, char** argv) {
    cs::log::set_level(std::getenv("CS_TEST_VERBOSE") ? cs::log::Level::Debug : cs::log::Level::Error);
    cs::log::install_library_hooks();
    int failed = 0, ran = 0;
    for (const auto& t : registry()) {
        if (argc > 1 && std::strstr(t.name, argv[1]) == nullptr) continue;
        ++ran;
        try {
            t.fn();
            std::printf("[ OK ] %s\n", t.name);
        } catch (const std::exception& e) {
            ++failed;
            std::printf("[FAIL] %s: %s\n", t.name, e.what());
        }
        std::fflush(stdout);
    }
    std::printf("%d/%d passed\n", ran - failed, ran);
    return failed == 0 && ran > 0 ? 0 : 1;
}

inline std::string models_dir() {
    const char* d = std::getenv("CS_TEST_MODELS");
    if (d == nullptr) throw CheckFailure("CS_TEST_MODELS not set");
    return d;
}
inline std::string model(const std::string& name) { return models_dir() + "/" + name; }

}  // namespace cstest

#define CS_STR2(x) #x
#define CS_STR(x) CS_STR2(x)
#define TEST(name)                                                    \
    static void name();                                               \
    static ::cstest::Registrar reg_##name(#name, name);               \
    static void name()
#define CHECK(cond)                                                                       \
    do {                                                                                  \
        if (!(cond))                                                                      \
            throw ::cstest::CheckFailure(std::string(__FILE__ ":" CS_STR(__LINE__) ": ") + \
                                         #cond);                                          \
    } while (0)
#define CHECK_MSG(cond, msg)                                                              \
    do {                                                                                  \
        if (!(cond))                                                                      \
            throw ::cstest::CheckFailure(std::string(__FILE__ ":" CS_STR(__LINE__) ": ") + \
                                         #cond + " -- " + (msg));                          \
    } while (0)

namespace cstest {

using cs::proto::ErrorCode;
using cs::proto::MsgType;

// Payload builder for requests.
class Payload {
public:
    Payload& u8(uint8_t v) { return raw(&v, 1); }
    Payload& u32(uint32_t v) { return raw(&v, 4); }
    Payload& i32(int32_t v) { return raw(&v, 4); }
    Payload& u64(uint64_t v) { return raw(&v, 8); }
    Payload& str(const std::string& s) {
        u32(static_cast<uint32_t>(s.size()));
        return raw(s.data(), s.size());
    }
    Payload& raw(const void* p, size_t n) {
        if (n == 0) return *this;
        const size_t old = b_.size();
        b_.resize(old + n);
        std::memcpy(b_.data() + old, p, n);
        return *this;
    }
    Payload& tensor_f32(const std::vector<float>& x, uint32_t n_tokens, uint32_t n_embd) {
        u8(0).u8(0).u8(0).u8(0).u32(n_tokens).u32(n_embd);
        return raw(x.data(), x.size() * 4);
    }
    Payload& tensor_f16(const std::vector<float>& x, uint32_t n_tokens, uint32_t n_embd) {
        u8(1).u8(0).u8(0).u8(0).u32(n_tokens).u32(n_embd);
        for (float f : x) {
            const uint16_t h = cs::proto::f32_to_f16(f);
            raw(&h, 2);
        }
        return *this;
    }
    Payload& session(const cs::proto::SessionId& s) { return raw(s.data(), s.size()); }
    const std::vector<uint8_t>& bytes() const { return b_; }

private:
    std::vector<uint8_t> b_;
};

struct Response {
    uint16_t type = 0;
    uint64_t id = 0;
    std::vector<uint8_t> payload;
    bool is_error() const { return type == static_cast<uint16_t>(MsgType::Error); }
    uint32_t error_code() const {
        uint32_t c = 0;
        if (payload.size() >= 4) std::memcpy(&c, payload.data(), 4);
        return c;
    }
    std::string error_message() const {
        if (payload.size() < 8) return {};
        return std::string(reinterpret_cast<const char*>(payload.data() + 8), payload.size() - 8);
    }
    template <typename T>
    T at(size_t off) const {
        if (off + sizeof(T) > payload.size()) throw CheckFailure("response too short");
        T v;
        std::memcpy(&v, payload.data() + off, sizeof(T));
        return v;
    }
};

inline cs::proto::SessionId sid(uint8_t tag) {
    cs::proto::SessionId s{};
    s.fill(tag);
    return s;
}

// In-process client: encodes frames, runs cs::Engine::handle, decodes.
class Client {
public:
    // cpu_only defaults to true so tests compare CPU kernels with CPU kernels
    // on machines that also have a GPU backend (Metal on macOS).
    explicit Client(uint32_t max_frame = cs::proto::kDefaultMaxFrame, bool cpu_only = true)
        : engine_(max_frame, cpu_only) {}

    Response call(MsgType t, const Payload& p) { return call_raw(static_cast<uint16_t>(t), p.bytes()); }
    Response call(MsgType t) { return call_raw(static_cast<uint16_t>(t), {}); }

    Response call_raw(uint16_t type, const std::vector<uint8_t>& payload) {
        cs::proto::Header h;
        h.version = 1;
        h.type = type;
        h.request_id = ++next_id_;
        h.payload_len = static_cast<uint32_t>(payload.size());
        auto out = engine_.handle(h, payload);
        last_outcome_shutdown_ = out.shutdown;
        // Decode with the real header parser.
        CHECK(out.response.size() >= cs::proto::kHeaderSize);
        cs::proto::Header rh;
        const auto st = cs::proto::parse_header(
            std::span<const uint8_t, 24>(out.response.data(), 24), 0xFFFFFFFFu, rh);
        CHECK(st == cs::proto::HeaderStatus::Ok);
        CHECK(rh.request_id == h.request_id);
        CHECK(rh.payload_len == out.response.size() - 24);
        Response r;
        r.type = rh.type;
        r.id = rh.request_id;
        r.payload.assign(out.response.begin() + 24, out.response.end());
        CHECK(r.is_error() == out.is_error);
        return r;
    }

    Response ok(MsgType t, const Payload& p, MsgType expect) {
        Response r = call(t, p);
        CHECK_MSG(!r.is_error(), r.error_message());
        CHECK(r.type == static_cast<uint16_t>(expect));
        return r;
    }

    void hello() { ok(MsgType::Hello, Payload{}, MsgType::HelloOk); }

    static Payload load_payload(const std::string& path, uint8_t mode, uint32_t ls, uint32_t le,
                                uint32_t n_ctx_max = 256, uint32_t max_sessions = 8,
                                uint64_t budget = uint64_t(1) << 30, uint32_t n_threads = 2) {
        Payload p;
        p.u8(mode).u8(0).u8(0).u8(0).u32(ls).u32(le).u32(n_ctx_max).u32(n_threads)
            .u32(max_sessions).u64(budget).str(path);
        return p;
    }

    // Returns n_embd.
    uint32_t load(const std::string& path, uint8_t mode, uint32_t ls = 0, uint32_t le = 0,
                  uint32_t n_ctx_max = 256, uint32_t max_sessions = 8,
                  uint64_t budget = uint64_t(1) << 30) {
        Response r = ok(MsgType::Load, load_payload(path, mode, ls, le, n_ctx_max, max_sessions, budget),
                        MsgType::LoadOk);
        const uint32_t arch_len = r.at<uint32_t>(0);
        n_embd_ = r.at<uint32_t>(4 + arch_len + 4);
        n_vocab_ = r.at<uint32_t>(4 + arch_len + 20);
        return n_embd_;
    }

    void open(const cs::proto::SessionId& s, uint32_t n_ctx) {
        Payload p;
        p.session(s).u32(n_ctx);
        ok(MsgType::OpenSession, p, MsgType::Ok);
    }

    static Payload open_range_payload(const cs::proto::SessionId& s, uint32_t n_ctx, uint32_t ls,
                                      uint32_t le) {
        Payload p;
        p.session(s).u32(n_ctx).u32(ls).u32(le);
        return p;
    }

    // A session over model layers [ls, le) of the loaded ones.
    void open_range(const cs::proto::SessionId& s, uint32_t n_ctx, uint32_t ls, uint32_t le) {
        ok(MsgType::OpenSessionRange, open_range_payload(s, n_ctx, ls, le), MsgType::Ok);
    }

    Response forward_raw(const cs::proto::SessionId& s, uint32_t pos, const std::vector<float>& x,
                         bool f16 = false) {
        const auto n = static_cast<uint32_t>(x.size() / n_embd_);
        Payload p;
        p.session(s).u32(pos);
        if (f16) p.tensor_f16(x, n, n_embd_);
        else p.tensor_f32(x, n, n_embd_);
        return call(MsgType::Forward, p);
    }

    std::vector<float> forward(const cs::proto::SessionId& s, uint32_t pos,
                               const std::vector<float>& x, bool f16 = false) {
        Response r = forward_raw(s, pos, x, f16);
        CHECK_MSG(!r.is_error(), r.error_message());
        return tensor_of(r);
    }

    struct BatchEntry {
        cs::proto::SessionId s{};
        uint32_t pos = 0;
        std::vector<float> x;
        bool f16 = false;
        uint32_t n_embd = 0;  // 0 = the model's
    };
    struct BatchOut {
        uint32_t code = 0;
        std::string message;
        std::vector<float> y;
    };

    Response forward_batch_raw(const std::vector<BatchEntry>& es) {
        Payload p;
        p.u32(static_cast<uint32_t>(es.size()));
        for (const auto& e : es) {
            const uint32_t ne = e.n_embd != 0 ? e.n_embd : n_embd_;
            const auto n = static_cast<uint32_t>(e.x.size() / ne);
            p.session(e.s).u32(e.pos);
            if (e.f16) p.tensor_f16(e.x, n, ne);
            else p.tensor_f32(e.x, n, ne);
        }
        return call(MsgType::ForwardBatch, p);
    }

    // Decodes TENSOR_BATCH strictly.
    std::vector<BatchOut> forward_batch(const std::vector<BatchEntry>& es) {
        Response r = forward_batch_raw(es);
        CHECK_MSG(!r.is_error(), r.error_message());
        CHECK(r.type == static_cast<uint16_t>(MsgType::TensorBatch));
        const uint32_t n = r.at<uint32_t>(0);
        CHECK(n == es.size());
        size_t off = 4;
        std::vector<BatchOut> out(n);
        for (uint32_t i = 0; i < n; ++i) {
            out[i].code = r.at<uint32_t>(off);
            off += 4;
            if (out[i].code != 0) {
                const uint32_t len = r.at<uint32_t>(off);
                CHECK(off + 4 + len <= r.payload.size());
                out[i].message.assign(reinterpret_cast<const char*>(r.payload.data() + off + 4), len);
                off += 4 + len;
                continue;
            }
            const uint8_t dtype = r.payload.at(off);
            CHECK(r.payload.at(off + 1) == 0 && r.payload.at(off + 2) == 0 && r.payload.at(off + 3) == 0);
            const uint32_t nt = r.at<uint32_t>(off + 4);
            const uint32_t ne = r.at<uint32_t>(off + 8);
            CHECK(nt * ne == es[i].x.size() && (dtype == 1) == es[i].f16);
            off += 12;
            out[i].y.resize(size_t(nt) * ne);
            for (size_t j = 0; j < out[i].y.size(); ++j) {
                if (dtype == 0) {
                    out[i].y[j] = r.at<float>(off);
                    off += 4;
                } else {
                    out[i].y[j] = cs::proto::f16_to_f32(r.at<uint16_t>(off));
                    off += 2;
                }
            }
        }
        CHECK(off == r.payload.size());
        return out;
    }

    std::vector<float> embed(const std::vector<int32_t>& ids) {
        Payload p;
        p.u32(static_cast<uint32_t>(ids.size()));
        for (int32_t t : ids) p.i32(t);
        return tensor_of(ok(MsgType::Embed, p, MsgType::Tensor));
    }

    std::vector<float> logits(const std::vector<float>& x, bool only_last = false) {
        Payload p;
        p.u8(only_last ? 1 : 0).u8(0).u8(0).u8(0);
        p.tensor_f32(x, static_cast<uint32_t>(x.size() / n_embd_), n_embd_);
        Response r = ok(MsgType::Logits, p, MsgType::LogitsOk);
        const uint32_t rows = r.at<uint32_t>(0);
        const uint32_t vocab = r.at<uint32_t>(4);
        CHECK(r.payload.size() == 8 + size_t(rows) * vocab * 4);
        std::vector<float> out(size_t(rows) * vocab);
        std::memcpy(out.data(), r.payload.data() + 8, out.size() * 4);
        return out;
    }

    std::vector<int32_t> tokenize(const std::string& text, bool add_bos = true) {
        Payload p;
        p.u8(add_bos ? 1 : 0).u8(0).u8(0).u8(0).str(text);
        Response r = ok(MsgType::Tokenize, p, MsgType::Tokens);
        const uint32_t n = r.at<uint32_t>(0);
        CHECK(r.payload.size() == 4 + size_t(n) * 4);
        std::vector<int32_t> out(n);
        std::memcpy(out.data(), r.payload.data() + 4, size_t(n) * 4);
        return out;
    }

    static std::vector<float> tensor_of(const Response& r) {
        CHECK(r.type == static_cast<uint16_t>(MsgType::Tensor));
        const uint8_t dtype = r.payload.at(0);
        const uint32_t n_tokens = r.at<uint32_t>(4);
        const uint32_t n_embd = r.at<uint32_t>(8);
        const size_t n = size_t(n_tokens) * n_embd;
        std::vector<float> out(n);
        if (dtype == 0) {
            CHECK(r.payload.size() == 12 + n * 4);
            std::memcpy(out.data(), r.payload.data() + 12, n * 4);
        } else {
            CHECK(r.payload.size() == 12 + n * 2);
            for (size_t i = 0; i < n; ++i) {
                uint16_t h;
                std::memcpy(&h, r.payload.data() + 12 + i * 2, 2);
                out[i] = cs::proto::f16_to_f32(h);
            }
        }
        return out;
    }

    uint32_t n_embd() const { return n_embd_; }
    uint32_t n_vocab() const { return n_vocab_; }
    bool last_shutdown() const { return last_outcome_shutdown_; }
    cs::Engine& engine() { return engine_; }

private:
    cs::Engine engine_;
    uint64_t next_id_ = 0;
    uint32_t n_embd_ = 0;
    uint32_t n_vocab_ = 0;
    bool last_outcome_shutdown_ = false;
};

inline float max_abs_diff(const std::vector<float>& a, const std::vector<float>& b) {
    if (a.size() != b.size()) throw CheckFailure("size mismatch");
    float m = 0;
    for (size_t i = 0; i < a.size(); ++i) m = std::max(m, std::fabs(a[i] - b[i]));
    return m;
}
inline float max_abs(const std::vector<float>& a) {
    float m = 0;
    for (float v : a) m = std::max(m, std::fabs(v));
    return m;
}

inline std::vector<float> rows(const std::vector<float>& x, size_t n_embd, size_t start, size_t n) {
    return std::vector<float>(x.begin() + static_cast<std::ptrdiff_t>(start * n_embd),
                              x.begin() + static_cast<std::ptrdiff_t>((start + n) * n_embd));
}

inline std::vector<float> random_hidden(size_t n_tokens, size_t n_embd, uint32_t seed) {
    std::vector<float> x(n_tokens * n_embd);
    uint64_t s = 0x9E3779B97F4A7C15ull ^ seed;
    for (float& v : x) {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        v = static_cast<float>(static_cast<double>(s % 20001) / 10000.0 - 1.0);
    }
    return x;
}

}  // namespace cstest
