package main

import (
	"bytes"
	"encoding/json"
	"os"
	"path/filepath"
	"testing"

	"github.com/compushare/compushare/model/manifest"
)

func writeManifest(t *testing.T, dir string, data []byte) string {
	t.Helper()
	sum, size, _, err := manifest.Hash(bytes.NewReader(data), 4)
	if err != nil {
		t.Fatal(err)
	}
	m := manifest.Manifest{
		SchemaVersion: manifest.SchemaVersion,
		ModelID:       "m",
		Source:        manifest.Source{URL: "https://example.com/r/resolve/rev1/f.gguf", Repo: "r", Revision: "rev1", File: "f.gguf"},
		FileSHA256:    sum,
		TotalSize:     size,
		PieceSize:     4,
	}
	b, _ := json.Marshal(m)
	p := filepath.Join(dir, "m.json")
	os.WriteFile(p, b, 0o644)
	return p
}

func TestGeneratesPiecesForGenuineFile(t *testing.T) {
	dir := t.TempDir()
	data := []byte("0123456789")
	mp := writeManifest(t, dir, data)
	fp := filepath.Join(dir, "f.gguf")
	os.WriteFile(fp, data, 0o644)

	if err := run(mp, fp); err != nil {
		t.Fatal(err)
	}
	m, err := manifest.Load(mp)
	if err != nil {
		t.Fatal(err)
	}
	if len(m.PieceHashes) != 3 {
		t.Fatalf("got %d piece hashes, want 3", len(m.PieceHashes))
	}
	if err := m.VerifyFile(fp); err != nil {
		t.Fatal(err)
	}
}

func TestRefusesWrongFile(t *testing.T) {
	dir := t.TempDir()
	mp := writeManifest(t, dir, []byte("0123456789"))
	before, _ := os.ReadFile(mp)
	fp := filepath.Join(dir, "f.gguf")
	os.WriteFile(fp, []byte("0123456780"), 0o644)

	if err := run(mp, fp); err == nil {
		t.Fatal("generated piece hashes from a file that does not match the manifest")
	}
	after, _ := os.ReadFile(mp)
	if !bytes.Equal(before, after) {
		t.Fatal("manifest was modified despite the mismatch")
	}
}
