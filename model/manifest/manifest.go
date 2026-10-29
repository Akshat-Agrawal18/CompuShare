// Package manifest describes a model file that CompuShare can distribute, and
// checks a local copy against it.
//
// The integrity anchor is the whole-file SHA-256 published by the upstream
// host (for Hugging Face, the LFS object ID), pinned together with the exact
// repository revision. Piece hashes, when present, let a downloader reject a
// bad piece from a peer early; they are generated from a file that already
// matches FileSHA256 (see cmd/manifestgen).
package manifest

import (
	"bytes"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/url"
	"os"
	"strings"
)

// SchemaVersion is the current manifest format.
const SchemaVersion = 2

// emptySHA256 is the SHA-256 of zero bytes. The old placeholder manifests used
// it (and variants of it), so it is rejected anywhere a hash is expected.
const emptySHA256 = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"

// Manifest describes one model file.
type Manifest struct {
	SchemaVersion int    `json:"schema_version"`
	ModelID       string `json:"model_id"`
	Version       string `json:"version"`
	Architecture  string `json:"architecture,omitempty"`
	Quantization  string `json:"quantization,omitempty"`
	TotalLayers   int    `json:"total_layers,omitempty"`

	Source Source `json:"source"`

	// FileSHA256 is the SHA-256 of the whole file, lowercase hex.
	FileSHA256 string `json:"file_sha256"`
	// TotalSize is the exact file size in bytes.
	TotalSize int64 `json:"total_size"`

	// PieceSize is the size of every piece but the last.
	PieceSize int64 `json:"piece_size"`
	// PieceHashes is the SHA-256 of each piece, in order. Empty means piece
	// hashes have not been generated yet; such a manifest can verify a whole
	// file but must not be used for peer-to-peer piece downloads.
	PieceHashes []string `json:"piece_hashes"`
}

// Source says where the canonical copy of the file lives.
type Source struct {
	// URL downloads the file at the pinned revision.
	URL string `json:"url"`
	// Repo and Revision identify the upstream repository and commit.
	Repo     string `json:"repo"`
	Revision string `json:"revision"`
	File     string `json:"file"`
}

// Parse decodes and validates a manifest. Unknown fields are rejected so a
// misspelled field cannot silently drop a check.
func Parse(data []byte) (*Manifest, error) {
	dec := json.NewDecoder(bytes.NewReader(data))
	dec.DisallowUnknownFields()
	var m Manifest
	if err := dec.Decode(&m); err != nil {
		return nil, fmt.Errorf("decode manifest: %w", err)
	}
	if dec.More() {
		return nil, errors.New("decode manifest: trailing data")
	}
	if err := m.Validate(); err != nil {
		return nil, err
	}
	return &m, nil
}

// Load reads and validates a manifest file.
func Load(path string) (*Manifest, error) {
	data, err := os.ReadFile(path)
	if err != nil {
		return nil, err
	}
	m, err := Parse(data)
	if err != nil {
		return nil, fmt.Errorf("%s: %w", path, err)
	}
	return m, nil
}

// Validate checks that the manifest is well formed and carries real hashes.
func (m *Manifest) Validate() error {
	if m.SchemaVersion != SchemaVersion {
		return fmt.Errorf("manifest %q: schema_version %d, want %d", m.ModelID, m.SchemaVersion, SchemaVersion)
	}
	if strings.TrimSpace(m.ModelID) == "" {
		return errors.New("manifest: model_id is required")
	}
	if err := checkHash(m.FileSHA256); err != nil {
		return fmt.Errorf("manifest %q: file_sha256: %w", m.ModelID, err)
	}
	if m.TotalSize <= 0 {
		return fmt.Errorf("manifest %q: total_size must be positive", m.ModelID)
	}
	if m.PieceSize <= 0 {
		return fmt.Errorf("manifest %q: piece_size must be positive", m.ModelID)
	}
	u, err := url.Parse(m.Source.URL)
	if err != nil || u.Scheme != "https" || u.Host == "" {
		return fmt.Errorf("manifest %q: source.url must be an https URL", m.ModelID)
	}
	if m.Source.Revision == "" {
		return fmt.Errorf("manifest %q: source.revision is required", m.ModelID)
	}
	if !strings.Contains(m.Source.URL, m.Source.Revision) {
		return fmt.Errorf("manifest %q: source.url must point at the pinned revision %s", m.ModelID, m.Source.Revision)
	}
	if len(m.PieceHashes) > 0 {
		if want := m.PieceCount(); int64(len(m.PieceHashes)) != want {
			return fmt.Errorf("manifest %q: %d piece hashes, want %d for %d bytes in %d-byte pieces",
				m.ModelID, len(m.PieceHashes), want, m.TotalSize, m.PieceSize)
		}
		for i, h := range m.PieceHashes {
			if err := checkHash(h); err != nil {
				return fmt.Errorf("manifest %q: piece %d: %w", m.ModelID, i, err)
			}
		}
	}
	return nil
}

// PieceCount is the number of pieces the file splits into.
func (m *Manifest) PieceCount() int64 {
	return (m.TotalSize + m.PieceSize - 1) / m.PieceSize
}

// HasPieceHashes reports whether the manifest can be used for piece-by-piece
// downloads from peers.
func (m *Manifest) HasPieceHashes() bool { return len(m.PieceHashes) > 0 }

// ErrMismatch means a file does not match its manifest.
var ErrMismatch = errors.New("model file does not match manifest")

// VerifyFile checks the file at path against the manifest: size, whole-file
// SHA-256, and every piece hash if the manifest has them.
func (m *Manifest) VerifyFile(path string) error {
	f, err := os.Open(path)
	if err != nil {
		return err
	}
	defer f.Close()
	return m.Verify(f)
}

// Verify checks r's contents against the manifest.
func (m *Manifest) Verify(r io.Reader) error {
	sum, size, pieces, err := Hash(r, m.PieceSize)
	if err != nil {
		return err
	}
	if size != m.TotalSize {
		return fmt.Errorf("%w: size %d, want %d", ErrMismatch, size, m.TotalSize)
	}
	if sum != m.FileSHA256 {
		return fmt.Errorf("%w: sha256 %s, want %s", ErrMismatch, sum, m.FileSHA256)
	}
	if m.HasPieceHashes() {
		for i := range pieces {
			if pieces[i] != m.PieceHashes[i] {
				return fmt.Errorf("%w: piece %d hash differs", ErrMismatch, i)
			}
		}
	}
	return nil
}

// VerifyPiece checks one downloaded piece. It fails if the manifest has no
// piece hashes, so callers cannot accept unverified peer data by accident.
func (m *Manifest) VerifyPiece(index int, data []byte) error {
	if !m.HasPieceHashes() {
		return fmt.Errorf("manifest %q has no piece hashes; peer downloads are not allowed", m.ModelID)
	}
	if index < 0 || index >= len(m.PieceHashes) {
		return fmt.Errorf("piece %d out of range", index)
	}
	want := m.PieceSize
	if int64(index) == m.PieceCount()-1 {
		want = m.TotalSize - int64(index)*m.PieceSize
	}
	if int64(len(data)) != want {
		return fmt.Errorf("%w: piece %d is %d bytes, want %d", ErrMismatch, index, len(data), want)
	}
	sum := sha256.Sum256(data)
	if hex.EncodeToString(sum[:]) != m.PieceHashes[index] {
		return fmt.Errorf("%w: piece %d hash differs", ErrMismatch, index)
	}
	return nil
}

// Hash reads r to the end and returns its SHA-256, its size, and the SHA-256
// of each pieceSize-byte piece.
func Hash(r io.Reader, pieceSize int64) (fileSHA256 string, size int64, pieces []string, err error) {
	if pieceSize <= 0 {
		return "", 0, nil, errors.New("piece size must be positive")
	}
	whole := sha256.New()
	buf := make([]byte, pieceSize)
	for {
		n, rerr := io.ReadFull(r, buf)
		if n > 0 {
			whole.Write(buf[:n])
			ps := sha256.Sum256(buf[:n])
			pieces = append(pieces, hex.EncodeToString(ps[:]))
			size += int64(n)
		}
		if rerr == io.EOF || rerr == io.ErrUnexpectedEOF {
			break
		}
		if rerr != nil {
			return "", 0, nil, rerr
		}
	}
	return hex.EncodeToString(whole.Sum(nil)), size, pieces, nil
}

func checkHash(h string) error {
	if len(h) != 64 {
		return fmt.Errorf("want 64 hex characters, got %d", len(h))
	}
	if _, err := hex.DecodeString(h); err != nil {
		return fmt.Errorf("not hex: %w", err)
	}
	if strings.ToLower(h) != h {
		return errors.New("must be lowercase hex")
	}
	// Placeholder hashes from the old manifests: the empty-input hash, and
	// copies of it with the first few characters edited.
	if h == emptySHA256 || strings.HasSuffix(h, emptySHA256[4:]) {
		return errors.New("placeholder hash (SHA-256 of empty input), not a real file hash")
	}
	return nil
}
