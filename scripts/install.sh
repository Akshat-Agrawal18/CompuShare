#!/usr/bin/env bash
# CompuShare installer for Linux (x86_64) and macOS (Apple silicon).
#
# Downloads a release archive from GitHub, checks its minisign signature
# against the public key below, checks its SHA-256 against the signed
# SHA256SUMS, and installs `compushare` and `cs-engine` into ~/.local/bin.
# Any mismatch stops the install before anything is written.
#
# Usage: install.sh [--version vX.Y.Z] [--dir DIR] [--yes]
#   --version  release tag to install (default: latest release)
#   --dir      install directory (default: $COMPUSHARE_INSTALL_DIR or ~/.local/bin)
#   --yes      do not ask before replacing existing binaries
#
# Needs: bash, curl, tar, minisign, and sha256sum or shasum.
set -euo pipefail

REPO="Akshat-Agrawal18/CompuShare"

# Release signing public key (minisign). PLACEHOLDER: replace with the
# second line of the release key's .pub file before the first release; see
# docs/releasing.md. The release workflow refuses to publish while this is a
# placeholder, and this script refuses to run.
MINISIGN_PUBKEY="PLACEHOLDER-set-at-first-release"

die() { printf 'install.sh: error: %s\n' "$*" >&2; exit 1; }
say() { printf 'install.sh: %s\n' "$*" >&2; }

version="${COMPUSHARE_VERSION:-}"
dir="${COMPUSHARE_INSTALL_DIR:-$HOME/.local/bin}"
assume_yes=0

while [[ $# -gt 0 ]]; do
    case "$1" in
        --version) [[ $# -ge 2 ]] || die "--version needs a value"; version="$2"; shift 2 ;;
        --dir) [[ $# -ge 2 ]] || die "--dir needs a value"; dir="$2"; shift 2 ;;
        --yes|-y) assume_yes=1; shift ;;
        -h|--help) sed -n '2,15p' "$0"; exit 0 ;;
        *) die "unknown argument: $1 (see --help)" ;;
    esac
done

if [[ "$MINISIGN_PUBKEY" == PLACEHOLDER* ]]; then
    die "this copy of install.sh has no release public key yet; download it from a tagged release"
fi

for tool in curl tar minisign uname mktemp; do
    command -v "$tool" > /dev/null 2>&1 || {
        if [[ "$tool" == minisign ]]; then
            die "minisign is required to verify the download (https://jedisct1.github.io/minisign/; e.g. 'apt install minisign' or 'brew install minisign')"
        fi
        die "$tool is required"
    }
done

if command -v sha256sum > /dev/null 2>&1; then
    sha256() { sha256sum -- "$1" | awk '{print $1}'; }
elif command -v shasum > /dev/null 2>&1; then
    sha256() { shasum -a 256 -- "$1" | awk '{print $1}'; }
else
    die "sha256sum or shasum is required"
fi

os="$(uname -s)"
arch="$(uname -m)"
case "$os/$arch" in
    Linux/x86_64) target="x86_64-unknown-linux-gnu" ;;
    Darwin/arm64|Darwin/aarch64) target="aarch64-apple-darwin" ;;
    *) die "no release build for $os/$arch; build from source (see README.md)" ;;
esac

curl_get() {
    # HTTPS only, including redirects; fail on HTTP errors.
    curl --proto '=https' --proto-redir '=https' --tlsv1.2 -fsSL --retry 3 "$@"
}

if [[ -z "$version" ]]; then
    latest_url="$(curl_get -o /dev/null -w '%{url_effective}' "https://github.com/$REPO/releases/latest")" \
        || die "cannot find the latest release"
    version="${latest_url##*/}"
fi
[[ "$version" == v* ]] || version="v$version"
if [[ ! "$version" =~ ^v[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.]+)?$ ]]; then
    die "'$version' is not a release tag like v0.2.0"
fi

name="compushare-$version-$target"
archive="$name.tar.gz"
base="https://github.com/$REPO/releases/download/$version"

tmp="$(mktemp -d "${TMPDIR:-/tmp}/compushare-install.XXXXXX")"
trap 'rm -rf "$tmp"' EXIT

say "downloading $archive ($version)"
for f in "$archive" "$archive.minisig" SHA256SUMS SHA256SUMS.minisig; do
    curl_get -o "$tmp/$f" "$base/$f" || die "download failed: $base/$f"
done

# minisign checks the signature and the signed trusted comment. The release
# workflow writes "compushare <tag> <file>" there, so a validly signed file
# from another release, or a different file, is refused.
verify_sig() {
    local file="$1" out want got
    out="$(minisign -V -P "$MINISIGN_PUBKEY" -m "$tmp/$file" -x "$tmp/$file.minisig" 2>&1)" \
        || die "BAD SIGNATURE for $file; not installing"$'\n'"$out"
    want="compushare $version $file"
    got="$(printf '%s\n' "$out" | sed -n 's/^Trusted comment: //p')"
    [[ "$got" == "$want" ]] \
        || die "signature for $file is for '$got', expected '$want'; not installing"
}
verify_sig SHA256SUMS
verify_sig "$archive"

expected="$(awk -v f="$archive" '$2 == f || $2 == "*" f {print $1}' "$tmp/SHA256SUMS")"
[[ "$expected" =~ ^[0-9a-f]{64}$ ]] || die "$archive is not listed exactly once in SHA256SUMS"
actual="$(sha256 "$tmp/$archive")"
[[ "$actual" == "$expected" ]] \
    || die "SHA-256 mismatch for $archive (expected $expected, got $actual); not installing"
say "signature and SHA-256 verified"

# Refuse archives with entries outside "$name/".
while IFS= read -r entry; do
    case "$entry" in
        "$name"|"$name/"|"$name/"*) ;;
        *) die "unexpected path in archive: $entry" ;;
    esac
    case "/$entry/" in
        */../*) die "unexpected path in archive: $entry" ;;
    esac
done < <(tar -tzf "$tmp/$archive")

mkdir "$tmp/x"
tar -xzf "$tmp/$archive" -C "$tmp/x"
for bin in compushare cs-engine; do
    [[ -f "$tmp/x/$name/$bin" && ! -L "$tmp/x/$name/$bin" ]] || die "archive is missing $bin"
done

if [[ $assume_yes -eq 0 && -t 0 ]]; then
    for bin in compushare cs-engine; do
        if [[ -e "$dir/$bin" ]]; then
            read -r -p "Replace existing $dir/$bin? [y/N] " ans
            [[ "$ans" == y || "$ans" == Y ]] || die "cancelled"
            break
        fi
    done
fi

mkdir -p "$dir"
for bin in compushare cs-engine; do
    # Copy next to the target, then rename, so a half-written binary is
    # never on PATH.
    install -m 0755 "$tmp/x/$name/$bin" "$dir/.$bin.new"
    mv -f "$dir/.$bin.new" "$dir/$bin"
done
if [[ "$os" == Darwin ]]; then
    # Files fetched by curl carry no quarantine attribute, but clear it in
    # case the archive was copied in from a browser download.
    xattr -d com.apple.quarantine "$dir/compushare" "$dir/cs-engine" 2> /dev/null || true
fi

say "installed compushare and cs-engine $version to $dir"
case ":$PATH:" in
    *":$dir:"*) ;;
    *) say "note: $dir is not on your PATH; add it, e.g. export PATH=\"$dir:\$PATH\"" ;;
esac
say "next: compushare init   (see README.md, Quick start)"
