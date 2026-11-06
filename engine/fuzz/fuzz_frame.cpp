// libFuzzer target for the pure frame/request parser (src/protocol.cpp).
// The input is treated as a stream of frames, exactly as cs-engine reads
// stdin: a 24-byte header, then payload_len bytes, repeated.
//
//   cmake -S engine -B build-fuzz -G Ninja -DCS_ENGINE_FUZZ=ON \
//         -DCMAKE_C_COMPILER=clang -DCMAKE_CXX_COMPILER=clang++
//   ninja -C build-fuzz fuzz_frame && build-fuzz/fuzz_frame -max_total_time=120
#include <cmath>
#include <cstdint>
#include <cstdlib>
#include <cstring>
#include <span>
#include <variant>
#include <vector>

#include "protocol.hpp"

namespace P = cs::proto;

namespace {

void require(bool ok) {
    if (!ok) std::abort();
}

void check_tensor(const P::TensorView& t) {
    require(t.n_tokens >= 1 && t.n_embd >= 1);
    require(t.data.size() == t.n_elements() * P::dtype_size(t.dtype));
    std::vector<float> v(t.n_elements());
    t.to_f32(v.data());
    for (float f : v) require(std::isfinite(f));
}

void check_request(const P::Request& r) {
    if (const auto* ld = std::get_if<P::LoadReq>(&r)) {
        require(P::valid_utf8(ld->model_path) && ld->model_path.size() <= P::kMaxStr);
    }
    if (const auto* tk = std::get_if<P::TokenizeReq>(&r)) require(P::valid_utf8(tk->text));
    if (const auto* fw = std::get_if<P::ForwardReq>(&r)) check_tensor(fw->tensor);
    if (const auto* lg = std::get_if<P::LogitsReq>(&r)) check_tensor(lg->tensor);
    if (const auto* fb = std::get_if<P::ForwardBatchReq>(&r)) {
        require(!fb->entries.empty() && fb->entries.size() <= P::kMaxBatchEntries);
        // Entries tile the payload: no overlap, nothing left over.
        std::vector<P::BatchResult> res;
        for (const auto& e : fb->entries) {
            check_tensor(e.tensor);
            P::BatchResult br;
            br.dtype = e.tensor.dtype;
            br.n_tokens = e.tensor.n_tokens;
            br.n_embd = e.tensor.n_embd;
            br.data.resize(e.tensor.n_elements());
            e.tensor.to_f32(br.data.data());
            if (e.pos % 2 == 1) {  // exercise the error encoding too
                br.code = P::ErrorCode::BadArg;
                br.message.assign(reinterpret_cast<const char*>(e.session.data()), e.session.size());
                br.data.clear();
            }
            res.push_back(std::move(br));
        }
        const auto f = P::encode_tensor_batch(1, res);
        require(f.size() >= P::kHeaderSize + 4);
    }
}

}  // namespace

extern "C" int LLVMFuzzerTestOneInput(const uint8_t* data, size_t size) {
    // A small max-frame, so the length checks are reachable.
    constexpr uint32_t kMaxFrame = 1u << 16;
    size_t off = 0;
    while (size - off >= P::kHeaderSize) {
        P::Header h;
        const auto st = P::parse_header(std::span<const uint8_t, P::kHeaderSize>(data + off, P::kHeaderSize),
                                        kMaxFrame, h);
        off += P::kHeaderSize;
        if (st != P::HeaderStatus::Ok) {
            require(P::header_status_message(st) != nullptr);
            auto e = P::encode_error(h.request_id, P::ErrorCode::BadFrame,
                                     P::header_status_message(st));
            require(e.size() >= P::kHeaderSize);
            return 0;
        }
        require(h.payload_len <= kMaxFrame);
        if (size - off < h.payload_len) return 0;  // truncated payload
        const std::span<const uint8_t> payload(data + off, h.payload_len);
        off += h.payload_len;
        const auto pr = P::parse_request(h.type, payload);
        if (const auto* e = std::get_if<P::ParseError>(&pr)) {
            require(e->code == P::ErrorCode::BadArg || e->code == P::ErrorCode::NotSupported);
            auto f = P::encode_error(h.request_id, e->code, e->message);
            require(f.size() >= P::kHeaderSize + 8);
        } else {
            check_request(std::get<P::Request>(pr));
        }
    }
    // Conversions and UTF-8 on the raw bytes as well.
    (void)P::valid_utf8(std::string_view(reinterpret_cast<const char*>(data), size));
    for (size_t i = 0; i + 1 < size && i < 64; i += 2) {
        uint16_t hv;
        std::memcpy(&hv, data + i, 2);
        const float f = P::f16_to_f32(hv);
        if (P::f16_is_finite(hv)) require(P::f32_to_f16(f) == hv || (hv & 0x7FFF) == 0);
    }
    return 0;
}
