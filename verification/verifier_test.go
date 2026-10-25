package verification

import (
	"testing"
)

func TestDeterministicHasher(t *testing.T) {
	h := NewDeterministicHasher(42)
	tokens := []int{1, 2, 3, 500}

	hash := h.HashResult(tokens)
	if hash != h.HashResult([]int{1, 2, 3, 500}) {
		t.Fatal("same tokens and seed produced different hashes")
	}
	if !h.VerifyDeterministic(tokens, hash) {
		t.Error("VerifyDeterministic rejected the matching hash")
	}

	for name, other := range map[string][]int{
		"changed token":   {1, 2, 3, 501},
		"reordered":       {2, 1, 3, 500},
		"truncated":       {1, 2, 3},
		"extra token":     {1, 2, 3, 500, 0},
		"split ambiguity": {12, 3, 500}, // must not collide with 1,2,3,500
	} {
		if h.VerifyDeterministic(other, hash) {
			t.Errorf("%s: VerifyDeterministic accepted different tokens %v", name, other)
		}
	}

	if NewDeterministicHasher(43).HashResult(tokens) == hash {
		t.Error("different seeds produced the same hash")
	}
}

func TestAddResultHash(t *testing.T) {
	a := AddResult("", []int{1, 2, 3}, 10)
	b := AddResult("", []int{1, 2, 3}, 99)
	c := AddResult("", []int{1, 2, 4}, 10)
	if a.ResultHash != b.ResultHash {
		t.Error("execution time must not affect the result hash")
	}
	if a.ResultHash == c.ResultHash {
		t.Error("different tokens produced the same result hash")
	}
}

func TestVerifyCheckpoint(t *testing.T) {
	weights := map[int][]byte{0: []byte("layer-a"), 1: []byte("layer-b"), 2: []byte("layer-c")}
	signed := func() *MerkleCheckpoint {
		cp := CreateCheckpoint("req-1", "tinyllama-1b", [2]int{10, 12}, weights)
		cp.Signature = []byte("sig")
		return cp
	}
	v := &Verifier{}

	if !v.VerifyCheckpoint(signed(), weights) {
		t.Fatal("VerifyCheckpoint rejected a checkpoint built from the same weights")
	}

	t.Run("nil checkpoint", func(t *testing.T) {
		if v.VerifyCheckpoint(nil, weights) {
			t.Error("accepted nil checkpoint")
		}
	})
	t.Run("missing signature", func(t *testing.T) {
		cp := signed()
		cp.Signature = nil
		if v.VerifyCheckpoint(cp, weights) {
			t.Error("accepted checkpoint without a signature")
		}
	})
	t.Run("different weights", func(t *testing.T) {
		other := map[int][]byte{0: []byte("layer-a"), 1: []byte("TAMPERED"), 2: []byte("layer-c")}
		if v.VerifyCheckpoint(signed(), other) {
			t.Error("accepted checkpoint against different weights")
		}
	})
	t.Run("missing layer", func(t *testing.T) {
		partial := map[int][]byte{0: []byte("layer-a"), 1: []byte("layer-b")}
		if v.VerifyCheckpoint(signed(), partial) {
			t.Error("accepted checkpoint with a missing layer")
		}
	})
}
