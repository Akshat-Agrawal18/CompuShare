package he

import (
	"math"
	"testing"

	"github.com/tuneinsight/lattigo/v6/core/rlwe"
)

// CKKS is approximate arithmetic; results are compared within this tolerance.
const tolerance = 1e-3

func newTestKeys(t *testing.T) (*KeyGenerator, *PublicKey, *SecretKey) {
	t.Helper()
	kg, err := NewKeyGenerator(128)
	if err != nil {
		t.Fatalf("NewKeyGenerator: %v", err)
	}
	pk, sk, err := kg.GenerateKeys()
	if err != nil {
		t.Fatalf("GenerateKeys: %v", err)
	}
	return kg, pk, sk
}

// newTestEvaluator builds an Evaluator with only a relinearization key. The real
// GenerateEvaluationKeys also creates a Galois key for every slot rotation, which is
// far too large to generate in a unit test.
func newTestEvaluator(kg *KeyGenerator, sk *SecretKey) *Evaluator {
	kgen := rlwe.NewKeyGenerator(kg.params)
	return NewEvaluator(&EvaluationKeys{
		RelinKey: kgen.GenRelinearizationKeyNew(sk.sk),
		params:   kg.params,
	})
}

func assertClose(t *testing.T, got []float64, want []float64) {
	t.Helper()
	if len(got) < len(want) {
		t.Fatalf("got %d values, want at least %d", len(got), len(want))
	}
	for i, w := range want {
		if math.Abs(got[i]-w) > tolerance {
			t.Errorf("slot %d = %v, want %v (±%v)", i, got[i], w, tolerance)
		}
	}
}

func TestEncryptDecryptVector(t *testing.T) {
	_, pk, sk := newTestKeys(t)
	in := []float64{0, 1, -1, 3.25, 42.5, -100.125}

	ct, err := EncryptVector(in, pk)
	if err != nil {
		t.Fatalf("EncryptVector: %v", err)
	}
	out, err := DecryptVector(ct, sk)
	if err != nil {
		t.Fatalf("DecryptVector: %v", err)
	}

	assertClose(t, out, in)
	// Padding slots must decrypt to zero.
	assertClose(t, out[len(in):len(in)+8], make([]float64, 8))
}

func TestEncryptInputDecryptOutput(t *testing.T) {
	_, pk, sk := newTestKeys(t)
	const msg = "Hello, CompuShare! \x00\xff"

	ct, err := EncryptInput(msg, pk)
	if err != nil {
		t.Fatalf("EncryptInput: %v", err)
	}
	out, err := DecryptOutput(ct, sk)
	if err != nil {
		t.Fatalf("DecryptOutput: %v", err)
	}

	if got := string(out[:len(msg)]); got != msg {
		t.Errorf("round trip = %q, want %q", got, msg)
	}
	for i, b := range out[len(msg):] {
		if b != 0 {
			t.Fatalf("padding byte %d = %d, want 0", len(msg)+i, b)
		}
	}
}

func TestCiphertextDoesNotContainPlaintext(t *testing.T) {
	_, pk, _ := newTestKeys(t)
	ct, err := EncryptVector([]float64{1, 2, 3}, pk)
	if err != nil {
		t.Fatalf("EncryptVector: %v", err)
	}
	ct2, err := EncryptVector([]float64{1, 2, 3}, pk)
	if err != nil {
		t.Fatalf("EncryptVector: %v", err)
	}
	if string(ct) == string(ct2) {
		t.Error("encrypting the same values twice produced identical ciphertexts; encryption must be randomized")
	}
}

func TestDecryptRejectsGarbage(t *testing.T) {
	_, _, sk := newTestKeys(t)
	for _, in := range [][]byte{nil, {}, []byte("not a ciphertext")} {
		if _, err := DecryptVector(in, sk); err == nil {
			t.Errorf("DecryptVector(%q) returned no error", in)
		}
		if _, err := DecryptOutput(in, sk); err == nil {
			t.Errorf("DecryptOutput(%q) returned no error", in)
		}
	}
}

func TestEvaluatorAddAndMultiply(t *testing.T) {
	kg, pk, sk := newTestKeys(t)
	eval := newTestEvaluator(kg, sk)

	a := []float64{1.5, -2, 3, 0.25}
	b := []float64{2, 4, -0.5, 8}
	ctA, err := EncryptVector(a, pk)
	if err != nil {
		t.Fatalf("EncryptVector(a): %v", err)
	}
	ctB, err := EncryptVector(b, pk)
	if err != nil {
		t.Fatalf("EncryptVector(b): %v", err)
	}

	t.Run("add", func(t *testing.T) {
		sum, err := eval.Add(ctA, ctB)
		if err != nil {
			t.Fatalf("Add: %v", err)
		}
		got, err := DecryptVector(sum, sk)
		if err != nil {
			t.Fatalf("DecryptVector: %v", err)
		}
		want := make([]float64, len(a))
		for i := range a {
			want[i] = a[i] + b[i]
		}
		assertClose(t, got, want)
	})

	t.Run("multiply", func(t *testing.T) {
		prod, err := eval.Multiply(ctA, ctB)
		if err != nil {
			t.Fatalf("Multiply: %v", err)
		}
		got, err := DecryptVector(prod, sk)
		if err != nil {
			t.Fatalf("DecryptVector: %v", err)
		}
		want := make([]float64, len(a))
		for i := range a {
			want[i] = a[i] * b[i]
		}
		assertClose(t, got, want)
	})

	t.Run("rejects garbage", func(t *testing.T) {
		if _, err := eval.Add(ctA, []byte("junk")); err == nil {
			t.Error("Add with invalid right operand returned no error")
		}
		if _, err := eval.Multiply([]byte("junk"), ctB); err == nil {
			t.Error("Multiply with invalid left operand returned no error")
		}
	})
}
