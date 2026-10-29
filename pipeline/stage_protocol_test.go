package pipeline

import (
	"bytes"
	"context"
	"encoding/json"
	"io"
	"testing"
	"time"

	"github.com/compushare/compushare/karma"
	cshost "github.com/compushare/compushare/network/libp2p"
	"github.com/compushare/compushare/storage"
	"github.com/libp2p/go-libp2p/core/protocol"
	mocknet "github.com/libp2p/go-libp2p/p2p/net/mock"
)

// echoEngine returns its input reversed, so the test can tell output from input.
type echoEngine struct{ gotKeys []byte }

func (e *echoEngine) ExecuteLayer(_ context.Context, _ LayerRange, in, keys []byte) ([]byte, error) {
	e.gotKeys = keys
	out := make([]byte, len(in))
	for i := range in {
		out[i] = in[len(in)-1-i]
	}
	return out, nil
}

func newStagePair(t *testing.T) (*Orchestrator, *Executor, *echoEngine) {
	t.Helper()
	mn, err := mocknet.FullMeshConnected(2)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { mn.Close() })
	hs := mn.Hosts()
	consumer, provider := cshost.Wrap(hs[0]), cshost.Wrap(hs[1])

	engine := &echoEngine{}
	exec := NewExecutor(provider, storage.NewContentStore(t.TempDir()), karma.NewReputer(provider, t.TempDir()), engine)
	if err := exec.registerInferenceHandler(context.Background()); err != nil {
		t.Fatal(err)
	}
	orch := NewOrchestrator(consumer, storage.NewContentStore(t.TempDir()), karma.NewReputer(consumer, t.TempDir()))
	return orch, exec, engine
}

// The stage round trip used to deadlock: the consumer never half-closed and
// the provider read until EOF. Binary payloads also arrived base64-encoded.
func TestStageRoundTrip(t *testing.T) {
	orch, exec, engine := newStagePair(t)
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()

	stage := PipelineStage{ProviderID: exec.host.PeerID(), StartLayer: 0, EndLayer: 3}
	keys := []byte{0, 1, 2, 0xff}
	out, err := orch.executeStage(ctx, stage, "tinyllama", keys, []byte{1, 2, 3, 0})
	if err != nil {
		t.Fatalf("executeStage: %v", err)
	}
	if !bytes.Equal(out, []byte{0, 3, 2, 1}) {
		t.Errorf("output = %v, want reversed input", out)
	}
	if !bytes.Equal(engine.gotKeys, keys) {
		t.Errorf("provider got keys %v, want raw bytes %v", engine.gotKeys, keys)
	}
}

func TestStageRejectsBadRequests(t *testing.T) {
	orch, exec, _ := newStagePair(t)
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()

	bad := []stageRequest{
		{ModelID: "../../etc", StartLayer: 0, EndLayer: 1, EncryptedIn: []byte{1}, EvalKeys: []byte{1}},
		{ModelID: "m", StartLayer: 0, EndLayer: 1 << 40, EncryptedIn: []byte{1}, EvalKeys: []byte{1}},
		{ModelID: "m", StartLayer: 5, EndLayer: 1, EncryptedIn: []byte{1}, EvalKeys: []byte{1}},
		{ModelID: "m", StartLayer: -1, EndLayer: 1, EncryptedIn: []byte{1}, EvalKeys: []byte{1}},
		{ModelID: "m", StartLayer: 0, EndLayer: 1},
	}
	for i, req := range bad {
		s, err := orch.host.Underlying().NewStream(ctx, exec.host.PeerID(), protocol.ID(InferenceProtocolID))
		if err != nil {
			t.Fatal(err)
		}
		data, _ := json.Marshal(req)
		s.Write(data)
		s.CloseWrite()
		out, _ := io.ReadAll(s)
		if len(out) != 0 {
			t.Errorf("request %d: provider answered %d bytes, want refusal", i, len(out))
		}
		s.Close()
	}
}

func TestReadLimitedRejectsOversize(t *testing.T) {
	if _, err := readLimited(bytes.NewReader(make([]byte, 11)), 10); err != errTooLarge {
		t.Errorf("err = %v, want errTooLarge", err)
	}
	if b, err := readLimited(bytes.NewReader(make([]byte, 10)), 10); err != nil || len(b) != 10 {
		t.Errorf("exact-size read = %d, %v", len(b), err)
	}
}
