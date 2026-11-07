#!/usr/bin/env bash
# Clone the pinned llama.cpp (includes ggml) into engine/third_party/llama.cpp
# and verify the exact commit. Pin lives in engine/cmake/deps.cmake.
#   --force   re-clone even if a checkout exists
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
engine="$(dirname "$here")"
pin="$engine/cmake/deps.cmake"
dest="$engine/third_party/llama.cpp"

val() { sed -n "s/^set($1 \"\(.*\)\")$/\1/p" "$pin"; }
tag="$(val CS_LLAMA_CPP_TAG)"
sha="$(val CS_LLAMA_CPP_SHA)"
url="$(val CS_LLAMA_CPP_URL)"
if [[ -z "$tag" || -z "$sha" || -z "$url" ]]; then
    echo "fetch-deps: cannot parse pin from $pin" >&2
    exit 1
fi
if [[ ! "$sha" =~ ^[0-9a-f]{40}$ ]]; then
    echo "fetch-deps: pin SHA '$sha' is not a full 40-hex commit id" >&2
    exit 1
fi

force=0
[[ "${1:-}" == "--force" ]] && force=1

if [[ -d "$dest/.git" && $force -eq 0 ]]; then
    head="$(git -C "$dest" rev-parse HEAD)"
    if [[ "$head" == "$sha" ]]; then
        echo "llama.cpp already at $tag ($sha)"
        exit 0
    fi
    echo "fetch-deps: $dest is at $head, expected $sha; use --force to re-clone" >&2
    exit 1
fi

rm -rf "$dest"
mkdir -p "$(dirname "$dest")"
git -c advice.detachedHead=false clone --depth 1 --branch "$tag" "$url" "$dest"
head="$(git -C "$dest" rev-parse HEAD)"
if [[ "$head" != "$sha" ]]; then
    echo "fetch-deps: tag $tag resolved to $head, expected $sha. Tag moved? Refusing." >&2
    rm -rf "$dest"
    exit 1
fi
echo "llama.cpp $tag ($sha) ready at $dest"
