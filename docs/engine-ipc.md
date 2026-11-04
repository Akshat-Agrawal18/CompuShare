# Engine pipe protocol (v1)

The Rust node (`cs-engine-host`) talks to the C++ engine (`cs-engine`) over the
engine's stdin (requests) and stdout (responses). stderr carries log lines only.
This is the only interface between the two. Both sides must reject anything
that does not match this document exactly.

All integers are little-endian. There is no padding except where stated.

## Process model

- The host spawns one engine process per loaded model slice.
- The engine handles one request at a time, in order. The host sends the next
  request only after it has read the response to the previous one.
- `LOAD` is accepted exactly once, as the first request after `HELLO`. After
  `LOAD_OK`, an engine started with `--sandbox` enters lockdown (seccomp,
  Landlock, rlimits; see `docs/sandbox.md`) and never opens another file.
- If the engine reads a malformed header (bad magic, version, reserved != 0,
  or a length above the limit) it writes one `ERROR` with code `BAD_FRAME`
  and exits with status 2, because the stream can no longer be trusted.
- Any other invalid request gets an `ERROR` response and the engine continues.

Command line: `cs-engine [--sandbox] [--max-frame BYTES] [--log-level LEVEL]`.
Default `--max-frame` is 268435456 (256 MiB). The host may lower it.

## Frame

```
offset size field
0      4    magic        0x31455343  (bytes "CSE1")
4      2    version      1
6      2    type         message type, below
8      8    request_id   chosen by the host; echoed in the response
16     4    payload_len  bytes that follow; <= max-frame
20     4    reserved     must be 0
24     ...  payload
```

## Encodings used in payloads

- `str`: `u32 len` + `len` bytes of UTF-8 (`len <= 1 MiB`, except `TOKENIZE`
  text which may be up to `max-frame`).
- `bytes`: `u32 len` + raw bytes.
- `session_id`: 16 raw bytes.
- `tensor`: 
  ```
  u8  dtype      0 = f32, 1 = f16
  u8  pad[3]     must be 0
  u32 n_tokens   >= 1
  u32 n_embd     must equal the model's n_embd
  ... n_tokens * n_embd elements, row-major, one row per token
  ```
  The tensor must end exactly at the end of the payload. Non-finite values
  (NaN, Inf) are rejected with `BAD_ARG`.

## Messages

| type | name | direction | payload |
| --- | --- | --- | --- |
| 1 | HELLO | host -> engine | empty |
| 2 | HELLO_OK | engine -> host | `u16 protocol_version`, `str engine_version`, `str llama_cpp_version`, `u32 n_backends`, `n_backends x str backend_name` |
| 3 | LOAD | host -> engine | `u8 mode` (0 = head, 1 = blocks), `u8 pad[3]`, `u32 layer_start`, `u32 layer_end` (exclusive; ignored in head mode), `u32 n_ctx_max`, `u32 n_threads` (0 = auto), `u32 max_sessions`, `u64 kv_budget_bytes`, `str model_path` |
| 4 | LOAD_OK | engine -> host | `str arch`, `u32 n_layer`, `u32 n_embd`, `u32 n_head`, `u32 n_head_kv`, `u32 n_ff`, `u32 n_vocab`, `u32 n_ctx_train`, `i32 bos`, `i32 eos`, `u64 weights_bytes` |
| 5 | TOKENIZE | head | `u8 add_bos`, `u8 parse_special`, `u8 pad[2]`, `str text` |
| 6 | TOKENS | engine -> host | `u32 n`, `n x i32` |
| 7 | DETOKENIZE | head | `u32 n`, `n x i32` |
| 8 | TEXT | engine -> host | `bytes` (raw; may end mid UTF-8 sequence) |
| 9 | EMBED | head | `u32 n`, `n x i32` token ids (each `0 <= id < n_vocab`) |
| 10 | TENSOR | engine -> host | `tensor` |
| 11 | OPEN_SESSION | blocks | `session_id`, `u32 n_ctx` (`1 <= n_ctx <= n_ctx_max`) |
| 12 | OK | engine -> host | empty |
| 13 | FORWARD | blocks | `session_id`, `u32 pos`, `tensor` |
| 15 | LOGITS | head | `u8 only_last` (1 = only the last row), `u8 pad[3]`, `tensor` |
| 16 | LOGITS_OK | engine -> host | `u32 n_rows`, `u32 n_vocab`, `n_rows x n_vocab x f32` |
| 17 | CLOSE_SESSION | blocks | `session_id` |
| 19 | STATS | any | empty |
| 20 | STATS_OK | engine -> host | `u32 sessions`, `u64 kv_bytes_used`, `u64 kv_bytes_budget`, `u64 requests_served` |
| 21 | SHUTDOWN | any | empty; engine replies `OK` and exits 0 |
| 255 | ERROR | engine -> host | `u32 code`, `str message` |

`FORWARD` semantics: `pos` is the position of the first row. `pos` must be
`<= current session length`. If it is smaller, the KV cache is truncated to
`pos` first (used for regeneration and failover replay). After the call the
session length is `pos + n_tokens`, which must be `<= n_ctx`. The response is
a `TENSOR` with the same `n_tokens` and dtype as the request: the hidden state
after the last block in the loaded range.

Head mode output: `EMBED` returns the token embeddings (input to layer 0).
`LOGITS` applies the final RMSNorm and output projection to its input (the
hidden state after the last layer).

Opening a session whose id exists, or exceeding `max_sessions` or
`kv_budget_bytes`, returns `ERROR` with `BUDGET` or `BAD_STATE`.

## Error codes

| code | name | meaning |
| --- | --- | --- |
| 1 | BAD_FRAME | malformed header; engine exits |
| 2 | BAD_STATE | request not valid now (e.g. FORWARD before LOAD, unknown session) |
| 3 | BAD_ARG | payload malformed or out of range |
| 4 | NOT_SUPPORTED | wrong mode, unknown type, unsupported architecture |
| 5 | BUDGET | session, context or memory limit reached |
| 6 | INTERNAL | engine failure; the host should restart the engine |
| 7 | IO | model file could not be read |
