package llamacpp

import (
	"archive/tar"
	"archive/zip"
	"bytes"
	"compress/gzip"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"net"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"runtime"
	"strconv"
	"strings"
	"sync/atomic"
	"testing"
	"time"
)

type tarEntry struct {
	name     string
	body     string
	mode     int64
	linkname string // set for symlinks
}

func makeTarGz(t *testing.T, entries []tarEntry) []byte {
	t.Helper()
	var buf bytes.Buffer
	gz := gzip.NewWriter(&buf)
	tw := tar.NewWriter(gz)
	for _, e := range entries {
		hdr := &tar.Header{Name: e.name, Mode: e.mode, Size: int64(len(e.body)), Typeflag: tar.TypeReg}
		if e.linkname != "" {
			hdr.Typeflag, hdr.Linkname, hdr.Size = tar.TypeSymlink, e.linkname, 0
		}
		if strings.HasSuffix(e.name, "/") {
			hdr.Typeflag, hdr.Size = tar.TypeDir, 0
		}
		if err := tw.WriteHeader(hdr); err != nil {
			t.Fatal(err)
		}
		if hdr.Typeflag == tar.TypeReg {
			if _, err := tw.Write([]byte(e.body)); err != nil {
				t.Fatal(err)
			}
		}
	}
	tw.Close()
	gz.Close()
	return buf.Bytes()
}

func makeZip(t *testing.T, files map[string]string) []byte {
	t.Helper()
	var buf bytes.Buffer
	zw := zip.NewWriter(&buf)
	for name, body := range files {
		w, err := zw.Create(name)
		if err != nil {
			t.Fatal(err)
		}
		w.Write([]byte(body))
	}
	zw.Close()
	return buf.Bytes()
}

func sha(b []byte) string {
	s := sha256.Sum256(b)
	return hex.EncodeToString(s[:])
}

// fakeRelease serves archive at /<name> and returns an installer for it.
func fakeRelease(t *testing.T, goos string, archive []byte, pinnedSHA string, format archiveFormat) (*Installer, *atomic.Int32) {
	t.Helper()
	name := "llama-test-bin.tar.gz"
	if format == formatZip {
		name = "llama-test-bin.zip"
	}
	var hits atomic.Int32
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != "/"+name {
			http.NotFound(w, r)
			return
		}
		hits.Add(1)
		w.Write(archive)
	}))
	t.Cleanup(srv.Close)
	inst := &Installer{
		Root: filepath.Join(t.TempDir(), "llama.cpp"),
		Release: Release{
			Tag:     "btest",
			BaseURL: srv.URL,
			Assets:  map[string]Asset{goos + "/amd64": {Name: name, SHA256: pinnedSHA, Format: format}},
		},
		GOOS:   goos,
		GOARCH: "amd64",
		Client: srv.Client(),
	}
	return inst, &hits
}

func goodTar(t *testing.T) []byte {
	return makeTarGz(t, []tarEntry{
		{name: "llama-btest/", mode: 0o755},
		{name: "llama-btest/ggml-rpc-server", body: "rpc-binary", mode: 0o755},
		{name: "llama-btest/llama-cli", body: "cli-binary", mode: 0o755},
		{name: "llama-btest/libggml.so.0.26.0", body: "lib", mode: 0o755},
		{name: "llama-btest/libggml.so.0", linkname: "libggml.so.0.26.0"},
		{name: "llama-btest/libggml.so", linkname: "libggml.so.0"},
	})
}

func TestInstallVerifiesAndUnpacks(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("tar symlinks need a Unix filesystem")
	}
	archive := goodTar(t)
	inst, hits := fakeRelease(t, "linux", archive, sha(archive), formatTarGz)

	if err := inst.Install(context.Background()); err != nil {
		t.Fatalf("Install: %v", err)
	}
	got, err := os.ReadFile(inst.RPCServerPath())
	if err != nil || string(got) != "rpc-binary" {
		t.Fatalf("rpc server = %q, %v", got, err)
	}
	fi, _ := os.Stat(inst.RPCServerPath())
	if fi.Mode().Perm()&0o100 == 0 {
		t.Fatalf("rpc server is not executable: %v", fi.Mode())
	}
	if b, err := os.ReadFile(filepath.Join(inst.Dir(), "libggml.so")); err != nil || string(b) != "lib" {
		t.Fatalf("library symlink chain broken: %q %v", b, err)
	}
	if err := inst.Verify(); err != nil {
		t.Fatalf("Verify after install: %v", err)
	}

	// A second start reuses the verified install without downloading.
	if err := inst.Install(context.Background()); err != nil {
		t.Fatal(err)
	}
	if hits.Load() != 1 {
		t.Fatalf("downloaded %d times, want 1", hits.Load())
	}
}

func TestInstallRejectsChecksumMismatch(t *testing.T) {
	archive := goodTar(t)
	wrong := strings.Repeat("ab", 32)
	inst, _ := fakeRelease(t, "linux", archive, wrong, formatTarGz)

	err := inst.Install(context.Background())
	if !errors.Is(err, ErrChecksumMismatch) {
		t.Fatalf("err = %v, want ErrChecksumMismatch", err)
	}
	if _, err := os.Stat(inst.Dir()); !errors.Is(err, os.ErrNotExist) {
		t.Fatal("install directory exists after a checksum mismatch")
	}
	// No downloads or staging directories are left behind.
	entries, _ := os.ReadDir(inst.Root)
	if len(entries) != 0 {
		t.Fatalf("leftover files after mismatch: %v", entries)
	}
}

func TestTamperedInstallIsReplaced(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("tar symlinks need a Unix filesystem")
	}
	archive := goodTar(t)
	inst, hits := fakeRelease(t, "linux", archive, sha(archive), formatTarGz)
	if err := inst.Install(context.Background()); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(inst.RPCServerPath(), []byte("evil"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := inst.Verify(); err == nil {
		t.Fatal("Verify passed on a modified binary")
	}
	if err := inst.Install(context.Background()); err != nil {
		t.Fatal(err)
	}
	if b, _ := os.ReadFile(inst.RPCServerPath()); string(b) != "rpc-binary" {
		t.Fatalf("binary not restored: %q", b)
	}
	if hits.Load() != 2 {
		t.Fatalf("downloads = %d, want 2", hits.Load())
	}
}

func TestExtraFileFailsVerify(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("tar symlinks need a Unix filesystem")
	}
	archive := goodTar(t)
	inst, _ := fakeRelease(t, "linux", archive, sha(archive), formatTarGz)
	if err := inst.Install(context.Background()); err != nil {
		t.Fatal(err)
	}
	// A planted library would be loaded by the RPC server, so it must count.
	os.WriteFile(filepath.Join(inst.Dir(), "libggml-cpu-evil.so"), []byte("x"), 0o755)
	if err := inst.Verify(); err == nil {
		t.Fatal("Verify passed with an extra file in the install")
	}
}

func TestInstallZip(t *testing.T) {
	archive := makeZip(t, map[string]string{
		"ggml-rpc-server.exe": "rpc",
		"llama-cli.exe":       "cli",
		"ggml-base.dll":       "dll",
	})
	inst, _ := fakeRelease(t, "windows", archive, sha(archive), formatZip)
	if err := inst.Install(context.Background()); err != nil {
		t.Fatalf("Install: %v", err)
	}
	if b, _ := os.ReadFile(filepath.Join(inst.Dir(), "ggml-base.dll")); string(b) != "dll" {
		t.Fatal("DLL next to the RPC server was not unpacked")
	}
	if err := inst.Verify(); err != nil {
		t.Fatal(err)
	}
}

func TestInstallRejectsPathTraversal(t *testing.T) {
	cases := map[string][]byte{
		"zip dotdot": makeZip(t, map[string]string{
			"ggml-rpc-server.exe": "rpc", "llama-cli.exe": "cli", "../escaped.txt": "x",
		}),
	}
	for name, archive := range cases {
		t.Run(name, func(t *testing.T) {
			inst, _ := fakeRelease(t, "windows", archive, sha(archive), formatZip)
			if err := inst.Install(context.Background()); err == nil {
				t.Fatal("archive with ../ entry was installed")
			}
			if _, err := os.Stat(filepath.Join(inst.Root, "escaped.txt")); err == nil {
				t.Fatal("file written outside the staging directory")
			}
		})
	}

	tarCases := map[string][]tarEntry{
		"tar dotdot": {
			{name: "ggml-rpc-server", body: "rpc", mode: 0o755},
			{name: "llama-cli", body: "cli", mode: 0o755},
			{name: "../escaped.txt", body: "x", mode: 0o644},
		},
		"tar absolute": {
			{name: "/tmp/escaped.txt", body: "x", mode: 0o644},
		},
		"tar symlink out": {
			{name: "ggml-rpc-server", body: "rpc", mode: 0o755},
			{name: "llama-cli", body: "cli", mode: 0o755},
			{name: "libx.so", linkname: "../../etc/passwd"},
		},
		"tar symlink absolute": {
			{name: "ggml-rpc-server", body: "rpc", mode: 0o755},
			{name: "llama-cli", body: "cli", mode: 0o755},
			{name: "libx.so", linkname: "/etc/passwd"},
		},
		"tar symlink then write through it": {
			{name: "ggml-rpc-server", linkname: "llama-cli"},
			{name: "llama-cli", body: "cli", mode: 0o755},
			{name: "ggml-rpc-server", body: "overwrite", mode: 0o755},
		},
	}
	for name, entries := range tarCases {
		t.Run(name, func(t *testing.T) {
			archive := makeTarGz(t, entries)
			inst, _ := fakeRelease(t, "linux", archive, sha(archive), formatTarGz)
			if err := inst.Install(context.Background()); err == nil {
				t.Fatal("unsafe archive was installed")
			}
			if _, err := os.Stat(filepath.Join(inst.Root, "escaped.txt")); err == nil {
				t.Fatal("file written outside the staging directory")
			}
		})
	}
}

func TestInstallRequiresBinaries(t *testing.T) {
	archive := makeTarGz(t, []tarEntry{{name: "llama-btest/llama-cli", body: "cli", mode: 0o755}})
	inst, _ := fakeRelease(t, "linux", archive, sha(archive), formatTarGz)
	err := inst.Install(context.Background())
	if err == nil || !strings.Contains(err.Error(), "ggml-rpc-server") {
		t.Fatalf("err = %v, want missing ggml-rpc-server", err)
	}
}

func TestInstallUnsupportedPlatform(t *testing.T) {
	inst := &Installer{Root: t.TempDir(), Release: PinnedRelease, GOOS: "plan9", GOARCH: "386"}
	if err := inst.Install(context.Background()); err == nil {
		t.Fatal("installed for a platform with no pinned build")
	}
}

func TestPinnedReleaseIsWellFormed(t *testing.T) {
	r := PinnedRelease
	if !strings.HasSuffix(r.BaseURL, "/"+r.Tag) || !strings.HasPrefix(r.BaseURL, "https://github.com/ggml-org/llama.cpp/") {
		t.Fatalf("BaseURL %q does not point at tag %s", r.BaseURL, r.Tag)
	}
	for _, p := range []string{"linux/amd64", "linux/arm64", "darwin/arm64", "darwin/amd64", "windows/amd64", "windows/arm64"} {
		a, ok := r.Assets[p]
		if !ok {
			t.Errorf("no pinned asset for %s", p)
			continue
		}
		if err := validSHA256(a.SHA256); err != nil {
			t.Errorf("%s: bad hash: %v", p, err)
		}
		if !strings.Contains(a.Name, "-"+r.Tag+"-") {
			t.Errorf("%s: asset %s is not from tag %s", p, a.Name, r.Tag)
		}
		wantZip := strings.HasPrefix(p, "windows/")
		if (a.Format == formatZip) != wantZip || (wantZip && !strings.HasSuffix(a.Name, ".zip")) || (!wantZip && !strings.HasSuffix(a.Name, ".tar.gz")) {
			t.Errorf("%s: format does not match %s", p, a.Name)
		}
	}
	seen := map[string]string{}
	for p, a := range r.Assets {
		if other, dup := seen[a.SHA256]; dup {
			t.Errorf("%s and %s share a hash", p, other)
		}
		seen[a.SHA256] = p
	}
}

func TestSidecarRefusesUnverifiedBinary(t *testing.T) {
	s := NewSidecar(t.TempDir())
	if err := s.Start(context.Background()); err == nil {
		s.Stop()
		t.Fatal("Start ran without a verified install")
	}
}

// TestRealPinnedDownload downloads the real pinned archive for this machine.
// It needs network access, so it only runs with COMPUSHARE_NETWORK_TESTS=1.
func TestRealPinnedDownload(t *testing.T) {
	if os.Getenv("COMPUSHARE_NETWORK_TESTS") != "1" {
		t.Skip("set COMPUSHARE_NETWORK_TESTS=1 to download the pinned llama.cpp release")
	}
	dataDir := t.TempDir()
	s := NewSidecar(dataDir)
	if err := s.Install(context.Background()); err != nil {
		t.Fatal(err)
	}
	if err := s.installer.Verify(); err != nil {
		t.Fatal(err)
	}

	// The verified RPC server starts and listens on loopback only.
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	if err := s.Start(ctx); err != nil {
		t.Fatal(err)
	}
	defer s.Stop()
	addr := net.JoinHostPort("127.0.0.1", strconv.Itoa(s.GetPort()))
	deadline := time.Now().Add(15 * time.Second)
	for {
		c, err := net.DialTimeout("tcp", addr, time.Second)
		if err == nil {
			c.Close()
			return
		}
		if time.Now().After(deadline) {
			t.Fatalf("RPC server never listened on %s: %v", addr, err)
		}
		time.Sleep(200 * time.Millisecond)
	}
}
