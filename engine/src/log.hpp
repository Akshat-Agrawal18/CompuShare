// stderr logging. stdout carries protocol frames only.
#pragma once

#include <cstdarg>
#include <string_view>

namespace cs::log {

enum class Level { Error = 0, Warn = 1, Info = 2, Debug = 3 };

void set_level(Level l);
Level level();
bool parse_level(std::string_view s, Level& out);

// Routes ggml and llama.cpp log output through this logger.
void install_library_hooks();

#if defined(__GNUC__)
__attribute__((format(printf, 2, 3)))
#endif
void write(Level l, const char* fmt, ...);

}  // namespace cs::log

#define CS_LOG_ERROR(...) ::cs::log::write(::cs::log::Level::Error, __VA_ARGS__)
#define CS_LOG_WARN(...) ::cs::log::write(::cs::log::Level::Warn, __VA_ARGS__)
#define CS_LOG_INFO(...) ::cs::log::write(::cs::log::Level::Info, __VA_ARGS__)
#define CS_LOG_DEBUG(...) ::cs::log::write(::cs::log::Level::Debug, __VA_ARGS__)
