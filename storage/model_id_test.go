package storage

import "testing"

func TestValidateModelID(t *testing.T) {
	good := []string{"tinyllama-1.1b", "llama-3.2-3b-instruct.Q4_K_M", "m"}
	bad := []string{"", ".", "..", "../x", "../../etc/passwd", "a/b", `a\b`, "/abs", "a..b", ".hidden", "x\x00y"}
	for _, id := range good {
		if err := ValidateModelID(id); err != nil {
			t.Errorf("ValidateModelID(%q) = %v, want ok", id, err)
		}
	}
	for _, id := range bad {
		if err := ValidateModelID(id); err == nil {
			t.Errorf("ValidateModelID(%q) accepted a path-like id", id)
		}
	}
}

func TestModelPathRejectsTraversal(t *testing.T) {
	cs := NewContentStore(t.TempDir())
	if _, err := cs.GetModelPath("../../etc"); err == nil {
		t.Error("GetModelPath accepted ../../etc")
	}
	if err := cs.SaveManifest(&ModelManifest{ModelID: "../escape"}); err == nil {
		t.Error("SaveManifest accepted ../escape")
	}
}
