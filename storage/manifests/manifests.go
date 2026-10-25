// Package manifests ships the model manifests built into CompuShare.
package manifests

import (
	"embed"
	"fmt"
	"io/fs"
	"sort"

	"github.com/compushare/compushare/model/manifest"
)

//go:embed *.json
var files embed.FS

// All parses and validates every built-in manifest, sorted by model ID.
func All() ([]*manifest.Manifest, error) {
	names, err := fs.Glob(files, "*.json")
	if err != nil {
		return nil, err
	}
	out := make([]*manifest.Manifest, 0, len(names))
	for _, name := range names {
		data, err := files.ReadFile(name)
		if err != nil {
			return nil, err
		}
		m, err := manifest.Parse(data)
		if err != nil {
			return nil, fmt.Errorf("%s: %w", name, err)
		}
		out = append(out, m)
	}
	sort.Slice(out, func(i, j int) bool { return out[i].ModelID < out[j].ModelID })
	return out, nil
}

// Get returns the built-in manifest for modelID.
func Get(modelID string) (*manifest.Manifest, error) {
	all, err := All()
	if err != nil {
		return nil, err
	}
	for _, m := range all {
		if m.ModelID == modelID {
			return m, nil
		}
	}
	return nil, fmt.Errorf("no built-in manifest for model %q", modelID)
}
