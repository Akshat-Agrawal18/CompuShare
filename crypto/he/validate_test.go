package he

import (
	"testing"

	"github.com/tuneinsight/lattigo/v6/core/rlwe"
	"github.com/tuneinsight/lattigo/v6/schemes/ckks"
)

// A forged Galois key count must be rejected before it drives an allocation.
func TestEvalKeysRejectForgedGaloisCount(t *testing.T) {
	kg, _, sk := newTestKeys(t)
	ek := &EvaluationKeys{RelinKey: rlwe.NewKeyGenerator(kg.params).GenRelinearizationKeyNew(sk.sk), params: kg.params}
	data, err := ek.MarshalBinary()
	if err != nil {
		t.Fatalf("MarshalBinary: %v", err)
	}
	// The last 4 bytes are the Galois key count (zero here). Forge it.
	n := len(data)
	data[n-4], data[n-3], data[n-2], data[n-1] = 0x7F, 0x7F, 0x7F, 0x7F
	if err := new(EvaluationKeys).UnmarshalBinary(data); err == nil {
		t.Fatal("accepted a Galois key count far larger than the message")
	}
}

func TestEvalKeysRejectUnlistedParameters(t *testing.T) {
	odd, err := ckks.NewParametersFromLiteral(ckks.ParametersLiteral{
		LogN: 12, LogQ: []int{40, 30}, LogP: []int{40}, LogDefaultScale: 30,
	})
	if err != nil {
		t.Fatalf("params: %v", err)
	}
	sk := rlwe.NewKeyGenerator(odd).GenSecretKeyNew()
	ek := &EvaluationKeys{RelinKey: rlwe.NewKeyGenerator(odd).GenRelinearizationKeyNew(sk), params: odd}
	data, err := ek.MarshalBinary()
	if err != nil {
		t.Fatalf("MarshalBinary: %v", err)
	}
	if err := new(EvaluationKeys).UnmarshalBinary(data); err == nil {
		t.Fatal("accepted CKKS parameters that are not an allowed set")
	}
}

// A ciphertext whose polynomials do not match the parameters used to panic
// inside Lattigo and take down the provider process.
func TestEvaluatorRejectsMalformedCiphertext(t *testing.T) {
	kg, pk, sk := newTestKeys(t)
	ev := newTestEvaluator(kg, sk)

	good, err := EncryptVector([]float64{1, 2, 3}, pk)
	if err != nil {
		t.Fatalf("EncryptVector: %v", err)
	}
	c, err := unmarshalCiphertext(good)
	if err != nil {
		t.Fatalf("unmarshal: %v", err)
	}
	// Truncate one ring polynomial.
	c.Ciphertext.Value[0].Coeffs[0] = c.Ciphertext.Value[0].Coeffs[0][:8]
	bad, err := marshalCiphertext(c.Ciphertext, kg.params)
	if err != nil {
		t.Fatalf("marshal: %v", err)
	}
	if _, err := ev.Add(bad, good); err == nil {
		t.Fatal("Add accepted a ciphertext with a short polynomial")
	}
	if _, err := DecryptVector(bad, sk); err == nil {
		t.Fatal("DecryptVector accepted a ciphertext with a short polynomial")
	}
}
