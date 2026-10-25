package pipeline

import (
	"crypto/rand"
	"testing"

	"github.com/compushare/compushare/network/discovery"
	"github.com/compushare/compushare/storage"
	"github.com/libp2p/go-libp2p/core/crypto"
	"github.com/libp2p/go-libp2p/core/peer"
)

func newTestIdentity(t *testing.T) (crypto.PrivKey, peer.ID) {
	t.Helper()
	priv, _, err := crypto.GenerateEd25519Key(rand.Reader)
	if err != nil {
		t.Fatalf("GenerateEd25519Key: %v", err)
	}
	id, err := peer.IDFromPrivateKey(priv)
	if err != nil {
		t.Fatalf("IDFromPrivateKey: %v", err)
	}
	return priv, id
}

func provider(t *testing.T, vram, ram int) *discovery.CapabilityManifest {
	t.Helper()
	_, id := newTestIdentity(t)
	return &discovery.CapabilityManifest{PeerID: id.String(), VRAMGB: vram, RAMGB: ram, IsProvider: true, RPCPort: 50052}
}

// checkCoverage asserts the allocation assigns every layer exactly once, in order,
// with no empty stages.
func checkCoverage(t *testing.T, alloc *LayerAllocation, totalLayers int) {
	t.Helper()
	if len(alloc.Stages) == 0 {
		t.Fatal("no stages allocated")
	}
	next := 0
	for i, s := range alloc.Stages {
		if s.StartLayer != next {
			t.Fatalf("stage %d starts at %d, want %d (gap or overlap): %+v", i, s.StartLayer, next, alloc.Stages)
		}
		if s.EndLayer <= s.StartLayer {
			t.Fatalf("stage %d is empty [%d,%d): %+v", i, s.StartLayer, s.EndLayer, alloc.Stages)
		}
		if s.ProviderID == "" {
			t.Fatalf("stage %d has no provider ID", i)
		}
		next = s.EndLayer
	}
	if next != totalLayers {
		t.Fatalf("allocation ends at layer %d, want %d: %+v", next, totalLayers, alloc.Stages)
	}
}

func TestAllocateLayers(t *testing.T) {
	la := NewLayerAllocator(storage.NewContentStore(t.TempDir()))

	tests := []struct {
		name        string
		modelID     string
		totalLayers int
		providers   []*discovery.CapabilityManifest
	}{
		{"single provider", "llama-7b", 32, []*discovery.CapabilityManifest{provider(t, 24, 64)}},
		{"equal providers", "llama-7b", 32, []*discovery.CapabilityManifest{provider(t, 8, 16), provider(t, 8, 16), provider(t, 8, 16)}},
		{"uneven providers", "llama-13b", 40, []*discovery.CapabilityManifest{provider(t, 24, 64), provider(t, 0, 8), provider(t, 12, 32)}},
		{"unknown model uses 32-layer default", "no-such-model", 32, []*discovery.CapabilityManifest{provider(t, 8, 16), provider(t, 4, 16)}},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			alloc := la.AllocateLayers(tt.providers, tt.modelID)
			checkCoverage(t, alloc, tt.totalLayers)
			if len(alloc.Stages) != len(tt.providers) {
				t.Errorf("got %d stages, want one per provider (%d)", len(alloc.Stages), len(tt.providers))
			}
		})
	}
}

func TestAllocateLayersFavoursBiggerProvider(t *testing.T) {
	la := NewLayerAllocator(storage.NewContentStore(t.TempDir()))
	big, small := provider(t, 24, 64), provider(t, 0, 8)

	alloc := la.AllocateLayers([]*discovery.CapabilityManifest{big, small}, "llama-7b")
	checkCoverage(t, alloc, 32)

	bigLayers := alloc.Stages[0].EndLayer - alloc.Stages[0].StartLayer
	smallLayers := alloc.Stages[1].EndLayer - alloc.Stages[1].StartLayer
	if bigLayers <= smallLayers {
		t.Errorf("big provider got %d layers, small got %d; expected big > small", bigLayers, smallLayers)
	}
}

func TestAllocateLayersMoreProvidersThanLayers(t *testing.T) {
	la := NewLayerAllocator(storage.NewContentStore(t.TempDir()))
	providers := make([]*discovery.CapabilityManifest, 30)
	for i := range providers {
		providers[i] = provider(t, 8, 16)
	}

	alloc := la.AllocateLayers(providers, "tinyllama-1b") // 22 layers
	checkCoverage(t, alloc, 22)
	if len(alloc.Stages) != 22 {
		t.Errorf("got %d stages, want 22 (one layer each, extra providers unused)", len(alloc.Stages))
	}
}

func TestCheckpointSignature(t *testing.T) {
	priv, id := newTestIdentity(t)
	cp := NewCheckpoint("req-1", "tinyllama-1b", 0, 11, []byte("encrypted activations"), id)

	sig, err := priv.Sign([]byte(cp.Hash()))
	if err != nil {
		t.Fatalf("Sign: %v", err)
	}
	cp.Signature = sig
	if err := cp.VerifySignature(); err != nil {
		t.Fatalf("VerifySignature on a valid signature: %v", err)
	}

	t.Run("tampered state", func(t *testing.T) {
		tampered := *cp
		tampered.EncryptedState = []byte("something else")
		if err := tampered.VerifySignature(); err == nil {
			t.Error("VerifySignature accepted a checkpoint whose state was changed after signing")
		}
	})

	t.Run("signed by another peer", func(t *testing.T) {
		otherPriv, _ := newTestIdentity(t)
		forged := *cp
		forged.Signature, err = otherPriv.Sign([]byte(cp.Hash()))
		if err != nil {
			t.Fatal(err)
		}
		if err := forged.VerifySignature(); err == nil {
			t.Error("VerifySignature accepted a signature from a different peer")
		}
	})

	t.Run("missing signature", func(t *testing.T) {
		unsigned := *cp
		unsigned.Signature = nil
		if err := unsigned.VerifySignature(); err == nil {
			t.Error("VerifySignature accepted a checkpoint with no signature")
		}
	})
}

func TestCheckpointHashDependsOnContent(t *testing.T) {
	_, id := newTestIdentity(t)
	a := NewCheckpoint("req-1", "m", 0, 1, []byte("x"), id)
	b := NewCheckpoint("req-1", "m", 0, 1, []byte("x"), id)
	c := NewCheckpoint("req-2", "m", 0, 1, []byte("x"), id)
	if a.Hash() != b.Hash() {
		t.Error("identical checkpoints hash differently")
	}
	if a.Hash() == c.Hash() {
		t.Error("checkpoints for different requests hash the same")
	}
}

func TestCheckpointStore(t *testing.T) {
	_, id := newTestIdentity(t)
	s := NewCheckpointStore()
	cp := NewCheckpoint("req-1", "m", 0, 1, []byte("x"), id)

	if _, ok := s.LoadCheckpoint("req-1"); ok {
		t.Fatal("LoadCheckpoint found a checkpoint in an empty store")
	}
	s.SaveCheckpoint("req-1", cp)
	got, ok := s.LoadCheckpoint("req-1")
	if !ok || got != cp {
		t.Fatalf("LoadCheckpoint = (%v, %v), want the saved checkpoint", got, ok)
	}
	s.DeleteCheckpoint("req-1")
	if _, ok := s.LoadCheckpoint("req-1"); ok {
		t.Error("checkpoint still present after DeleteCheckpoint")
	}
}
