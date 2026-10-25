package karma

import (
	"crypto/rand"
	"math"
	"testing"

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

func TestUnknownPeerHasBaseKarma(t *testing.T) {
	r := NewReputer(nil, t.TempDir())
	if got := r.GetScore(newPeerID(t)).Karma; got != 1.0 {
		t.Errorf("unknown peer karma = %v, want 1.0", got)
	}
}

func TestAddContribution(t *testing.T) {
	r := NewReputer(nil, t.TempDir())
	id := newPeerID(t)

	r.AddContribution(id, 1000)
	r.AddContribution(id, 500)

	s := r.GetScore(id)
	if s.TotalContribution != 1500 || s.TotalRequests != 2 || s.SuccessfulRequests != 2 {
		t.Errorf("score = %+v, want 1500 ms over 2 successful requests", s)
	}
	if want := 1.0 + math.Log1p(1500); math.Abs(s.Karma-want) > 1e-9 {
		t.Errorf("karma = %v, want 1 + ln(1 + 1500) = %v", s.Karma, want)
	}
}

func TestAddFailure(t *testing.T) {
	r := NewReputer(nil, t.TempDir())
	id := newPeerID(t)

	r.AddContribution(id, 100000)
	before := r.GetScore(id).Karma
	r.AddFailure(id)
	s := r.GetScore(id)

	if s.Karma >= before {
		t.Errorf("karma after failure = %v, want less than %v", s.Karma, before)
	}
	if s.TotalRequests != 2 || s.SuccessfulRequests != 1 {
		t.Errorf("score = %+v, want 2 requests with 1 success", s)
	}

	// Karma never drops below the base of 1.0.
	newcomer := newPeerID(t)
	for i := 0; i < 10; i++ {
		r.AddFailure(newcomer)
	}
	if got := r.GetScore(newcomer).Karma; got != 1.0 {
		t.Errorf("karma after repeated failures = %v, want floor of 1.0", got)
	}
}

func TestGetTopProviders(t *testing.T) {
	r := NewReputer(nil, t.TempDir())
	low, mid, high := newPeerID(t), newPeerID(t), newPeerID(t)
	r.AddContribution(mid, 10_000)
	r.AddContribution(low, 10)
	r.AddContribution(high, 10_000_000)

	top := r.GetTopProviders(2)
	if len(top) != 2 || top[0].PeerID != high || top[1].PeerID != mid {
		t.Fatalf("GetTopProviders(2) = %v, want [high, mid]", top)
	}
	if all := r.GetTopProviders(10); len(all) != 3 {
		t.Errorf("GetTopProviders(10) returned %d scores, want 3", len(all))
	}
}

func TestSaveLoadRoundTrip(t *testing.T) {
	dir := t.TempDir()
	r := NewReputer(nil, dir)
	id := newPeerID(t)
	r.AddContribution(id, 4242)
	if err := r.Save(); err != nil {
		t.Fatalf("Save: %v", err)
	}

	loaded := NewReputer(nil, dir)
	if err := loaded.Load(); err != nil {
		t.Fatalf("Load: %v", err)
	}
	got, want := loaded.GetScore(id), r.GetScore(id)
	if got.TotalContribution != want.TotalContribution || got.Karma != want.Karma {
		t.Errorf("loaded score = %+v, want %+v", got, want)
	}
}

func TestLoadWithoutFileIsNotAnError(t *testing.T) {
	if err := NewReputer(nil, t.TempDir()).Load(); err != nil {
		t.Errorf("Load with no saved file: %v", err)
	}
}
