//! `/compushare/2/forward`: run hidden states through a provider's blocks.
//!
//! Each request carries one step of one session. `step` increases by one
//! per request in a session so that a provider can detect replays and
//! reordering; `pos` is the position of the first row, which may move
//! backwards to truncate the KV cache (regeneration, failover replay).

use crate::error::ErrorMsg;
use crate::frame::Message;
use crate::tensor::Tensor;
use crate::types::SessionId;
use crate::wire::{Decode, Encode, Reader, WireError, WireResult, Writer};

/// Protocol name.
pub const PROTOCOL: &str = "/compushare/2/forward";
/// Largest tensor payload accepted in one forward frame (64 MiB: e.g. 2048
/// tokens of an 8192-wide f32 hidden state). Longer prompts are split.
pub const MAX_FORWARD_TENSOR_BYTES: usize = 64 * 1024 * 1024;
/// Frame limit for forward messages.
pub const MAX_FORWARD_FRAME: usize = MAX_FORWARD_TENSOR_BYTES + 64;

/// One forward step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardRequest {
    /// Session opened on `/compushare/2/session`.
    pub session_id: SessionId,
    /// Per-session step counter.
    pub step: u64,
    /// Position of the first row.
    pub pos: u32,
    /// Input hidden states.
    pub tensor: Tensor,
}

/// Result of one forward step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForwardResponse {
    /// Tag 1: output hidden states. Body: `u64 step`, `tensor`.
    Ok {
        /// Echo of the request's step.
        step: u64,
        /// Output, same shape and dtype as the input.
        tensor: Tensor,
    },
    /// Tag 255: failure.
    Error(ErrorMsg),
}

/// Why a forward response does not match its request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ForwardMismatch {
    /// `step` differs.
    #[error("response step does not match request")]
    Step,
    /// Shape or dtype differs.
    #[error("response tensor shape or dtype does not match request")]
    Shape,
}

impl ForwardResponse {
    /// Check an `Ok` response against the request that produced it. Error
    /// responses always match.
    pub fn check_matches(&self, req: &ForwardRequest) -> Result<(), ForwardMismatch> {
        match self {
            ForwardResponse::Ok { step, tensor } => {
                if *step != req.step {
                    return Err(ForwardMismatch::Step);
                }
                if tensor.dtype() != req.tensor.dtype()
                    || tensor.n_tokens() != req.tensor.n_tokens()
                    || tensor.n_embd() != req.tensor.n_embd()
                {
                    return Err(ForwardMismatch::Shape);
                }
                Ok(())
            }
            ForwardResponse::Error(_) => Ok(()),
        }
    }
}

fn check_tensor_size(t: &Tensor) -> WireResult<()> {
    if t.data().len() > MAX_FORWARD_TENSOR_BYTES {
        return Err(WireError::TooLong {
            field: "forward.tensor",
            len: t.data().len() as u64,
            max: MAX_FORWARD_TENSOR_BYTES as u64,
        });
    }
    Ok(())
}

/// Body: `session_id`, `u64 step`, `u32 pos`, `tensor`.
impl Encode for ForwardRequest {
    fn encode(&self, w: &mut Writer) {
        self.session_id.encode(w);
        w.u64(self.step).u32(self.pos);
        self.tensor.encode(w);
    }
}

impl Decode for ForwardRequest {
    fn decode(r: &mut Reader<'_>) -> WireResult<Self> {
        let session_id = SessionId::decode(r)?;
        let step = r.u64()?;
        let pos = r.u32()?;
        let tensor = Tensor::decode(r)?;
        check_tensor_size(&tensor)?;
        if pos.checked_add(tensor.n_tokens()).is_none() {
            return Err(WireError::Invalid {
                field: "forward.pos",
                reason: "pos + n_tokens overflows",
            });
        }
        Ok(Self {
            session_id,
            step,
            pos,
            tensor,
        })
    }
}

impl Encode for ForwardResponse {
    fn encode(&self, w: &mut Writer) {
        match self {
            ForwardResponse::Ok { step, tensor } => {
                w.u8(1).u64(*step);
                tensor.encode(w);
            }
            ForwardResponse::Error(e) => {
                w.u8(255);
                e.encode(w);
            }
        }
    }
}

impl Decode for ForwardResponse {
    fn decode(r: &mut Reader<'_>) -> WireResult<Self> {
        match r.u8()? {
            1 => {
                let step = r.u64()?;
                let tensor = Tensor::decode(r)?;
                check_tensor_size(&tensor)?;
                Ok(ForwardResponse::Ok { step, tensor })
            }
            255 => Ok(ForwardResponse::Error(ErrorMsg::decode(r)?)),
            t => Err(WireError::UnknownVariant {
                field: "forward_response.tag",
                value: u64::from(t),
            }),
        }
    }
}

impl Message for ForwardRequest {
    const MAX_FRAME: usize = MAX_FORWARD_FRAME;
}

impl Message for ForwardResponse {
    const MAX_FRAME: usize = MAX_FORWARD_FRAME;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorCode;

    fn req() -> ForwardRequest {
        ForwardRequest {
            session_id: SessionId([5; 16]),
            step: 3,
            pos: 10,
            tensor: Tensor::from_f32(2, 2, &[1.0, 2.0, 3.0, 4.0]).unwrap(),
        }
    }

    #[test]
    fn round_trip() {
        let r = req();
        assert_eq!(ForwardRequest::from_bytes(&r.to_bytes()), Ok(r));
    }

    #[test]
    fn pos_overflow_rejected() {
        let mut r = req();
        r.pos = u32::MAX;
        assert!(ForwardRequest::from_bytes(&r.to_bytes()).is_err());
    }

    #[test]
    fn mismatch_detected() {
        let r = req();
        let bad = ForwardResponse::Ok {
            step: 4,
            tensor: r.tensor.clone(),
        };
        assert_eq!(bad.check_matches(&r), Err(ForwardMismatch::Step));
        let bad = ForwardResponse::Ok {
            step: 3,
            tensor: Tensor::from_f32(1, 4, &[0.0; 4]).unwrap(),
        };
        assert_eq!(bad.check_matches(&r), Err(ForwardMismatch::Shape));
        let e = ForwardResponse::Error(ErrorMsg::new(ErrorCode::Busy, "x"));
        assert_eq!(e.check_matches(&r), Ok(()));
    }
}
