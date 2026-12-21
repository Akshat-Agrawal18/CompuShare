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
- `HELLO` must be the first request and is accepted once. `STATS` and
  `SHUTDOWN` are accepted at any time; anything else before `HELLO` gets
  `BAD_STATE`.
- `LOAD` is accepted exactly once, as the first request after `HELLO`. A
  `LOAD` that fails with `ERROR` loads nothing and may be retried. An engine
  started with `--sandbox` enters lockdown (seccomp, Landlock, rlimits; see
  `docs/sandbox.md`) after a successful load and before it writes `LOAD_OK`,
  and never opens another file. If lockdown fails it writes `ERROR`
  (`INTERNAL`) instead and exits with status 3.
- If the engine reads a malformed header (bad magic, version, reserved != 0,
  or a length above the limit) it writes one `ERROR` with code `BAD_FRAME`
  (echoing the bad header's `request_id`) and exits with status 2, because
  the stream can no longer be trusted.
- Any other invalid request gets an `ERROR` response and the engine continues.
- Exit status: 0 after `SHUTDOWN` or when stdin is closed between frames,
  1 if writing to stdout fails, 2 after `BAD_FRAME` (including a header or
  payload cut short by end of input), 3 if sandbox lockdown fails, 64 for a
  bad command line.

Command line: `cs-engine [--sandbox] [--cpu-only] [--max-frame BYTES] [--log-level LEVEL]`.
`--cpu-only` keeps the engine on the CPU even when a GPU backend is built in
and a device is present.
Default `--max-frame` is 268435456 (256 MiB). The host may lower it.
The limit applies to responses too: if a response payload would exceed it,
the engine replies `ERROR` with `BUDGET` instead. Every response carries the
`request_id` of the request it answers.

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

Every payload must be consumed exactly; trailing bytes are `BAD_ARG`.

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
| 25 | OPEN_SESSION_RANGE | blocks | `session_id`, `u32 n_ctx`, `u32 layer_start`, `u32 layer_end`: a session over model layers `[layer_start, layer_end)` only, which must lie inside the loaded range (`BAD_ARG` otherwise). Its `FORWARD`s run just those layers and its KV cache holds just those layers. |
| 13 | FORWARD | blocks | `session_id`, `u32 pos`, `tensor` |
| 15 | LOGITS | head | `u8 only_last` (1 = only the last row), `u8 pad[3]`, `tensor` |
| 16 | LOGITS_OK | engine -> host | `u32 n_rows`, `u32 n_vocab`, `n_rows x n_vocab x f32` |
| 17 | CLOSE_SESSION | blocks | `session_id` |
| 19 | STATS | any | empty |
| 20 | STATS_OK | engine -> host | `u32 sessions`, `u64 kv_bytes_used`, `u64 kv_bytes_budget`, `u64 requests_served` |
| 21 | SHUTDOWN | any | empty; engine replies `OK` and exits 0 |
| 23 | FORWARD_BATCH | blocks | `u32 n_entries` (`1 <= n_entries <= 64`), then `n_entries x (session_id, u32 pos, tensor)` |
| 24 | TENSOR_BATCH | engine -> host | `u32 n_entries`, then `n_entries x (u32 status, result)`: `result` is a `tensor` when `status` is 0, else `str message` and `status` is an error code |
| 255 | ERROR | engine -> host | `u32 code`, `str message` |

`FORWARD` semantics: `pos` is the position of the first row. `pos` must be
`<= current session length`. If it is smaller, the KV cache is truncated to
`pos` first (used for regeneration and failover replay). After the call the
session length is `pos + n_tokens`, which must be `<= n_ctx`. The response is
a `TENSOR` with the same `n_tokens` and dtype as the request: the hidden state
after the last block in the loaded range.

`FORWARD_BATCH` runs several sessions' `FORWARD` steps in one request; the
engine computes their rows together (one ggml graph for up to 16 entries and
512 rows, per-session KV views and causal masks; an entry longer than 512
rows runs on its own, chunked like a `FORWARD`). Inside the payload each
entry's `tensor` is followed directly by the next entry, so the tensor ends
where its `n_tokens * n_embd` elements end; the last one must end exactly at
the end of the payload. A malformed payload (truncated, trailing bytes, a bad
tensor header, a non-finite value, `n_entries` out of range) is rejected
whole with `BAD_ARG`, and wrong mode, ordering or a too large response with
the usual frame-level `ERROR`; nothing runs then. The response size check
assumes the worst case for every entry (its tensor, or an error message of
1024 bytes). Otherwise the reply is a `TENSOR_BATCH` with one result per
entry, in request order. Each entry is validated and applied exactly like a
`FORWARD` on its own: the same error codes (`BAD_STATE` for an unknown
session, `BAD_ARG` for `pos` beyond the session length, `n_embd` not the
model's or a non-finite result, `BUDGET` for `pos + n_tokens > n_ctx`), the
same truncation, and the same rollback, so a failed entry leaves its session
unchanged while the other entries succeed. A session may appear only once
per request; later occurrences get `BAD_ARG`. A failed graph computation
fails (and rolls back) every entry computed in that graph with `INTERNAL`.
Each successful tensor has the request entry's `n_tokens` and dtype and the
values a `FORWARD` with that entry alone would return, up to float rounding
(the engine keeps single-row entries on ggml's single-row matmul kernel so
that on the CPU backend they match to about 1e-6 or better). Error messages
are at most 1024 bytes. A `TENSOR_BATCH` counts as one served response in
`requests_served`, whatever its entries' statuses.

Head mode output: `EMBED` returns the token embeddings (input to layer 0)
as an `f32` tensor.
`LOGITS` applies the final RMSNorm and output projection to its input (the
hidden state after the last layer). `LOGITS_OK` values are finite; `n_rows` is
1 when `only_last` is set, otherwise the input's `n_tokens`.

`OPEN_SESSION`, `CLOSE_SESSION` and `SHUTDOWN` reply `OK` on success. Every
request is answered either by its success type from the table or by `ERROR`;
any other reply is a protocol violation and the host kills the engine.

Opening a session whose id exists returns `BAD_STATE`; exceeding
`max_sessions` or `kv_budget_bytes` returns `BUDGET`. `n_ctx` outside
`1..n_ctx_max` returns `BAD_ARG`. In `FORWARD`, `pos` greater than the session
length returns `BAD_ARG` and `pos + n_tokens > n_ctx` returns `BUDGET`; a
`FORWARD` rejected for its arguments leaves the session unchanged. An unknown
session returns `BAD_STATE`.

Tokenizer: `TOKENIZE` with `add_bos = 1` puts the model's BOS token first if
the model has one. `TEXT` is the concatenation of each token's text piece;
special tokens (BOS, EOS, ...) produce no text.

`requests_served` in `STATS_OK` counts the successful responses sent before
this one.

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
