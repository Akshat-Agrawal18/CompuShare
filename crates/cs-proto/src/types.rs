//! Small value types shared by several protocols.

use crate::wire::{Decode, Encode, Reader, WireError, WireResult, Writer};

/// Highest layer index (exclusive) any range may name. Far above any real
/// model; exists only to bound arithmetic.
pub const MAX_LAYERS: u32 = 4096;

macro_rules! fixed_id {
    ($(#[$m:meta])* $name:ident, $len:expr) => {
        $(#[$m])*
        #[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name(pub [u8; $len]);

        impl $name {
            /// Raw bytes.
            pub fn as_bytes(&self) -> &[u8; $len] {
                &self.0
            }

            /// Lowercase hex form.
            pub fn to_hex(&self) -> String {
                let mut s = String::with_capacity($len * 2);
                for b in self.0 {
                    s.push(char::from(b"0123456789abcdef"[usize::from(b >> 4)]));
                    s.push(char::from(b"0123456789abcdef"[usize::from(b & 0xf)]));
                }
                s
            }

            /// Parse the lowercase or uppercase hex form.
            pub fn from_hex(s: &str) -> Option<Self> {
                let b = s.as_bytes();
                if b.len() != $len * 2 {
                    return None;
                }
                let mut out = [0u8; $len];
                for (i, pair) in b.chunks_exact(2).enumerate() {
                    let hi = (pair[0] as char).to_digit(16)?;
                    let lo = (pair[1] as char).to_digit(16)?;
                    out[i] = u8::try_from(hi * 16 + lo).ok()?;
                }
                Some(Self(out))
            }
        }

        impl std::fmt::Debug for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "{}({})", stringify!($name), self.to_hex())
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(&self.to_hex())
            }
        }

        impl Encode for $name {
            fn encode(&self, w: &mut Writer) {
                w.raw(&self.0);
            }
        }

        impl Decode for $name {
            fn decode(r: &mut Reader<'_>) -> WireResult<Self> {
                Ok(Self(r.array()?))
            }
        }
    };
}

fixed_id!(
    /// BLAKE3 identifier of a model manifest (see `cs-models`).
    ManifestId,
    32
);
fixed_id!(
    /// Identifier of a private swarm, derived from its authority key (see
    /// `cs-identity`).
    SwarmId,
    32
);
fixed_id!(
    /// A peer's raw Ed25519 public key. Its libp2p `PeerId` is derived from
    /// it by `cs-net`.
    PeerKey,
    32
);
fixed_id!(
    /// Provider-chosen random session identifier.
    SessionId,
    16
);

/// A half-open range of transformer blocks `[start, end)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LayerRange {
    start: u32,
    end: u32,
}

impl LayerRange {
    /// Build a non-empty range with `end <= MAX_LAYERS`.
    pub fn new(start: u32, end: u32) -> Option<Self> {
        (start < end && end <= MAX_LAYERS).then_some(Self { start, end })
    }

    /// First block.
    pub fn start(&self) -> u32 {
        self.start
    }

    /// One past the last block.
    pub fn end(&self) -> u32 {
        self.end
    }

    /// Number of blocks.
    pub fn len(&self) -> u32 {
        self.end - self.start
    }

    /// Always false: ranges are non-empty by construction.
    pub fn is_empty(&self) -> bool {
        false
    }

    /// Whether `layer` lies in the range.
    pub fn contains(&self, layer: u32) -> bool {
        (self.start..self.end).contains(&layer)
    }

    /// Whether `other` lies entirely inside `self`.
    pub fn covers(&self, other: &LayerRange) -> bool {
        self.start <= other.start && other.end <= self.end
    }
}

impl Encode for LayerRange {
    fn encode(&self, w: &mut Writer) {
        w.u32(self.start).u32(self.end);
    }
}

impl Decode for LayerRange {
    fn decode(r: &mut Reader<'_>) -> WireResult<Self> {
        let start = r.u32()?;
        let end = r.u32()?;
        LayerRange::new(start, end).ok_or(WireError::Invalid {
            field: "layers",
            reason: "range must be non-empty and below MAX_LAYERS",
        })
    }
}

/// Compute backend a provider runs on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Backend {
    /// CPU only.
    Cpu = 0,
    /// NVIDIA CUDA.
    Cuda = 1,
    /// Apple Metal.
    Metal = 2,
    /// Vulkan.
    Vulkan = 3,
    /// AMD ROCm / HIP.
    Rocm = 4,
}

impl Backend {
    /// Parse the wire value.
    pub fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            0 => Backend::Cpu,
            1 => Backend::Cuda,
            2 => Backend::Metal,
            3 => Backend::Vulkan,
            4 => Backend::Rocm,
            _ => return None,
        })
    }
}

impl Encode for Backend {
    fn encode(&self, w: &mut Writer) {
        w.u8(*self as u8);
    }
}

impl Decode for Backend {
    fn decode(r: &mut Reader<'_>) -> WireResult<Self> {
        let v = r.u8()?;
        Backend::from_u8(v).ok_or(WireError::UnknownVariant {
            field: "backend",
            value: u64::from(v),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_round_trip() {
        let id = ManifestId([0xab; 32]);
        assert_eq!(ManifestId::from_hex(&id.to_hex()), Some(id));
        assert_eq!(ManifestId::from_hex("zz"), None);
    }

    #[test]
    fn empty_or_huge_range_rejected() {
        assert!(LayerRange::new(3, 3).is_none());
        assert!(LayerRange::new(4, 3).is_none());
        assert!(LayerRange::new(0, MAX_LAYERS + 1).is_none());
        let r = LayerRange::new(2, 5).unwrap();
        assert!(r.contains(4) && !r.contains(5));
        assert!(r.covers(&LayerRange::new(3, 5).unwrap()));
    }
}
