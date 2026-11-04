//! `/compushare/2/chunk`: fetch model bytes from peers.
//!
//! Peers serve byte ranges of the GGUF header blob or of one tensor, named
//! by manifest id. The requester already holds the signed manifest and
//! verifies every completed blob against its BLAKE3 hash, so a chunk
//! response is never trusted on its own.

use crate::error::ErrorMsg;
use crate::frame::Message;
use crate::types::ManifestId;
use crate::wire::{Decode, Encode, Reader, WireError, WireResult, Writer};

/// Protocol name.
pub const PROTOCOL: &str = "/compushare/2/chunk";
/// Longest tensor name (GGML limits names to 63 bytes; leave headroom).
pub const MAX_TENSOR_NAME: usize = 256;
/// Largest chunk one request may ask for.
pub const MAX_CHUNK_LEN: u32 = 4 * 1024 * 1024;
/// Frame limit for chunk requests.
pub const MAX_CHUNK_REQUEST_FRAME: usize = 1024;
/// Frame limit for chunk responses.
pub const MAX_CHUNK_RESPONSE_FRAME: usize = MAX_CHUNK_LEN as usize + 2048;

/// What a chunk is cut from.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ChunkTarget {
    /// Tag 0: the GGUF header blob (bytes before the tensor data section).
    Header,
    /// Tag 1: one tensor's data, by name. Body: `str name`.
    Tensor(String),
}

/// Ask for `len` bytes at `offset` within `target`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkRequest {
    /// Manifest the target belongs to.
    pub manifest_id: ManifestId,
    /// Header or tensor.
    pub target: ChunkTarget,
    /// Offset within the target.
    pub offset: u64,
    /// Bytes wanted, `1..=MAX_CHUNK_LEN`.
    pub len: u32,
}

/// Response to a [`ChunkRequest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChunkResponse {
    /// Tag 1: exactly the requested bytes. Body: `bytes data`.
    Data(Vec<u8>),
    /// Tag 255: failure.
    Error(ErrorMsg),
}

impl ChunkResponse {
    /// Whether a `Data` response has exactly the requested length.
    pub fn matches(&self, req: &ChunkRequest) -> bool {
        match self {
            ChunkResponse::Data(d) => d.len() == req.len as usize,
            ChunkResponse::Error(_) => true,
        }
    }
}

/// Body: `manifest_id`, `u8 target_tag` [+ `str name`], `u64 offset`, `u32 len`.
impl Encode for ChunkRequest {
    fn encode(&self, w: &mut Writer) {
        self.manifest_id.encode(w);
        match &self.target {
            ChunkTarget::Header => {
                w.u8(0);
            }
            ChunkTarget::Tensor(n) => {
                w.u8(1).str(n);
            }
        }
        w.u64(self.offset).u32(self.len);
    }
}

impl Decode for ChunkRequest {
    fn decode(r: &mut Reader<'_>) -> WireResult<Self> {
        let manifest_id = ManifestId::decode(r)?;
        let target = match r.u8()? {
            0 => ChunkTarget::Header,
            1 => {
                let name = r.str("tensor_name", MAX_TENSOR_NAME)?;
                if name.is_empty() {
                    return Err(WireError::Invalid {
                        field: "tensor_name",
                        reason: "empty",
                    });
                }
                ChunkTarget::Tensor(name.to_owned())
            }
            t => {
                return Err(WireError::UnknownVariant {
                    field: "chunk.target",
                    value: u64::from(t),
                });
            }
        };
        let offset = r.u64()?;
        let len = r.u32()?;
        if len == 0 || len > MAX_CHUNK_LEN {
            return Err(WireError::Invalid {
                field: "chunk.len",
                reason: "must be in 1..=MAX_CHUNK_LEN",
            });
        }
        if offset.checked_add(u64::from(len)).is_none() {
            return Err(WireError::Invalid {
                field: "chunk.offset",
                reason: "offset + len overflows",
            });
        }
        Ok(Self {
            manifest_id,
            target,
            offset,
            len,
        })
    }
}

impl Encode for ChunkResponse {
    fn encode(&self, w: &mut Writer) {
        match self {
            ChunkResponse::Data(d) => {
                w.u8(1).bytes(d);
            }
            ChunkResponse::Error(e) => {
                w.u8(255);
                e.encode(w);
            }
        }
    }
}

impl Decode for ChunkResponse {
    fn decode(r: &mut Reader<'_>) -> WireResult<Self> {
        match r.u8()? {
            1 => {
                let d = r.bytes("chunk.data", MAX_CHUNK_LEN as usize)?;
                if d.is_empty() {
                    return Err(WireError::Invalid {
                        field: "chunk.data",
                        reason: "empty",
                    });
                }
                Ok(ChunkResponse::Data(d.to_vec()))
            }
            255 => Ok(ChunkResponse::Error(ErrorMsg::decode(r)?)),
            t => Err(WireError::UnknownVariant {
                field: "chunk_response.tag",
                value: u64::from(t),
            }),
        }
    }
}

impl Message for ChunkRequest {
    const MAX_FRAME: usize = MAX_CHUNK_REQUEST_FRAME;
}

impl Message for ChunkResponse {
    const MAX_FRAME: usize = MAX_CHUNK_RESPONSE_FRAME;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_limits() {
        let r = ChunkRequest {
            manifest_id: ManifestId([1; 32]),
            target: ChunkTarget::Tensor("blk.0.attn_q.weight".into()),
            offset: 4096,
            len: 1024,
        };
        assert_eq!(ChunkRequest::from_bytes(&r.to_bytes()), Ok(r.clone()));
        let mut big = r.clone();
        big.len = MAX_CHUNK_LEN + 1;
        assert!(ChunkRequest::from_bytes(&big.to_bytes()).is_err());
        let mut ovf = r;
        ovf.offset = u64::MAX;
        assert!(ChunkRequest::from_bytes(&ovf.to_bytes()).is_err());
    }

    #[test]
    fn response_length_match() {
        let r = ChunkRequest {
            manifest_id: ManifestId([1; 32]),
            target: ChunkTarget::Header,
            offset: 0,
            len: 3,
        };
        assert!(ChunkResponse::Data(vec![1, 2, 3]).matches(&r));
        assert!(!ChunkResponse::Data(vec![1, 2]).matches(&r));
    }
}
