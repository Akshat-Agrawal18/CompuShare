//! CompuShare v2 networking.
//!
//! One libp2p swarm per node: QUIC with a TCP fallback (TCP only when a pnet
//! pre-shared key is configured, because pnet cannot wrap QUIC), Noise,
//! Yamux, identify, ping, Kademlia, circuit relay with DCUtR hole punching,
//! AutoNAT and connection limits.
//!
//! Nodes behind NAT reserve a slot on a relay (a bootstrap peer or another
//! reachable member), are dialed there, and hole punch a direct connection;
//! when punching fails the traffic stays on the relay.
//!
//! CompuShare protocols run over `request_response` with [`codec::FramedCodec`],
//! which applies the `cs-proto` frame limits before allocating:
//!
//! - `/compushare/2/auth`: membership handshake in private swarms
//!   ([`auth`]). Until it succeeds a peer gets `Unauthorized` on every other
//!   protocol and is never added to the routing table; peers that fail it are
//!   disconnected and blocked for a while.
//! - `/compushare/2/session`, `/compushare/2/forward`, `/compushare/2/relay`,
//!   `/compushare/2/chunk`: handled by an [`InboundHandler`] supplied by the
//!   node.
//! - `/compushare/2/announce`: signed provider records ([`records`]),
//!   discovered through Kademlia provider announcements under keys derived
//!   from the swarm, manifest id and layer range.
//!
//! [`Network::start`] spawns the swarm task and returns a [`NetHandle`].

#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

pub mod auth;
mod behaviour;
pub mod codec;
pub mod config;
mod direct;
mod gate;
pub mod keys;
pub mod ratelimit;
mod reach;
pub mod records;
mod service;

pub use auth::{AuthHello, AuthRequest, AuthResponse, Gate};
pub use config::{NetConfig, NetLimits, NetTimeouts, PrivateSwarm, RateLimits, SwarmMode};
pub use keys::{key_from_peer_id, libp2p_keypair, peer_id_from_key};
pub use libp2p::{Multiaddr, PeerId};
pub use records::{RecordBook, RecordInfo, ip_prefix, manifest_key, public_swarm_id, range_key};
pub use service::{
    InboundHandler, NetEvent, NetHandle, Network, NoHandler, PeerInfo, PeerPaths, Reachability,
};

/// Networking errors.
#[derive(Debug, thiserror::Error)]
pub enum NetError {
    /// The swarm could not be built or could not listen.
    #[error("transport setup: {0}")]
    Setup(String),
    /// A key could not be converted.
    #[error("key: {0}")]
    Key(String),
    /// A multiaddr is malformed or lacks a peer id.
    #[error("address: {0}")]
    Address(String),
    /// Dialing failed.
    #[error("dial {peer}: {reason}")]
    Dial {
        /// Peer (or address) dialed.
        peer: String,
        /// Why.
        reason: String,
    },
    /// The peer is not a swarm member (or refused us).
    #[error("peer {0} is not an authenticated swarm member")]
    Unauthorized(PeerId),
    /// The request failed on the wire (timeout, stream closed, codec).
    #[error("request to {peer} failed: {reason}")]
    Request {
        /// Peer.
        peer: PeerId,
        /// Why.
        reason: String,
    },
    /// The request timed out.
    #[error("request to {0} timed out")]
    Timeout(PeerId),
    /// The network task has stopped.
    #[error("network task stopped")]
    Stopped,
}

/// Current Unix time in seconds (0 if the clock is before 1970).
pub fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}
