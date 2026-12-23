//! Network configuration.

use std::time::Duration;

use cs_identity::{PreSharedKey, SignedCert, SignedRevocationList, TrustAnchor};
use libp2p::Multiaddr;

use crate::ratelimit::Rate;

/// Which network the node joins.
#[derive(Debug, Clone)]
pub enum SwarmMode {
    /// The open public network: no membership, anyone may connect.
    Public,
    /// A private swarm: only certificate holders may talk to this node.
    Private(Box<PrivateSwarm>),
}

/// Private swarm credentials.
#[derive(Debug, Clone)]
pub struct PrivateSwarm {
    /// The swarm authority's public key.
    pub anchor: TrustAnchor,
    /// This node's membership certificate.
    pub cert: SignedCert,
    /// Optional pnet key. When set, every connection is wrapped in pnet and
    /// QUIC is disabled (pnet only works over stream transports).
    pub psk: Option<PreSharedKey>,
    /// The newest revocation list known.
    pub revocations: Option<SignedRevocationList>,
}

/// Connection and concurrency limits.
#[derive(Debug, Clone)]
pub struct NetLimits {
    /// Established connections in total.
    pub max_established: u32,
    /// Established connections per peer.
    pub max_established_per_peer: u32,
    /// Pending incoming connections (handshakes in progress).
    pub max_pending_incoming: u32,
    /// Pending outgoing connections.
    pub max_pending_outgoing: u32,
    /// Inbound requests handled concurrently across all peers.
    pub max_inbound_in_flight: usize,
    /// Connections from peers whose certificate is not verified yet
    /// (private swarm). Beyond this, new unverified connections are closed.
    pub max_unverified_connections: usize,
    /// Per-peer request rates.
    pub rates: RateLimits,
}

/// Per-peer, per-protocol request rates.
#[derive(Debug, Clone, Copy)]
pub struct RateLimits {
    /// `/compushare/2/auth`.
    pub auth: Rate,
    /// `/compushare/2/session`.
    pub session: Rate,
    /// `/compushare/2/forward`.
    pub forward: Rate,
    /// `/compushare/2/relay` (steps, hand-offs and cancels together).
    pub relay: Rate,
    /// `/compushare/2/chunk`.
    pub chunk: Rate,
    /// Bytes of model data served to one peer over `/compushare/2/chunk`.
    pub chunk_bytes: Rate,
    /// `/compushare/2/announce`.
    pub announce: Rate,
}

impl Default for RateLimits {
    fn default() -> Self {
        Self {
            auth: Rate::new(1.0, 5.0),
            session: Rate::new(5.0, 20.0),
            forward: Rate::new(200.0, 400.0),
            // A relayed step costs a step and a cancel at most from the
            // consumer, and one hand-off from the previous provider.
            relay: Rate::new(400.0, 800.0),
            chunk: Rate::new(200.0, 400.0),
            // 64 MiB/s with a 256 MiB burst per peer.
            chunk_bytes: Rate::new(64.0 * 1024.0 * 1024.0, 256.0 * 1024.0 * 1024.0),
            announce: Rate::new(2.0, 10.0),
        }
    }
}

impl Default for NetLimits {
    fn default() -> Self {
        Self {
            max_established: 512,
            max_established_per_peer: 4,
            max_pending_incoming: 64,
            max_pending_outgoing: 64,
            max_inbound_in_flight: 256,
            max_unverified_connections: 64,
            rates: RateLimits::default(),
        }
    }
}

/// Request timeouts.
#[derive(Debug, Clone)]
pub struct NetTimeouts {
    /// Membership handshake (also the time an unauthenticated peer may stay
    /// connected).
    pub auth: Duration,
    /// Session open and close.
    pub session: Duration,
    /// One forward step (prefill of a long prompt on a CPU can be slow).
    pub forward: Duration,
    /// One relayed step: it waits for every hop before it, so it may take
    /// several forward steps' time.
    pub relay: Duration,
    /// One chunk.
    pub chunk: Duration,
    /// Announce query or push.
    pub announce: Duration,
    /// Kademlia queries.
    pub kad_query: Duration,
    /// Idle connections are closed after this.
    pub idle_connection: Duration,
    /// Dial attempts.
    pub dial: Duration,
    /// How long requests wait for hole punching to replace a relayed
    /// connection with a direct one, before using the relayed one.
    pub punch: Duration,
    /// How often dropped bootstrap and relay peers are redialed.
    pub redial: Duration,
    /// First wait before asking a relay again after it refused or dropped a
    /// reservation (doubles up to ten minutes).
    pub relay_retry: Duration,
}

impl Default for NetTimeouts {
    fn default() -> Self {
        Self {
            auth: Duration::from_secs(10),
            session: Duration::from_secs(30),
            forward: Duration::from_secs(120),
            relay: Duration::from_secs(600),
            chunk: Duration::from_secs(60),
            announce: Duration::from_secs(10),
            kad_query: Duration::from_secs(15),
            idle_connection: Duration::from_secs(120),
            dial: Duration::from_secs(20),
            punch: Duration::from_secs(3),
            redial: Duration::from_secs(30),
            relay_retry: Duration::from_secs(15),
        }
    }
}

/// Everything [`crate::Network::start`] needs besides the node key.
#[derive(Debug, Clone)]
pub struct NetConfig {
    /// Addresses to listen on.
    pub listen: Vec<Multiaddr>,
    /// Peers to dial at start (with `/p2p/<peer id>`).
    pub bootstrap: Vec<Multiaddr>,
    /// Relays to reserve a circuit on (with `/p2p/<peer id>`). A
    /// reservation on these is kept whether or not this node is reachable.
    pub relays: Vec<Multiaddr>,
    /// When this node has no public address, also reserve a circuit on a
    /// bootstrap peer or another reachable peer that relays, so others can
    /// reach it.
    pub auto_relay: bool,
    /// Public addresses of this node (for a port forward or a server), so
    /// it need not wait for AutoNAT to find them.
    pub external_addresses: Vec<Multiaddr>,
    /// Public network or private swarm.
    pub mode: SwarmMode,
    /// Use QUIC in addition to TCP (ignored with a pnet key).
    pub enable_quic: bool,
    /// Act as a relay for others. It only takes effect once this node has
    /// a public address. In a private swarm only members can use it.
    pub relay_server: bool,
    /// Force Kademlia server mode. `None` lets the node switch to server
    /// mode once AutoNAT confirms a public address. Private swarms default
    /// to server mode because members are trusted and often on one LAN.
    pub kad_server: Option<bool>,
    /// Limits.
    pub limits: NetLimits,
    /// Timeouts.
    pub timeouts: NetTimeouts,
    /// Allowed clock skew for certificates.
    pub cert_skew_secs: u64,
    /// How long a peer that failed the membership check stays blocked.
    pub reject_block: Duration,
}

impl NetConfig {
    /// Defaults: listen on all interfaces on random ports.
    pub fn new(mode: SwarmMode) -> Self {
        let listen = vec![
            "/ip4/0.0.0.0/udp/0/quic-v1".parse(),
            "/ip4/0.0.0.0/tcp/0".parse(),
            "/ip6/::/udp/0/quic-v1".parse(),
            "/ip6/::/tcp/0".parse(),
        ]
        .into_iter()
        .filter_map(Result::ok)
        .collect();
        // Members of a private swarm help each other: they serve the DHT and
        // relay for those behind NAT. On the public network both are opt-in
        // or decided by reachability.
        let private = matches!(mode, SwarmMode::Private(_));
        let kad_server = private.then_some(true);
        Self {
            listen,
            bootstrap: Vec::new(),
            relays: Vec::new(),
            auto_relay: true,
            external_addresses: Vec::new(),
            mode,
            enable_quic: true,
            relay_server: private,
            kad_server,
            limits: NetLimits::default(),
            timeouts: NetTimeouts::default(),
            cert_skew_secs: 300,
            reject_block: Duration::from_secs(600),
        }
    }

    /// Defaults for tests on one machine: loopback TCP only, forced
    /// Kademlia server mode, no relaying.
    pub fn localhost(mode: SwarmMode) -> Self {
        let mut c = Self::new(mode);
        c.listen = "/ip4/127.0.0.1/tcp/0".parse().into_iter().collect();
        c.enable_quic = false;
        c.kad_server = Some(true);
        c.relay_server = false;
        c
    }

    /// Whether this is a private swarm.
    pub fn is_private(&self) -> bool {
        matches!(self.mode, SwarmMode::Private(_))
    }
}
