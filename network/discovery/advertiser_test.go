package discovery

import (
	"crypto/rand"
	"fmt"
	"testing"
	"time"

	"github.com/libp2p/go-libp2p/core/crypto"
	"github.com/libp2p/go-libp2p/core/peer"
)

func newPeerID(t *testing.T) peer.ID {
	t.Helper()
	priv, _, err := crypto.GenerateEd25519Key(rand.Reader)
	if err != nil {
		t.Fatalf("GenerateEd25519Key: %v", err)
	}
	id, err := peer.IDFromPrivateKey(priv)
	if err != nil {
		t.Fatalf("IDFromPrivateKey: %v", err)
	}
	return id
}

func TestFindProvidersForTask(t *testing.T) {
	cs := NewCapabilityStore()
	add := func(vram, ram int, isProvider bool) peer.ID {
		id := newPeerID(t)
		cs.UpdateProvider(id, &CapabilityManifest{PeerID: id.String(), VRAMGB: vram, RAMGB: ram, IsProvider: isProvider})
		return id
	}
	add(24, 64, true)   // big GPU box
	add(8, 16, true)    // mid GPU box
	add(0, 32, true)    // CPU-only provider
	add(48, 128, false) // consumer: must never be selected, however capable

	tests := []struct {
		name               string
		minVRAM, minRAM, n int
		want               int
	}{
		{"everything that provides", 0, 0, 10, 3},
		{"needs a GPU", 1, 0, 10, 2},
		{"needs a big GPU", 16, 0, 10, 1},
		{"needs lots of RAM", 0, 32, 10, 2},
		{"impossible", 100, 0, 10, 0},
		{"capped by count", 0, 0, 2, 2},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			got := cs.FindProvidersForTask(tt.minVRAM, tt.minRAM, tt.n)
			if len(got) != tt.want {
				t.Fatalf("got %d providers, want %d", len(got), tt.want)
			}
			for _, p := range got {
				if !p.IsProvider || p.VRAMGB < tt.minVRAM || p.RAMGB < tt.minRAM {
					t.Errorf("returned provider does not meet requirements: %+v", p)
				}
			}
		})
	}
}

func TestUpdateAndRemoveProvider(t *testing.T) {
	cs := NewCapabilityStore()
	id := newPeerID(t)

	cs.UpdateProvider(id, &CapabilityManifest{PeerID: id.String(), VRAMGB: 8, IsProvider: true})
	cs.UpdateProvider(id, &CapabilityManifest{PeerID: id.String(), VRAMGB: 16, IsProvider: true})
	got := cs.GetProviders()
	if len(got) != 1 || got[0].VRAMGB != 16 {
		t.Fatalf("after two updates GetProviders = %+v, want one entry with VRAM 16", got)
	}

	cs.RemoveProvider(id)
	if n := len(cs.GetProviders()); n != 0 {
		t.Errorf("after RemoveProvider, %d providers remain", n)
	}
}

func TestCleanupStaleProviders(t *testing.T) {
	cs := NewCapabilityStore()
	stale, fresh := newPeerID(t), newPeerID(t)
	cs.UpdateProvider(stale, &CapabilityManifest{PeerID: stale.String(), IsProvider: true})
	cs.UpdateProvider(fresh, &CapabilityManifest{PeerID: fresh.String(), IsProvider: true})
	cs.timestamps[stale] = time.Now().Add(-10 * time.Minute)

	cs.CleanupStaleProviders(5 * time.Minute)

	got := cs.GetProviders()
	if len(got) != 1 || got[0].PeerID != fresh.String() {
		t.Errorf("after cleanup GetProviders = %+v, want only the fresh provider", got)
	}
}

func TestCapabilityStoreConcurrentAccess(t *testing.T) {
	cs := NewCapabilityStore()
	ids := make([]peer.ID, 20)
	for i := range ids {
		ids[i] = newPeerID(t)
	}
	done := make(chan struct{})
	go func() {
		defer close(done)
		for i := 0; i < 500; i++ {
			id := ids[i%len(ids)]
			cs.UpdateProvider(id, &CapabilityManifest{PeerID: id.String(), RAMGB: i, IsProvider: true})
			if i%50 == 0 {
				cs.CleanupStaleProviders(time.Hour)
			}
		}
	}()
	for i := 0; i < 500; i++ {
		for _, p := range cs.GetProviders() {
			_ = p.RAMGB
		}
		cs.FindProvidersForTask(0, 0, 5)
	}
	<-done
}

func TestCapabilityStoreIsBounded(t *testing.T) {
	cs := NewCapabilityStore()
	for i := 0; i < maxStoredProviders+5; i++ {
		id := peer.ID(fmt.Sprintf("peer-%d", i))
		cs.UpdateProvider(id, &CapabilityManifest{IsProvider: true})
	}
	if n := len(cs.GetProviders()); n != maxStoredProviders {
		t.Errorf("store holds %d providers, want cap of %d", n, maxStoredProviders)
	}
}
