package manifests

import (
	"strings"
	"testing"
)

func TestBuiltInManifestsAreReal(t *testing.T) {
	all, err := All()
	if err != nil {
		t.Fatal(err)
	}
	if len(all) == 0 {
		t.Fatal("no built-in manifests")
	}
	seen := map[string]bool{}
	for _, m := range all {
		if seen[m.FileSHA256] {
			t.Errorf("%s reuses another model's hash", m.ModelID)
		}
		seen[m.FileSHA256] = true
		if !strings.HasPrefix(m.Source.URL, "https://huggingface.co/"+m.Source.Repo+"/resolve/"+m.Source.Revision+"/") ||
			!strings.HasSuffix(m.Source.URL, "/"+m.Source.File) {
			t.Errorf("%s: source URL %s does not match repo/revision/file", m.ModelID, m.Source.URL)
		}
		if len(m.Source.Revision) != 40 {
			t.Errorf("%s: revision %q is not a full commit hash", m.ModelID, m.Source.Revision)
		}
	}
}

func TestKnownUpstreamHashes(t *testing.T) {
	// Values published by Hugging Face for these files at the pinned revisions.
	want := map[string]struct {
		sha  string
		size int64
	}{
		"tinyllama-1b":  {"da3087fb14aede55fde6eb81a0e55e886810e43509ec82ecdc7aa5d62a03b556", 637699456},
		"mistral-7b-q4": {"3e0039fd0273fcbebb49228943b17831aadd55cbcbf56f0af00499be2040ccf9", 4368439584},
	}
	for id, w := range want {
		m, err := Get(id)
		if err != nil {
			t.Fatal(err)
		}
		if m.FileSHA256 != w.sha || m.TotalSize != w.size {
			t.Errorf("%s: got %s/%d, want %s/%d", id, m.FileSHA256, m.TotalSize, w.sha, w.size)
		}
	}
}
