# Running a provider

A provider serves a contiguous range of a model's layers to the members of
its swarm. This page covers what a provider needs, how it connects, where
to look when something goes wrong, and how to upgrade or remove it.

## Before you start

- You need a membership certificate with the **provider** or **admin**
  role. Consumers cannot serve layers. Ask your swarm admin for an invite.
- Anyone whose requests your machine runs can be read by you, and you can
  read theirs. Members trust providers with their prompts; see
  [privacy.md](privacy.md).
- Run providers on Linux when you can. The engine sandbox is strongest
  there; on Windows it does not block network or file access (see
  [threat-model.md](threat-model.md#engine-sandbox-by-operating-system)).

## Resources

**CPU.** Release builds for x86_64 need AVX2, FMA and F16C (Intel Haswell,
AMD Excavator or newer). Apple silicon builds need any M-series chip.

**Operating system.** The Linux release is built on Ubuntu 24.04 and needs
glibc 2.39 or newer. Older distributions should build from source.

**Memory for weights.** A provider holds only its layers. Roughly, its share
is the model file size times the fraction of layers it serves. A Llama 3 8B
model quantized to Q4_K_M is about 4.9 GB, so a provider serving 16 of its
32 layers needs about 2.5 GB for weights. Weights are read into memory, not
memory-mapped, so this is resident memory.

**Memory for sessions.** Each open session reserves its KV cache when it
opens:

```
KV bytes per session = layers served × 2 × n_embd_kv × n_ctx × 2
```

`n_embd_kv` is the key/value width (head size times KV heads). For Llama 3
8B it is 1024. Sixteen layers at a 4096-token context therefore take
16 × 2 × 1024 × 4096 × 2 bytes, about 256 MiB per session. The engine
refuses sessions that would exceed its KV budget, and the provider also
caps sessions in total and per peer.

**Disk.** The model store keeps the verified tensors you downloaded plus an
assembled slice file for the engine, so plan for about twice your share of
the model.

**How many layers.** Without `--layers` or `--blocks`, `provide` serves as
many layers as fit in memory: 80% of the RAM that is available when it
starts, minus 512 MiB. Per layer it counts the weights and the KV cache of
two sessions of `n_ctx_max` tokens, and it prints what it decided. Set
`[provider] memory_budget_mib` to give it a different budget; do this when
the engine uses a GPU (the estimate reads system RAM, not VRAM) or when the
machine is shared. Ranges of different providers may overlap and need not
line up.

**Bandwidth.** Each generated token sends one hidden state in and one out
per session: `n_embd` values, 2 bytes each as f16 (8 KiB for an 8B Llama),
or 4 bytes with `[consumer] wire_dtype = "f32"`. A prompt sends one row
per prompt token. With direct forwarding (`[consumer] direct_forwarding`,
on by default) the consumer uploads it once and the providers pass it
along, so a 2,000-token prompt for an 8B model uploads about 16 MiB
however many providers there are; without it, 16 MiB per provider. Each
provider also sends its result back to the consumer, so downloads stay one
per provider. For a generated token, latency matters more than throughput:
a token costs one trip around the chain (consumer, each provider in turn,
consumer), or a round trip per provider without direct forwarding.
`compushare chat --verbose` prints the time to the first token, tokens per
second, the bytes sent and received, and how many steps went provider to
provider.

**Direct forwarding on a provider.** A provider must be able to open
connections to the other providers of a route (the same addresses and
relays consumers use). A hand-off that cannot reach the next provider only
costs speed: the consumer notices within a few seconds and sends that step
itself, and after two such problems in one generation it stops relaying
for the rest of it. A provider keeps steps waiting for their input for at
most 300 s and hand-offs waiting for their step for at most 15 s (at most
64 of them and 256 MiB). Its metrics count `relay_steps`,
`relay_handoffs` and `relay_handoff_failures`.

**GPU.** `cs-engine` uses a ggml GPU backend when it was built with one and
finds a device, and falls back to the CPU. Release archives ship the CPU
build on Linux and Windows and Metal on macOS. For CUDA, Vulkan or ROCm,
build `cs-engine` from source with the matching ggml option (for example
`-DGGML_CUDA=ON`). GPU paths are compiled in CI but not yet tested.

## Ports and transports

By default a node listens on all interfaces, IPv4 and IPv6, on random ports:

| Transport | Default listen address |
| --- | --- |
| QUIC (UDP) | `/ip4/0.0.0.0/udp/0/quic-v1`, `/ip6/::/udp/0/quic-v1` |
| TCP | `/ip4/0.0.0.0/tcp/0`, `/ip6/::/tcp/0` |

Members behind home routers need no fixed port (see
[NAT and relays](#nat-and-relays)). A machine that others dial by address,
such as the bootstrap peer of a LAN swarm, should listen on a fixed port and
allow it through its firewall, for both UDP (QUIC) and TCP:

```sh
compushare provide --model <name> \
  --listen /ip4/0.0.0.0/udp/4001/quic-v1 --listen /ip4/0.0.0.0/tcp/4001
```

The same list can be set in `[net] listen` in `config.toml`.

If your swarm uses a pre-shared key (pnet), QUIC is turned off, because pnet
only wraps stream transports. Only the TCP port matters then.

All CompuShare protocols run inside these connections:

| Protocol | Purpose |
| --- | --- |
| `/compushare/2/auth` | Membership handshake (private swarms) |
| `/compushare/2/announce` | Signed provider records |
| `/compushare/2/session` | Open and close sessions |
| `/compushare/2/forward` | Hidden states in and out |
| `/compushare/2/relay` | Hidden states handed from one provider to the next |
| `/compushare/2/chunk` | Model data between peers |

libp2p's identify, ping, Kademlia, AutoNAT, relay and DCUtR protocols run
alongside them. In a private swarm, a peer may open only auth streams
(and identify, ping and relay traffic) to a node until that node has
verified its certificate; its Kademlia and CompuShare request streams are
refused until then. Peers that fail the membership handshake are
disconnected and that peer id is blocked for 10 minutes.

Consumers in a private swarm do not audit by default. To turn audits on,
add this to `config.toml`:

```toml
[consumer]
audit_rate = 0.05   # fraction of steps recomputed on a second provider
```

## NAT and relays

Most home connections are behind NAT: machines can call out, but nothing can
call in. CompuShare handles this without router settings, as long as the
swarm has **one machine with a public address** that the others can reach.

### The one public machine

Any small server with a public IP address will do, or a home machine with a
forwarded port. It needs no model and little memory:

```sh
compushare relay --external-address /ip4/<public ip>/udp/4001/quic-v1 \
  --external-address /ip4/<public ip>/tcp/4001
```

It listens on port 4001 (UDP and TCP) unless you pass `--listen`; open that
port in its firewall. It prints its peer id. Members find it through the
bootstrap address in their invite, so create the swarm with it:

```sh
compushare swarm create --name lab \
  --bootstrap /ip4/<public ip>/tcp/4001/p2p/<its peer id>
```

In a private swarm the relay must itself be a member (`compushare swarm
invite`, then `compushare swarm join` on the server). Joining it that way
keeps the swarm's authority key off the public server.

Without `--external-address` the node waits until other members have
confirmed its address (AutoNAT) before it relays.

### What the other members do

Nothing needs configuring. A node without a public address takes a slot on up
to two reachable peers (`[net] auto_relay`, on by default) and others dial it
through them. `compushare provide` says which case applies:

| Message | Meaning |
| --- | --- |
| `Reachable from other networks through relay …` | Behind NAT, and reachable. |
| `Reachable from other networks directly.` | It has a public address. |
| `Only machines on your local network can reach this one so far.` | No reachable relay. Check the public machine and the bootstrap address. |

When two members meet through a relay, both try **hole punching** (DCUtR) to
get a direct connection, and requests wait up to 3 s for it. If it works,
the relayed connection is closed and hidden states go straight between the
homes. If it does not (some routers pick a new port for every destination,
and many mobile and carrier-grade NATs do), everything keeps going through
the relay. It works, but each token also takes the trip to the relay and
back, and the relay's bandwidth carries it: put the relay close to your
members.

Hole punching normally runs over QUIC. A swarm with a pre-shared key has only
TCP, and TCP hole punching has been checked only on Linux, in simulation: on
Windows and macOS such a swarm may stay on the relay.

Relayed traffic stays end-to-end Noise encrypted. The relay sees who connects
to whom, when, and how much.

### Who relays for whom

`[net] relay_server` decides whether a node with a public address relays for
others. Unset, it does in a private swarm (members only; strangers are
refused) and does not on the public network. `compushare relay` always does.

| Limit per relay | Private swarm | Public network |
| --- | --- | --- |
| Relayed connections | 512 (64 per peer) | 64 (8 per peer) |
| Life of one connection | 24 hours | 1 hour |
| Bytes per connection | unlimited | 512 MiB |

So a member with a public address also spends bandwidth relaying for members
behind NAT. Set `relay_server = false` to stop that. Configuration files
written by earlier source builds contain `relay_server = false`; delete the
line to get the new behaviour.

`[net] relays` lists relays to keep a slot on even when a node has a public
address of its own.

## Running

```sh
compushare provide --model <name>
```

A provider picks the layer range that the swarm covers least, among ranges
that join cleanly onto ranges others already serve, downloads and verifies
those tensors, starts `cs-engine --sandbox`, and announces signed records.
Records are valid for 10 minutes by default and never more than an hour,
so a provider that stops disappears from routes soon after. A running
provider re-announces itself.

Run it under a service manager so it restarts after a crash or reboot, as
your normal user, not root. A minimal systemd user unit:

```ini
# ~/.config/systemd/user/compushare-provider.service
[Unit]
Description=CompuShare provider
After=network-online.target

[Service]
ExecStart=%h/.local/bin/compushare provide --model <name>
Restart=on-failure
RestartSec=10
NoNewPrivileges=yes

[Install]
WantedBy=default.target
```

```sh
systemctl --user daemon-reload
systemctl --user enable --now compushare-provider
loginctl enable-linger "$USER"   # keep it running when you log out
```

## Logs and health

- The node logs to stderr. `RUST_LOG` sets the level (for example
  `RUST_LOG=info,cs_net=debug`); the default is `info` for `provide`,
  `serve` and `relay`, and `warn` otherwise.
- `cs-engine` writes only log lines to its stderr, which the node forwards
  into its own log. On start after loading, a sandboxed engine logs
  `sandbox active:` followed by what was applied, for example
  `no_new_privs=on seccomp=on landlock_abi=6 rlimits=on`. If you see
  `Landlock unavailable`, your kernel lacks Landlock (Linux 5.13+) and the
  engine runs with seccomp only.
- Under systemd: `journalctl --user -u compushare-provider -f`.
- `compushare status` shows the node's keys, swarm membership, bootstrap
  addresses and installed models.

Things worth watching:

| Symptom | Likely cause |
| --- | --- |
| `peer refused` with a reason | A peer failed the membership check: expired or revoked certificate, wrong swarm, clock far off. |
| `cannot listen` | The port is taken or the address is not on this machine. |
| `bootstrap address lacks /p2p/<peer id>` | A bootstrap multiaddr without the peer id suffix; it is ignored. |
| Engine exits with status 3 | Sandbox lockdown failed. The provider will not serve unsandboxed. |
| Engine exits with status 2 | It received a malformed frame; the node restarts it. Report this as a bug. |
| Sessions refused with `BUDGET` | KV budget, total context or session caps are reached. |

Keep the system clock in sync (NTP). Certificates allow 5 minutes of skew
and provider records 2 minutes.

## Batching and speculative decoding

A provider batches steps from concurrent sessions into one engine call. The
defaults suit most machines:

```toml
[provider]
batch_window_ms = 2    # longest wait for more steps; 0 turns waiting off
batch_max_rows = 512   # most rows per batch
```

The wait applies only when other sessions were active in the last second, so
a provider with one user never waits. Batching raises total throughput when
several sessions are decoding at once, because one read of the weights
serves all of them. It does not make a single stream faster. The provider's
metrics count `forward_batches` (engine calls) and `batched_steps` (steps
they carried). The ratio is the average batch size.

A consumer can draft tokens with a small local model and have the swarm
check several at once:

```toml
[consumer]
draft_model = "/path/to/small-model.gguf"   # same tokenizer and vocabulary
draft_tokens = 4                            # start value; adapts from 1 to 8
```

The draft must use the same vocabulary, BOS and EOS tokens and tokenizer as
the main model, for example a 1B model from the same family. If it does not,
the consumer refuses to start with `draft model ... refused`. The draft runs
entirely on the consumer and reserves up to 1 GiB for its KV cache.

What to expect: each pass through the chain yields one token plus every
accepted draft token. On links with high round-trip times and a draft that
agrees often, expect about 1.5 to 3 times more tokens per second. On a fast
local network, or with a draft that is often wrong, expect no gain or a
small loss. The node logs a `speculative decoding` line after each request
with the acceptance rate, and `compushare chat --verbose` prints
`[speculative: A of P draft tokens accepted (X%)]`. If the rate stays under
about 30%, remove `draft_model`.

## Upgrading

1. Read the release notes in `CHANGELOG.md` for protocol or file format
   changes. The protocols are versioned (`/compushare/2/...`); a change to
   that number means old and new nodes cannot talk.
2. Stop the provider (`systemctl --user stop compushare-provider`). Open
   sessions end and consumers fail over to other providers.
3. Install the new version with the verified installer (see the README),
   for example `./install.sh --version v0.2.1`. It replaces `compushare`
   and `cs-engine` together; always keep the two from the same release.
4. Start the provider again.

Keys, certificates, the keyring and the model store are kept across
upgrades.

## Uninstalling

1. Stop and disable the service:
   `systemctl --user disable --now compushare-provider`, then remove the
   unit file.
2. Remove the binaries: `rm ~/.local/bin/compushare ~/.local/bin/cs-engine`
   (on Windows, delete `%LOCALAPPDATA%\Programs\CompuShare` and remove it
   from your PATH).
3. Remove the config and data directories if you no longer need them. They
   hold your node key, membership certificate, keyring, local peer stats and
   the model store. `compushare status` prints both paths.

**If you are a swarm admin, back up the authority key first.** Without it
nobody can invite members or revoke them, and the swarm has to be recreated.
Ask the admin to revoke your certificate when you leave a swarm for good.
