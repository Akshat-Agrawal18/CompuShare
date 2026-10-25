package tunnel

import (
	"bufio"
	"context"
	"errors"
	"io"
	"net"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/libp2p/go-libp2p/core/host"
	"github.com/libp2p/go-libp2p/core/peer"
	mocknet "github.com/libp2p/go-libp2p/p2p/net/mock"
)

// echoServer stands in for llama.cpp's RPC server. It counts connections so
// tests can prove a refused peer never reached it.
type echoServer struct {
	port  int
	conns atomic.Int32
}

func startEcho(t *testing.T) *echoServer {
	t.Helper()
	l, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { l.Close() })
	e := &echoServer{port: l.Addr().(*net.TCPAddr).Port}
	go func() {
		for {
			c, err := l.Accept()
			if err != nil {
				return
			}
			e.conns.Add(1)
			go func() {
				defer c.Close()
				_, _ = io.Copy(c, c)
			}()
		}
	}()
	return e
}

// twoHosts returns a connected provider and consumer.
func twoHosts(t *testing.T, n int) []host.Host {
	t.Helper()
	mn, err := mocknet.FullMeshConnected(n)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { mn.Close() })
	return mn.Hosts()
}

func startServer(t *testing.T, h host.Host, port int, auth Authorizer, lim Limits) *Server {
	t.Helper()
	s, err := NewServer(h, port, auth, lim)
	if err != nil {
		t.Fatal(err)
	}
	s.Start()
	t.Cleanup(s.Close)
	return s
}

func ctx(t *testing.T) context.Context {
	t.Helper()
	c, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	t.Cleanup(cancel)
	return c
}

func roundTrip(t *testing.T, rw io.ReadWriter, msg string) {
	t.Helper()
	if _, err := io.WriteString(rw, msg+"\n"); err != nil {
		t.Fatal(err)
	}
	got, err := bufio.NewReader(rw).ReadString('\n')
	if err != nil {
		t.Fatal(err)
	}
	if strings.TrimSpace(got) != msg {
		t.Fatalf("echo = %q, want %q", got, msg)
	}
}

func TestAllowedPeerReachesRPCServer(t *testing.T) {
	hs := twoHosts(t, 2)
	provider, consumer := hs[0], hs[1]
	echo := startEcho(t)
	startServer(t, provider, echo.port, NewAllowList(consumer.ID()), DefaultLimits())

	st, err := Dial(ctx(t), consumer, provider.ID())
	if err != nil {
		t.Fatalf("Dial: %v", err)
	}
	defer st.Close()
	roundTrip(t, st, "hello rpc")
}

func TestUnknownPeerIsRefusedBeforeRPCServer(t *testing.T) {
	hs := twoHosts(t, 3)
	provider, trusted, stranger := hs[0], hs[1], hs[2]
	echo := startEcho(t)
	startServer(t, provider, echo.port, NewAllowList(trusted.ID()), DefaultLimits())

	if _, err := Dial(ctx(t), stranger, provider.ID()); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("Dial from stranger: err = %v, want ErrUnauthorized", err)
	}
	if err := Probe(ctx(t), stranger, provider.ID()); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("Probe from stranger: err = %v, want ErrUnauthorized", err)
	}
	if _, err := OpenTunnel(ctx(t), stranger, provider.ID()); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("OpenTunnel from stranger: err = %v, want ErrUnauthorized", err)
	}
	if n := echo.conns.Load(); n != 0 {
		t.Fatalf("RPC server saw %d connections from a refused peer", n)
	}
}

func TestEmptyAllowListRefusesEveryone(t *testing.T) {
	hs := twoHosts(t, 2)
	echo := startEcho(t)
	startServer(t, hs[0], echo.port, NewAllowList(), DefaultLimits())

	if _, err := Dial(ctx(t), hs[1], hs[0].ID()); !errors.Is(err, ErrUnauthorized) {
		t.Fatalf("err = %v, want ErrUnauthorized", err)
	}
	if echo.conns.Load() != 0 {
		t.Fatal("RPC server was reached with an empty allowlist")
	}
}

func TestRawStreamWithoutHandshakeGetsNothing(t *testing.T) {
	// A client speaking the old protocol (raw bytes, no op byte) to the new
	// handler must not reach the RPC server.
	hs := twoHosts(t, 2)
	echo := startEcho(t)
	startServer(t, hs[0], echo.port, NewAllowList(), DefaultLimits())

	st, err := hs[1].NewStream(ctx(t), hs[0].ID(), ProtocolID)
	if err != nil {
		t.Fatal(err)
	}
	_, _ = st.Write([]byte("GGML RPC hello"))
	_ = st.CloseWrite()
	reply, _ := io.ReadAll(st)
	if len(reply) != 1 || reply[0] != statusUnauthorized {
		t.Fatalf("reply = %v, want [statusUnauthorized]", reply)
	}
	if echo.conns.Load() != 0 {
		t.Fatal("RPC server was reached without a handshake")
	}
}

func TestOldProtocolIsNotServed(t *testing.T) {
	hs := twoHosts(t, 2)
	echo := startEcho(t)
	startServer(t, hs[0], echo.port, NewAllowList(hs[1].ID()), DefaultLimits())

	if _, err := hs[1].NewStream(ctx(t), hs[0].ID(), "/compushare/tunnel/1.0"); err == nil {
		t.Fatal("provider still accepts the unauthenticated /compushare/tunnel/1.0 protocol")
	}
}

func TestBadOpIsRejected(t *testing.T) {
	hs := twoHosts(t, 2)
	echo := startEcho(t)
	startServer(t, hs[0], echo.port, NewAllowList(hs[1].ID()), DefaultLimits())

	st, err := handshake(ctx(t), hs[1], hs[0].ID(), 0x7f)
	if !errors.Is(err, ErrProtocol) {
		t.Fatalf("err = %v, want ErrProtocol", err)
	}
	if st != nil {
		t.Fatal("got a stream for a bad op")
	}
	if echo.conns.Load() != 0 {
		t.Fatal("RPC server was reached on a bad op")
	}
}

func TestPerPeerStreamLimit(t *testing.T) {
	hs := twoHosts(t, 3)
	provider, a, b := hs[0], hs[1], hs[2]
	echo := startEcho(t)
	lim := Limits{MaxStreamsPerPeer: 2, MaxStreamsTotal: 10, OpensPerMinute: 600, OpenBurst: 100}
	startServer(t, provider, echo.port, NewAllowList(a.ID(), b.ID()), lim)

	var open []io.Closer
	defer func() {
		for _, c := range open {
			c.Close()
		}
	}()
	for i := 0; i < 2; i++ {
		st, err := Dial(ctx(t), a, provider.ID())
		if err != nil {
			t.Fatalf("stream %d: %v", i, err)
		}
		open = append(open, st)
	}
	if _, err := Dial(ctx(t), a, provider.ID()); !errors.Is(err, ErrBusy) {
		t.Fatalf("third stream: err = %v, want ErrBusy", err)
	}
	// Another peer is not affected by a's limit.
	st, err := Dial(ctx(t), b, provider.ID())
	if err != nil {
		t.Fatalf("other peer: %v", err)
	}
	open = append(open, st)

	// Closing a stream frees the slot.
	open[0].Close()
	open = open[1:]
	waitFor(t, func() bool {
		st, err := Dial(ctx(t), a, provider.ID())
		if err != nil {
			return false
		}
		open = append(open, st)
		return true
	})
}

func TestTotalStreamLimit(t *testing.T) {
	hs := twoHosts(t, 3)
	provider, a, b := hs[0], hs[1], hs[2]
	echo := startEcho(t)
	lim := Limits{MaxStreamsPerPeer: 5, MaxStreamsTotal: 1, OpensPerMinute: 600, OpenBurst: 100}
	startServer(t, provider, echo.port, NewAllowList(a.ID(), b.ID()), lim)

	st, err := Dial(ctx(t), a, provider.ID())
	if err != nil {
		t.Fatal(err)
	}
	defer st.Close()
	if _, err := Dial(ctx(t), b, provider.ID()); !errors.Is(err, ErrBusy) {
		t.Fatalf("err = %v, want ErrBusy", err)
	}
}

func TestOpenRateLimit(t *testing.T) {
	hs := twoHosts(t, 2)
	echo := startEcho(t)
	lim := Limits{MaxStreamsPerPeer: 100, MaxStreamsTotal: 100, OpensPerMinute: 1, OpenBurst: 3}
	startServer(t, hs[0], echo.port, NewAllowList(hs[1].ID()), lim)

	for i := 0; i < 3; i++ {
		if err := Probe(ctx(t), hs[1], hs[0].ID()); err != nil {
			t.Fatalf("probe %d: %v", i, err)
		}
	}
	if err := Probe(ctx(t), hs[1], hs[0].ID()); !errors.Is(err, ErrBusy) {
		t.Fatalf("probe over burst: err = %v, want ErrBusy", err)
	}
}

func TestRPCServerDown(t *testing.T) {
	hs := twoHosts(t, 2)
	// Grab a port with nothing listening on it.
	l, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	port := l.Addr().(*net.TCPAddr).Port
	l.Close()
	startServer(t, hs[0], port, NewAllowList(hs[1].ID()), DefaultLimits())

	if _, err := Dial(ctx(t), hs[1], hs[0].ID()); !errors.Is(err, ErrUnavailable) {
		t.Fatalf("err = %v, want ErrUnavailable", err)
	}
}

func TestOpenTunnelEndToEnd(t *testing.T) {
	hs := twoHosts(t, 2)
	provider, consumer := hs[0], hs[1]
	echo := startEcho(t)
	startServer(t, provider, echo.port, NewAllowList(consumer.ID()), DefaultLimits())

	c, cancel := context.WithCancel(ctx(t))
	defer cancel()
	port, err := OpenTunnel(c, consumer, provider.ID())
	if err != nil {
		t.Fatalf("OpenTunnel: %v", err)
	}
	// Two separate local connections, as llama-cli would make.
	for i := 0; i < 2; i++ {
		conn, err := net.Dial("tcp", net.JoinHostPort("127.0.0.1", strconv.Itoa(port)))
		if err != nil {
			t.Fatal(err)
		}
		roundTrip(t, conn, "token batch "+strconv.Itoa(i))
		conn.Close()
	}

	cancel()
	waitFor(t, func() bool {
		c, err := net.DialTimeout("tcp", net.JoinHostPort("127.0.0.1", strconv.Itoa(port)), 200*time.Millisecond)
		if err != nil {
			return true
		}
		c.Close()
		return false
	})
}

func TestNewServerRequiresAuthorizer(t *testing.T) {
	hs := twoHosts(t, 1)
	if _, err := NewServer(hs[0], 1234, nil, DefaultLimits()); err == nil {
		t.Fatal("NewServer accepted a nil Authorizer")
	}
	if _, err := NewServer(hs[0], 0, NewAllowList(), DefaultLimits()); err == nil {
		t.Fatal("NewServer accepted port 0")
	}
}

func TestParseAllowList(t *testing.T) {
	hs := twoHosts(t, 2)
	in := "# trusted peers\n\n  " + hs[0].ID().String() + "  # laptop\n" + hs[1].ID().String() + "\n"
	a, err := ParseAllowList(strings.NewReader(in))
	if err != nil {
		t.Fatal(err)
	}
	if a.Len() != 2 || !a.Authorize(hs[0].ID()) || !a.Authorize(hs[1].ID()) {
		t.Fatalf("allowlist = %d peers, want both hosts", a.Len())
	}
	if a.Authorize("") {
		t.Fatal("empty peer ID authorized")
	}

	_, err = ParseAllowList(strings.NewReader(hs[0].ID().String() + "\nnot-a-peer-id\n"))
	if err == nil || !strings.Contains(err.Error(), "line 2") {
		t.Fatalf("err = %v, want an error naming line 2", err)
	}
}

func TestLoadAuthorizer(t *testing.T) {
	hs := twoHosts(t, 2)
	dir := t.TempDir()

	// Missing file: deny everyone, no error.
	a, err := LoadAuthorizer(filepath.Join(dir, "missing"), nil)
	if err != nil || a.Len() != 0 {
		t.Fatalf("missing file: len=%d err=%v, want empty list", a.Len(), err)
	}

	path := filepath.Join(dir, "allow")
	if err := os.WriteFile(path, []byte(hs[0].ID().String()+"\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	a, err = LoadAuthorizer(path, []string{" " + hs[1].ID().String() + " ", ""})
	if err != nil {
		t.Fatal(err)
	}
	if !a.Authorize(hs[0].ID()) || !a.Authorize(hs[1].ID()) {
		t.Fatal("file and flag peers should both be allowed")
	}

	if _, err := LoadAuthorizer(path, []string{"bogus"}); err == nil {
		t.Fatal("bad flag peer ID accepted")
	}
}

func TestLimiterRefill(t *testing.T) {
	now := time.Unix(0, 0)
	l := newLimiter(Limits{MaxStreamsPerPeer: 10, MaxStreamsTotal: 10, OpensPerMinute: 60, OpenBurst: 2})
	l.now = func() time.Time { return now }
	p := peer.ID("p")

	if !l.allowOpen(p) || !l.allowOpen(p) {
		t.Fatal("burst of 2 should be allowed")
	}
	if l.allowOpen(p) {
		t.Fatal("third open should wait for refill")
	}
	now = now.Add(time.Second) // 60/min = 1 per second
	if !l.allowOpen(p) {
		t.Fatal("one token should have refilled")
	}
	now = now.Add(time.Hour)
	if !l.allowOpen(p) || !l.allowOpen(p) || l.allowOpen(p) {
		t.Fatal("refill must be capped at the burst size")
	}
}

func waitFor(t *testing.T, cond func() bool) {
	t.Helper()
	deadline := time.Now().Add(5 * time.Second)
	for time.Now().Before(deadline) {
		if cond() {
			return
		}
		time.Sleep(20 * time.Millisecond)
	}
	t.Fatal("condition not met in time")
}
