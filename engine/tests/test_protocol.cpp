// Unit tests for the pure frame/payload codec (src/protocol.cpp).
#include <array>
#include <cmath>
#include <limits>

#include "ggml.h"
#include "test_util.hpp"

using namespace cstest;
namespace P = cs::proto;

namespace {

std::array<uint8_t, 24> header(uint32_t magic, uint16_t ver, uint16_t type, uint64_t id,
                               uint32_t len, uint32_t reserved) {
    std::array<uint8_t, 24> h{};
    std::memcpy(h.data(), &magic, 4);
    std::memcpy(h.data() + 4, &ver, 2);
    std::memcpy(h.data() + 6, &type, 2);
    std::memcpy(h.data() + 8, &id, 8);
    std::memcpy(h.data() + 16, &len, 4);
    std::memcpy(h.data() + 20, &reserved, 4);
    return h;
}

P::ParseResult parse(MsgType t, const Payload& p) {
    return P::parse_request(static_cast<uint16_t>(t), p.bytes());
}

bool is_err(const P::ParseResult& r, ErrorCode c) {
    const auto* e = std::get_if<P::ParseError>(&r);
    return e != nullptr && e->code == c;
}

template <typename T>
T req(const P::ParseResult& r) {
    const auto* q = std::get_if<P::Request>(&r);
    if (q == nullptr) throw CheckFailure("parse failed: " + std::get<P::ParseError>(r).message);
    return std::get<T>(*q);
}

}  // namespace

TEST(header_ok_and_fields) {
    auto h = header(P::kMagic, 1, 13, 0x1122334455667788ull, 100, 0);
    P::Header out;
    CHECK(P::parse_header(h, 1000, out) == P::HeaderStatus::Ok);
    CHECK(out.type == 13);
    CHECK(out.request_id == 0x1122334455667788ull);
    CHECK(out.payload_len == 100);
    // "CSE1" bytes
    CHECK(h[0] == 'C' && h[1] == 'S' && h[2] == 'E' && h[3] == '1');
}

TEST(header_rejections) {
    P::Header out;
    CHECK(P::parse_header(header(0x31455344, 1, 1, 7, 0, 0), 100, out) == P::HeaderStatus::BadMagic);
    CHECK(out.request_id == 7);
    CHECK(P::parse_header(header(P::kMagic, 2, 1, 0, 0, 0), 100, out) == P::HeaderStatus::BadVersion);
    CHECK(P::parse_header(header(P::kMagic, 0, 1, 0, 0, 0), 100, out) == P::HeaderStatus::BadVersion);
    CHECK(P::parse_header(header(P::kMagic, 1, 1, 0, 0, 1), 100, out) == P::HeaderStatus::BadReserved);
    CHECK(P::parse_header(header(P::kMagic, 1, 1, 0, 101, 0), 100, out) == P::HeaderStatus::TooLong);
    CHECK(P::parse_header(header(P::kMagic, 1, 1, 0, 100, 0), 100, out) == P::HeaderStatus::Ok);
}

TEST(empty_payload_messages) {
    for (MsgType t : {MsgType::Hello, MsgType::Stats, MsgType::Shutdown}) {
        CHECK(std::holds_alternative<P::Request>(parse(t, Payload{})));
        CHECK(is_err(parse(t, Payload{}.u8(0)), ErrorCode::BadArg));
    }
}

TEST(unknown_and_response_types_not_supported) {
    for (int t : {0, 2, 4, 6, 8, 10, 12, 14, 16, 18, 20, 22, 254, 255, 65535}) {
        CHECK(is_err(P::parse_request(static_cast<uint16_t>(t), {}), ErrorCode::NotSupported));
    }
}

TEST(load_parse) {
    Payload p = Client::load_payload("/m/x.gguf", 1, 2, 4, 128, 3, 999);
    const auto q = req<P::LoadReq>(parse(MsgType::Load, p));
    CHECK(q.mode == 1 && q.layer_start == 2 && q.layer_end == 4 && q.n_ctx_max == 128);
    CHECK(q.max_sessions == 3 && q.kv_budget_bytes == 999 && q.n_threads == 2);
    CHECK(q.model_path == "/m/x.gguf");

    // bad mode
    Payload bad_mode = Client::load_payload("/m", 2, 0, 0);
    CHECK(is_err(parse(MsgType::Load, bad_mode), ErrorCode::BadArg));
    // non-zero pad
    Payload pad;
    pad.u8(0).u8(1).u8(0).u8(0).u32(0).u32(0).u32(1).u32(0).u32(1).u64(0).str("/m");
    CHECK(is_err(parse(MsgType::Load, pad), ErrorCode::BadArg));
    // trailing byte
    Payload tr = Client::load_payload("/m", 0, 0, 0);
    tr.u8(0);
    CHECK(is_err(parse(MsgType::Load, tr), ErrorCode::BadArg));
    // empty path, NUL in path, invalid utf-8
    CHECK(is_err(parse(MsgType::Load, Client::load_payload("", 0, 0, 0)), ErrorCode::BadArg));
    CHECK(is_err(parse(MsgType::Load, Client::load_payload(std::string("a\0b", 3), 0, 0, 0)),
                 ErrorCode::BadArg));
    CHECK(is_err(parse(MsgType::Load, Client::load_payload("\xff\xfe", 0, 0, 0)), ErrorCode::BadArg));
    // every truncation is rejected
    const auto& full = p.bytes();
    for (size_t n = 0; n < full.size(); ++n) {
        std::vector<uint8_t> cut(full.begin(), full.begin() + static_cast<std::ptrdiff_t>(n));
        CHECK(is_err(P::parse_request(3, cut), ErrorCode::BadArg));
    }
}

TEST(load_path_length_limit) {
    std::string big(P::kMaxStr + 1, 'a');
    CHECK(is_err(parse(MsgType::Load, Client::load_payload(big, 0, 0, 0)), ErrorCode::BadArg));
    std::string ok(P::kMaxStr, 'a');
    CHECK(std::holds_alternative<P::Request>(parse(MsgType::Load, Client::load_payload(ok, 0, 0, 0))));
}

TEST(tokenize_parse) {
    Payload p;
    p.u8(1).u8(0).u8(0).u8(0).str("héllo");
    const auto q = req<P::TokenizeReq>(parse(MsgType::Tokenize, p));
    CHECK(q.add_bos && !q.parse_special && q.text == "héllo");
    Payload flag2;
    flag2.u8(2).u8(0).u8(0).u8(0).str("x");
    CHECK(is_err(parse(MsgType::Tokenize, flag2), ErrorCode::BadArg));
    Payload pad;
    pad.u8(0).u8(0).u8(0).u8(9).str("x");
    CHECK(is_err(parse(MsgType::Tokenize, pad), ErrorCode::BadArg));
    Payload bad_utf;
    bad_utf.u8(0).u8(0).u8(0).u8(0).str("\xc3\x28");
    CHECK(is_err(parse(MsgType::Tokenize, bad_utf), ErrorCode::BadArg));
    // TOKENIZE text may exceed the 1 MiB str limit
    std::string big(P::kMaxStr + 10, 'a');
    Payload pb;
    pb.u8(0).u8(0).u8(0).u8(0).str(big);
    CHECK(std::holds_alternative<P::Request>(parse(MsgType::Tokenize, pb)));
}

TEST(token_lists) {
    Payload p;
    p.u32(3).i32(5).i32(-1).i32(7);
    CHECK(req<P::DetokenizeReq>(parse(MsgType::Detokenize, p)).tokens.size() == 3);
    CHECK(req<P::EmbedReq>(parse(MsgType::Embed, p)).tokens[1] == -1);
    Payload zero;
    zero.u32(0);
    CHECK(req<P::DetokenizeReq>(parse(MsgType::Detokenize, zero)).tokens.empty());
    CHECK(is_err(parse(MsgType::Embed, zero), ErrorCode::BadArg));
    Payload shortp;
    shortp.u32(3).i32(1).i32(2);
    CHECK(is_err(parse(MsgType::Embed, shortp), ErrorCode::BadArg));
    Payload huge;
    huge.u32(0xFFFFFFFFu).i32(1);
    CHECK(is_err(parse(MsgType::Detokenize, huge), ErrorCode::BadArg));
}

TEST(session_messages) {
    Payload o;
    o.session(sid(3)).u32(64);
    const auto q = req<P::OpenSessionReq>(parse(MsgType::OpenSession, o));
    CHECK(q.session == sid(3) && q.n_ctx == 64);
    Payload z;
    z.session(sid(3)).u32(0);
    CHECK(is_err(parse(MsgType::OpenSession, z), ErrorCode::BadArg));
    Payload rg;
    rg.session(sid(5)).u32(64).u32(2).u32(7);
    const auto qr = req<P::OpenSessionRangeReq>(parse(MsgType::OpenSessionRange, rg));
    CHECK(qr.session == sid(5) && qr.n_ctx == 64 && qr.layer_start == 2 && qr.layer_end == 7);
    Payload rg_empty;
    rg_empty.session(sid(5)).u32(64).u32(3).u32(3);
    CHECK(is_err(parse(MsgType::OpenSessionRange, rg_empty), ErrorCode::BadArg));
    Payload rg_zero;
    rg_zero.session(sid(5)).u32(0).u32(0).u32(1);
    CHECK(is_err(parse(MsgType::OpenSessionRange, rg_zero), ErrorCode::BadArg));
    Payload rg_short;
    rg_short.session(sid(5)).u32(64).u32(0);
    CHECK(is_err(parse(MsgType::OpenSessionRange, rg_short), ErrorCode::BadArg));
    Payload rg_long;
    rg_long.session(sid(5)).u32(64).u32(0).u32(1).u32(9);
    CHECK(is_err(parse(MsgType::OpenSessionRange, rg_long), ErrorCode::BadArg));
    Payload c;
    c.session(sid(4));
    CHECK(req<P::CloseSessionReq>(parse(MsgType::CloseSession, c)).session == sid(4));
    c.u8(0);
    CHECK(is_err(parse(MsgType::CloseSession, c), ErrorCode::BadArg));
    Payload c15;
    c15.raw(sid(1).data(), 15);
    CHECK(is_err(parse(MsgType::CloseSession, c15), ErrorCode::BadArg));
}

TEST(forward_tensor_parse) {
    std::vector<float> x = {1, 2, 3, 4, 5, 6};
    Payload p;
    p.session(sid(1)).u32(9).tensor_f32(x, 2, 3);
    const auto q = req<P::ForwardReq>(parse(MsgType::Forward, p));
    CHECK(q.pos == 9 && q.tensor.n_tokens == 2 && q.tensor.n_embd == 3);
    CHECK(q.tensor.get(5) == 6.0f);

    Payload h;
    h.session(sid(1)).u32(0).tensor_f16(x, 3, 2);
    const auto qh = req<P::ForwardReq>(parse(MsgType::Forward, h));
    std::vector<float> back(6);
    qh.tensor.to_f32(back.data());
    CHECK(back == x);

    auto bad = [](uint8_t dtype, uint8_t pad, uint32_t nt, uint32_t ne, size_t data_bytes) {
        Payload b;
        b.session(sid(1)).u32(0).u8(dtype).u8(pad).u8(0).u8(0).u32(nt).u32(ne);
        std::vector<uint8_t> d(data_bytes, 0);
        b.raw(d.data(), d.size());
        return P::parse_request(13, b.bytes());
    };
    CHECK(is_err(bad(2, 0, 1, 1, 4), ErrorCode::BadArg));   // dtype
    CHECK(is_err(bad(0, 1, 1, 1, 4), ErrorCode::BadArg));   // pad
    CHECK(is_err(bad(0, 0, 0, 1, 0), ErrorCode::BadArg));   // n_tokens 0
    CHECK(is_err(bad(0, 0, 1, 0, 0), ErrorCode::BadArg));   // n_embd 0
    CHECK(is_err(bad(0, 0, 2, 2, 12), ErrorCode::BadArg));  // short
    CHECK(is_err(bad(0, 0, 2, 2, 20), ErrorCode::BadArg));  // long
    CHECK(is_err(bad(1, 0, 2, 2, 12), ErrorCode::BadArg));  // f16 long
    CHECK(std::holds_alternative<P::Request>(bad(1, 0, 2, 2, 8)));
    // overflow: n_tokens * n_embd * 4 wraps 32 bits
    CHECK(is_err(bad(0, 0, 0x10000, 0x10000, 0), ErrorCode::BadArg));
    // 2^62 f32 elements: the byte count wraps 64 bits to 0.
    CHECK(is_err(bad(0, 0, 0x80000000u, 0x80000000u, 0), ErrorCode::BadArg));
}

TEST(forward_batch_parse) {
    const std::vector<float> a = {1, 2, 3, 4, 5, 6}, b = {7, 8, 9};
    Payload p;
    p.u32(2);
    p.session(sid(1)).u32(4).tensor_f32(a, 2, 3);
    p.session(sid(2)).u32(0).tensor_f16(b, 1, 3);
    const auto q = req<P::ForwardBatchReq>(parse(MsgType::ForwardBatch, p));
    CHECK(q.entries.size() == 2);
    CHECK(q.entries[0].session == sid(1) && q.entries[0].pos == 4);
    CHECK(q.entries[0].tensor.n_tokens == 2 && q.entries[0].tensor.get(5) == 6.0f);
    CHECK(q.entries[1].session == sid(2) && q.entries[1].tensor.dtype == P::DType::F16);
    CHECK(q.entries[1].tensor.get(2) == 9.0f);

    const auto with_n = [&](uint32_t n, size_t real) {
        Payload x;
        x.u32(n);
        for (size_t i = 0; i < real; ++i) x.session(sid(1)).u32(0).tensor_f32(b, 1, 3);
        return parse(MsgType::ForwardBatch, x);
    };
    CHECK(is_err(with_n(0, 0), ErrorCode::BadArg));
    CHECK(is_err(with_n(P::kMaxBatchEntries + 1, P::kMaxBatchEntries + 1), ErrorCode::BadArg));
    CHECK(std::holds_alternative<P::Request>(with_n(P::kMaxBatchEntries, P::kMaxBatchEntries)));
    CHECK(is_err(with_n(3, 2), ErrorCode::BadArg));  // truncated
    CHECK(is_err(with_n(1, 2), ErrorCode::BadArg));  // trailing entry
    // A short tensor in the middle, a bad pad, a non-finite value.
    Payload s;
    s.u32(2).session(sid(1)).u32(0).u8(0).u8(0).u8(0).u8(0).u32(2).u32(3);
    s.raw(b.data(), 12);
    s.session(sid(2)).u32(0).tensor_f32(b, 1, 3);
    CHECK(is_err(parse(MsgType::ForwardBatch, s), ErrorCode::BadArg));
    Payload pd;
    pd.u32(1).session(sid(1)).u32(0).u8(0).u8(1).u8(0).u8(0).u32(1).u32(3).raw(b.data(), 12);
    CHECK(is_err(parse(MsgType::ForwardBatch, pd), ErrorCode::BadArg));
    Payload nf;
    nf.u32(1).session(sid(1)).u32(0).tensor_f32({1.0f, std::nanf(""), 2.0f}, 1, 3);
    CHECK(is_err(parse(MsgType::ForwardBatch, nf), ErrorCode::BadArg));
    // TENSOR_BATCH is engine -> host only.
    CHECK(is_err(parse(MsgType::TensorBatch, Payload{}), ErrorCode::NotSupported));
}

TEST(tensor_batch_encoding) {
    std::vector<P::BatchResult> r(2);
    r[0].dtype = P::DType::F16;
    r[0].n_tokens = 1;
    r[0].n_embd = 2;
    r[0].data = {1.5f, -2.0f};
    r[1].code = ErrorCode::BadState;
    r[1].message = std::string(2000, 'x');
    const auto f = P::encode_tensor_batch(7, r);
    uint32_t len = 0, n = 0, c0 = 0, c1 = 0, mlen = 0;
    std::memcpy(&len, f.data() + 16, 4);
    CHECK(len == f.size() - 24);
    std::memcpy(&n, f.data() + 24, 4);
    std::memcpy(&c0, f.data() + 28, 4);
    CHECK(n == 2 && c0 == 0 && f[32] == 1);
    uint16_t h = 0;
    std::memcpy(&h, f.data() + 44, 2);
    CHECK(P::f16_to_f32(h) == 1.5f);
    std::memcpy(&c1, f.data() + 48, 4);
    std::memcpy(&mlen, f.data() + 52, 4);
    CHECK(c1 == 2 && mlen == P::kMaxErrorMessage && f.size() == 56 + mlen);
}

TEST(non_finite_rejected) {
    for (float v : {std::numeric_limits<float>::infinity(), -std::numeric_limits<float>::infinity(),
                    std::numeric_limits<float>::quiet_NaN()}) {
        Payload p;
        p.session(sid(1)).u32(0).tensor_f32({1.0f, v}, 1, 2);
        CHECK(is_err(parse(MsgType::Forward, p), ErrorCode::BadArg));
    }
    for (uint16_t h : {uint16_t(0x7C00), uint16_t(0xFC00), uint16_t(0x7E00)}) {
        Payload p;
        p.session(sid(1)).u32(0).u8(1).u8(0).u8(0).u8(0).u32(1).u32(1).raw(&h, 2);
        CHECK(is_err(parse(MsgType::Forward, p), ErrorCode::BadArg));
    }
    Payload lg;
    lg.u8(0).u8(0).u8(0).u8(0).tensor_f32({std::nanf("")}, 1, 1);
    CHECK(is_err(parse(MsgType::Logits, lg), ErrorCode::BadArg));
}

TEST(logits_parse) {
    Payload p;
    p.u8(1).u8(0).u8(0).u8(0).tensor_f32({1, 2}, 1, 2);
    CHECK(req<P::LogitsReq>(parse(MsgType::Logits, p)).only_last);
    Payload b;
    b.u8(3).u8(0).u8(0).u8(0).tensor_f32({1, 2}, 1, 2);
    CHECK(is_err(parse(MsgType::Logits, b), ErrorCode::BadArg));
}

TEST(utf8_validation) {
    CHECK(P::valid_utf8(""));
    CHECK(P::valid_utf8("plain ascii"));
    CHECK(P::valid_utf8("\xc3\xa9\xe2\x82\xac\xf0\x9f\x98\x80"));  // é € 😀
    CHECK(!P::valid_utf8("\xc0\xaf"));                            // overlong
    CHECK(!P::valid_utf8("\xe0\x80\xaf"));                        // overlong
    CHECK(!P::valid_utf8("\xed\xa0\x80"));                        // surrogate
    CHECK(!P::valid_utf8("\xf4\x90\x80\x80"));                    // > U+10FFFF
    CHECK(!P::valid_utf8("\xf8\x88\x80\x80\x80"));                // 5-byte
    CHECK(!P::valid_utf8("\xe2\x82"));                            // truncated
    CHECK(!P::valid_utf8("\x80"));                                // lone continuation
}

TEST(f16_conversion_matches_ggml) {
    // Every half value decodes like ggml and round-trips.
    for (uint32_t h = 0; h < 0x10000; ++h) {
        const auto hv = static_cast<uint16_t>(h);
        const float ours = P::f16_to_f32(hv);
        ggml_fp16_t gh;
        std::memcpy(&gh, &hv, 2);
        const float theirs = ggml_fp16_to_fp32(gh);
        if (std::isnan(theirs)) {
            CHECK(std::isnan(ours));
            continue;
        }
        CHECK_MSG(std::memcmp(&ours, &theirs, 4) == 0, std::to_string(h));
        CHECK(P::f32_to_f16(ours) == hv);
    }
    // Encoding matches ggml (round to nearest even) on many floats.
    uint32_t s = 12345;
    for (int i = 0; i < 2000000; ++i) {
        s = s * 1664525u + 1013904223u;
        float f;
        std::memcpy(&f, &s, 4);
        if (!std::isfinite(f)) continue;
        const ggml_fp16_t g = ggml_fp32_to_fp16(f);
        uint16_t gv;
        std::memcpy(&gv, &g, 2);
        CHECK_MSG(P::f32_to_f16(f) == gv, std::to_string(f));
    }
}

TEST(response_encoding) {
    auto e = P::encode_error(42, ErrorCode::Budget, "too big");
    P::Header h;
    CHECK(P::parse_header(std::span<const uint8_t, 24>(e.data(), 24), 1 << 20, h) ==
          P::HeaderStatus::Ok);
    CHECK(h.type == 255 && h.request_id == 42 && h.payload_len == 4 + 4 + 7);
    uint32_t code;
    std::memcpy(&code, e.data() + 24, 4);
    CHECK(code == 5);
    // invalid UTF-8 in messages is sanitised
    auto e2 = P::encode_error(1, ErrorCode::Io, "bad \xff path");
    CHECK(P::valid_utf8(std::string_view(reinterpret_cast<const char*>(e2.data() + 32), e2.size() - 32)));

    std::vector<float> x = {1.5f, -2.0f};
    auto t = P::encode_tensor(9, P::DType::F16, 1, 2, x.data());
    CHECK(t.size() == 24 + 12 + 4);
    auto ok = P::encode_ok(3);
    CHECK(ok.size() == 24);
}

int main(int argc, char** argv) { return cstest::run_all(argc, argv); }
