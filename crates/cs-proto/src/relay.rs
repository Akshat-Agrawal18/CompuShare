//! `/compushare/2/relay`: providers hand hidden states straight to the next
//! provider of a route.
//!
//! Without relaying, every hop of every step is a round trip from the
//! consumer: the consumer uploads the hidden state to hop 1, downloads the
//! result, uploads it to hop 2, and so on. With relaying the consumer sends
//! one [`RelayRequest::Step`] to every hop of the route at once:
//!
//! - hop 1's step carries the input tensor and names hop 2 as `next`;
//! - every later hop's step carries no tensor, only the peer it is to come
//!   from ([`RelayInput::Upstream`]), and names the hop after it.
//!
//! When hop `i` has computed its output it starts handing it to hop `i + 1`
//! with [`RelayRequest::Pass`] and, without waiting for that, answers its own
//! step with the output ([`Handoff`] says whether a hand-off started). Waiting
//! would put the hand-off's acknowledgement on the critical path; whether it
//! arrived shows in the next hop's answer instead. The consumer therefore
//! still receives every hop's output (for audits, failover and the history
//! it replays from), but it uploads each hidden state once, and the critical
//! path is `consumer → hop 1 → hop 2 → … → consumer` instead of a round trip
//! per hop.
//!
//! Authorization stays with the consumer. Sessions remain bound to the peer
//! that opened them, and only that peer may send `Step` or `Cancel`. A
//! `Pass` carries data only: it is used solely to complete a `Step` the
//! session's owner already sent, naming the passing peer as `Upstream`, for
//! the same step, position and row count. A provider never relays anything
//! a consumer did not ask for, and never to a peer the consumer did not name.
//!
//! [`RelayRequest::Cancel`] withdraws a `Step` that is still waiting for its
//! input or its turn, or has not arrived yet, so that the consumer can fall back to plain
//! `/compushare/2/forward` without waiting for a timeout.

use crate::error::ErrorMsg;
use crate::forward::MAX_FORWARD_TENSOR_BYTES;
use crate::frame::Message;
use crate::tensor::{MAX_N_TOKENS, Tensor};
use crate::types::{PeerKey, SessionId};
use crate::wire::{Decode, Encode, Reader, WireError, WireResult, Writer};

/// Protocol name.
pub const PROTOCOL: &str = "/compushare/2/relay";
/// Frame limit for relay messages: one forward tensor plus headers and an
/// error message.
pub const MAX_RELAY_FRAME: usize = MAX_FORWARD_TENSOR_BYTES + 2048;

/// Where a step's input comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelayInput {
    /// Tag 1: the input itself. Body: `tensor`.
    Tensor(Tensor),
    /// Tag 2: handed over by the previous hop. Body: `peer`, `u32 n_tokens`.
    Upstream {
        /// The only peer whose `Pass` completes this step.
        peer: PeerKey,
        /// Rows the input must have (`1..=MAX_N_TOKENS`).
        n_tokens: u32,
    },
}

impl RelayInput {
    /// Rows of the input.
    pub fn n_tokens(&self) -> u32 {
        match self {
            RelayInput::Tensor(t) => t.n_tokens(),
            RelayInput::Upstream { n_tokens, .. } => *n_tokens,
        }
    }
}

/// The hop a provider hands its output to. Body: `peer`, `session_id`,
/// `u64 step`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NextHop {
    /// The next provider.
    pub peer: PeerKey,
    /// The consumer's session on it.
    pub session_id: SessionId,
    /// The step that session expects.
    pub step: u64,
}

/// Requests on `/compushare/2/relay`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelayRequest {
    /// Tag 1, consumer to provider: run one step. Body: `session_id`,
    /// `u64 step`, `u32 pos`, `input`, `u8 has_next`, then `next` when
    /// `has_next` is 1.
    Step {
        /// Session opened on `/compushare/2/session` by the sender.
        session_id: SessionId,
        /// Per-session step counter, as on `/compushare/2/forward`.
        step: u64,
        /// Position of the first row.
        pos: u32,
        /// The input, or where it comes from.
        input: RelayInput,
        /// Where to hand the output, if anywhere.
        next: Option<NextHop>,
    },
    /// Tag 2, provider to provider: the input of a waiting step. Body:
    /// `session_id`, `u64 step`, `u32 pos`, `tensor`.
    Pass {
        /// The receiving provider's session (named in the sender's `next`).
        session_id: SessionId,
        /// The step it completes.
        step: u64,
        /// Position of the first row.
        pos: u32,
        /// The hidden states.
        tensor: Tensor,
    },
    /// Tag 3, consumer to provider: withdraw a step still waiting for its
    /// input. Body: `session_id`, `u64 step`.
    Cancel {
        /// Session.
        session_id: SessionId,
        /// Step to withdraw.
        step: u64,
    },
}

/// What became of a provider's hand-off to the next hop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Handoff {
    /// Tag 0: the step named no next hop.
    None,
    /// Tag 1: the hand-off is on its way. Whether it arrived shows in the
    /// next hop's answer.
    Started,
    /// Tag 2: the hand-off could not even start. Body: `error`.
    Failed(ErrorMsg),
}

/// Responses on `/compushare/2/relay`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelayResponse {
    /// Tag 1, answer to `Step`: the output and whether a hand-off started.
    /// Body: `u64 step`, `tensor`, `handoff`.
    Output {
        /// Echo of the request's step.
        step: u64,
        /// Output hidden states, same shape and dtype as the input.
        tensor: Tensor,
        /// The hand-off to the next hop.
        handoff: Handoff,
    },
    /// Tag 2, answer to `Pass`: a waiting step took the tensor.
    Accepted,
    /// Tag 3, answer to `Cancel`. Body: `bool withdrawn`: true when the
    /// step will not run (it was waiting, or has not arrived and will be
    /// refused when it does; either way it answers with a `Relay` error),
    /// false when it ran or is running.
    Cancelled {
        /// Whether a waiting step was withdrawn.
        withdrawn: bool,
    },
    /// Tag 255: failure.
    Error(ErrorMsg),
}

fn check_tensor(t: &Tensor) -> WireResult<()> {
    if t.data().len() > MAX_FORWARD_TENSOR_BYTES {
        return Err(WireError::TooLong {
            field: "relay.tensor",
            len: t.data().len() as u64,
            max: MAX_FORWARD_TENSOR_BYTES as u64,
        });
    }
    Ok(())
}

fn check_pos(pos: u32, n_tokens: u32) -> WireResult<()> {
    if pos.checked_add(n_tokens).is_none() {
        return Err(WireError::Invalid {
            field: "relay.pos",
            reason: "pos + n_tokens overflows",
        });
    }
    Ok(())
}

impl Encode for RelayInput {
    fn encode(&self, w: &mut Writer) {
        match self {
            RelayInput::Tensor(t) => {
                w.u8(1);
                t.encode(w);
            }
            RelayInput::Upstream { peer, n_tokens } => {
                w.u8(2);
                peer.encode(w);
                w.u32(*n_tokens);
            }
        }
    }
}

impl Decode for RelayInput {
    fn decode(r: &mut Reader<'_>) -> WireResult<Self> {
        match r.u8()? {
            1 => {
                let t = Tensor::decode(r)?;
                check_tensor(&t)?;
                Ok(RelayInput::Tensor(t))
            }
            2 => {
                let peer = PeerKey::decode(r)?;
                let n_tokens = r.u32()?;
                if n_tokens == 0 || n_tokens > MAX_N_TOKENS {
                    return Err(WireError::Invalid {
                        field: "relay.n_tokens",
                        reason: "must be in 1..=MAX_N_TOKENS",
                    });
                }
                Ok(RelayInput::Upstream { peer, n_tokens })
            }
            t => Err(WireError::UnknownVariant {
                field: "relay_input.tag",
                value: u64::from(t),
            }),
        }
    }
}

impl Encode for NextHop {
    fn encode(&self, w: &mut Writer) {
        self.peer.encode(w);
        self.session_id.encode(w);
        w.u64(self.step);
    }
}

impl Decode for NextHop {
    fn decode(r: &mut Reader<'_>) -> WireResult<Self> {
        Ok(Self {
            peer: PeerKey::decode(r)?,
            session_id: SessionId::decode(r)?,
            step: r.u64()?,
        })
    }
}

impl Encode for RelayRequest {
    fn encode(&self, w: &mut Writer) {
        match self {
            RelayRequest::Step {
                session_id,
                step,
                pos,
                input,
                next,
            } => {
                w.u8(1);
                session_id.encode(w);
                w.u64(*step).u32(*pos);
                input.encode(w);
                match next {
                    None => {
                        w.u8(0);
                    }
                    Some(n) => {
                        w.u8(1);
                        n.encode(w);
                    }
                }
            }
            RelayRequest::Pass {
                session_id,
                step,
                pos,
                tensor,
            } => {
                w.u8(2);
                session_id.encode(w);
                w.u64(*step).u32(*pos);
                tensor.encode(w);
            }
            RelayRequest::Cancel { session_id, step } => {
                w.u8(3);
                session_id.encode(w);
                w.u64(*step);
            }
        }
    }
}

impl Decode for RelayRequest {
    fn decode(r: &mut Reader<'_>) -> WireResult<Self> {
        match r.u8()? {
            1 => {
                let session_id = SessionId::decode(r)?;
                let step = r.u64()?;
                let pos = r.u32()?;
                let input = RelayInput::decode(r)?;
                check_pos(pos, input.n_tokens())?;
                let next = if r.bool("relay.has_next")? {
                    Some(NextHop::decode(r)?)
                } else {
                    None
                };
                Ok(RelayRequest::Step {
                    session_id,
                    step,
                    pos,
                    input,
                    next,
                })
            }
            2 => {
                let session_id = SessionId::decode(r)?;
                let step = r.u64()?;
                let pos = r.u32()?;
                let tensor = Tensor::decode(r)?;
                check_tensor(&tensor)?;
                check_pos(pos, tensor.n_tokens())?;
                Ok(RelayRequest::Pass {
                    session_id,
                    step,
                    pos,
                    tensor,
                })
            }
            3 => Ok(RelayRequest::Cancel {
                session_id: SessionId::decode(r)?,
                step: r.u64()?,
            }),
            t => Err(WireError::UnknownVariant {
                field: "relay_request.tag",
                value: u64::from(t),
            }),
        }
    }
}

impl Encode for Handoff {
    fn encode(&self, w: &mut Writer) {
        match self {
            Handoff::None => {
                w.u8(0);
            }
            Handoff::Started => {
                w.u8(1);
            }
            Handoff::Failed(e) => {
                w.u8(2);
                e.encode(w);
            }
        }
    }
}

impl Decode for Handoff {
    fn decode(r: &mut Reader<'_>) -> WireResult<Self> {
        match r.u8()? {
            0 => Ok(Handoff::None),
            1 => Ok(Handoff::Started),
            2 => Ok(Handoff::Failed(ErrorMsg::decode(r)?)),
            t => Err(WireError::UnknownVariant {
                field: "handoff.tag",
                value: u64::from(t),
            }),
        }
    }
}

impl Encode for RelayResponse {
    fn encode(&self, w: &mut Writer) {
        match self {
            RelayResponse::Output {
                step,
                tensor,
                handoff,
            } => {
                w.u8(1).u64(*step);
                tensor.encode(w);
                handoff.encode(w);
            }
            RelayResponse::Accepted => {
                w.u8(2);
            }
            RelayResponse::Cancelled { withdrawn } => {
                w.u8(3).bool(*withdrawn);
            }
            RelayResponse::Error(e) => {
                w.u8(255);
                e.encode(w);
            }
        }
    }
}

impl Decode for RelayResponse {
    fn decode(r: &mut Reader<'_>) -> WireResult<Self> {
        match r.u8()? {
            1 => {
                let step = r.u64()?;
                let tensor = Tensor::decode(r)?;
                check_tensor(&tensor)?;
                let handoff = Handoff::decode(r)?;
                Ok(RelayResponse::Output {
                    step,
                    tensor,
                    handoff,
                })
            }
            2 => Ok(RelayResponse::Accepted),
            3 => Ok(RelayResponse::Cancelled {
                withdrawn: r.bool("relay.withdrawn")?,
            }),
            255 => Ok(RelayResponse::Error(ErrorMsg::decode(r)?)),
            t => Err(WireError::UnknownVariant {
                field: "relay_response.tag",
                value: u64::from(t),
            }),
        }
    }
}

impl Message for RelayRequest {
    const MAX_FRAME: usize = MAX_RELAY_FRAME;
}

impl Message for RelayResponse {
    const MAX_FRAME: usize = MAX_RELAY_FRAME;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorCode;
    use crate::tensor::DType;

    fn t() -> Tensor {
        Tensor::from_f32(2, 2, &[1.0, 2.0, 3.0, 4.0]).unwrap()
    }

    fn all_requests() -> Vec<RelayRequest> {
        let next = NextHop {
            peer: PeerKey([9; 32]),
            session_id: SessionId([4; 16]),
            step: 7,
        };
        vec![
            RelayRequest::Step {
                session_id: SessionId([1; 16]),
                step: 3,
                pos: 10,
                input: RelayInput::Tensor(t()),
                next: Some(next),
            },
            RelayRequest::Step {
                session_id: SessionId([1; 16]),
                step: 3,
                pos: 10,
                input: RelayInput::Upstream {
                    peer: PeerKey([2; 32]),
                    n_tokens: 2,
                },
                next: None,
            },
            RelayRequest::Pass {
                session_id: SessionId([1; 16]),
                step: 0,
                pos: 0,
                tensor: t().convert(DType::F16).unwrap(),
            },
            RelayRequest::Cancel {
                session_id: SessionId([1; 16]),
                step: 5,
            },
        ]
    }

    #[test]
    fn requests_round_trip() {
        for r in all_requests() {
            assert_eq!(RelayRequest::from_bytes(&r.to_bytes()), Ok(r));
        }
    }

    #[test]
    fn responses_round_trip() {
        for r in [
            RelayResponse::Output {
                step: 1,
                tensor: t(),
                handoff: Handoff::None,
            },
            RelayResponse::Output {
                step: 1,
                tensor: t(),
                handoff: Handoff::Started,
            },
            RelayResponse::Output {
                step: 1,
                tensor: t(),
                handoff: Handoff::Failed(ErrorMsg::new(ErrorCode::Timeout, "slow")),
            },
            RelayResponse::Accepted,
            RelayResponse::Cancelled { withdrawn: true },
            RelayResponse::Cancelled { withdrawn: false },
            RelayResponse::Error(ErrorMsg::new(ErrorCode::Relay, "x")),
        ] {
            assert_eq!(RelayResponse::from_bytes(&r.to_bytes()), Ok(r));
        }
    }

    #[test]
    fn malformed_rejected() {
        // Zero upstream rows.
        let r = RelayRequest::Step {
            session_id: SessionId([1; 16]),
            step: 0,
            pos: 0,
            input: RelayInput::Upstream {
                peer: PeerKey([2; 32]),
                n_tokens: 0,
            },
            next: None,
        };
        assert!(RelayRequest::from_bytes(&r.to_bytes()).is_err());
        // Position overflow.
        let r = RelayRequest::Step {
            session_id: SessionId([1; 16]),
            step: 0,
            pos: u32::MAX,
            input: RelayInput::Upstream {
                peer: PeerKey([2; 32]),
                n_tokens: 1,
            },
            next: None,
        };
        assert!(RelayRequest::from_bytes(&r.to_bytes()).is_err());
        // A has_next byte other than 0 or 1.
        let mut b = all_requests()[1].to_bytes();
        let last = b.len() - 1;
        b[last] = 2;
        assert!(RelayRequest::from_bytes(&b).is_err());
        // Trailing bytes.
        let mut b = all_requests()[3].to_bytes();
        b.push(0);
        assert!(RelayRequest::from_bytes(&b).is_err());
        // Unknown tags.
        assert!(RelayRequest::from_bytes(&[9]).is_err());
        assert!(RelayResponse::from_bytes(&[9]).is_err());
    }
}
