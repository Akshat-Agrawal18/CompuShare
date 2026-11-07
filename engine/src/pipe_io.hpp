// Blocking whole-buffer reads/writes on stdin/stdout.
#pragma once

#include <cstddef>
#include <cstdint>

namespace cs::io {

enum class ReadStatus { Ok, Eof, Truncated, Error };

void init_binary_stdio();
// Ok when n bytes were read; Eof when 0 bytes were available; Truncated when
// the stream ended part way.
ReadStatus read_exact(void* buf, size_t n);
// Reads and discards n bytes.
ReadStatus skip(size_t n);
bool write_all(const void* buf, size_t n);

}  // namespace cs::io
