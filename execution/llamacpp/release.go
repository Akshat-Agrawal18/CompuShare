package llamacpp

import "runtime"

// Release pins one llama.cpp build: its tag and the SHA-256 of every archive
// CompuShare may download. An archive whose hash does not match is never
// unpacked or run.
type Release struct {
	Tag     string
	BaseURL string
	// Assets is keyed by GOOS/GOARCH, for example "linux/amd64".
	Assets map[string]Asset
}

// Asset is one downloadable archive in a Release.
type Asset struct {
	Name   string
	SHA256 string // lowercase hex
	Format archiveFormat
}

type archiveFormat int

const (
	formatZip archiveFormat = iota + 1
	formatTarGz
)

// PinnedRelease is the llama.cpp build CompuShare installs.
//
// b11500 (2026-10-08) replaces b4419. The b4419 Linux and macOS archives ship
// rpc-server without the libggml shared libraries it links against, so it
// could not start there, and it misses almost two years of upstream fixes to
// the RPC server.
//
// The hashes were computed from the release assets on 2026-10-25. To bump the
// pin, run scripts/pin-llamacpp.sh <tag> and paste its output here. Consumer
// and provider must run the same tag, because the RPC wire format changes
// between llama.cpp releases.
var PinnedRelease = Release{
	Tag:     "b11500",
	BaseURL: "https://github.com/ggml-org/llama.cpp/releases/download/b11500",
	Assets: map[string]Asset{
		"linux/amd64": {
			Name:   "llama-b11500-bin-ubuntu-x64.tar.gz",
			SHA256: "5138a6d8359ffb2fb3aea72564c7b14710735fe8cef0cbf17be8390e2a28c8f9",
			Format: formatTarGz,
		},
		"linux/arm64": {
			Name:   "llama-b11500-bin-ubuntu-arm64.tar.gz",
			SHA256: "197000b9dff100b4bbe82072bf1f323d60d284c0402975d0ac03a98c673f75b5",
			Format: formatTarGz,
		},
		"darwin/arm64": {
			Name:   "llama-b11500-bin-macos-arm64.tar.gz",
			SHA256: "79d3e427997941882e0b61d8798ee233328a0bcdc2f91d419d20ccbd4adaaefd",
			Format: formatTarGz,
		},
		"darwin/amd64": {
			Name:   "llama-b11500-bin-macos-x64.tar.gz",
			SHA256: "b30e13cdb4f722e20e73ef55b87ccfc34bf1f1ba545294f91956887f158807ee",
			Format: formatTarGz,
		},
		"windows/amd64": {
			Name:   "llama-b11500-bin-win-cpu-x64.zip",
			SHA256: "cbead2b8dce29312ba80e82190abe8d44a03d24daad4fbbb02dc821c430d8e4c",
			Format: formatZip,
		},
		"windows/arm64": {
			Name:   "llama-b11500-bin-win-cpu-arm64.zip",
			SHA256: "9fb45e6460b3430e68a83bdd43d62fccb639c6a3c738b5ce408a094ee21fe331",
			Format: formatZip,
		},
	},
}

// AssetFor returns the archive for goos/goarch, if the release has one.
func (r Release) AssetFor(goos, goarch string) (Asset, bool) {
	a, ok := r.Assets[goos+"/"+goarch]
	return a, ok
}

// Executable names inside a release archive.
const (
	rpcServerName = "ggml-rpc-server"
	cliName       = "llama-cli"
)

func exeName(base, goos string) string {
	if goos == "windows" {
		return base + ".exe"
	}
	return base
}

func hostGOOS() string   { return runtime.GOOS }
func hostGOARCH() string { return runtime.GOARCH }
