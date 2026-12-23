# CompuShare

CompuShare lets a group of machines run one large language model together.
Each provider runs a slice of the model's layers. Your machine keeps the
tokenizer and the first and last parts of the model, and sends each token
through the providers in turn.

It is free software (MIT). There are no tokens, credits or payments.

## Privacy, plainly

- Traffic between peers is encrypted and authenticated (libp2p Noise).
- **A provider that runs your request can read your prompt and the reply.**
  CompuShare does not encrypt inference, and no feature here hides your
  data from the providers you use.
- That is why private swarms are the default: you decide who may be a
  provider. Use people and machines you trust.
- The public network is opt-in. CompuShare warns you before your first
  request there.

Details: [docs/privacy.md](docs/privacy.md).

## Status

**v0.2.0, a full rewrite, in progress.** The Go version (v0.1) never worked
end to end and has been removed.

| Part | State |
| --- | --- |
| `cs-engine` (C++ layer engine, sandbox) | Written and tested on CPU; GPU paths compile but are untested |
| Wire protocol, identity, swarm membership | Written, fuzzed and property-tested |
| Model manifests, verified downloads, model store | Written and tested |
| Networking (libp2p, membership gate, discovery, relays, hole punching) | Written; home routers tested in simulation, not yet across real ones |
| Provider service, consumer pipeline, routing, audits | Written |
| `compushare` CLI and local OpenAI-compatible API | Written and tested |

Supported models: the `llama` architecture (Llama 2 and 3, Mistral,
TinyLlama and similar) and `qwen2`. Mixture-of-experts models are not
supported.

## Install

Release archives exist for Linux x86_64, macOS on Apple silicon and Windows
x86_64. Each is signed with [minisign](https://jedisct1.github.io/minisign/).
The installers check the signature and the SHA-256 checksum and refuse to
install on any mismatch. You need `minisign` installed first.

Linux and macOS (installs to `~/.local/bin`):

```sh
v=v0.2.0
curl -fLO "https://raw.githubusercontent.com/Akshat-Agrawal18/CompuShare/$v/scripts/install.sh"
less install.sh          # read it; check MINISIGN_PUBKEY against docs/releasing.md
bash install.sh --version "$v"
```

Windows (PowerShell):

```powershell
$v = 'v0.2.0'
Invoke-WebRequest "https://raw.githubusercontent.com/Akshat-Agrawal18/CompuShare/$v/scripts/install.ps1" -OutFile install.ps1
notepad install.ps1      # read it; check $MinisignPubKey against docs/releasing.md
powershell -ExecutionPolicy Bypass -File .\install.ps1 -Version $v -AddToPath
```

Please do not pipe the script straight into a shell. Download it from a
tagged release, read it, then run it. To verify an archive by hand, see
[docs/releasing.md](docs/releasing.md#verifying-a-release-by-hand).

Requirements: x86_64 builds need a CPU with AVX2 (2013 or newer). The Linux
build needs glibc 2.39 or newer (Ubuntu 24.04, Debian 13, Fedora 40 or
later); on older systems, build from source.

## Quick start: a private swarm with two providers and one consumer

Three machines on one local network: **alice** runs the swarm and a provider,
**bob** runs a second provider, **carol** chats. For machines in different
homes, see [across the internet](#across-the-internet).

1. Everyone creates a node identity:

   ```sh
   compushare init
   ```

2. Alice creates the swarm, with the address the others can reach her at
   (her IP on the local network and her peer id from `compushare status`).
   Her machine holds the swarm authority key, which signs every membership.
   Back it up and keep it private.

   ```sh
   compushare swarm create --name lab \
     --bootstrap /ip4/<alice's ip>/tcp/4001/p2p/<alice's peer id>
   ```

3. Bob and Carol send Alice their node keys (shown by `compushare status`).
   Alice issues invites with the right roles:

   ```sh
   compushare swarm invite --key <bob's key> --role provider
   compushare swarm invite --key <carol's key> --role consumer
   ```

   An invite may contain the swarm's pre-shared key. Send it over a private
   channel.

4. Bob and Carol join:

   ```sh
   compushare swarm join csinv1.…
   ```

5. Alice adds a model (a `llama` or `qwen2` GGUF file) and signs a manifest
   for it:

   ```sh
   compushare models add --name mymodel model.gguf
   compushare models sign --name mymodel -o mymodel.csm model.gguf
   ```

   The second command prints her publisher key. Bob and Carol trust that key
   and add the manifest file; the model data they need is fetched from the
   swarm.

   ```sh
   compushare models trust alice <alice's publisher key>
   compushare models add mymodel.csm
   ```

   A manifest pins every tensor of one GGUF file by BLAKE3 hash. Only
   manifests signed by a publisher in your keyring are accepted.

6. Alice and Bob start providing. Each serves as many layers as fit in its
   free memory, picking the ones the swarm covers least, and starts a
   sandboxed engine:

   ```sh
   compushare provide --model mymodel --listen /ip4/0.0.0.0/tcp/4001   # alice
   compushare provide --model mymodel                                  # bob
   ```

7. Carol chats, or serves an OpenAI-compatible API on `127.0.0.1` with the
   bearer token in her `api.token` file:

   ```sh
   compushare chat --model mymodel
   compushare serve --model mymodel
   ```

8. Check the swarm, and revoke members who leave:

   ```sh
   compushare swarm status
   compushare swarm revoke --key <member's key>
   ```

### Across the internet

Homes behind ordinary routers cannot call each other directly. Run
`compushare relay` on one machine with a public address (a small server is
enough), join it to the swarm like any member, and put its address in the
swarm's `--bootstrap`. The others then find each other through it, connect
directly where their routers allow it, and go through it where they do not.
See [NAT and relays](docs/operations.md#nat-and-relays).

Running a provider long term (resources, ports, NAT, logs, upgrades):
[docs/operations.md](docs/operations.md).

## How it works

```
 consumer                    provider A           provider B
 tokenizer, embedding  ──▶   layers 0–15    ──▶   layers 16–31
 output head, sampling ◀──────────────────────────────┘
```

For each token, the consumer embeds it and sends the hidden state to
provider A, which hands its output straight to provider B; the consumer
turns B's output into the next token. Every provider also returns its output
to the consumer, for audits and failover. Providers never see token ids or
output probabilities, but they do see hidden states, which can be turned
back into text.

- The Rust node owns everything that faces the network: rust-libp2p (QUIC
  or TCP, Noise, Kademlia, relays, hole punching), membership checks,
  signed records, routing and the CLI.
- `cs-engine` is a separate C++ process on a pinned llama.cpp/ggml. It talks
  to the node only over pipes, opens no sockets, and locks itself down after
  loading: seccomp and Landlock on Linux, Seatbelt on macOS, a job object on
  Windows (weaker; see the threat model).
- Model files are checked against a signed manifest, tensor by tensor,
  before the engine reads them. No program code is downloaded at runtime.
- Each consumer ranks providers only by what it has measured itself, and
  can audit a sample of steps on a second provider (on by default on the
  public network, opt-in in private swarms). Nothing reputational is
  gossiped.

- Providers batch steps from concurrent sessions into one engine call. This
  raises a provider's total throughput under load, but does not speed up a
  single stream. Consumers can set `[consumer] draft_model` to a small model
  with the same tokenizer and decode speculatively. On high-latency links
  with a good draft, expect about 1.5 to 3 times more tokens per second; with
  a poor draft, expect nothing. See
  [operations](docs/operations.md#batching-and-speculative-decoding).

More: [architecture](docs/architecture.md),
[threat model](docs/threat-model.md), [peer protocol](docs/protocol.md),
[engine](docs/engine.md), [engine pipe protocol](docs/engine-ipc.md),
[decisions](docs/decisions/).

## Build from source

You need Rust 1.88 or newer, CMake 3.21+, a C++20 compiler and git. Python
3.9+ is needed only for the engine tests.

```sh
git clone https://github.com/Akshat-Agrawal18/CompuShare.git
cd CompuShare

# Engine: fetches llama.cpp at the pinned commit and checks it.
engine/scripts/fetch-deps.sh
cmake -S engine -B engine/build -DCMAKE_BUILD_TYPE=Release -DCS_ENGINE_TESTS=OFF
cmake --build engine/build --config Release -j 4

# Node and CLI.
cargo build --release --locked -p compushare
```

The binaries are `target/release/compushare` and `engine/build/cs-engine`
(on Windows, `engine\build\Release\cs-engine.exe`). Keep both from the same
commit. For a GPU build of the engine, add the ggml option, for example
`-DGGML_CUDA=ON`. A source build keeps ggml's default `GGML_NATIVE=ON`,
which tunes the engine to your CPU, so do not copy it to older machines.

Tests:

```sh
cargo test --workspace --locked
python3 -m pip install -r tools/requirements.txt
cmake -S engine -B engine/build -DCMAKE_BUILD_TYPE=Release -DCS_ENGINE_TESTS=ON
cmake --build engine/build -j 4
ctest --test-dir engine/build --output-on-failure
```

## Security

Report vulnerabilities privately; see [SECURITY.md](SECURITY.md).

## License

MIT. See [LICENSE](LICENSE). Release archives also contain llama.cpp and
ggml (MIT), linked statically into `cs-engine`.
