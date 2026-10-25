#!/usr/bin/env bash
# Print the SHA-256 of each llama.cpp release archive CompuShare pins, for
# pasting into execution/llamacpp/release.go.
#
#   scripts/pin-llamacpp.sh b11500
#
# If the GitHub CLI is available, also compare against the digests GitHub
# publishes for each asset, as an independent check of the download.
set -euo pipefail

tag="${1:?usage: $0 <llama.cpp tag, e.g. b11500>}"
base="https://github.com/ggml-org/llama.cpp/releases/download/${tag}"
assets=(
  "linux/amd64   llama-${tag}-bin-ubuntu-x64.tar.gz"
  "linux/arm64   llama-${tag}-bin-ubuntu-arm64.tar.gz"
  "darwin/arm64  llama-${tag}-bin-macos-arm64.tar.gz"
  "darwin/amd64  llama-${tag}-bin-macos-x64.tar.gz"
  "windows/amd64 llama-${tag}-bin-win-cpu-x64.zip"
  "windows/arm64 llama-${tag}-bin-win-cpu-arm64.zip"
)

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

for entry in "${assets[@]}"; do
  read -r platform name <<<"$entry"
  curl -fsSL -o "$tmp/$name" "$base/$name"
  sum="$(sha256sum "$tmp/$name" | cut -d' ' -f1)"
  printf '%-14s %s %s\n' "$platform" "$sum" "$name"
  if command -v gh >/dev/null 2>&1; then
    published="$(gh release view "$tag" -R ggml-org/llama.cpp --json assets \
      -q ".assets[] | select(.name == \"$name\") | .digest" 2>/dev/null || true)"
    if [[ -n "$published" && "$published" != "sha256:$sum" ]]; then
      echo "MISMATCH: GitHub publishes $published for $name" >&2
      exit 1
    fi
  fi
done
