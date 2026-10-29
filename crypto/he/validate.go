package he

import (
	"fmt"

	"github.com/tuneinsight/lattigo/v6/core/rlwe"
	"github.com/tuneinsight/lattigo/v6/schemes/ckks"
)

// Peers send CKKS parameters, keys and ciphertexts. Lattigo assumes its inputs
// are well formed and panics (or allocates without bound) when they are not,
// so everything from the network is checked here before Lattigo sees it.

// maxGaloisKeys bounds how many rotation keys a peer may send.
const maxGaloisKeys = 8192

// allowedParameters are the only CKKS parameter sets a node accepts from a
// peer: the ones NewKeyGenerator can produce. Accepting arbitrary parameters
// lets a peer make setup arbitrarily expensive.
var allowedParameters = func() []ckks.Parameters {
	var out []ckks.Parameters
	for _, size := range []int{128, 256} {
		kg, err := NewKeyGenerator(size)
		if err != nil {
			panic(fmt.Sprintf("he: building allowed parameters: %v", err))
		}
		out = append(out, kg.params)
	}
	return out
}()

func checkAllowedParameters(p ckks.Parameters) error {
	for i := range allowedParameters {
		if p.Equal(&allowedParameters[i]) {
			return nil
		}
	}
	return fmt.Errorf("he: CKKS parameters are not an allowed set")
}

// checkCiphertext verifies that ct has the shape params expects, so that
// evaluating or decrypting it cannot index out of range.
func checkCiphertext(ct *rlwe.Ciphertext, params ckks.Parameters) error {
	if ct == nil || ct.MetaData == nil {
		return fmt.Errorf("he: ciphertext has no metadata")
	}
	if d := len(ct.Value) - 1; d < 1 || d > 2 {
		return fmt.Errorf("he: ciphertext degree %d not supported", d)
	}
	level := len(ct.Value[0].Coeffs) - 1
	if level < 0 || level > params.MaxLevel() {
		return fmt.Errorf("he: ciphertext level %d out of range", level)
	}
	for _, p := range ct.Value {
		if len(p.Coeffs) != level+1 {
			return fmt.Errorf("he: ciphertext polynomials have mismatched levels")
		}
		for _, c := range p.Coeffs {
			if len(c) != params.N() {
				return fmt.Errorf("he: ciphertext ring degree does not match parameters")
			}
		}
	}
	return nil
}

// loadCiphertext decodes a peer-supplied ciphertext and checks it against
// the evaluator's parameters.
func (e *Evaluator) loadCiphertext(data []byte) (*ciphertextContainer, error) {
	c, err := unmarshalCiphertext(data)
	if err != nil {
		return nil, err
	}
	p, err := c.getParams()
	if err != nil {
		return nil, err
	}
	if !p.Equal(&e.params) {
		return nil, fmt.Errorf("he: ciphertext parameters do not match evaluation keys")
	}
	if err := checkCiphertext(c.Ciphertext, e.params); err != nil {
		return nil, err
	}
	return c, nil
}

// loadForDecrypt decodes a ciphertext for decryption under the secret key's
// own parameters. A ciphertext claiming other parameters is rejected rather
// than trusted.
func loadForDecrypt(data []byte, sk *SecretKey) (*ciphertextContainer, error) {
	c, err := unmarshalCiphertext(data)
	if err != nil {
		return nil, fmt.Errorf("failed to deserialize ciphertext: %w", err)
	}
	p, err := c.getParams()
	if err != nil {
		return nil, fmt.Errorf("failed to restore CKKS parameters: %w", err)
	}
	if !p.Equal(&sk.params) {
		return nil, fmt.Errorf("he: ciphertext parameters do not match the secret key")
	}
	if err := checkCiphertext(c.Ciphertext, sk.params); err != nil {
		return nil, err
	}
	return c, nil
}
