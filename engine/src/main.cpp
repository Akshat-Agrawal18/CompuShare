// cs-engine: CompuShare inference engine. Protocol: docs/engine-ipc.md.
//   cs-engine [--sandbox] [--cpu-only] [--max-frame BYTES] [--log-level LEVEL]
#include <cerrno>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <new>
#include <string>
#include <string_view>
#include <vector>

#include "engine.hpp"
#include "llama.h"
#include "log.hpp"
#include "pipe_io.hpp"
#include "protocol.hpp"
#include "sandbox.hpp"

namespace {

constexpr int kExitOk = 0;
constexpr int kExitIo = 1;
constexpr int kExitBadFrame = 2;
constexpr int kExitSandbox = 3;
constexpr int kExitUsage = 64;

void usage() {
    std::fprintf(stderr,
                 "usage: cs-engine [--sandbox] [--cpu-only] [--max-frame BYTES] [--log-level LEVEL]\n"
                 "  --cpu-only   compute on the CPU even if a GPU backend is available\n"
                 "  --max-frame  %u..%u (default %u)\n"
                 "  --log-level  error|warn|info|debug (default warn)\n",
                 cs::proto::kMinMaxFrame, cs::proto::kDefaultMaxFrame,
                 cs::proto::kDefaultMaxFrame);
}

bool parse_u32(const char* s, uint32_t& out) {
    if (s == nullptr || *s == '\0') return false;
    char* end = nullptr;
    errno = 0;
    const unsigned long long v = std::strtoull(s, &end, 10);
    if (errno != 0 || *end != '\0' || v > 0xFFFFFFFFull || s[0] == '-') return false;
    out = static_cast<uint32_t>(v);
    return true;
}

[[noreturn]] void bad_frame(uint64_t request_id, const char* msg) {
    CS_LOG_ERROR("bad frame: %s", msg);
    const auto f = cs::proto::encode_error(request_id, cs::proto::ErrorCode::BadFrame, msg);
    cs::io::write_all(f.data(), f.size());
    std::fflush(stderr);
    std::_Exit(kExitBadFrame);
}

}  // namespace

int main(int argc, char** argv) {
    bool sandbox = false;
    bool cpu_only = false;
    uint32_t max_frame = cs::proto::kDefaultMaxFrame;
    for (int i = 1; i < argc; ++i) {
        const std::string_view a = argv[i];
        if (a == "--sandbox") {
            sandbox = true;
        } else if (a == "--cpu-only") {
            cpu_only = true;
        } else if (a == "--max-frame" && i + 1 < argc) {
            if (!parse_u32(argv[++i], max_frame) || max_frame < cs::proto::kMinMaxFrame ||
                max_frame > cs::proto::kDefaultMaxFrame) {
                usage();
                return kExitUsage;
            }
        } else if (a == "--log-level" && i + 1 < argc) {
            cs::log::Level l{};
            if (!cs::log::parse_level(argv[++i], l)) {
                usage();
                return kExitUsage;
            }
            cs::log::set_level(l);
        } else {
            usage();
            return kExitUsage;
        }
    }

    // Never fork a debugger from inside the engine on GGML_ABORT.
#if !defined(_WIN32)
    setenv("GGML_NO_BACKTRACE", "1", 0);
#endif
    cs::io::init_binary_stdio();
    cs::log::install_library_hooks();
    llama_backend_init();

    int rc = kExitOk;
    {
        cs::Engine engine(max_frame, cpu_only);
        std::vector<uint8_t> payload;
        for (;;) {
            uint8_t hdr_bytes[cs::proto::kHeaderSize];
            const auto st = cs::io::read_exact(hdr_bytes, sizeof(hdr_bytes));
            if (st == cs::io::ReadStatus::Eof) break;  // host closed the pipe
            if (st != cs::io::ReadStatus::Ok) bad_frame(0, "truncated frame header");

            cs::proto::Header h;
            const auto hs = cs::proto::parse_header(std::span<const uint8_t, 24>(hdr_bytes),
                                                    max_frame, h);
            if (hs != cs::proto::HeaderStatus::Ok) {
                bad_frame(h.request_id, cs::proto::header_status_message(hs));
            }

            bool have_payload = true;
            try {
                payload.resize(h.payload_len);
            } catch (const std::bad_alloc&) {
                have_payload = false;
            }
            if (!have_payload) {
                if (cs::io::skip(h.payload_len) != cs::io::ReadStatus::Ok) {
                    bad_frame(h.request_id, "truncated payload");
                }
                const auto e = cs::proto::encode_error(h.request_id, cs::proto::ErrorCode::Budget,
                                                       "out of memory for request payload");
                if (!cs::io::write_all(e.data(), e.size())) {
                    rc = kExitIo;
                    break;
                }
                continue;
            }
            if (h.payload_len > 0 &&
                cs::io::read_exact(payload.data(), payload.size()) != cs::io::ReadStatus::Ok) {
                bad_frame(h.request_id, "truncated payload");
            }

            auto out = engine.handle(h, payload);

            if (out.loaded && sandbox) {
                cs::sandbox::Options opts;
                opts.gpu = engine.uses_gpu();
                cs::sandbox::Report report;
                std::string err;
                if (!cs::sandbox::lockdown(opts, report, err)) {
                    CS_LOG_ERROR("sandbox lockdown failed: %s", err.c_str());
                    const auto e = cs::proto::encode_error(
                        h.request_id, cs::proto::ErrorCode::Internal, "sandbox lockdown failed: " + err);
                    cs::io::write_all(e.data(), e.size());
                    std::fflush(stderr);
                    std::_Exit(kExitSandbox);
                }
                CS_LOG_INFO("sandbox active: %s", report.summary().c_str());
            }

            if (!cs::io::write_all(out.response.data(), out.response.size())) {
                CS_LOG_ERROR("write to host failed; exiting");
                rc = kExitIo;
                break;
            }
            if (out.shutdown) break;
            if (payload.capacity() > (size_t(64) << 20)) {
                std::vector<uint8_t>().swap(payload);
            }
        }
    }
    llama_backend_free();
    return rc;
}
