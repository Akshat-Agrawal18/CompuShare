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

// Gossiped karma must never change the first-hand score used for routing,
// otherwise any peer can promote itself to receive users' prompts.
func TestGossipCannotRaiseRoutingKarma(t *testing.T) {
	r := NewReputer(nil, t.TempDir())
	attacker, accomplice, honest := newPeerID(t), newPeerID(t), newPeerID(t)
	r.AddContribution(honest, 50_000)
	honestBefore := r.GetScore(honest).Karma

	r.MergeScores(accomplice, []*Score{
		{PeerID: attacker, Karma: 1e9},
		{PeerID: honest, Karma: 0},
	})
	r.MergeScores(attacker, []*Score{{PeerID: attacker, Karma: 1e9}})

	if got := r.GetScore(attacker).Karma; got != 1.0 {
		t.Errorf("attacker routing karma = %v after gossip, want base 1.0", got)
	}
	if got := r.GetScore(honest).Karma; got != honestBefore {
		t.Errorf("honest routing karma = %v after gossip, want unchanged %v", got, honestBefore)
	}
	if top := r.GetTopProviders(1); len(top) != 1 || top[0].PeerID != honest {
		t.Errorf("top provider = %v, want the honest peer", top)
	}

	// The claim is kept for display, clamped, and self-reports are dropped.
	med, n := r.ReportedKarma(attacker)
	if n != 1 || med != maxKarma {
		t.Errorf("ReportedKarma(attacker) = (%v, %d), want (%v, 1)", med, n, maxKarma)
	}
}

func TestGossipRejectsBadValuesAndIsBounded(t *testing.T) {
	r := NewReputer(nil, t.TempDir())
	subject := newPeerID(t)
	r.MergeScores(newPeerID(t), []*Score{
		nil,
		{PeerID: subject, Karma: math.NaN()},
		{PeerID: subject, Karma: math.Inf(1)},
		{PeerID: subject, Karma: -5},
		{PeerID: "not-a-peer-id", Karma: 5},
	})
	if _, n := r.ReportedKarma(subject); n != 0 {
		t.Errorf("stored %d invalid reports, want 0", n)
	}

	for i := 0; i < maxReportersPerSubject+10; i++ {
		r.MergeScores(newPeerID(t), []*Score{{PeerID: subject, Karma: 3}})
	}
	if _, n := r.ReportedKarma(subject); n != maxReportersPerSubject {
		t.Errorf("reporters stored = %d, want cap of %d", n, maxReportersPerSubject)
	}
}

func TestGetScoreReturnsCopy(t *testing.T) {
	r := NewReputer(nil, t.TempDir())
	id := newPeerID(t)
	r.AddContribution(id, 10)
	r.GetScore(id).Karma = 999
	if r.GetScore(id).Karma == 999 {
		t.Error("caller mutated internal score through GetScore")
	}
}
