# Threat model

This page lists what CompuShare v2 protects, from whom, how, and what is
left over. It describes the code in this repository at v0.2.0.

Read [privacy.md](privacy.md) first. The short version: traffic between
peers is encrypted, but **a provider that runs your request can read it**.
Nothing in this model changes that.

## Assets

| Asset | Where it lives | Why it matters |
| --- | --- | --- |
| Prompts and responses | Consumer; hidden states at each provider in the route | User data. Hidden states can be inverted back to text. |
| Swarm authority key | The admin's machine | Signs every membership certificate and revocation list. Whoever holds it controls the swarm. |
| Node keys | Every node | Identify the node; bound to its membership certificate. |
| pnet pre-shared key | Every member; inside invite tokens | Keeps non-members from completing a transport handshake. |
| Publisher keys and keyring | Publisher; every node's keyring | Decide which model manifests a node accepts. |
| Model files | Local content-addressed store | Weights the engine loads. |
| Provider compute | Providers | CPU, GPU, memory and bandwidth donated to the swarm. |
| Local API token | Consumer | Guards the OpenAI-compatible API. |
| Release signing key | GitHub secret `MINISIGN_SECRET_KEY` | Signs release archives that users install. |

## Actors

| Actor | Capabilities assumed |
| --- | --- |
| Network attacker | Sees, drops, delays, replays and injects packets between peers. |
| Outsider | Not a swarm member. Can find and dial nodes, send arbitrary bytes. |
| Malicious member | Holds a valid certificate (provider or consumer role). Can run modified software. |
| Malicious provider | A member that serves layers: reads what it processes, can return wrong outputs, can stall. |
| Malicious publisher | Its key is in your keyring, but the model it signs is harmful. |
| Local user | Another account, or another program, on the same machine. |
| Compromised engine | Code execution inside `cs-engine`, for example through a ggml bug triggered by input. |
| Supply-chain attacker | Tampers with a dependency, the build, a release asset or the installer download. |

Out of scope: an attacker with root or administrator rights on your
machine; physical access; side channels in the CPU or GPU; a compromised
operating system.

## Trust boundaries

```
 ┌───────────────────────── consumer machine ─────────────────────────┐
 │  you ── 127.0.0.1 API (bearer token) ───────────┐                   │
 │                                                 ▼                   │
 │   compushare node ── pipes ──▶ cs-engine (head)   [sandbox]  (B2)   │
 │        │                                                            │
 └────────┼────────────────────────────────────────────────────────────┘
          │ (B1) libp2p: Noise, optional pnet, auth handshake
 ┌────────▼───────────────── provider machine ─────────────────────────┐
 │   compushare node ── pipes ──▶ cs-engine (blocks) [sandbox]  (B2)   │
 └────────▲────────────────────────────────────────────────────────────┘
          │ (B3) model data: HTTP range requests or /compushare/2/chunk,
          │      checked against a signed manifest
     model host / peers

 (B4) build and release: GitHub Actions → signed archive → install script
```

- **B1, peer to peer.** Everything that crosses it is untrusted until it is
  decoded strictly and, in a private swarm, until the peer passes the
  membership handshake. Hidden states that cross it are readable by the
  provider that receives them.
- **B2, node to engine.** The engine is treated as hostile after it reads
  data that came from the network. The node validates tensors before
  sending them and treats any malformed reply as fatal for that engine.
- **B3, model data.** Bytes are trusted only after they match the BLAKE3
  hash in a manifest signed by a key in your keyring.
- **B4, release.** Users trust binaries only after the minisign signature
  and SHA-256 check in the installer pass.

## Threats and mitigations

Ratings are likelihood × impact for a private swarm unless stated.

### B1: peer to peer

| STRIDE | Threat | Rating | Mitigation | Residual risk |
| --- | --- | --- | --- | --- |
| Spoofing | An outsider poses as a member. | High | Noise authenticates the peer's Ed25519 key. The `/compushare/2/auth` handshake requires a certificate signed by the swarm authority whose subject is that same key. Until it passes, this node refuses the peer's inbound Kademlia and request streams during protocol negotiation, other protocols answer `UNAUTHORIZED`, and the peer is not added to the routing table. A failed handshake blocks that peer id for 10 minutes. With a PSK, pnet stops outsiders before Noise. | A stolen node key plus its certificate passes until revoked. The 10-minute block is per peer id; an outsider with a fresh key can try again at once (it still fails). |
| Spoofing | Forged provider records steer consumers to an attacker. | Medium | Records are signed by the provider's node key, bound to the swarm id, valid for at most an hour, and accepted only from the peer that signed them. Kademlia stores only who provides what. | A member can still advertise false throughput or free sessions. Consumers rank by their own measurements; a peer they have not measured yet is costed no better than the median measured peer (or the default 200 ms per hop when nothing is measured), so a high throughput claim does not win routes by itself. |
| Tampering | A network attacker alters hidden states or replies. | High | Noise encrypts and authenticates every stream. Forward requests carry a step counter, and replies must echo the step and match the request's shape. | None known at the transport layer. |
| Tampering | A malicious provider returns wrong hidden states. | High | Consumers can audit: the same step runs on a second provider for the same range and the outputs are compared. On the public network 5% of steps are audited by default. In a private swarm auditing is off by default, because members are trusted; turn it on with `audit_rate = 0.05` (or any fraction) under `[consumer]` in `config.toml`. The relative tolerance is 0.02 (`‖a − b‖ / ‖a‖`). On a mismatch a third provider for the same range, if there is one, replays the session and breaks the tie: the loser is excluded for this run and charged an audit loss in the local stats, and if the primary lost, the auditor takes over the hop. Without a third provider both peers are excluded for this run only, each gets a strike that lives only in memory, and the hop moves to another provider. A peer is distrusted for good after 3 confirmed losses, or for the rest of the process after 3 strikes. | Detection is sampled and after the fact, and off by default in private swarms. A range served by only one provider cannot be audited. Two colluding providers can outvote an honest one in a tiebreak. Small, targeted changes may stay within the comparison tolerance. |
| Info disclosure | A provider reads your prompt and response. | Certain in public mode; trust-based in a private swarm | Not mitigated technically. The consumer keeps tokenizer, embedding and output head, so providers never see token ids or logits directly, but hidden states can be inverted. Private swarms limit who can be a provider. The public network warns before the first request. | Inherent. See [privacy.md](privacy.md). |
| Info disclosure | A network attacker learns what you do. | Medium | Noise hides content. pnet hides that the traffic is CompuShare at all from parties without the PSK. | Who talks to whom, when, and how much is visible. Request sizes and timing reveal prompt length and generation speed. |
| Info disclosure | Members learn which peers serve which model and range. | Low | Expected inside a swarm. In a private swarm a node refuses a peer's inbound Kademlia streams until it has verified that peer's certificate, so outsiders cannot query the DHT. Identify is not gated: it tells a connecting outsider our listen addresses, protocols and agent version. | Members see swarm topology. Without a PSK an outsider learns that a node runs CompuShare and where it listens. |
| Info disclosure | A provider learns who else is on a route. | Low in a private swarm; Medium in public mode | Only with direct forwarding (`[consumer] direct_forwarding`, on by default). A provider learns the peer before it and the peer (and session id) after it, nothing more; it still sees only its own layers' hidden states. The public-network warning says so. Turn direct forwarding off to keep providers unaware of each other. | Colluding providers on one route can link their parts of a session directly instead of by timing. |
| Tampering | A provider injects data into another session through a hand-off (`/compushare/2/relay` `Pass`). | Medium | A `Pass` only completes a step that the session's owner already sent and that names the passing peer, for the same step, position and row count; it never starts work. Only the owner may send steps or cancel them. Waiting hand-offs are capped (64, 256 MiB, 15 s) and the protocol is rate-limited per peer like the others. | A provider the owner named as upstream can hand over wrong hidden states, exactly as it could return them; audits cover both, and the consumer receives every hop's output. |
| Info disclosure | A relay learns about the members it connects. | Low in a private swarm; Medium in public mode | Relayed connections stay Noise encrypted end to end, so the relay sees no content. A direct connection replaces the relayed one when hole punching works. In a private swarm choose who runs the relay; it must be a member. | The relay sees which peers talk, when, and how much. |
| Denial of service | A relay is used by strangers, or a member's bandwidth is used up. | Medium | In a private swarm a node relays only for verified members; the relay protocol is refused to everyone else. On the public network a node does not relay unless `relay_server` is set or it runs `compushare relay`, and then within limits (64 connections, 8 per peer, 1 hour and 512 MiB each). | Members with a public address relay for members behind NAT by default in a private swarm, without a byte limit. `relay_server = false` stops it. |
| Denial of service | Connection or request floods. | High | Connection limits (512 total, 4 per peer, 64 pending each way, at most 64 connections from peers that have not passed the handshake); per-peer, per-protocol token-bucket rate limits, plus a per-peer byte budget for chunk transfers; at most 256 inbound requests in flight; a peer that has not passed the handshake can open only the auth protocol (at most 2 concurrent streams), so it cannot make the node buffer large request frames; frame length checked against a per-message limit before the frame is buffered; idle connections closed after 2 minutes. | Bandwidth floods below the libp2p layer are not handled. |
| Denial of service | A member hogs sessions or memory. | Medium | Per-peer and global session caps, a total context budget, a KV-memory budget in the engine, idle session eviction, a per-peer row budget (token bucket, 256 rows/s by default) and at most 512 rows per forward, so one call finishes well inside the engine timeout. A failed forward closes its engine session, and a disconnected peer's sessions are freed. A node keeps at most 64 provider records per signer, evicting that signer's oldest. | A member can still use its fair share all the time. |
| Denial of service | Sybil peers in the public network. | High (public only) | Private swarm is the default. Route planning penalizes chains that reuse a network prefix (IPv4 /24, IPv6 /48). | Public mode has no admission control. Many cheap peers can still fill routes. |
| Elevation | A crafted message exploits a parser bug in the node. | Medium | One canonical encoding with explicit maximums; trailing bytes rejected; `unsafe` code denied workspace-wide; fuzz targets for every message type, certificates, invites, manifests and GGUF; property tests. | Bugs in dependencies (libp2p, ring, tokio) are covered only by `cargo deny` advisories. |
| Repudiation | A provider denies having served a bad result. | Low | Each peer's identity is its certificate-bound key. Local stats record what this node saw. | There is no signed log of individual forward steps. Stats are not evidence to anyone else. |

### Membership

| STRIDE | Threat | Rating | Mitigation | Residual risk |
| --- | --- | --- | --- | --- |
| Elevation | The authority key leaks. | High impact | Keep it on the admin machine, offline when possible. Key files are written owner-only and never overwritten: mode `0600` on Unix, refused if group or others can read them; on Windows a protected DACL for the current user and `SYSTEM`, refused if any other account or group (`Everyone`, `Users`, `Authenticated Users`, ...) except `Administrators` may read or change them. | Total: the holder can admit anyone. Recovery means a new swarm and new invites. |
| Spoofing | An invite token leaks. | Medium | The certificate inside names the invitee's own node key, so it is useless without that key. | If the token carries a PSK, the leaker learns the PSK and bootstrap addresses. The handshake still stops them, but pnet no longer hides the swarm from them. Rotate the PSK if that matters. |
| Elevation | A revoked member keeps access. | Medium | Revocation lists are authority-signed and spread at every handshake. A node that receives a newer list drops connected peers it now revokes. | Nodes that have not yet received the list still accept the revoked peer. Certificates also expire. |
| Tampering | Clock manipulation to use an expired certificate. | Low | 5-minute skew tolerance for certificates, 2 minutes for records. | A node with a badly wrong clock may accept a recently expired certificate. |

### B2: node to engine

| STRIDE | Threat | Rating | Mitigation | Residual risk |
| --- | --- | --- | --- | --- |
| Elevation | Input from the network triggers a memory bug in ggml or the engine. | Medium | The node checks every tensor first (dtype, `n_embd`, finite values, position, context). The engine checks again. The pipe protocol is fuzzed. The engine is built with stack protector, `_FORTIFY_SOURCE=3`, PIE, full RELRO and CET (`/GS`, CFG, ASLR and DEP with MSVC), and locks down after loading (table below). | On Windows and macOS the lockdown is weaker (below). |
| Elevation | A compromised engine attacks the node. | Medium | Replies are length-checked and fully decoded; any protocol violation kills the engine. The engine starts with a cleared environment except an allowlist: `PATH`, `LD_LIBRARY_PATH`, `DYLD_LIBRARY_PATH`, `TMPDIR` and GPU device variables (`DEFAULT_ENV_ALLOWLIST` in `cs-engine-host`). Its stderr is logged with control characters replaced and at most 50 lines per second. | A compromised engine can return wrong numbers that pass shape checks. |
| Info disclosure | A compromised engine leaks prompts it processes. | Medium | Linux: no sockets, no file opens, no exec. macOS: no network, no writes, no exec; with the CPU backend also no file reads. Windows: no child processes, no writes to your files, no access to your other processes. | Windows: network is not restricted, so a compromised engine there can send what it processes anywhere, and can read any file your user can. macOS with Metal: file reads are allowed. |

### B3: model data

| STRIDE | Threat | Rating | Mitigation | Residual risk |
| --- | --- | --- | --- | --- |
| Tampering | A peer or mirror serves altered weights. | High | Sizes come only from the signed manifest. Every blob is hashed with BLAKE3 and compared before it enters the store. A peer that sends a wrong length counts as a failed attempt and the chunk is fetched elsewhere; the peer is not banned. | None for content; a bad source can waste bandwidth. |
| Tampering | A manifest from an untrusted publisher. | High | Manifests are accepted only if the publisher key is in the local keyring and the signature verifies strictly. | You must check a publisher key out of band before adding it. |
| Elevation | A trusted publisher signs a malicious GGUF. | Low | The GGUF reader is strict and fuzzed; the engine checks shapes and types before allocating; weights are data, never code. | A model can still be trained to behave badly. |
| Elevation | Binaries fetched at runtime. | Eliminated | The node downloads no executables. `cs-engine` and llama.cpp are built from a pinned commit. | None. |

### Local machine

| STRIDE | Threat | Rating | Mitigation | Residual risk |
| --- | --- | --- | --- | --- |
| Spoofing | Another local user or a web page calls the local API. | Medium | The API listens on 127.0.0.1 only and needs a bearer token; a browser cannot attach the header cross-origin without CORS consent, which the API never gives. Chat message text is tokenized with special-token parsing off, so text such as `<|im_start|>` in a message cannot open a new turn or role. | Any process running as you can read the token. |
| Info disclosure | Another local user reads your keys. | Medium | Unix: key files and stats files are mode `0600`, and keys with looser modes are refused. Windows: key and PSK files, the membership file (which can hold the PSK), the API token and stats files are created with a protected DACL (you and `SYSTEM`), and loading key files refuses a missing DACL or any allow entry that gives read, write, delete or permission changes to anyone else except `Administrators`. | Windows: administrators can read keys. The directories the node creates keep inherited ACLs. |

### B4: build and release

| STRIDE | Threat | Rating | Mitigation | Residual risk |
| --- | --- | --- | --- | --- |
| Tampering | A malicious dependency update. | Medium | `Cargo.lock` with `--locked`; `cargo deny` for advisories, licenses and sources; llama.cpp pinned by commit and checked by both the fetch script and CMake; an SBOM with every release. | A malicious version already in the lock file. |
| Tampering | A compromised CI step or action. | Medium | Every action pinned by full commit SHA; least-privilege `permissions`; no `pull_request_target`; no build caches in release jobs; signing only in a job gated by the `release` environment. | GitHub itself, or a maintainer account, is trusted. |
| Tampering | A swapped or rolled-back release asset. | Medium | `install.sh` and `install.ps1` verify the minisign signature with an embedded public key, check that the signed trusted comment names the requested version and file, and check the SHA-256 against the signed `SHA256SUMS`. | You trust the installer script you downloaded. Fetch it from a tagged release and read it. Asking for an old version with `--version` installs that old version. |

## Engine sandbox by operating system

`cs-engine --sandbox` applies these after a successful `LOAD` and before it
replies `LOAD_OK`. If a mandatory layer fails, the engine replies `ERROR` and
exits with status 3. Source: `engine/src/sandbox.cpp`.

| Control | Linux | macOS | Windows |
| --- | --- | --- | --- |
| Mechanism | seccomp-BPF allowlist, Landlock, `no_new_privs`, rlimits | `sandbox_init` (Seatbelt) SBPL profile, rlimits | Job objects (host and engine), process mitigation policies, privileges removed, Low integrity token |
| Network | Denied: `socket`, `connect` and friends fail with `EPERM`; Landlock ABI 4+ also denies TCP bind and connect | Denied: `connect`, `bind`, `listen` and sends fail (`deny network*`). `socket()` itself still succeeds; Seatbelt does not gate it | **Not restricted** |
| Read files | Denied: every `open*` fails; Landlock (ABI 1+) with no rules denies all filesystem access | CPU backend: denied except `/dev/null`, `/dev/random`, `/dev/urandom`. Metal: **allowed** | **Allowed** for everything the user can read (Low integrity blocks writes up, not reads) |
| Write or create files | Denied | Denied (`deny file-write*`) | Denied for the user's files, registry keys and other Medium objects (no-write-up). Low-integrity locations (`AppData\LocalLow`) stay writable |
| Start programs | Denied: `execve` blocked; `clone` allowed only for threads | Denied (`deny process-exec*`, `deny process-fork`) | Denied: active process limit of 1 in both jobs; child-process mitigation where Windows accepts it at run time |
| Other processes of the user | Signals only to itself (`kill`, `tgkill` checked); `ptrace` and `process_vm_*` denied | CPU backend: signals only to itself, no Mach service lookups. Metal: not restricted | Cannot open them for memory access or injection (no-read-up / no-write-up on process objects) |
| New executable memory | Denied with the CPU backend; allowed with a GPU backend (drivers need it) | Not restricted | Denied with the CPU backend (Arbitrary Code Guard); allowed with a GPU backend |
| DLL / library loading | No file opens, so nothing new can be loaded | No file reads (CPU backend) | No remote or Low-label images; System32 preferred; no AppInit DLLs, LSPs, hooks or IMEs |
| Device `ioctl` | Denied with the CPU backend; allowed with a GPU backend | CPU backend: no IOKit. Metal: not restricted | Not restricted |
| Privileges | `no_new_privs` | n/a | Every privilege removed except `SeChangeNotifyPrivilege` |
| Core dumps and debugging | `RLIMIT_CORE` 0, not dumpable | `RLIMIT_CORE` 0 | Dies on unhandled exception (no dialog); strict handle checks |
| File descriptors / handles | Capped at the highest open fd | Capped at 64 | Not capped |
| Lifetime | Dies with the node through the pipes | Dies with the node through the pipes | Killed by the kernel when the node's job handle closes, even if the node crashes |
| Other | Wrong CPU ABI (i386, x32) kills the process | `sandbox_init` is deprecated | UI restrictions: no clipboard, desktop switching, global atoms, or USER handles of other processes |
| If unavailable | Landlock missing: warning, seccomp still applies. seccomp missing or unsupported CPU: engine refuses to run sandboxed | rlimit or `sandbox_init` failure: engine refuses | Job, mitigation, privilege or integrity failure: engine refuses. Host job failure: the node does not start the engine. Child-process policy refused: warning only |

What this means in practice:

- **Linux** is the strongest. A compromised engine can compute and write to
  its pipes, and little else. With a GPU backend the filter is looser
  (`mmap`, `mprotect` and `ioctl` are allowed), so the driver becomes part of
  the attack surface.
- **macOS with the CPU backend** is close to Linux for files and network: a
  compromised engine cannot open, create or connect anything. There is no
  system-call filter, so the kernel attack surface is unchanged. **With
  Metal** (the default when the Mac has a GPU) it can still read any file
  your user can, though it cannot send what it reads anywhere except back
  through its own pipe to the node. Start the engine with `--cpu-only` for
  the strict profile.
- **Windows** stops child processes, new executable code (CPU backend),
  writes to your files and access to your other processes, but **not
  network access or file reads**. A compromised engine there can read your
  files and send them, and the prompts it processes, over the network.
  Prefer Linux for providers on untrusted networks or in the public network.
- `sandbox_init` is a deprecated macOS API. It still works on current
  macOS, but may stop working in a future release.
- The Linux sandbox is tested in CI (`test_sandbox`, `pytest_e2e`); the
  macOS CPU profile (`test_sandbox_macos`) and the Windows lockdown
  (`test_sandbox_windows`) are tested on their CI runners. The GPU
  relaxations and the macOS Metal profile are not exercised by tests.

## Residual risk summary

- **Providers read what they process.** Accepted by design; documented in
  [privacy.md](privacy.md) and decision
  [0001](decisions/0001-privacy-guarantee.md). Use a private swarm of people
  you trust.
- **Wrong answers from a malicious provider** are detected only by sampled
  audits and only where a second provider serves the same range. Audits
  are off by default in private swarms.
- **Authority key compromise** compromises the swarm. Keep the key offline;
  recovery is a new swarm.
- **Weaker engine isolation on Windows** (network and file reads open) and
  file-read access on macOS with Metal. Run public-facing providers on
  Linux.
- **Traffic analysis** reveals who uses whom and how much.
- **Public mode has no admission control.** It is opt-in for that reason.
