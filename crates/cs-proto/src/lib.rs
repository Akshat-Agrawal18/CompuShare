//! CompuShare v2 peer-to-peer wire formats.
//!
//! - [`wire`]: the strict canonical binary encoding every format uses.
//! - [`frame`]: `u32`-length-prefixed framing with per-message size limits and
//!   async helpers over `futures` `AsyncRead`/`AsyncWrite`.
//! - [`sig`]: domain-separated Ed25519 signatures.
//! - Protocols: [`announce`], [`session`], [`forward`], [`relay`], [`chunk`], each with
//!   its libp2p protocol name, request and response types.
//! - [`error`]: error responses with machine-readable codes.
//!
//! The byte-level format is specified in `docs/protocol.md`. Decoders never
//! panic, never allocate more than their frame limit, and reject trailing
//! bytes, unknown tags, out-of-range values and non-finite floats.

#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

pub mod announce;
pub mod chunk;
pub mod error;
pub mod forward;
pub mod frame;
pub mod relay;
pub mod session;
pub mod sig;
pub mod tensor;
pub mod types;
pub mod wire;

pub use error::{ErrorCode, ErrorMsg};
pub use frame::{FrameError, Message, read_message, write_message};
pub use tensor::{DType, Tensor, TensorError};
pub use types::{Backend, LayerRange, ManifestId, PeerKey, SessionId, SwarmId};
pub use wire::{Decode, Encode, WireError};

/// Re-export so dependants use the same Ed25519 types.
pub use ed25519_dalek;
