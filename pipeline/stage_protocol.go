package pipeline

import (
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"time"

	"github.com/compushare/compushare/storage"
)

// InferenceProtocolID is the stream protocol for one HE pipeline stage. The
// consumer writes one JSON stageRequest and half-closes its side; the
// provider replies with the raw output ciphertext and closes.
const InferenceProtocolID = "/compushare/inference/1.0"

// Limits for the inference stream. Any peer can open one, so every bound here
// is a defence against a remote peer, not just a sanity check.
const (
	// maxStageRequestBytes bounds the JSON request (base64 inflates by 4/3).
	maxStageRequestBytes = 96 << 20
	// maxStageResponseBytes bounds the ciphertext a consumer will buffer.
	maxStageResponseBytes = 64 << 20
	// maxLayersPerStage bounds the work one request can ask for.
	maxLayersPerStage = 512
	// stageTimeout bounds how long one stage may hold a stream.
	stageTimeout = 2 * time.Minute
	// maxConcurrentStages bounds how many stages a provider runs at once.
	maxConcurrentStages = 2
)

// stageRequest is the wire format for a stage. []byte fields are base64 in
// JSON, and encoding/json decodes them, so both sides agree on encoding.
type stageRequest struct {
	ModelID     string `json:"model_id"`
	StartLayer  int    `json:"start_layer"`
	EndLayer    int    `json:"end_layer"`
	EncryptedIn []byte `json:"encrypted_in"`
	EvalKeys    []byte `json:"eval_keys"`
}

var errTooLarge = errors.New("message exceeds size limit")

// readLimited reads all of r, failing (instead of silently truncating) when
// it holds more than limit bytes.
func readLimited(r io.Reader, limit int64) ([]byte, error) {
	data, err := io.ReadAll(io.LimitReader(r, limit+1))
	if err != nil {
		return nil, err
	}
	if int64(len(data)) > limit {
		return nil, errTooLarge
	}
	return data, nil
}

func decodeStageRequest(data []byte) (*stageRequest, error) {
	var req stageRequest
	if err := json.Unmarshal(data, &req); err != nil {
		return nil, fmt.Errorf("parse request: %w", err)
	}
	if err := req.validate(); err != nil {
		return nil, err
	}
	return &req, nil
}

func (r *stageRequest) validate() error {
	if err := storage.ValidateModelID(r.ModelID); err != nil {
		return err
	}
	if r.StartLayer < 0 || r.EndLayer < r.StartLayer || r.EndLayer-r.StartLayer >= maxLayersPerStage {
		return fmt.Errorf("invalid layer range %d-%d", r.StartLayer, r.EndLayer)
	}
	if len(r.EncryptedIn) == 0 || len(r.EvalKeys) == 0 {
		return fmt.Errorf("missing ciphertext or evaluation keys")
	}
	return nil
}
