package tunnel

import (
	"bufio"
	"errors"
	"fmt"
	"io"
	"os"
	"strings"
	"sync"

	"github.com/libp2p/go-libp2p/core/peer"
)

// Authorizer decides whether a remote peer may open a tunnel to this node's
// llama.cpp RPC server.
//
// The peer ID passed in comes from the libp2p secure channel (Noise or TLS),
// so it has already been proven by the remote side's private key. An
// Authorizer only has to decide which proven identities are trusted.
type Authorizer interface {
	Authorize(p peer.ID) bool
}

// AllowList is an Authorizer that admits only the peer IDs it contains.
// An empty AllowList admits nobody. It is safe for concurrent use.
type AllowList struct {
	mu    sync.RWMutex
	peers map[peer.ID]struct{}
}

// NewAllowList returns an AllowList holding the given peers.
func NewAllowList(peers ...peer.ID) *AllowList {
	a := &AllowList{peers: make(map[peer.ID]struct{}, len(peers))}
	for _, p := range peers {
		a.peers[p] = struct{}{}
	}
	return a
}

// Authorize reports whether p is on the list.
func (a *AllowList) Authorize(p peer.ID) bool {
	if a == nil || p == "" {
		return false
	}
	a.mu.RLock()
	defer a.mu.RUnlock()
	_, ok := a.peers[p]
	return ok
}

// Add puts p on the list.
func (a *AllowList) Add(p peer.ID) {
	a.mu.Lock()
	defer a.mu.Unlock()
	a.peers[p] = struct{}{}
}

// Len returns how many peers are on the list.
func (a *AllowList) Len() int {
	a.mu.RLock()
	defer a.mu.RUnlock()
	return len(a.peers)
}

// AddStrings parses each string as a peer ID and adds it. Empty strings and
// surrounding whitespace are ignored. It stops at the first invalid ID.
func (a *AllowList) AddStrings(ids []string) error {
	for _, raw := range ids {
		s := strings.TrimSpace(raw)
		if s == "" {
			continue
		}
		p, err := peer.Decode(s)
		if err != nil {
			return fmt.Errorf("invalid peer ID %q: %w", s, err)
		}
		a.Add(p)
	}
	return nil
}

// ParseAllowList reads one peer ID per line. Blank lines and anything after
// a '#' are ignored. An invalid peer ID is an error that names its line, so a
// typo never silently locks a trusted peer out or lets the wrong one in.
func ParseAllowList(r io.Reader) (*AllowList, error) {
	a := NewAllowList()
	sc := bufio.NewScanner(r)
	line := 0
	for sc.Scan() {
		line++
		text := sc.Text()
		if i := strings.IndexByte(text, '#'); i >= 0 {
			text = text[:i]
		}
		text = strings.TrimSpace(text)
		if text == "" {
			continue
		}
		p, err := peer.Decode(text)
		if err != nil {
			return nil, fmt.Errorf("line %d: invalid peer ID %q: %w", line, text, err)
		}
		a.Add(p)
	}
	if err := sc.Err(); err != nil {
		return nil, err
	}
	return a, nil
}

// LoadAllowList reads an allowlist file. A missing file gives an empty list
// (deny everyone) rather than an error, because that is the safe default for a
// fresh install.
func LoadAllowList(path string) (*AllowList, error) {
	f, err := os.Open(path)
	if errors.Is(err, os.ErrNotExist) {
		return NewAllowList(), nil
	}
	if err != nil {
		return nil, fmt.Errorf("open tunnel allowlist: %w", err)
	}
	defer f.Close()
	a, err := ParseAllowList(f)
	if err != nil {
		return nil, fmt.Errorf("parse tunnel allowlist %s: %w", path, err)
	}
	return a, nil
}

// LoadAuthorizer builds the provider allowlist from the file at path (which
// may be missing) plus any extra peer IDs, for example from a command-line
// flag.
func LoadAuthorizer(path string, extra []string) (*AllowList, error) {
	a, err := LoadAllowList(path)
	if err != nil {
		return nil, err
	}
	if err := a.AddStrings(extra); err != nil {
		return nil, fmt.Errorf("tunnel allow flag: %w", err)
	}
	return a, nil
}
