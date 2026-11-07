//! `/compushare/2/session`: open and close inference sessions on a provider.
//!
//! A session reserves KV-cache space for one generation stream on the
//! provider's block range. The provider chooses the session id (random,
//! 16 bytes) and binds it to the opening peer; `cs-node` must reject forward
//! calls for a session from any other peer.

use crate::error::ErrorMsg;
use crate::frame::Message;
use crate::tensor::DType;
use crate::types::{LayerRange, ManifestId, SessionId};
use crate::wire::{Decode, Encode, Reader, WireError, WireResult, Writer};

/// Protocol name.
pub const PROTOCOL: &str = "/compushare/2/session";
/// Largest context a session may ask for.
pub const MAX_SESSION_CTX: u32 = 1 << 20;
/// Frame limit for session messages.
pub const MAX_SESSION_FRAME: usize = 4 * 1024;

/// Requests on `/compushare/2/session`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionRequest {
    /// Tag 1: open a session. Body: `manifest_id`, `layers`, `u32 n_ctx`,
    /// `u8 dtype`.
    Open {
        /// Model the session runs.
        manifest_id: ManifestId,
        /// Blocks requested; must be covered by what the provider serves.
        layers: LayerRange,
        /// Context length to reserve, `1..=MAX_SESSION_CTX`.
        n_ctx: u32,
        /// Element type the client will send and expects back.
        dtype: DType,
    },
    /// Tag 2: close a session. Body: `session_id`.
    Close {
        /// Session to close.
        session_id: SessionId,
    },
}

/// Responses on `/compushare/2/session`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionResponse {
    /// Tag 1: session opened. Body: `session_id`, `u32 n_ctx`,
    /// `u32 idle_timeout_ms`.
    Opened {
        /// Provider-chosen id.
        session_id: SessionId,
        /// Context actually reserved (equals the request).
        n_ctx: u32,
        /// The provider closes the session after this much inactivity.
        idle_timeout_ms: u32,
    },
    /// Tag 2: session closed. Body: `session_id`.
    Closed {
        /// Session that was closed.
        session_id: SessionId,
    },
    /// Tag 255: failure.
    Error(ErrorMsg),
}

fn ctx_ok(n: u32) -> WireResult<u32> {
    if n == 0 || n > MAX_SESSION_CTX {
        Err(WireError::Invalid {
            field: "n_ctx",
            reason: "must be in 1..=MAX_SESSION_CTX",
        })
    } else {
        Ok(n)
    }
}

impl Encode for SessionRequest {
    fn encode(&self, w: &mut Writer) {
        match self {
            SessionRequest::Open {
                manifest_id,
                layers,
                n_ctx,
                dtype,
            } => {
                w.u8(1);
                manifest_id.encode(w);
                layers.encode(w);
                w.u32(*n_ctx).u8(*dtype as u8);
            }
            SessionRequest::Close { session_id } => {
                w.u8(2);
                session_id.encode(w);
            }
        }
    }
}

impl Decode for SessionRequest {
    fn decode(r: &mut Reader<'_>) -> WireResult<Self> {
        match r.u8()? {
            1 => {
                let manifest_id = ManifestId::decode(r)?;
                let layers = LayerRange::decode(r)?;
                let n_ctx = ctx_ok(r.u32()?)?;
                let d = r.u8()?;
                let dtype = DType::from_u8(d).ok_or(WireError::UnknownVariant {
                    field: "dtype",
                    value: u64::from(d),
                })?;
                Ok(SessionRequest::Open {
                    manifest_id,
                    layers,
                    n_ctx,
                    dtype,
                })
            }
            2 => Ok(SessionRequest::Close {
                session_id: SessionId::decode(r)?,
            }),
            t => Err(WireError::UnknownVariant {
                field: "session_request.tag",
                value: u64::from(t),
            }),
        }
    }
}

impl Encode for SessionResponse {
    fn encode(&self, w: &mut Writer) {
        match self {
            SessionResponse::Opened {
                session_id,
                n_ctx,
                idle_timeout_ms,
            } => {
                w.u8(1);
                session_id.encode(w);
                w.u32(*n_ctx).u32(*idle_timeout_ms);
            }
            SessionResponse::Closed { session_id } => {
                w.u8(2);
                session_id.encode(w);
            }
            SessionResponse::Error(e) => {
                w.u8(255);
                e.encode(w);
            }
        }
    }
}

impl Decode for SessionResponse {
    fn decode(r: &mut Reader<'_>) -> WireResult<Self> {
        match r.u8()? {
            1 => Ok(SessionResponse::Opened {
                session_id: SessionId::decode(r)?,
                n_ctx: ctx_ok(r.u32()?)?,
                idle_timeout_ms: r.u32()?,
            }),
            2 => Ok(SessionResponse::Closed {
                session_id: SessionId::decode(r)?,
            }),
            255 => Ok(SessionResponse::Error(ErrorMsg::decode(r)?)),
            t => Err(WireError::UnknownVariant {
                field: "session_response.tag",
                value: u64::from(t),
            }),
        }
    }
}

impl Message for SessionRequest {
    const MAX_FRAME: usize = MAX_SESSION_FRAME;
}

impl Message for SessionResponse {
    const MAX_FRAME: usize = MAX_SESSION_FRAME;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_ctx_rejected() {
        let m = SessionRequest::Open {
            manifest_id: ManifestId([0; 32]),
            layers: LayerRange::new(0, 1).unwrap(),
            n_ctx: 0,
            dtype: DType::F16,
        };
        assert!(SessionRequest::from_bytes(&m.to_bytes()).is_err());
    }

    #[test]
    fn unknown_dtype_rejected() {
        let m = SessionRequest::Open {
            manifest_id: ManifestId([0; 32]),
            layers: LayerRange::new(0, 1).unwrap(),
            n_ctx: 8,
            dtype: DType::F16,
        };
        let mut b = m.to_bytes();
        let last = b.len() - 1;
        b[last] = 7;
        assert!(SessionRequest::from_bytes(&b).is_err());
    }
}
