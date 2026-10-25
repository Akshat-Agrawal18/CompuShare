// Command manifestgen fills in piece hashes for a model manifest from a local
// copy of the model file.
//
// It refuses to write anything unless the file's size and whole-file SHA-256
// already match the manifest, so piece hashes can only ever come from the
// genuine upstream file.
//
//	manifestgen -manifest storage/manifests/tinyllama-1b.json -file tinyllama-1.1b-chat-v1.0.Q4_0.gguf
package main

import (
	"encoding/json"
	"flag"
	"fmt"
	"os"

	"github.com/compushare/compushare/model/manifest"
)

func main() {
	manifestPath := flag.String("manifest", "", "manifest JSON to update in place")
	filePath := flag.String("file", "", "local copy of the model file (download it from the manifest's source.url)")
	flag.Parse()
	if *manifestPath == "" || *filePath == "" {
		flag.Usage()
		os.Exit(2)
	}
	if err := run(*manifestPath, *filePath); err != nil {
		fmt.Fprintln(os.Stderr, "manifestgen:", err)
		os.Exit(1)
	}
}

func run(manifestPath, filePath string) error {
	m, err := manifest.Load(manifestPath)
	if err != nil {
		return err
	}
	f, err := os.Open(filePath)
	if err != nil {
		return err
	}
	defer f.Close()

	sum, size, pieces, err := manifest.Hash(f, m.PieceSize)
	if err != nil {
		return err
	}
	if size != m.TotalSize || sum != m.FileSHA256 {
		return fmt.Errorf("%s does not match the manifest (size %d sha256 %s, want size %d sha256 %s); refusing to generate piece hashes",
			filePath, size, sum, m.TotalSize, m.FileSHA256)
	}
	m.PieceHashes = pieces
	if err := m.Validate(); err != nil {
		return err
	}
	data, err := json.MarshalIndent(m, "", "  ")
	if err != nil {
		return err
	}
	data = append(data, '\n')
	if err := os.WriteFile(manifestPath, data, 0o644); err != nil {
		return err
	}
	fmt.Printf("%s: wrote %d piece hashes\n", manifestPath, len(pieces))
	return nil
}
