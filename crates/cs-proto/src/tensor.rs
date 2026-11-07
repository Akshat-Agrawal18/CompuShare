//! Hidden-state tensors: the only model data that crosses the network.

use crate::wire::{Decode, Encode, Reader, WireError, WireResult, Writer};

/// Largest accepted embedding width.
pub const MAX_N_EMBD: u32 = 65_536;
/// Largest accepted number of rows (tokens) in one tensor.
pub const MAX_N_TOKENS: u32 = 65_536;

/// Element type of a hidden-state tensor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum DType {
    /// IEEE-754 binary32.
    F32 = 0,
    /// IEEE-754 binary16.
    F16 = 1,
}

impl DType {
    /// Bytes per element.
    pub const fn size(self) -> usize {
        match self {
            DType::F32 => 4,
            DType::F16 => 2,
        }
    }

    /// Parse the wire discriminant.
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(DType::F32),
            1 => Some(DType::F16),
            _ => None,
        }
    }
}

/// Why a tensor was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TensorError {
    /// `n_tokens` or `n_embd` was zero or above the maximum.
    #[error("tensor shape out of range")]
    Shape,
    /// The byte length is not `n_tokens * n_embd * dtype.size()`.
    #[error("tensor byte length does not match its shape")]
    Length,
    /// An element is NaN or infinite.
    #[error("tensor contains a non-finite value")]
    NonFinite,
}

impl From<TensorError> for WireError {
    fn from(e: TensorError) -> Self {
        WireError::Invalid {
            field: "tensor",
            reason: match e {
                TensorError::Shape => "shape out of range",
                TensorError::Length => "byte length does not match shape",
                TensorError::NonFinite => "non-finite value",
            },
        }
    }
}

/// A validated row-major `[n_tokens, n_embd]` tensor stored as little-endian
/// bytes.
///
/// The constructor enforces every invariant, so any `Tensor` value is safe to
/// hand to the engine.
#[derive(Clone, PartialEq, Eq)]
pub struct Tensor {
    dtype: DType,
    n_tokens: u32,
    n_embd: u32,
    data: Vec<u8>,
}

impl std::fmt::Debug for Tensor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tensor")
            .field("dtype", &self.dtype)
            .field("n_tokens", &self.n_tokens)
            .field("n_embd", &self.n_embd)
            .field("bytes", &self.data.len())
            .finish()
    }
}

/// Expected byte length for a shape, or `None` on overflow / bad shape.
pub fn expected_len(dtype: DType, n_tokens: u32, n_embd: u32) -> Option<usize> {
    if n_tokens == 0 || n_embd == 0 || n_tokens > MAX_N_TOKENS || n_embd > MAX_N_EMBD {
        return None;
    }
    (n_tokens as usize)
        .checked_mul(n_embd as usize)?
        .checked_mul(dtype.size())
}

/// Check that every element of a little-endian buffer is finite.
pub fn all_finite(dtype: DType, data: &[u8]) -> bool {
    match dtype {
        DType::F32 => data.chunks_exact(4).all(|c| {
            let bits = u32::from_le_bytes([c[0], c[1], c[2], c[3]]);
            bits & 0x7f80_0000 != 0x7f80_0000
        }),
        DType::F16 => data.chunks_exact(2).all(|c| {
            let bits = u16::from_le_bytes([c[0], c[1]]);
            bits & 0x7c00 != 0x7c00
        }),
    }
}

impl Tensor {
    /// Build a tensor from raw little-endian bytes, validating shape, length
    /// and finiteness.
    pub fn new(
        dtype: DType,
        n_tokens: u32,
        n_embd: u32,
        data: Vec<u8>,
    ) -> Result<Self, TensorError> {
        let want = expected_len(dtype, n_tokens, n_embd).ok_or(TensorError::Shape)?;
        if data.len() != want {
            return Err(TensorError::Length);
        }
        if !all_finite(dtype, &data) {
            return Err(TensorError::NonFinite);
        }
        Ok(Self {
            dtype,
            n_tokens,
            n_embd,
            data,
        })
    }

    /// Build an f32 tensor from values.
    pub fn from_f32(n_tokens: u32, n_embd: u32, values: &[f32]) -> Result<Self, TensorError> {
        let mut data = Vec::with_capacity(values.len() * 4);
        for v in values {
            data.extend_from_slice(&v.to_le_bytes());
        }
        Self::new(DType::F32, n_tokens, n_embd, data)
    }

    /// Element type.
    pub fn dtype(&self) -> DType {
        self.dtype
    }

    /// Number of rows.
    pub fn n_tokens(&self) -> u32 {
        self.n_tokens
    }

    /// Row width.
    pub fn n_embd(&self) -> u32 {
        self.n_embd
    }

    /// Raw little-endian element bytes.
    pub fn data(&self) -> &[u8] {
        &self.data
    }

    /// Take the raw bytes.
    pub fn into_data(self) -> Vec<u8> {
        self.data
    }

    /// Decode elements as f32 (f16 values are widened).
    pub fn to_f32(&self) -> Vec<f32> {
        match self.dtype {
            DType::F32 => self
                .data
                .chunks_exact(4)
                .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                .collect(),
            DType::F16 => self
                .data
                .chunks_exact(2)
                .map(|c| f16_to_f32(u16::from_le_bytes([c[0], c[1]])))
                .collect(),
        }
    }

    /// Encoded size in bytes on the CompuShare wire.
    pub fn encoded_len(&self) -> usize {
        1 + 4 + 4 + 4 + self.data.len()
    }
}

/// Convert IEEE binary16 bits to f32.
pub fn f16_to_f32(h: u16) -> f32 {
    let sign = u32::from(h >> 15) << 31;
    let exp = u32::from((h >> 10) & 0x1f);
    let mant = u32::from(h & 0x3ff);
    let bits = match (exp, mant) {
        (0, 0) => sign,
        (0, m) => {
            // Subnormal: normalise.
            let mut e: i32 = -14;
            let mut m = m;
            while m & 0x400 == 0 {
                m <<= 1;
                e -= 1;
            }
            let m = m & 0x3ff;
            sign | (((e + 127) as u32) << 23) | (m << 13)
        }
        (0x1f, m) => sign | 0x7f80_0000 | (m << 13),
        (e, m) => sign | ((e + 127 - 15) << 23) | (m << 13),
    };
    f32::from_bits(bits)
}

/// Wire encoding: `u8 dtype`, `u32 n_tokens`, `u32 n_embd`, `bytes data`.
impl Encode for Tensor {
    fn encode(&self, w: &mut Writer) {
        w.u8(self.dtype as u8)
            .u32(self.n_tokens)
            .u32(self.n_embd)
            .bytes(&self.data);
    }
}

impl Decode for Tensor {
    fn decode(r: &mut Reader<'_>) -> WireResult<Self> {
        let d = r.u8()?;
        let dtype = DType::from_u8(d).ok_or(WireError::UnknownVariant {
            field: "tensor.dtype",
            value: u64::from(d),
        })?;
        let n_tokens = r.u32()?;
        let n_embd = r.u32()?;
        let want = expected_len(dtype, n_tokens, n_embd).ok_or(TensorError::Shape)?;
        let data = r.bytes("tensor.data", want)?;
        if data.len() != want {
            return Err(TensorError::Length.into());
        }
        Ok(Tensor::new(dtype, n_tokens, n_embd, data.to_vec())?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_length_mismatch() {
        assert_eq!(
            Tensor::new(DType::F32, 2, 2, vec![0; 12]),
            Err(TensorError::Length)
        );
    }

    #[test]
    fn rejects_zero_shape() {
        assert_eq!(
            Tensor::new(DType::F32, 0, 2, vec![]),
            Err(TensorError::Shape)
        );
    }

    #[test]
    fn rejects_nan_and_inf() {
        assert_eq!(
            Tensor::from_f32(1, 2, &[1.0, f32::NAN]),
            Err(TensorError::NonFinite)
        );
        assert_eq!(
            Tensor::from_f32(1, 1, &[f32::NEG_INFINITY]),
            Err(TensorError::NonFinite)
        );
        // f16 +Inf is 0x7c00.
        assert_eq!(
            Tensor::new(DType::F16, 1, 1, vec![0x00, 0x7c]),
            Err(TensorError::NonFinite)
        );
    }

    #[test]
    fn decode_rejects_wrong_length_prefix() {
        let t = Tensor::from_f32(1, 2, &[1.0, 2.0]).unwrap_or_else(|e| panic!("{e}"));
        let mut b = t.to_bytes();
        // Corrupt the data length prefix (bytes 9..13).
        b[9] = 4;
        assert!(Tensor::from_bytes(&b).is_err());
    }

    #[test]
    fn f16_conversion() {
        assert_eq!(f16_to_f32(0x3c00), 1.0);
        assert_eq!(f16_to_f32(0xc000), -2.0);
        assert_eq!(f16_to_f32(0x0001), 2f32.powi(-24));
        assert_eq!(f16_to_f32(0x7bff), 65504.0);
    }
}
