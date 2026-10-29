// Package pipeline handles distributed inference pipeline execution.
package pipeline

import (
	"context"
	"fmt"
	"time"

	"github.com/compushare/compushare/karma"
	"github.com/compushare/compushare/network/libp2p"
	"github.com/compushare/compushare/storage"
	"github.com/golang/glog"
	"github.com/libp2p/go-libp2p/core/network"
	"github.com/libp2p/go-libp2p/core/protocol"
)

// InferenceEngine defines the interface for running inference layers.
// Implementation will bridge to vLLM or similar engine.
type InferenceEngine interface {
	ExecuteLayer(ctx context.Context, layerRange LayerRange, encryptedInput []byte, evalKeysBytes []byte) ([]byte, error)
}

// Executor runs inference on provider nodes.
type Executor struct {
	host        *libp2p.Host
	store       *storage.ContentStore
	reputer     *karma.Reputer
	engine      InferenceEngine
	modelLoader *ModelLoader
}

// NewExecutor creates a new executor for provider-side inference
func NewExecutor(host *libp2p.Host, store *storage.ContentStore, reputer *karma.Reputer, engine InferenceEngine) *Executor {
	return &Executor{
		host:        host,
		store:       store,
		reputer:     reputer,
		engine:      engine,
		modelLoader: NewModelLoader(store),
	}
}

// Start starts the executor service
func (e *Executor) Start(ctx context.Context) error {
	glog.Info("Starting executor...")
	if err := e.registerInferenceHandler(ctx); err != nil {
		return fmt.Errorf("failed to register inference handler: %w", err)
	}
	if err := e.host.ConnectToBootstrap(ctx); err != nil {
		glog.Warningf("Failed to connect to bootstrap peers: %v", err)
	}
	glog.Info("Executor started successfully")
	return nil
}

func (e *Executor) registerInferenceHandler(ctx context.Context) error {
	e.host.Underlying().SetStreamHandler(protocol.ID(InferenceProtocolID), e.handleInferenceStream)
	return nil
}

// stageSlots bounds concurrent stages: HE evaluation is CPU-heavy and any peer
// can open a stream.
var stageSlots = make(chan struct{}, maxConcurrentStages)

func (e *Executor) handleInferenceStream(stream network.Stream) {
	select {
	case stageSlots <- struct{}{}:
		defer func() { <-stageSlots }()
	default:
		_ = stream.Reset()
		return
	}
	defer stream.Close()

	// A panic while handling peer input must not kill the provider process.
	defer func() {
		if r := recover(); r != nil {
			glog.Errorf("Inference handler panic from %s: %v", stream.Conn().RemotePeer(), r)
			_ = stream.Reset()
		}
	}()

	ctx, cancel := context.WithTimeout(context.Background(), stageTimeout)
	defer cancel()
	_ = stream.SetDeadline(time.Now().Add(stageTimeout))

	// 1. Read the request: the consumer half-closes after writing it.
	requestData, err := readLimited(stream, maxStageRequestBytes)
	if err != nil {
		glog.Warningf("Failed to read inference request: %v", err)
		_ = stream.Reset()
		return
	}

	// 2. Parse and validate.
	req, err := decodeStageRequest(requestData)
	if err != nil {
		glog.Warningf("Rejected inference request from %s: %v", stream.Conn().RemotePeer(), err)
		_ = stream.Reset()
		return
	}

	layerRange := LayerRange{
		ModelID:    req.ModelID,
		StartLayer: req.StartLayer,
		EndLayer:   req.EndLayer,
	}

	// 3. Execute.
	encryptedOutput, err := e.ExecuteLayer(ctx, layerRange, req.EncryptedIn, req.EvalKeys)
	if err != nil {
		glog.Errorf("Inference execution failed: %v", err)
		_ = stream.Reset()
		return
	}

	// 4. Send output back; Close (deferred) signals EOF to the consumer.
	if _, err := stream.Write(encryptedOutput); err != nil {
		glog.Errorf("Failed to write output to stream: %v", err)
	}
}

// ExecuteLayer executes a single pipeline stage (layer range) on encrypted input
func (e *Executor) ExecuteLayer(ctx context.Context, layerRange LayerRange, encryptedInput []byte, evalKeysBytes []byte) ([]byte, error) {
	startTime := time.Now()

	// Execute via the engine (HE-aware)
	encryptedOutput, err := e.engine.ExecuteLayer(ctx, layerRange, encryptedInput, evalKeysBytes)
	if err != nil {
		return nil, fmt.Errorf("HE execution failed: %w", err)
	}

	executionTime := time.Since(startTime).Milliseconds()
	e.reputer.AddContribution(e.host.PeerID(), executionTime)

	return encryptedOutput, nil
}

// LayerRange represents a range of model layers to execute
type LayerRange struct {
	ModelID    string
	StartLayer int
	EndLayer   int
}

// ModelLayers represents loaded model layers
type ModelLayers struct {
	Weights map[int][]byte // layer index -> serialized weights
}

// ModelLoader handles loading model layers from storage
type ModelLoader struct {
	store *storage.ContentStore
	cache map[string]*ModelLayers // model ID -> loaded layers
}

// NewModelLoader creates a new model loader
func NewModelLoader(store *storage.ContentStore) *ModelLoader {
	return &ModelLoader{
		store: store,
		cache: make(map[string]*ModelLayers),
	}
}

// LoadLayers loads the specified layer range for a model
func (ml *ModelLoader) LoadLayers(ctx context.Context, range_ LayerRange) (*ModelLayers, error) {
	if cached, ok := ml.cache[range_.ModelID]; ok {
		return ml.extractRange(cached, range_.StartLayer, range_.EndLayer), nil
	}
	modelPath, err := ml.store.GetModelPath(range_.ModelID)
	if err != nil {
		return nil, fmt.Errorf("model not found: %w", err)
	}
	layers, err := ml.loadAllLayers(modelPath)
	if err != nil {
		return nil, fmt.Errorf("failed to load model: %w", err)
	}
	ml.cache[range_.ModelID] = layers
	return ml.extractRange(layers, range_.StartLayer, range_.EndLayer), nil
}

func (ml *ModelLoader) loadAllLayers(modelPath string) (*ModelLayers, error) {
	return &ModelLayers{Weights: make(map[int][]byte)}, nil
}

func (ml *ModelLoader) extractRange(layers *ModelLayers, start, end int) *ModelLayers {
	extracted := &ModelLayers{Weights: make(map[int][]byte)}
	for i := start; i < end; i++ {
		if w, ok := layers.Weights[i]; ok {
			extracted.Weights[i] = w
		}
	}
	return extracted
}
