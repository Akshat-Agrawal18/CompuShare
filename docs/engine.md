# cs-engine

`cs-engine` is the C++ inference process a CompuShare node starts for each
model slice it serves. It speaks the pipe protocol in
[`engine-ipc.md`](engine-ipc.md) on stdin/stdout and nothing else. It is built
on a pinned llama.cpp/ggml.

## Build

```sh
engine/scripts/fetch-deps.sh          # clones llama.cpp at the pinned tag and checks the SHA
cmake -S engine -B engine/build -DCMAKE_BUILD_TYPE=Release
cmake --build engine/build -j 3       # -> engine/build/cs-engine
```

The pin (tag `b12087`, commit `28b812d6cb9cfe569d368c2774c3886ad4fe10e8`)
lives in `engine/cmake/deps.cmake`. CMake stops with an error if
`engine/third_party/llama.cpp` is missing, at another commit, or has local
changes. ggml and llama are linked statically.

Needs CMake 3.21+, a C++20 compiler and Python 3.9+ (for the tests).

| CMake option | Default | Effect |
| --- | --- | --- |
| `CS_ENGINE_TESTS` | ON | build the tests |
| `CS_ENGINE_WERROR` | ON | warnings are errors in engine sources |
| `CS_ENGINE_HARDEN` | ON | stack protector, `_FORTIFY_SOURCE=3`, PIE, full RELRO, CET (`/guard:cf` on MSVC) |
| `CS_ENGINE_ASAN`, `CS_ENGINE_UBSAN` | OFF | sanitizers for everything, ggml included |
| `CS_ENGINE_FUZZ` | OFF | build only the parser and its libFuzzer target (clang) |
| `GGML_CUDA`, `GGML_METAL`, `GGML_VULKAN`, `GGML_NATIVE`, ... | ggml defaults | passed to ggml unchanged |

## What it runs

- Architectures: `llama` (LLaMA 1/2/3, Mistral and other models that use the
  llama layout) and `qwen2` (Q/K/V biases, NeoX RoPE). Any other
  `general.architecture`, and MoE models, are refused with `NOT_SUPPORTED`.
- RoPE: frequency base, linear and YaRN scaling, and `rope_freqs.weight`
  (Llama 3.1 frequency factors). GQA and MHA. Tied output embeddings.
- Weights: any ggml type the CPU backend can multiply (F32, F16, BF16, Q4_0,
  Q8_0, the K-quants, ...). Tested: F32, F16, Q8_0, Q4_0, Q4_K, Q6_K.
- Backends: the CPU backend is always built. A GPU backend is used when ggml was
  built with one and a device is found, with the CPU as fallback. Only the
  CPU path is tested.
- Slices: a GGUF that holds only some tensors works. Head mode needs
  `token_embd`, `output_norm` and optionally `output`. Blocks mode needs
  `blk.N.*` for its layer range and `rope_freqs.weight` if the model has it.
  Every tensor is checked for shape and type before anything is allocated.

## Tests

```sh
python3 -m pip install -r tools/requirements.txt
ctest --test-dir engine/build --output-on-failure
```

`make_models` writes tiny random GGUF models into `engine/build/models` first
(`tools/gen_tiny_model.py`, quantized by `cs-test-quantize`, sliced by
`tools/slice_gguf.py`). Then:

| Test | Checks |
| --- | --- |
| `test_protocol` | header and request parsing, UTF-8, every response encoding, f16 conversion against ggml |
| `test_engine` | request order, LOAD errors, split equals whole, slices equal the full file, incremental equals full recompute, truncation, sessions and KV budget, bad input, f16 tensors, long prompts |
| `test_oracle` | head + 2 block stages reproduce llama.cpp's own `llama_decode` logits (prompt and token-by-token) for every test model, both on the CPU with per-weight-type tolerances; plus the engine's default device (a GPU where present) against the CPU reference with looser bounds |
| `test_sandbox` | (Linux) inference works after lockdown; files, sockets, processes, signals and executable memory are refused |
| `test_sandbox_macos` | (macOS) the same with the strict Seatbelt profile: connect, bind and send, file opens and creation, `fork` and a second `LOAD` are refused |
| `test_sandbox_windows` | (Windows) inference works after lockdown; Low integrity, no child processes, no executable memory, no writes to `%TEMP%` |
| `pytest_e2e` | the real binary over pipes: blocks and logits against the NumPy reference (`tools/reference.py`), greedy decode, tokenizer, f16, errors, BAD_FRAME exit codes, `--sandbox` |

Sanitizers: configure a second build directory with `-DCS_ENGINE_ASAN=ON
-DCS_ENGINE_UBSAN=ON -DCMAKE_BUILD_TYPE=Debug` and run ctest there.

Fuzzing the frame parser (needs clang with compiler-rt):

```sh
cmake -S engine -B engine/build-fuzz -DCS_ENGINE_FUZZ=ON -DCMAKE_C_COMPILER=clang -DCMAKE_CXX_COMPILER=clang++
cmake --build engine/build-fuzz
engine/build-fuzz/fuzz_frame -max_total_time=120 -max_len=4096
```

## Design notes

- `src/protocol.cpp` is pure: bytes in, structs or an error out. No I/O, no
  ggml. The fuzzer and `test_protocol` link only this file.
- Weights are read with plain `fread` into ggml backend buffers. Nothing is
  memory-mapped, so a slice uses only the memory of the tensors it holds, and
  after `LOAD` the model file is closed.
- Blocks mode builds its own ggml graph per micro-batch of at most 512 rows.
  Attention is the same math as llama.cpp without flash attention: `K·Q` with
  F32 accumulation, a causal mask, softmax, then `V`.
- The KV cache is F16, one buffer per session: K as `[n_embd_kv, n_ctx]`, V
  transposed as `[n_ctx, n_embd_kv]`. The session length is a counter, so
  truncation (`FORWARD` with a smaller `pos`) is free.
- KV memory per session is `layers × 2 × n_embd_kv × n_ctx × 2` bytes and is
  counted against `kv_budget_bytes` when the session opens.
- The CPU thread pool starts on the first compute, which is after lockdown.
- llama.cpp's repacked/AMX CPU weight layouts are not used. Results therefore
  match `llama_decode` with `use_extra_bufts = false` exactly, and default
  llama.cpp to about 1e-2. The cost is speed on CPUs that have those
  kernels.
- One row and many rows go through different CPU matmul kernels. That changes
  some F16 KV roundings, so incremental decoding matches a full recompute to
  about 1e-3 relative, not bit for bit.
- The tokenizer is llama.cpp's, loaded with `vocab_only`. `TOKENIZE` never adds
  special tokens itself; `add_bos` prepends BOS. `DETOKENIZE` concatenates
  token pieces (an SPM vocab gives a leading space).
- `--sandbox` locks the process down after `LOAD`; see [`sandbox.md`](sandbox.md).
- `--cpu-only` never uses a GPU device. On macOS this also selects the strict
  sandbox profile instead of the Metal one.

## Known gaps

- GPU backends compile through ggml but are not tested, and the Linux
  sandbox's GPU allowances are not tested on a GPU.
- macOS and Windows builds and their sandboxes are not tested here (CI only).
- No repacked/AMX CPU kernels (see above).
