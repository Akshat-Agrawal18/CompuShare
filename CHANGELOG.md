# Changelog

All notable changes to CompuShare are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
[Semantic Versioning](https://semver.org/). Before 1.0, a minor version may
break compatibility.

## [Unreleased]

### Added

- **Machines behind home routers can reach each other.** A node without a
  public address takes a slot on a reachable peer (`[net] auto_relay`, on
  by default), the two ends try hole punching, and traffic stays on the
  relay only when that fails. New command `compushare relay` for the one
  machine with a public address, and `--external-address` /
  `[net] external_addresses` to declare it. `provide` says whether other
  networks can reach it. See
  [NAT and relays](docs/operations.md#nat-and-relays).
- `tools/nat_testbed.sh` runs the real binaries behind simulated home
  routers (Linux network namespaces).
- **Routes over overlapping layer ranges.** A session may cover any
  contiguous part of the range a provider serves, so providers whose
  ranges overlap or do not line up still form a route. Failover and audits
  accept any provider that covers the hop's layers. New engine message
  `OPEN_SESSION_RANGE`.
- **Providers size themselves.** `compushare provide` without `--layers`
  or `--blocks` serves as many layers as fit in free memory
  (`[provider] memory_budget_mib` overrides the estimate) instead of
  trying to load the whole model.
- **Pipelined prefill.** With several providers, prompt chunks overlap
  across hops (`[consumer] pipelined_prefill`, on by default).
- **Direct forwarding.** Providers hand hidden states straight to the next
  provider of the route over the new `/compushare/2/relay` protocol, so a
  token costs one trip around the chain instead of a round trip per hop,
  and a prompt is uploaded once instead of once per provider. Every
  provider still answers the consumer, so audits and failover are
  unchanged, and any relay problem falls back to the old path.
  `[consumer] direct_forwarding`, on by default, also on the public
  network. New error code `RELAY` (12).
- `compushare chat --verbose` prints time to first token, tokens per
  second and bytes of hidden states transferred.

### Changed

- In a private swarm, a node with a public address relays for members
  behind NAT unless `[net] relay_server = false`. Configuration files
  written by earlier source builds contain that line; delete it to get the
  new behaviour.
- **Providers learn their neighbours on a route** when direct forwarding is
  on: the peer before and the peer after them. The public-network warning
  says so.

- **Hidden states travel as f16 by default**, half the bytes. A generation
  falls back to f32 by itself when a value does not fit. f16 rounds, so
  output can differ from a local run where two tokens were nearly tied;
  set `[consumer] wire_dtype = "f32"` for exact results.
- Sessions are opened on all hops of a route at once.
- Placement picks the least-covered window anywhere in the model.

See [decision 0004](docs/decisions/0004-capacity-and-transfer.md).

### Fixed

- Two peers that dialled each other over TCP and QUIC at once could be left
  with the membership handshake done on one side only, until they
  reconnected. In chains of several providers this silently switched direct
  forwarding off and made generation several times slower.
- A bootstrap peer that started after the others was not found.

## [0.2.0] - unreleased

A rewrite from scratch. The Go implementation (v0.1) never ran end to end
and has been removed. v0.2 is a Rust node and a sandboxed C++ inference
engine. See [decision 0002](docs/decisions/0002-v2-architecture.md).

### Changed

- **Privacy claims.** CompuShare no longer claims homomorphic or any other
  encryption of inference. Traffic between peers is encrypted; providers
  that run your request can read it. See [docs/privacy.md](docs/privacy.md)
  and [decision 0001](docs/decisions/0001-privacy-guarantee.md).
- **Layer split.** Each provider runs a contiguous range of transformer
  blocks and downloads only those weights. The consumer keeps the
  tokenizer, embedding and output head. Only hidden-state tensors of a
  checked shape cross the network. Previously, providers exposed llama.cpp
  `rpc-server` and the consumer had to hold the whole model.
- **Private swarms by default.** Membership certificates signed by a swarm
  authority, revocation lists, invite tokens and an optional pnet
  pre-shared key decide who may connect. The public network is opt-in.
- **Trust from first-hand data only.** Each consumer ranks providers by its
  own measurements and audits. The gossiped karma system is gone.

### Added

- `cs-engine` (C++20, pinned llama.cpp `b12087`): head and blocks modes for
  `llama` and `qwen2` architectures, per-session F16 KV caches with budgets,
  a strict pipe protocol ([docs/engine-ipc.md](docs/engine-ipc.md)), and a
  post-load sandbox: seccomp, Landlock and rlimits on Linux, Seatbelt on
  macOS, a job object on Windows.
- Peer protocol `/compushare/2/*` over rust-libp2p with QUIC (TCP
  fallback), Noise, Kademlia, AutoNAT, relays and DCUtR hole punching; a
  membership handshake; per-peer rate limits and frame limits checked
  before allocation ([docs/protocol.md](docs/protocol.md)).
- Signed model manifests with a BLAKE3 hash for every tensor, a publisher
  keyring, resumable verified downloads over HTTP and from peers, and a
  content-addressed model store.
- Consumer pipeline with route planning across network prefixes, failover
  with replay, and sampled audits (5% of steps by default) that stop using
  a provider whose output disagrees.
- Fuzz targets for every wire format, certificates, invites, manifests,
  GGUF parsing and the engine codecs; property tests; sanitizer builds of
  the engine in CI.
- Release workflow: archives for Linux x86_64, macOS Apple silicon and
  Windows x86_64, SHA-256 checksums, CycloneDX SBOMs, minisign signatures
  ([docs/releasing.md](docs/releasing.md)).
- `scripts/install.sh` and `scripts/install.ps1`, which refuse to install
  unless the signature, its version and the checksum all match.
- Documentation: [architecture](docs/architecture.md),
  [threat model](docs/threat-model.md), [operations](docs/operations.md),
  [security policy](SECURITY.md).

### Removed

- The Go implementation, its mock homomorphic-encryption engine, runtime
  downloads of llama.cpp binaries, and gossiped karma.

### Known limitations

- Speed over the internet is bounded by one round trip per provider per
  token.
- GPU backends compile but are not tested yet. Release archives ship CPU
  builds for Linux and Windows and Metal for macOS.
- On Windows the engine sandbox does not restrict network or file access.

[Unreleased]: https://github.com/Akshat-Agrawal18/CompuShare/compare/v0.2.0...HEAD
[0.2.0]: https://github.com/Akshat-Agrawal18/CompuShare/releases/tag/v0.2.0
