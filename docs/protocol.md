# CompuShare v2 peer protocol

This document specifies the bytes that cross the network between CompuShare
nodes, and the signed formats they exchange (records, certificates, invites,
manifests). The reference implementation is `crates/cs-proto` (wire formats),
`crates/cs-identity` (membership) and `crates/cs-models` (manifests). The
engine pipe protocol between a node and its local `cs-engine` is separate; see
[engine-ipc.md](engine-ipc.md).

All peers run inside a private swarm. Transport is rust-libp2p (QUIC/TCP with
Noise, optionally a pnet pre-shared key). Each protocol below is a libp2p
stream protocol: the dialer opens a stream, writes one request frame, reads
one response frame and closes the stream.

## 1. Canonical encoding

Every message uses one encoding with exactly one valid byte form per value,
so that signatures over encodings are well defined. Decoders reject anything
else.

| type | encoding |
| --- | --- |
| `u8 u16 u32 u64 i32` | fixed width, little-endian |
| `f32` | IEEE-754 binary32, little-endian; NaN and ±Inf rejected |
| `bool` | one byte, `0` or `1`; other values rejected |
| `[N]` | `N` raw bytes |
| `bytes` | `u32 len` + `len` bytes; each field has its own maximum, checked before allocation |
| `str` | `bytes` that must be valid UTF-8 |
| `option<T>` | `bool present` + `T` if present |
| `seq<T>` | `u32 count` + elements; each field has a maximum count, and a count that cannot fit in the remaining input is rejected before allocation |
| enum | tag byte (or `u16`/`u32` where stated); unknown tags rejected |

A top-level value must consume its whole buffer: trailing bytes are an error.
A decoded value always re-encodes to the identical bytes (this property is
fuzzed and property-tested).

## 2. Framing

```
u32 len      little-endian, 1 <= len <= MAX_FRAME(message type)
len bytes    the message encoding
```

The length is checked against the limit for the message type *before* any
buffer is allocated. A zero length, an over-limit length, truncation, or a
payload that does not decode exactly is a protocol error; the receiver closes
the stream. A clean EOF before the first length byte means the peer closed
the stream.

| messages | MAX_FRAME |
| --- | --- |
| announce request / response | 8 KiB |
| session request / response | 4 KiB |
| forward request / response | 64 MiB + 64 (tensor data at most 64 MiB) |
| relay request / response | 64 MiB + 2 KiB (tensor data at most 64 MiB) |
| chunk request | 1 KiB |
| chunk response | 4 MiB + 2 KiB |
| auth request / response | 3 MiB (see section 14) |

## 3. Shared types

| name | encoding |
| --- | --- |
| `ManifestId` | `[32]` (see §9) |
| `SwarmId` | `[32]`, `BLAKE3-derive_key("compushare swarm-id v1", authority_public_key)` |
| `PeerKey` | `[32]` raw Ed25519 public key; the libp2p `PeerId` is derived from it |
| `SessionId` | `[16]`, random, chosen by the provider |
| `LayerRange` | `u32 start`, `u32 end`; `start < end <= 4096` (half-open) |
| `Backend` | `u8`: 0 CPU, 1 CUDA, 2 Metal, 3 Vulkan, 4 ROCm |
| `DType` | `u8`: 0 f32, 1 f16 |
| `Tensor` | `u8 dtype`, `u32 n_tokens`, `u32 n_embd`, `bytes data` |
| `Error` | `u16 code`, `str message` (<= 1024 bytes) |

`Tensor` rules: `1 <= n_tokens <= 65536`, `1 <= n_embd <= 65536`,
`len(data) == n_tokens * n_embd * size(dtype)` exactly, row-major, one row
per token, and every element finite (f16 values with all exponent bits set
are rejected).

Error codes:

| code | name | meaning |
| --- | --- | --- |
| 1 | BAD_REQUEST | malformed or out-of-range request |
| 2 | UNAUTHORIZED | not a swarm member, or role not allowed |
| 3 | NOT_FOUND | manifest, tensor, session or range not served here |
| 4 | BUSY | no free sessions / capacity; retry elsewhere |
| 5 | BUDGET | context, memory or size limit |
| 6 | BAD_STATE | not valid now (e.g. wrong step) |
| 7 | INTERNAL | provider failure |
| 8 | UNSUPPORTED | dtype or architecture not supported |
| 9 | RATE_LIMITED | too many requests |
| 10 | TIMEOUT | provider's engine timed out |
| 11 | EXPIRED | session or record expired |
| 12 | RELAY | a relayed step did not get its input, or was withdrawn; not the answering provider's fault |

The message text is for logs only; decisions use the code.

## 4. Signatures

All signatures are Ed25519 over `context || 0x00 || body`, where `body` is
the canonical encoding of the signed value. Verification is strict
(`verify_strict`: non-canonical signatures and small-order keys rejected).

| context | signer | body |
| --- | --- | --- |
| `compushare/announce/v1` | provider node key | `ProviderRecord` |
| `compushare/membership/v1` | swarm authority | `MembershipCert` |
| `compushare/revocation/v1` | swarm authority | `RevocationList` |
| `compushare/manifest/v1` | manifest publisher | `Manifest` |

## 5. `/compushare/2/announce`

```
ProviderRecord:
  SwarmId swarm_id      the record is only valid in this swarm
  PeerKey peer          the provider (signer)
  ManifestId manifest_id
  LayerRange layers
  Backend backend
  f32 throughput_tps    0 <= x <= 1e7, self-measured
  u32 free_sessions     <= max_sessions
  u32 max_sessions
  u32 n_ctx_max         1..=2^20
  u64 issued_at         unix seconds
  u64 expires_at        issued_at < expires_at <= issued_at + 3600
  u64 seq               higher replaces lower for (peer, manifest_id, layers)

SignedProviderRecord: ProviderRecord, [64] signature

AnnounceRequest:
  tag 1 Query  option<ManifestId>        ask for the responder's records
  tag 2 Push   seq<SignedProviderRecord> (<= 16) push the sender's own records
AnnounceResponse:
  tag 1 Records seq<SignedProviderRecord> (<= 16)
  tag 2 Ack
  tag 255 Error
```

A receiver accepts a record only if the signature verifies, `swarm_id` is its
swarm, `issued_at <= now + skew`, `now < expires_at + skew`, and `peer` holds
a valid membership certificate with a role that may provide. Records are
claims, never relayed reputation: consumers rank providers by their own
measurements.

## 6. `/compushare/2/session`

```
SessionRequest:
  tag 1 Open   ManifestId manifest_id, LayerRange layers, u32 n_ctx (1..=2^20), DType dtype
  tag 2 Close  SessionId
SessionResponse:
  tag 1 Opened SessionId, u32 n_ctx, u32 idle_timeout_ms
  tag 2 Closed SessionId
  tag 255 Error
```

The provider picks a random session id and binds it to the opening peer; it
must reject forward or close calls for that session from any other peer.
A provider refuses `Open` with `UNSUPPORTED` for a `dtype` its engine does
not accept.

`layers` may be the provider's whole served range or any contiguous part of
it. The session then runs only those layers, and its inputs and outputs are
the hidden states before `layers.start` and after `layers.end - 1`. A range
that reaches outside the served one is refused with `NOT_FOUND`. A provider
whose engine cannot run part of its range refuses with `UNSUPPORTED`.

Consumers send f16 hidden states by default and f32 on request. When a
result does not fit in f16 the provider answers the forward with
`BAD_REQUEST`; the consumer then opens f32 sessions and replays.

## 7. `/compushare/2/forward`

```
ForwardRequest:  SessionId session_id, u64 step, u32 pos, Tensor tensor
ForwardResponse:
  tag 1 Ok     u64 step, Tensor tensor
  tag 255 Error
```

`step` increases by one per request within a session (replay and reordering
detection). `pos` is the position of the first row; `pos + n_tokens` must not
overflow `u32`. A smaller `pos` than the session length truncates the KV
cache (regeneration, failover replay). An `Ok` response must echo `step` and
have the same `dtype`, `n_tokens` and `n_embd` as the request; the client
checks this (`ForwardResponse::check_matches`).

A provider caps the rows per request (`n_tokens`, 512 by default; more is
`BUDGET`) and charges rows to a per-peer token bucket (256 rows/s, burst of
twice the context size by default; over budget is `RATE_LIMITED`). A request
rejected before it reaches the engine leaves the session as it was. If the
engine fails the step, the provider ends the session and frees its engine
state; later calls for it get `NOT_FOUND`.

## 7a. `/compushare/2/relay`

Direct forwarding: providers hand hidden states straight to the next
provider of a route, so the consumer uploads each step once and a step's
critical path is consumer, hop 1, hop 2, and so on, back to the consumer,
instead of one round trip per hop.

```
PeerKey next.peer; SessionId next.session_id; u64 next.step     (NextHop)
RelayInput:
  tag 1 Tensor     Tensor tensor
  tag 2 Upstream   PeerKey peer, u32 n_tokens (1..=65536)
RelayRequest:
  tag 1 Step       SessionId session_id, u64 step, u32 pos, RelayInput input,
                   bool has_next, NextHop next (when has_next)
  tag 2 Pass       SessionId session_id, u64 step, u32 pos, Tensor tensor
  tag 3 Cancel     SessionId session_id, u64 step
Handoff:
  tag 0 None
  tag 1 Started
  tag 2 Failed     Error
RelayResponse:
  tag 1 Output     u64 step, Tensor tensor, Handoff handoff
  tag 2 Accepted
  tag 3 Cancelled  bool withdrawn
  tag 255 Error
```

For one step the consumer sends a `Step` to every hop of the route at once.
Hop 1's carries the input tensor; every later hop's names the previous hop
as `Upstream`, the only peer whose input it takes. Each `Step` but the last
names the next hop's peer, session and step. `pos + n_tokens` must not
overflow `u32`.

- **Step** (consumer to provider). Only the peer that opened the session may
  send it; anyone else gets `NOT_FOUND`. `step` may be the session's next
  step or up to 8 beyond it (`BAD_STATE` otherwise): a step sent ahead waits
  until the session has run every earlier step, so a consumer can stream a
  prompt's chunks through the route. A step with an `Upstream` input waits
  for a `Pass` from exactly that peer, at the same `pos` and row count (at
  most `relay_wait`, 300 s by default; then `RELAY`). The step then runs
  exactly like a `/compushare/2/forward` request from the owner, with the
  same checks, row cap and rate limit. When it names a next hop, the
  provider starts a `Pass` of its output to that peer and answers its own
  step without waiting for the pass: `Output` carries the output (same shape
  and dtype as the input, `step` echoed) and `handoff` says whether the pass
  started. Whether it arrived shows in the next hop's answer.
- **Pass** (provider to provider). Data only. It completes only a waiting
  `Step` that names the sender as `Upstream`, for the same session, step,
  position and row count, and never starts work by itself. A pass that
  arrives before its step waits (at most `relay_pass_wait`, 15 s by default;
  at most 64 passes and 256 MiB per provider, `BUSY` beyond). The answer is
  `Accepted` once a step took it; `NOT_FOUND` when a different step waits
  there; `RELAY` when no step came.
- **Cancel** (consumer to provider). From the session's owner only.
  `withdrawn = true` means the step will not run: it was waiting for its
  input or its turn (it then answers `RELAY`), or it has not arrived yet (it
  is refused with `RELAY` when it does; the last 1,024 such withdrawals are
  remembered). `false` means it ran or is running, or the sender does not
  own the session.

The consumer still receives every hop's output. It books each hop exactly
as with `/compushare/2/forward` (history for replay, step counter, audits on
the same fraction of steps). If hop `i + 1` has not answered within a grace
period after hop `i` (2 s plus three times the transfer time at 10 Mbit/s),
the consumer cancels it; when the cancel withdraws the step, it sends the
step again over `/compushare/2/forward` itself. Any failure (a provider that
does not speak this protocol, a pass that could not start or did not arrive,
an audit that replaced an output) ends relaying for that step: the consumer
first cancels the steps still waiting and books those that ran, then
continues hop by hop with the usual failover. After two relay problems in
one generation it stops relaying for the rest of it.

What a provider learns: the peer and session that come after it on the
route (from `next`) and the peer before it (from `Upstream`). Without
relaying it learns neither. It still sees only its own layers' hidden
states, as before.

## 8. `/compushare/2/chunk`

```
ChunkTarget:   u8 tag: 0 Header | 1 Tensor + str name (1..=256 bytes)
ChunkRequest:  ManifestId manifest_id, ChunkTarget target, u64 offset, u32 len (1..=4 MiB)
ChunkResponse:
  tag 1 Data   bytes (1..=4 MiB), exactly `len` bytes
  tag 255 Error
```

`offset` is relative to the target (the header blob or one tensor's data).
`offset + len` must not overflow and must lie inside the target as given by
the manifest. The requester never trusts a chunk on its own: sizes come only
from the signed manifest, and every completed blob is checked against its
BLAKE3 hash before use.

## 9. Model manifests

A manifest pins one GGUF file. Encoding (strings and sequences per §1):

```
u8   version = 1
str  name (<= 128)
str  arch (<= 64)
u32  n_layer, n_embd, n_head, n_head_kv, n_ff, n_vocab, n_ctx_train
str  source_url (<= 2048)
str  source_revision (<= 256)
u64  file_size
u32  gguf_version
u32  alignment                power of two
u64  header_size              bytes before the data section, aligned
[32] header_blake3            BLAKE3 of bytes [0, header_size)
seq  tensors (<= 65536), each:
  str  name (1..=63)
  u32  ggml_type
  u8   n_dims (1..=4), then n_dims x u64 dim (each >= 1)
  u64  offset                 absolute in the original file
  u64  size                   must equal ggml_nbytes(type, shape)
  [32] blake3

SignedManifest: Manifest, [32] publisher public key, [64] signature
```

Tensors are in ascending offset order, do not overlap, start at or after
`header_size`, are aligned relative to it and end within `file_size`.

`ManifestId = BLAKE3-derive_key("compushare manifest-id v1", Manifest encoding)`.
The signature does not enter the id, so a re-signed manifest keeps its id.
Nodes accept a manifest only if its publisher is in their keyring.

Slice GGUFs given to the engine contain the original metadata section byte
for byte, only the selected tensors (`blk.{i}.*` for a layer range plus
`rope_freqs.*`, or the head set `token_embd.*`, `output_norm.*`, `output.*`,
`rope_freqs.*`), tensor offsets recomputed from 0 and every tensor padded to
the alignment, as ggml's own writer does.

## 10. Membership

```
MembershipCert:
  SwarmId swarm_id
  [32] subject                 member's node public key
  u8   role                    1 admin, 2 provider, 3 consumer
  u64  not_before, not_after   unix seconds; not_before < not_after, span <= 5 years
  u64  serial
SignedCert: MembershipCert, [64] signature        (153 bytes)

RevocationList:
  SwarmId swarm_id
  u64 version                  accepted only if newer than the held version
  u64 issued_at
  seq<u64> revoked_serials     strictly ascending (<= 65536)
  seq<[32]> revoked_keys       strictly ascending (<= 65536)
SignedRevocationList: RevocationList, [64] signature
```

A certificate is valid at `now` with skew `s` when the authority signature
verifies, `swarm_id` matches the authority, `now + s >= not_before`,
`now < not_after + s`, and neither its serial nor its subject is revoked.
Admins and providers may provide; all roles may consume.

## 11. Invite tokens

Text form `csinv1.` + base64url (no padding) of:

```
u8   version = 1
[32] swarm_id                  must equal the id derived from the authority key
[32] authority public key
str  swarm_name (<= 64)
SignedCert                     the invitee's certificate
option<[32]> pnet pre-shared key
seq<str> bootstrap multiaddrs (<= 16, each <= 512 bytes)
```

The invitee checks that the certificate verifies and names its own key. A
token with a PSK is a secret.

## 12. Key files

Node, authority and publisher keys: one line
`compushare-key v1 <node|authority|publisher> <base64url 32-byte seed>\n`,
mode `0600`, written to a temporary file, fsynced and hard-linked into place
(never overwriting an existing file). Loading refuses files readable or
writable by group or others.

pnet keys use the libp2p format:

```
/key/swarm/psk/1.0.0/
/base16/
<64 hex digits>
```

## 13. Fuzzing

Fuzz targets (cargo-fuzz layout, excluded from the workspace):

- `crates/cs-proto/fuzz`: `announce`, `session`, `forward`, `relay`, `chunk`,
  `frame_stream`, `identity` (certificates, revocation lists, invites, PSKs).
- `crates/cs-models/fuzz`: `gguf_parse`, `manifest_decode`.
- `crates/cs-engine-host/fuzz`: `engine_codec`.

Run with nightly: `cd crates/cs-proto/fuzz && cargo +nightly fuzz run forward`.
On stable, the same targets build with coverage instrumentation and run as
plain libFuzzer binaries:

```sh
RUSTFLAGS="-Cpasses=sancov-module -Cllvm-args=-sanitizer-coverage-level=4 \
  -Cllvm-args=-sanitizer-coverage-inline-8bit-counters \
  -Cllvm-args=-sanitizer-coverage-pc-table \
  -Cllvm-args=-sanitizer-coverage-trace-compares --cfg fuzzing -Cdebug-assertions" \
  cargo build --release --bins --target x86_64-unknown-linux-gnu
./target/x86_64-unknown-linux-gnu/release/forward -max_total_time=60 corpus/
```

Property tests with the same invariants run under `cargo test`.

## 14. `/compushare/2/auth`

The membership handshake. It is implemented in `crates/cs-net` (`auth.rs`),
not in `cs-proto`, and uses the same framing (section 2) with a 3 MiB frame
limit, which fits a certificate plus a full revocation list.

```
AuthHello:
  u8   version                 1
  SwarmId swarm_id
  SignedCert cert              the sender's membership certificate (section 10)
  option<SignedRevocationList> revocations   the newest list the sender holds
AuthRequest:  AuthHello
AuthResponse:
  tag 1   Ok    AuthHello      the responder's own hello
  tag 255 Error ErrorMsg
```

In a private swarm, as soon as a connection is established, each side opens
an auth stream and sends its hello. A receiver accepts a hello only if
`swarm_id` is its own swarm, the certificate is valid under section 10
(authority signature, validity window with skew, not revoked by the newest
list either side holds) and the certificate's `subject` equals the Ed25519
key behind the remote libp2p peer id. A certificate copied from another
member therefore fails: the Noise handshake already proved the peer holds the
key of its peer id. The receiver checks the certificate first and looks at
the revocation list in the hello only if the certificate passes, so a
non-member cannot make it verify or store a list; the cheap swarm and
version checks run before the list's signature check.

A peer is *ready* only when both directions succeeded: we verified its hello
and it answered our request with `Ok`. Each connection has a gate for
inbound streams. Until the node has verified the peer's hello, the gate is
closed and every inbound `session`, `forward`, `relay`, `chunk`, `announce` and
Kademlia stream from that peer is refused during protocol negotiation,
before any of its bytes are read; at most 2 auth streams may be open at
once. The node opens the gate after verifying the hello and before it sends
its `Ok`, so a peer that has seen `Ok` finds the gate open. Requests that
arrive after the gate opens but before the peer is ready fail with
`Unauthorized`. At most 64 connections from peers that are not yet
verified are kept; more are closed. A peer that fails is disconnected and
blocked for 10 minutes (per peer id). A peer that sends `Error` is treated
the same way. The disconnect comes 1 to 1.5 seconds after the verdict, not
at once: both hellos cross at the same time, and closing straight away
could drop the refusal or the other side's hello in flight, so one side
would never learn the outcome. Until then only the auth protocol is open to
that peer, and any further auth request gets `Error`.

Revocation lists spread through the handshake: a receiver that sees a newer
list signed by its authority adopts and persists it, re-checks every
connected peer against it and disconnects those it now revokes. Every ready
peer is also re-checked periodically so that certificates that expire drop
off.

In public mode no handshake runs. Any peer may use the other protocols,
subject to the rate and connection limits, and records are accepted on
their signature alone.

Kademlia runs under a swarm-specific protocol name,
`/compushare/2/kad/<first 8 bytes of swarm_id in hex>`, so the DHTs of
different swarms do not merge. The DHT stores only *provider announcements*
under two keys: BLAKE3 in derive-key mode with context
`compushare dht-manifest-key v1` over (swarm, manifest), and with context
`compushare dht-range-key v1` over (swarm, manifest, layer range). The signed
`ProviderRecord` itself is fetched directly from the provider with an
`announce` Query, so the DHT never relays signed claims. In a private swarm
a node refuses inbound Kademlia streams until the peer's gate opens (see
above), and adds Kademlia routing entries only for ready peers. Identify is
not gated: without a pnet key, an outsider that connects learns our listen
addresses, supported protocols and agent version. Use a PSK to hide those.

