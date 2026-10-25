package torrent

import (
	"os"
	"path/filepath"
	"testing"
)

func TestVerifyGGUF(t *testing.T) {
	dir := t.TempDir()
	write := func(name string, data []byte) string {
		p := filepath.Join(dir, name)
		if err := os.WriteFile(p, data, 0o600); err != nil {
			t.Fatal(err)
		}
		return p
	}

	if err := VerifyGGUF(write("ok.gguf", []byte("GGUF\x03\x00\x00\x00rest-of-file"))); err != nil {
		t.Errorf("valid GGUF header rejected: %v", err)
	}
	for name, data := range map[string][]byte{
		"wrong magic": []byte("GGML\x03\x00\x00\x00"),
		"too short":   []byte("GG"),
		"empty":       {},
	} {
		if err := VerifyGGUF(write(name, data)); err == nil {
			t.Errorf("%s: VerifyGGUF accepted invalid file", name)
		}
	}
	if err := VerifyGGUF(filepath.Join(dir, "does-not-exist")); err == nil {
		t.Error("VerifyGGUF accepted a missing file")
	}
}
