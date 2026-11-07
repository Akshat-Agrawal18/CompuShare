#include "pipe_io.hpp"

#include <cerrno>
#include <cstdio>

#if defined(_WIN32)
#include <fcntl.h>
#include <io.h>
#else
#include <csignal>
#include <unistd.h>
#endif

namespace cs::io {

void init_binary_stdio() {
#if defined(_WIN32)
    _setmode(_fileno(stdin), _O_BINARY);
    _setmode(_fileno(stdout), _O_BINARY);
#else
    // A vanished host must surface as a write error, not a signal.
    std::signal(SIGPIPE, SIG_IGN);
#endif
}

namespace {
long sys_read(void* buf, size_t n) {
#if defined(_WIN32)
    return _read(0, buf, static_cast<unsigned>(n > 1u << 30 ? 1u << 30 : n));
#else
    return ::read(0, buf, n);
#endif
}
long sys_write(const void* buf, size_t n) {
#if defined(_WIN32)
    return _write(1, buf, static_cast<unsigned>(n > 1u << 30 ? 1u << 30 : n));
#else
    return ::write(1, buf, n);
#endif
}
}  // namespace

ReadStatus read_exact(void* buf, size_t n) {
    auto* p = static_cast<unsigned char*>(buf);
    size_t got = 0;
    while (got < n) {
        const long r = sys_read(p + got, n - got);
        if (r < 0) {
            if (errno == EINTR) continue;
            return ReadStatus::Error;
        }
        if (r == 0) return got == 0 ? ReadStatus::Eof : ReadStatus::Truncated;
        got += static_cast<size_t>(r);
    }
    return ReadStatus::Ok;
}

ReadStatus skip(size_t n) {
    unsigned char tmp[65536];
    size_t left = n;
    bool any = false;
    while (left > 0) {
        const size_t k = left < sizeof(tmp) ? left : sizeof(tmp);
        const ReadStatus st = read_exact(tmp, k);
        if (st == ReadStatus::Eof) return any ? ReadStatus::Truncated : ReadStatus::Eof;
        if (st != ReadStatus::Ok) return st;
        any = true;
        left -= k;
    }
    return ReadStatus::Ok;
}

bool write_all(const void* buf, size_t n) {
    const auto* p = static_cast<const unsigned char*>(buf);
    size_t done = 0;
    while (done < n) {
        const long w = sys_write(p + done, n - done);
        if (w < 0) {
            if (errno == EINTR) continue;
            return false;
        }
        done += static_cast<size_t>(w);
    }
    return true;
}

}  // namespace cs::io
