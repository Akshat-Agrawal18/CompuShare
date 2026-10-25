// Package tunnel carries llama.cpp RPC traffic between a consumer and a
// provider over libp2p.
//
// A provider runs llama.cpp's RPC server bound to 127.0.0.1. That server is
// not built to face untrusted input, so the provider only bridges a libp2p
// stream to it after the remote peer passes an Authorizer check and the
// per-peer and global Limits.
//
// Wire format (protocol /compushare/tunnel/2.0.0):
//
//	client -> server: 1 byte op   (opConnect or opProbe)
//	server -> client: 1 byte status
//
// After statusOK on opConnect, the stream is a raw byte pipe to the RPC
// server. Any other status ends the stream. opProbe only checks access and
// never touches the RPC server.
package tunnel

import (
	"context"
	"errors"
	"fmt"
	"io"
	"net"
	"sync"
	"time"

	"github.com/golang/glog"
	"github.com/libp2p/go-libp2p/core/host"
	"github.com/libp2p/go-libp2p/core/network"
	"github.com/libp2p/go-libp2p/core/peer"
	"github.com/libp2p/go-libp2p/core/protocol"
)

// ProtocolID is the libp2p protocol for authenticated tunnels. It replaces the
// unauthenticated /compushare/tunnel/1.0, which providers no longer serve.
const ProtocolID protocol.ID = "/compushare/tunnel/2.0.0"

const (
	opConnect byte = 0x01
	opProbe   byte = 0x02
)

const (
	statusOK           byte = 0x00
	statusUnauthorized byte = 0x01
	statusBusy         byte = 0x02
	statusUnavailable  byte = 0x03
	statusBadRequest   byte = 0x04
)

// Errors a consumer sees when a provider refuses a tunnel.
var (
	ErrUnauthorized = errors.New("tunnel: provider does not allow this peer")
	ErrBusy         = errors.New("tunnel: provider is at its connection or rate limit")
	ErrUnavailable  = errors.New("tunnel: provider's RPC server is unavailable")
	ErrProtocol     = errors.New("tunnel: protocol error")
)

const (
	defaultHandshakeTimeout = 10 * time.Second
	defaultDialTimeout      = 5 * time.Second
)

// Server bridges authorized libp2p streams to a local TCP port.
type Server struct {
	host      host.Host
	localAddr string
	auth      Authorizer
	limiter   *limiter

	handshakeTimeout time.Duration
	dialTimeout      time.Duration
}

// NewServer prepares a tunnel server for the RPC server on 127.0.0.1:localPort.
// auth is required: there is no way to run an open tunnel.
func NewServer(h host.Host, localPort int, auth Authorizer, limits Limits) (*Server, error) {
	if h == nil {
		return nil, errors.New("tunnel: nil host")
	}
	if auth == nil {
		return nil, errors.New("tunnel: an Authorizer is required")
	}
	if localPort <= 0 || localPort > 65535 {
		return nil, fmt.Errorf("tunnel: invalid local port %d", localPort)
	}
	return &Server{
		host:             h,
		localAddr:        net.JoinHostPort("127.0.0.1", fmt.Sprint(localPort)),
		auth:             auth,
		limiter:          newLimiter(limits),
		handshakeTimeout: defaultHandshakeTimeout,
		dialTimeout:      defaultDialTimeout,
	}, nil
}

// Start registers the stream handler.
func (s *Server) Start() {
	s.host.SetStreamHandler(ProtocolID, s.handle)
	glog.Infof("Tunnel handler registered for %s -> %s (authorization required)", ProtocolID, s.localAddr)
}

// Close unregisters the stream handler. Open tunnels are left to finish.
func (s *Server) Close() {
	s.host.RemoveStreamHandler(ProtocolID)
}

func (s *Server) handle(st network.Stream) {
	remote := st.Conn().RemotePeer()

	_ = st.SetDeadline(time.Now().Add(s.handshakeTimeout))
	var op [1]byte
	if _, err := io.ReadFull(st, op[:]); err != nil {
		_ = st.Reset()
		return
	}

	// Authorize before anything else, so unknown peers cannot use up rate
	// limit state or reach the RPC server.
	if !s.auth.Authorize(remote) {
		glog.Warningf("Tunnel refused: peer %s is not on the allowlist", remote)
		s.reject(st, statusUnauthorized)
		return
	}

	switch op[0] {
	case opProbe:
		if !s.limiter.allowOpen(remote) {
			s.reject(st, statusBusy)
			return
		}
		s.reject(st, statusOK) // nothing more to do after a successful probe
		return
	case opConnect:
	default:
		s.reject(st, statusBadRequest)
		return
	}

	if !s.limiter.acquire(remote) {
		glog.Warningf("Tunnel refused: peer %s is over its limits", remote)
		s.reject(st, statusBusy)
		return
	}
	defer s.limiter.release(remote)

	conn, err := net.DialTimeout("tcp", s.localAddr, s.dialTimeout)
	if err != nil {
		glog.Errorf("Tunnel: cannot reach local RPC server at %s: %v", s.localAddr, err)
		s.reject(st, statusUnavailable)
		return
	}

	if _, err := st.Write([]byte{statusOK}); err != nil {
		conn.Close()
		_ = st.Reset()
		return
	}
	_ = st.SetDeadline(time.Time{})

	glog.Infof("Tunnel opened for peer %s", remote)
	bridge(st, conn)
	glog.Infof("Tunnel closed for peer %s", remote)
}

func (s *Server) reject(st network.Stream, status byte) {
	_, _ = st.Write([]byte{status})
	_ = st.Close()
}

// bridge copies bytes both ways and tears both ends down as soon as either
// direction stops, matching the one-connection-per-session use by llama.cpp.
func bridge(st network.Stream, conn net.Conn) {
	var once sync.Once
	shutdown := func() {
		once.Do(func() {
			_ = conn.Close()
			_ = st.Close()
		})
	}
	var wg sync.WaitGroup
	wg.Add(2)
	go func() {
		defer wg.Done()
		_, _ = io.Copy(conn, st)
		shutdown()
	}()
	go func() {
		defer wg.Done()
		_, _ = io.Copy(st, conn)
		shutdown()
	}()
	wg.Wait()
}

// Dial opens an authorized tunnel stream to target. On success the stream is
// a raw pipe to the provider's RPC server.
func Dial(ctx context.Context, h host.Host, target peer.ID) (network.Stream, error) {
	return handshake(ctx, h, target, opConnect)
}

// Probe checks whether target would accept a tunnel from this node, without
// touching its RPC server.
func Probe(ctx context.Context, h host.Host, target peer.ID) error {
	st, err := handshake(ctx, h, target, opProbe)
	if err != nil {
		return err
	}
	return st.Close()
}

func handshake(ctx context.Context, h host.Host, target peer.ID, op byte) (network.Stream, error) {
	st, err := h.NewStream(ctx, target, ProtocolID)
	if err != nil {
		return nil, fmt.Errorf("tunnel: open stream to %s: %w", target, err)
	}
	deadline := time.Now().Add(defaultHandshakeTimeout)
	if d, ok := ctx.Deadline(); ok && d.Before(deadline) {
		deadline = d
	}
	_ = st.SetDeadline(deadline)

	if _, err := st.Write([]byte{op}); err != nil {
		_ = st.Reset()
		return nil, fmt.Errorf("tunnel: send request to %s: %w", target, err)
	}
	var status [1]byte
	if _, err := io.ReadFull(st, status[:]); err != nil {
		_ = st.Reset()
		return nil, fmt.Errorf("tunnel: read reply from %s: %w", target, err)
	}
	if err := statusError(status[0]); err != nil {
		_ = st.Close()
		return nil, err
	}
	_ = st.SetDeadline(time.Time{})
	return st, nil
}

func statusError(s byte) error {
	switch s {
	case statusOK:
		return nil
	case statusUnauthorized:
		return ErrUnauthorized
	case statusBusy:
		return ErrBusy
	case statusUnavailable:
		return ErrUnavailable
	default:
		return fmt.Errorf("%w: status 0x%02x", ErrProtocol, s)
	}
}

// OpenTunnel checks that target accepts this node, then listens on a random
// 127.0.0.1 port and bridges each local connection (from llama-cli) over a
// new authorized stream. It returns the local port. The listener stops when
// ctx is cancelled.
func OpenTunnel(ctx context.Context, h host.Host, target peer.ID) (int, error) {
	// Fail fast if the provider will refuse us, so the caller can pick another.
	if err := Probe(ctx, h, target); err != nil {
		return 0, err
	}

	l, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		return 0, err
	}
	localPort := l.Addr().(*net.TCPAddr).Port
	glog.Infof("Local tunnel listener on 127.0.0.1:%d for peer %s", localPort, target)

	go func() {
		<-ctx.Done()
		l.Close()
	}()

	go func() {
		for {
			conn, err := l.Accept()
			if err != nil {
				if ctx.Err() == nil {
					glog.Errorf("Tunnel listener for %s stopped: %v", target, err)
				}
				return
			}
			go func() {
				st, err := Dial(ctx, h, target)
				if err != nil {
					glog.Errorf("Tunnel to %s refused: %v", target, err)
					conn.Close()
					return
				}
				bridge(st, conn)
			}()
		}
	}()

	return localPort, nil
}

// StartProvider loads the allowlist (file plus extra IDs), and starts serving
// authorized tunnels to the RPC server on 127.0.0.1:localPort.
func StartProvider(h host.Host, localPort int, allowFile string, allowPeers []string) (*Server, error) {
	allow, err := LoadAuthorizer(allowFile, allowPeers)
	if err != nil {
		return nil, err
	}
	if allow.Len() == 0 {
		glog.Warningf("Tunnel allowlist is empty: every peer will be refused. Add trusted peer IDs to %s (one per line) or pass --tunnel-allow", allowFile)
	} else {
		glog.Infof("Tunnel allowlist has %d peer(s)", allow.Len())
	}
	srv, err := NewServer(h, localPort, allow, DefaultLimits())
	if err != nil {
		return nil, err
	}
	srv.Start()
	return srv, nil
}
