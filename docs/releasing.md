# Releasing

Releases are built by `.github/workflows/release.yml` when a tag `v*` is
pushed. The workflow builds `cs-engine` and `compushare` for three
platforms, packages them, writes SHA-256 checksums and SBOMs, signs
everything with minisign, and creates a GitHub release.

| Platform | Runner | Archive |
| --- | --- | --- |
| Linux x86_64 | `ubuntu-24.04` | `compushare-vX.Y.Z-x86_64-unknown-linux-gnu.tar.gz` |
| macOS Apple silicon | `macos-14` | `compushare-vX.Y.Z-aarch64-apple-darwin.tar.gz` |
| Windows x86_64 | `windows-2022` | `compushare-vX.Y.Z-x86_64-pc-windows-msvc.zip` |

Each archive holds one folder with `compushare`, `cs-engine`, `LICENSE` and
`README.md`. The release also carries:

- `SHA256SUMS`: checksums of every archive and SBOM.
- `compushare-vX.Y.Z.cdx.json`: CycloneDX SBOM of the Rust binary
  (`cargo-cyclonedx`, all targets).
- `cs-engine-vX.Y.Z.cdx.json`: CycloneDX SBOM of the engine's one
  third-party dependency, the pinned llama.cpp commit.
- A `.minisig` file next to every file above.

## One-time setup

### 1. Create the signing key

On a trusted machine with [minisign](https://jedisct1.github.io/minisign/)
installed:

```sh
minisign -G -W -p compushare-release.pub -s compushare-release.key
```

`-W` creates a key without a password, because the workflow signs
non-interactively. The key is protected by GitHub's secret storage and the
`release` environment instead (step 3). Keep an offline backup of
`compushare-release.key`, for example on an encrypted USB stick, and delete
it from the machine afterwards.

### 2. Publish the public key

The `.pub` file has two lines; the second is the key, starting with `RW`.
Put that line in both installers:

- `scripts/install.sh`: `MINISIGN_PUBKEY="RW..."`
- `scripts/install.ps1`: `$MinisignPubKey = 'RW...'`

Also replace the placeholder in the "Public key" section below, commit, and
merge before tagging. The workflow refuses to publish while `install.sh`
still holds the placeholder, and it verifies every signature against that
committed key before it creates the release.

### 3. Store the secret behind an environment

1. Repository **Settings → Environments → New environment**, name it
   `release`.
2. Under **Deployment protection rules**, add yourself (and any other
   maintainer) as a **required reviewer**, and limit deployment to tags
   matching `v*`.
3. In that environment, add a secret `MINISIGN_SECRET_KEY` whose value is
   the full contents of `compushare-release.key` (both lines).

Only the `release` job uses this environment, so build jobs never see the
key. Do not add the secret at repository level.

### 4. Turn on private vulnerability reporting

**Settings → Code security → Private vulnerability reporting → Enable.**
`SECURITY.md` points reporters there.

## Making a release

1. Update `version` under `[workspace.package]` in `Cargo.toml` and run
   `cargo check` so `Cargo.lock` follows.
2. Add a `## [X.Y.Z] - YYYY-MM-DD` section to `CHANGELOG.md`. The workflow
   uses it as the release notes and fails if it is missing.
3. Merge to `main` and wait for CI to pass.
4. Tag and push:

   ```sh
   git tag -s vX.Y.Z -m "CompuShare vX.Y.Z"
   git push origin vX.Y.Z
   ```

   A tag with a suffix such as `v0.3.0-rc.1` is published as a prerelease.
5. Approve the `release` job when GitHub asks.
6. Check the release page, then install from it with `scripts/install.sh`
   on a clean machine.

The workflow checks that the tag matches the `Cargo.toml` version before it
builds anything.

## What the workflow does to stay trustworthy

- Every action is pinned by full commit SHA. Update pins with
  `git ls-remote https://github.com/<owner>/<repo>.git refs/tags/<tag>` and
  use the peeled commit (`^{}`) for annotated tags.
- Workflow-level permissions are empty. Build jobs get `contents: read`;
  only the release job gets `contents: write`.
- No `pull_request_target`, no build caches, and no persisted checkout
  credentials.
- `cargo build --locked` with a pinned Rust toolchain, and llama.cpp
  checked against its pinned commit by both `fetch-deps.sh` and CMake.
- `GGML_NATIVE=OFF`, so binaries do not depend on the build machine's CPU.
  x86_64 builds target AVX2, FMA and F16C.
- The signed trusted comment of each file is `compushare vX.Y.Z <file>`.
  The installers check it, so a validly signed file from another release, or
  another file, is refused.

## Verifying a release by hand

```sh
v=v0.2.0
f=compushare-$v-x86_64-unknown-linux-gnu.tar.gz
base=https://github.com/Akshat-Agrawal18/CompuShare/releases/download/$v
curl -fL -O "$base/$f" -O "$base/$f.minisig" -O "$base/SHA256SUMS" -O "$base/SHA256SUMS.minisig"

minisign -V -P "<public key below>" -m SHA256SUMS
minisign -V -P "<public key below>" -m "$f"
sha256sum -c --ignore-missing SHA256SUMS
```

Both `minisign` commands must print `Signature and comment signature
verified` and a trusted comment naming `$v` and the file. `sha256sum` must
print `OK` for your archive. If any check fails, do not run the binaries.

## Rotating or losing the key

If the secret key leaks, or you lose it: generate a new key, update both
installers and this page, replace the `MINISIGN_SECRET_KEY` secret, and
announce the change in the release notes and a security advisory. Users
need a fresh copy of the installer to trust the new key. Old releases stay
verifiable only with the old public key; keep it listed below with the
versions it signed.

## Public key

```
PLACEHOLDER: set at first release (see "One-time setup")
```
