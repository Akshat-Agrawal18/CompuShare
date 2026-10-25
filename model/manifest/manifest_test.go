package manifest

import (
	"bytes"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func fixture(t *testing.T, data []byte, pieceSize int64, withPieces bool) *Manifest {
	t.Helper()
	sum, size, pieces, err := Hash(bytes.NewReader(data), pieceSize)
	if err != nil {
		t.Fatal(err)
	}
	m := &Manifest{
		SchemaVersion: SchemaVersion,
		ModelID:       "test-model",
		Source: Source{
			URL:      "https://example.com/org/repo/resolve/abc123/model.gguf",
			Repo:     "org/repo",
			Revision: "abc123",
			File:     "model.gguf",
		},
		FileSHA256: sum,
		TotalSize:  size,
		PieceSize:  pieceSize,
	}
	if withPieces {
		m.PieceHashes = pieces
	}
	if err := m.Validate(); err != nil {
		t.Fatal(err)
	}
	return m
}

func TestHashSplitsPieces(t *testing.T) {
	data := []byte("0123456789") // 10 bytes in 4-byte pieces: 4,4,2
	sum, size, pieces, err := Hash(bytes.NewReader(data), 4)
	if err != nil {
		t.Fatal(err)
	}
	whole := sha256.Sum256(data)
	if sum != hex.EncodeToString(whole[:]) || size != 10 || len(pieces) != 3 {
		t.Fatalf("Hash = %s %d %d pieces", sum, size, len(pieces))
	}
	last := sha256.Sum256([]byte("89"))
	if pieces[2] != hex.EncodeToString(last[:]) {
		t.Fatal("last piece hash is wrong")
	}
}

func TestVerifyFile(t *testing.T) {
	data := bytes.Repeat([]byte("gguf"), 1000)
	path := filepath.Join(t.TempDir(), "model.gguf")
	os.WriteFile(path, data, 0o600)

	for _, withPieces := range []bool{false, true} {
		m := fixture(t, data, 1024, withPieces)
		if err := m.VerifyFile(path); err != nil {
			t.Fatalf("pieces=%v: genuine file rejected: %v", withPieces, err)
		}
	}

	m := fixture(t, data, 1024, true)
	tampered := append([]byte(nil), data...)
	tampered[2500] ^= 1
	if err := m.Verify(bytes.NewReader(tampered)); !errors.Is(err, ErrMismatch) {
		t.Fatalf("tampered file: err = %v, want ErrMismatch", err)
	}
	if err := m.Verify(bytes.NewReader(data[:len(data)-1])); !errors.Is(err, ErrMismatch) {
		t.Fatalf("truncated file: err = %v, want ErrMismatch", err)
	}
}

func TestVerifyPiece(t *testing.T) {
	data := []byte("0123456789")
	m := fixture(t, data, 4, true)
	if err := m.VerifyPiece(0, []byte("0123")); err != nil {
		t.Fatal(err)
	}
	if err := m.VerifyPiece(2, []byte("89")); err != nil {
		t.Fatalf("short last piece: %v", err)
	}
	if err := m.VerifyPiece(1, []byte("XXXX")); !errors.Is(err, ErrMismatch) {
		t.Fatalf("bad piece: err = %v", err)
	}
	if err := m.VerifyPiece(0, []byte("012")); !errors.Is(err, ErrMismatch) {
		t.Fatalf("short piece: err = %v", err)
	}
	if err := m.VerifyPiece(3, nil); err == nil {
		t.Fatal("out of range piece accepted")
	}

	noPieces := fixture(t, data, 4, false)
	if err := noPieces.VerifyPiece(0, []byte("0123")); err == nil {
		t.Fatal("piece accepted from a manifest with no piece hashes")
	}
}

func TestValidateRejectsBadManifests(t *testing.T) {
	data := []byte("0123456789")
	cases := map[string]func(m *Manifest){
		"old schema":        func(m *Manifest) { m.SchemaVersion = 1 },
		"no model id":       func(m *Manifest) { m.ModelID = " " },
		"empty-input hash":  func(m *Manifest) { m.FileSHA256 = emptySHA256 },
		"edited empty hash": func(m *Manifest) { m.FileSHA256 = "a4b0" + emptySHA256[4:] },
		"short hash":        func(m *Manifest) { m.FileSHA256 = "abc" },
		"uppercase hash":    func(m *Manifest) { m.FileSHA256 = strings.ToUpper(m.FileSHA256) },
		"zero size":         func(m *Manifest) { m.TotalSize = 0 },
		"zero piece size":   func(m *Manifest) { m.PieceSize = 0 },
		"http source":       func(m *Manifest) { m.Source.URL = "http://example.com/abc123/m.gguf" },
		"no revision":       func(m *Manifest) { m.Source.Revision = "" },
		"url not pinned":    func(m *Manifest) { m.Source.URL = "https://example.com/resolve/main/m.gguf" },
		"wrong piece count": func(m *Manifest) { m.PieceHashes = m.PieceHashes[:2] },
		"placeholder piece": func(m *Manifest) { m.PieceHashes[1] = emptySHA256 },
	}
	for name, mutate := range cases {
		t.Run(name, func(t *testing.T) {
			m := fixture(t, data, 4, true)
			mutate(m)
			if err := m.Validate(); err == nil {
				t.Fatal("invalid manifest accepted")
			}
		})
	}
}

func TestParseRejectsUnknownFields(t *testing.T) {
	m := fixture(t, []byte("abc"), 4, false)
	good, _ := json.Marshal(m)
	if _, err := Parse(good); err != nil {
		t.Fatal(err)
	}
	bad := bytes.Replace(good, []byte(`"file_sha256"`), []byte(`"file_sha265"`), 1)
	if _, err := Parse(bad); err == nil {
		t.Fatal("misspelled field accepted")
	}
}
