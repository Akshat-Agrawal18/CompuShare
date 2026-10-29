package tunnel

import (
	"sync"
	"time"

	"github.com/libp2p/go-libp2p/core/peer"
)

// Limits bounds how much of a provider any peer can use through tunnels.
type Limits struct {
	// MaxStreamsPerPeer caps open tunnels from a single peer.
	MaxStreamsPerPeer int
	// MaxStreamsTotal caps open tunnels from all peers together.
	MaxStreamsTotal int
	// OpensPerMinute is the sustained rate at which one peer may open new
	// tunnels (including probes).
	OpensPerMinute int
	// OpenBurst is how many opens a peer may make back to back before the
	// per-minute rate applies.
	OpenBurst int
}

// DefaultLimits returns conservative limits. llama-cli opens one connection
// per RPC server, so a well-behaved consumer needs very few streams.
func DefaultLimits() Limits {
	return Limits{
		MaxStreamsPerPeer: 4,
		MaxStreamsTotal:   32,
		OpensPerMinute:    30,
		OpenBurst:         10,
	}
}

func (l Limits) withDefaults() Limits {
	d := DefaultLimits()
	if l.MaxStreamsPerPeer <= 0 {
		l.MaxStreamsPerPeer = d.MaxStreamsPerPeer
	}
	if l.MaxStreamsTotal <= 0 {
		l.MaxStreamsTotal = d.MaxStreamsTotal
	}
	if l.OpensPerMinute <= 0 {
		l.OpensPerMinute = d.OpensPerMinute
	}
	if l.OpenBurst <= 0 {
		l.OpenBurst = d.OpenBurst
	}
	return l
}

// bucket is a token bucket for one peer.
type bucket struct {
	tokens float64
	last   time.Time
}

// limiter tracks open streams and open rate per peer.
type limiter struct {
	limits Limits
	now    func() time.Time

	mu      sync.Mutex
	active  map[peer.ID]int
	total   int
	buckets map[peer.ID]*bucket
}

func newLimiter(l Limits) *limiter {
	return &limiter{
		limits:  l.withDefaults(),
		now:     time.Now,
		active:  make(map[peer.ID]int),
		buckets: make(map[peer.ID]*bucket),
	}
}

// allowOpen spends one open token for p. Callers must only pass peers that
// are already authorized, so the bucket map stays bounded by the allowlist.
func (l *limiter) allowOpen(p peer.ID) bool {
	l.mu.Lock()
	defer l.mu.Unlock()
	return l.takeTokenLocked(p)
}

func (l *limiter) takeTokenLocked(p peer.ID) bool {
	now := l.now()
	b, ok := l.buckets[p]
	if !ok {
		b = &bucket{tokens: float64(l.limits.OpenBurst), last: now}
		l.buckets[p] = b
	}
	rate := float64(l.limits.OpensPerMinute) / time.Minute.Seconds()
	b.tokens += now.Sub(b.last).Seconds() * rate
	if max := float64(l.limits.OpenBurst); b.tokens > max {
		b.tokens = max
	}
	b.last = now
	if b.tokens < 1 {
		return false
	}
	b.tokens--
	return true
}

// acquire spends an open token and reserves a stream slot for p. It returns
// false when the peer is over its rate or either concurrency cap is reached.
func (l *limiter) acquire(p peer.ID) bool {
	l.mu.Lock()
	defer l.mu.Unlock()
	if l.total >= l.limits.MaxStreamsTotal || l.active[p] >= l.limits.MaxStreamsPerPeer {
		return false
	}
	if !l.takeTokenLocked(p) {
		return false
	}
	l.active[p]++
	l.total++
	return true
}

// release frees a slot reserved by acquire.
func (l *limiter) release(p peer.ID) {
	l.mu.Lock()
	defer l.mu.Unlock()
	if l.active[p] > 0 {
		l.active[p]--
		l.total--
	}
	if l.active[p] == 0 {
		delete(l.active, p)
	}
}
