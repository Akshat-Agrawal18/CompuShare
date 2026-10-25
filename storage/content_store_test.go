package storage

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"os"
	"path/filepath"
	"sort"
	"testing"
)

func newStartedStore(t *testing.T) *ContentStore {
	t.Helper()
	cs := NewContentStore(t.TempDir())
	if err := cs.Start(context.Background()); err != nil {
		t.Fatalf("Start: %v", err)
	}
	return cs
}

func hashOf(data []byte) string {
	sum := sha256.Sum256(data)
	return hex.EncodeToString(sum[:])
}

func TestAddAndGetChunk(t *testing.T) {
	cs := newStartedStore(t)
	data := []byte("model weights, layer 0")

	path, err := cs.AddChunk(data)
	if err != nil {
		t.Fatalf("AddChunk: %v", err)
	}
	hash := hashOf(data)
	if filepath.Base(path) != hash {
		t.Errorf("chunk stored at %q, want file named by its SHA-256 %q", path, hash)
	}
	if !cs.HasChunk(hash) {
		t.Error("HasChunk = false after AddChunk")
	}

	got, err := cs.GetChunk(hash)
	if err != nil {
		t.Fatalf("GetChunk: %v", err)
	}
	if string(got) != string(data) {
		t.Errorf("GetChunk = %q, want %q", got, data)
	}
}

func TestAddChunkIsIdempotent(t *testing.T) {
	cs := newStartedStore(t)
	data := []byte("same bytes")

	p1, err := cs.AddChunk(data)
	if err != nil {
		t.Fatalf("AddChunk: %v", err)
	}
	p2, err := cs.AddChunk(data)
	if err != nil {
		t.Fatalf("AddChunk (again): %v", err)
	}
	if p1 != p2 {
		t.Errorf("paths differ: %q vs %q", p1, p2)
	}
	if n := len(cs.ListChunks()); n != 1 {
		t.Errorf("ListChunks has %d entries, want 1", n)
	}
}

func TestChunkFileIsPrivate(t *testing.T) {
	if os.PathSeparator == '\\' {
		t.Skip("Unix file permissions are not meaningful on Windows")
	}
	cs := newStartedStore(t)
	path, err := cs.AddChunk([]byte("secret"))
	if err != nil {
		t.Fatalf("AddChunk: %v", err)
	}
	info, err := os.Stat(path)
	if err != nil {
		t.Fatalf("Stat: %v", err)
	}
	if perm := info.Mode().Perm(); perm&0o077 != 0 {
		t.Errorf("chunk permissions = %v, want no group/other access", perm)
	}
}

func TestGetChunkMissing(t *testing.T) {
	cs := newStartedStore(t)
	missing := hashOf([]byte("never added"))
	if cs.HasChunk(missing) {
		t.Error("HasChunk = true for a chunk that was never added")
	}
	if _, err := cs.GetChunk(missing); err == nil {
		t.Error("GetChunk returned no error for a missing chunk")
	}
}

func TestStartIndexesExistingChunks(t *testing.T) {
	dir := t.TempDir()
	first := NewContentStore(dir)
	if err := first.Start(context.Background()); err != nil {
		t.Fatalf("Start: %v", err)
	}
	var want []string
	for _, s := range []string{"a", "b", "c"} {
		if _, err := first.AddChunk([]byte(s)); err != nil {
			t.Fatalf("AddChunk: %v", err)
		}
		want = append(want, hashOf([]byte(s)))
	}
	// A file whose name is not a SHA-256 hex digest must be ignored.
	if err := os.WriteFile(filepath.Join(dir, "chunks", "README"), []byte("x"), 0o600); err != nil {
		t.Fatal(err)
	}

	reopened := NewContentStore(dir)
	if err := reopened.Start(context.Background()); err != nil {
		t.Fatalf("Start (reopen): %v", err)
	}
	got := reopened.ListChunks()
	sort.Strings(got)
	sort.Strings(want)
	if len(got) != len(want) {
		t.Fatalf("ListChunks = %v, want %v", got, want)
	}
	for i := range want {
		if got[i] != want[i] {
			t.Fatalf("ListChunks = %v, want %v", got, want)
		}
	}
}

func TestGetModelPath(t *testing.T) {
	cs := newStartedStore(t)
	if _, err := cs.GetModelPath("tinyllama-1b"); err == nil {
		t.Error("GetModelPath returned no error for a model that is not on disk")
	}
	want := filepath.Join(cs.GetDataDir(), "models", "tinyllama-1b")
	if err := os.MkdirAll(want, 0o700); err != nil {
		t.Fatal(err)
	}
	got, err := cs.GetModelPath("tinyllama-1b")
	if err != nil {
		t.Fatalf("GetModelPath: %v", err)
	}
	if got != want {
		t.Errorf("GetModelPath = %q, want %q", got, want)
	}
}
