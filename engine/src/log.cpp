#include "log.hpp"

#include <atomic>
#include <cstdio>
#include <cstring>

#include "ggml.h"
#include "llama.h"

namespace cs::log {

namespace {
std::atomic<int> g_level{static_cast<int>(Level::Warn)};

const char* name(Level l) {
    switch (l) {
        case Level::Error: return "error";
        case Level::Warn: return "warn";
        case Level::Info: return "info";
        case Level::Debug: return "debug";
    }
    return "?";
}

// ggml/llama emit partial lines (GGML_LOG_LEVEL_CONT); buffer per thread and
// emit complete lines only.
thread_local char t_line[2048];
thread_local size_t t_len = 0;
thread_local Level t_line_level = Level::Info;

void flush_line() {
    if (t_len == 0) return;
    if (static_cast<int>(t_line_level) <= g_level.load(std::memory_order_relaxed)) {
        std::fprintf(stderr, "cs-engine: %s: [ggml] %.*s\n", name(t_line_level),
                     static_cast<int>(t_len), t_line);
    }
    t_len = 0;
}

void lib_log(enum ggml_log_level lvl, const char* text, void*) {
    if (text == nullptr) return;
    if (lvl != GGML_LOG_LEVEL_CONT) {
        flush_line();
        switch (lvl) {
            case GGML_LOG_LEVEL_ERROR: t_line_level = Level::Error; break;
            case GGML_LOG_LEVEL_WARN: t_line_level = Level::Warn; break;
            case GGML_LOG_LEVEL_INFO: t_line_level = Level::Info; break;
            default: t_line_level = Level::Debug; break;
        }
    }
    for (const char* p = text; *p != '\0'; ++p) {
        if (*p == '\n') {
            flush_line();
        } else if (t_len < sizeof(t_line)) {
            t_line[t_len++] = *p;
        }
    }
}
}  // namespace

void set_level(Level l) { g_level.store(static_cast<int>(l)); }
Level level() { return static_cast<Level>(g_level.load()); }

bool parse_level(std::string_view s, Level& out) {
    if (s == "error") out = Level::Error;
    else if (s == "warn") out = Level::Warn;
    else if (s == "info") out = Level::Info;
    else if (s == "debug") out = Level::Debug;
    else return false;
    return true;
}

void install_library_hooks() {
    ggml_log_set(lib_log, nullptr);
    llama_log_set(lib_log, nullptr);
}

void write(Level l, const char* fmt, ...) {
    if (static_cast<int>(l) > g_level.load(std::memory_order_relaxed)) return;
    char buf[2048];
    va_list ap;
    va_start(ap, fmt);
    std::vsnprintf(buf, sizeof(buf), fmt, ap);
    va_end(ap);
    std::fprintf(stderr, "cs-engine: %s: %s\n", name(l), buf);
}

}  // namespace cs::log
