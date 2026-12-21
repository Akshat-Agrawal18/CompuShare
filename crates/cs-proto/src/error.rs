//! Protocol-level error responses sent between peers.

use crate::wire::{Decode, Encode, Reader, WireError, WireResult, Writer};

/// Maximum length of a human-readable error message, in bytes.
pub const MAX_ERROR_MESSAGE: usize = 1024;

/// Machine-readable error code carried in every error response.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u16)]
pub enum ErrorCode {
    /// The request was malformed or out of range.
    BadRequest = 1,
    /// The peer is not a member of the swarm or lacks the required role.
    Unauthorized = 2,
    /// The manifest, tensor, session or layer range is not served here.
    NotFound = 3,
    /// No free sessions or capacity right now; retry later or elsewhere.
    Busy = 4,
    /// A context, memory or size limit would be exceeded.
    Budget = 5,
    /// The request is not valid in the current state (e.g. out-of-order step).
    BadState = 6,
    /// The provider failed internally.
    Internal = 7,
    /// The request is understood but not supported (dtype, architecture).
    Unsupported = 8,
    /// The peer is sending too many requests.
    RateLimited = 9,
    /// The provider gave up waiting on its engine.
    Timeout = 10,
    /// The session or record has expired.
    Expired = 11,
    /// A relayed step did not get its input from the previous hop, or was
    /// withdrawn. Not this provider's fault: retry over
    /// `/compushare/2/forward`.
    Relay = 12,
}

impl ErrorCode {
    /// Parse the wire value; unknown values are rejected.
    pub fn from_u16(v: u16) -> Option<Self> {
        use ErrorCode::*;
        Some(match v {
            1 => BadRequest,
            2 => Unauthorized,
            3 => NotFound,
            4 => Busy,
            5 => Budget,
            6 => BadState,
            7 => Internal,
            8 => Unsupported,
            9 => RateLimited,
            10 => Timeout,
            11 => Expired,
            12 => Relay,
            _ => return None,
        })
    }

    /// Whether retrying the same request against another provider is
    /// reasonable.
    pub fn is_retryable_elsewhere(self) -> bool {
        matches!(
            self,
            ErrorCode::Busy
                | ErrorCode::Internal
                | ErrorCode::RateLimited
                | ErrorCode::Timeout
                | ErrorCode::NotFound
                | ErrorCode::Expired
        )
    }
}

/// An error response: code plus a short message for logs.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{code:?}: {message}")]
pub struct ErrorMsg {
    /// Machine-readable code.
    pub code: ErrorCode,
    /// Human-readable detail (at most [`MAX_ERROR_MESSAGE`] bytes). Never
    /// trust it for decisions; only log it.
    pub message: String,
}

impl ErrorMsg {
    /// Build an error, truncating the message on a char boundary if needed.
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        let mut message = message.into();
        if message.len() > MAX_ERROR_MESSAGE {
            let mut cut = MAX_ERROR_MESSAGE;
            while !message.is_char_boundary(cut) {
                cut -= 1;
            }
            message.truncate(cut);
        }
        Self { code, message }
    }
}

impl Encode for ErrorMsg {
    fn encode(&self, w: &mut Writer) {
        w.u16(self.code as u16).str(&self.message);
    }
}

impl Decode for ErrorMsg {
    fn decode(r: &mut Reader<'_>) -> WireResult<Self> {
        let c = r.u16()?;
        let code = ErrorCode::from_u16(c).ok_or(WireError::UnknownVariant {
            field: "error.code",
            value: u64::from(c),
        })?;
        let message = r.str("error.message", MAX_ERROR_MESSAGE)?.to_owned();
        Ok(Self { code, message })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_message_truncated_on_char_boundary() {
        let e = ErrorMsg::new(ErrorCode::Internal, "é".repeat(MAX_ERROR_MESSAGE));
        assert!(e.message.len() <= MAX_ERROR_MESSAGE);
        assert_eq!(ErrorMsg::from_bytes(&e.to_bytes()), Ok(e));
    }

    #[test]
    fn unknown_code_rejected() {
        let mut w = Writer::new();
        w.u16(999).str("");
        assert!(ErrorMsg::from_bytes(&w.into_bytes()).is_err());
    }
}
