//! The composed libp2p behaviour and swarm construction.

use std::error::Error;
use std::time::Duration;

use cs_proto::announce::{AnnounceRequest, AnnounceResponse};
use cs_proto::chunk::{ChunkRequest, ChunkResponse};
use cs_proto::forward::{ForwardRequest, ForwardResponse};
use cs_proto::relay::{RelayRequest, RelayResponse};
use cs_proto::session::{SessionRequest, SessionResponse};
use libp2p::core::upgrade::Version;
use libp2p::kad::store::{MemoryStore, MemoryStoreConfig};
use libp2p::pnet::PnetConfig;
use libp2p::request_response::{self as rr, ProtocolSupport};
use libp2p::swarm::NetworkBehaviour;
use libp2p::swarm::behaviour::toggle::Toggle;
use libp2p::{
    StreamProtocol, Swarm, SwarmBuilder, Transport, allow_block_list, autonat, connection_limits,
    dcutr, identify, identity, kad, noise, ping, relay, tcp, yamux,
};

use crate::NetError;
use crate::auth::{self, AuthRequest, AuthResponse};
use crate::codec::FramedCodec;
use crate::config::{NetConfig, SwarmMode};
use crate::direct::DirectOnly;
use crate::gate::Gated;
use crate::records::public_swarm_id;

/// Identify protocol version string.
pub(crate) const IDENTIFY_PROTOCOL: &str = "/compushare/2/id";
/// Provider announcements expire after this long unless republished.
pub(crate) const PROVIDER_TTL: Duration = Duration::from_secs(600);
/// Kademlia republishes provider announcements this often.
pub(crate) const PROVIDER_REPUBLISH: Duration = Duration::from_secs(240);

type Rr<Req, Resp> = rr::Behaviour<FramedCodec<Req, Resp>>;

#[derive(NetworkBehaviour)]
pub(crate) struct Behaviour {
    pub limits: connection_limits::Behaviour,
    pub blocked: allow_block_list::Behaviour<allow_block_list::BlockedPeers>,
    pub identify: identify::Behaviour,
    pub ping: ping::Behaviour,
    pub kad: Gated<kad::Behaviour<MemoryStore>>,
    pub relay_client: relay::client::Behaviour,
    /// Gated like the request protocols: in a private swarm only members
    /// can reserve a slot or open a circuit.
    pub relay_server: Toggle<Gated<DirectOnly<relay::Behaviour>>>,
    pub dcutr: dcutr::Behaviour,
    pub autonat: autonat::Behaviour,
    // Gated: in a private swarm these refuse inbound streams from a peer
    // until its certificate was verified (see `gate.rs`). They come before
    // `auth` so that a gate opened while handling an auth request is
    // delivered before the auth response is.
    pub session: Gated<Rr<SessionRequest, SessionResponse>>,
    pub forward: Gated<Rr<ForwardRequest, ForwardResponse>>,
    pub relay: Gated<Rr<RelayRequest, RelayResponse>>,
    pub chunk: Gated<Rr<ChunkRequest, ChunkResponse>>,
    pub announce: Gated<Rr<AnnounceRequest, AnnounceResponse>>,
    pub auth: Rr<AuthRequest, AuthResponse>,
}

/// What this node offers as a relay. Circuits carry model traffic until (or
/// instead of) a direct connection, so the library's defaults (128 KiB and
/// two minutes per circuit) would break every session.
fn relay_config(public: bool) -> relay::Config {
    let mut c = relay::Config::default();
    if public {
        // Strangers: bounded, but enough for a session's hidden states.
        c.max_circuits = 64;
        c.max_circuits_per_peer = 8;
        c.max_circuit_duration = Duration::from_secs(3600);
        c.max_circuit_bytes = 512 * 1024 * 1024;
    } else {
        // Members of the same swarm.
        c.max_circuits = 512;
        c.max_circuits_per_peer = 64;
        c.max_circuit_duration = Duration::from_secs(24 * 3600);
        c.max_circuit_bytes = 0; // unlimited
    }
    c
}

/// Inbound auth streams per connection. One is enough for the handshake;
/// the cap bounds what an unauthenticated peer can make us buffer
/// (`MAX_AUTH_FRAME` each).
const AUTH_STREAMS: usize = 2;

fn rr_behaviour<Req, Resp>(proto: &'static str, timeout: Duration, streams: usize) -> Rr<Req, Resp>
where
    Req: cs_proto::frame::Message + Send + 'static,
    Resp: cs_proto::frame::Message + Send + 'static,
{
    rr::Behaviour::new(
        [(StreamProtocol::new(proto), ProtocolSupport::Full)],
        rr::Config::default()
            .with_request_timeout(timeout)
            .with_max_concurrent_streams(streams),
    )
}

/// Kademlia protocol name: separate DHTs per swarm, so a private swarm's
/// records never mix with the public network's.
pub(crate) fn kad_protocol(cfg: &NetConfig) -> Result<StreamProtocol, NetError> {
    let id = match &cfg.mode {
        SwarmMode::Public => public_swarm_id(),
        SwarmMode::Private(p) => p.anchor.swarm_id(),
    };
    StreamProtocol::try_from_owned(format!("/compushare/2/kad/{}", &id.to_hex()[..16]))
        .map_err(|e| NetError::Setup(e.to_string()))
}

impl Behaviour {
    fn new(
        key: &identity::Keypair,
        relay_client: relay::client::Behaviour,
        cfg: &NetConfig,
    ) -> Result<Self, Box<dyn Error + Send + Sync>> {
        let peer_id = key.public().to_peer_id();
        let l = &cfg.limits;
        let t = &cfg.timeouts;
        let limits = connection_limits::ConnectionLimits::default()
            .with_max_established(Some(l.max_established))
            .with_max_established_per_peer(Some(l.max_established_per_peer))
            .with_max_pending_incoming(Some(l.max_pending_incoming))
            .with_max_pending_outgoing(Some(l.max_pending_outgoing));

        let identify = identify::Behaviour::new(
            identify::Config::new(IDENTIFY_PROTOCOL.into(), key.public())
                .with_agent_version(format!("compushare/{}", env!("CARGO_PKG_VERSION")))
                // A relay reservation adds an address after the peers that
                // will hand it out have already asked.
                .with_push_listen_addr_updates(true),
        );

        let mut kc = kad::Config::new(kad_protocol(cfg)?);
        // Peers enter the routing table only after the membership check
        // (private) or identify (public); never just because they connected.
        kc.set_kbucket_inserts(kad::BucketInserts::Manual);
        // Inbound ADD_PROVIDER / PUT_VALUE are surfaced to the service, which
        // stores provider announcements from members only and ignores values.
        kc.set_record_filtering(kad::StoreInserts::FilterBoth);
        kc.set_provider_record_ttl(Some(PROVIDER_TTL));
        kc.set_provider_publication_interval(Some(PROVIDER_REPUBLISH));
        kc.set_record_ttl(Some(PROVIDER_TTL));
        kc.set_query_timeout(t.kad_query);
        kc.set_max_packet_size(64 * 1024);
        let store = MemoryStore::with_config(
            peer_id,
            MemoryStoreConfig {
                max_records: 256,
                max_value_bytes: 4096,
                max_providers_per_key: 64,
                max_provided_keys: 1024,
            },
        );
        let mut kad = kad::Behaviour::with_config(peer_id, store, kc);
        kad.set_mode(match cfg.kad_server {
            Some(true) => Some(kad::Mode::Server),
            Some(false) => Some(kad::Mode::Client),
            None => None,
        });

        let open = matches!(cfg.mode, SwarmMode::Public);
        let relay_server = Toggle::from(cfg.relay_server.then(|| {
            let server = relay::Behaviour::new(peer_id, relay_config(open));
            Gated::new(DirectOnly(server), open)
        }));

        Ok(Self {
            limits: connection_limits::Behaviour::new(limits),
            blocked: allow_block_list::Behaviour::default(),
            identify,
            ping: ping::Behaviour::new(ping::Config::new()),
            kad: Gated::new(kad, open),
            relay_client,
            relay_server,
            dcutr: dcutr::Behaviour::new(peer_id),
            autonat: autonat::Behaviour::new(peer_id, autonat::Config::default()),
            session: Gated::new(
                rr_behaviour(cs_proto::session::PROTOCOL, t.session, 64),
                open,
            ),
            forward: Gated::new(
                rr_behaviour(cs_proto::forward::PROTOCOL, t.forward, 256),
                open,
            ),
            relay: Gated::new(rr_behaviour(cs_proto::relay::PROTOCOL, t.relay, 256), open),
            chunk: Gated::new(rr_behaviour(cs_proto::chunk::PROTOCOL, t.chunk, 64), open),
            announce: Gated::new(
                rr_behaviour(cs_proto::announce::PROTOCOL, t.announce, 32),
                open,
            ),
            auth: rr_behaviour(auth::PROTOCOL, t.auth, AUTH_STREAMS),
        })
    }
}

fn setup<E: std::fmt::Display>(e: E) -> NetError {
    NetError::Setup(e.to_string())
}

/// Build the swarm: TCP (+ pnet when a PSK is configured) or TCP + QUIC,
/// DNS, Noise, Yamux and the relay client transport.
pub(crate) fn build_swarm(
    key: identity::Keypair,
    cfg: &NetConfig,
) -> Result<Swarm<Behaviour>, NetError> {
    let idle = cfg.timeouts.idle_connection;
    let tcp_cfg = || tcp::Config::default().nodelay(true);
    let psk = match &cfg.mode {
        SwarmMode::Private(p) => p
            .psk
            .as_ref()
            .map(|k| libp2p::pnet::PreSharedKey::new(*k.as_bytes())),
        SwarmMode::Public => None,
    };
    let behaviour =
        |k: &identity::Keypair, rc: relay::client::Behaviour| Behaviour::new(k, rc, cfg);

    if let Some(psk) = psk {
        let swarm = SwarmBuilder::with_existing_identity(key)
            .with_tokio()
            .with_other_transport(|k| -> Result<_, Box<dyn Error + Send + Sync>> {
                let noise = noise::Config::new(k)?;
                Ok(tcp::tokio::Transport::new(tcp_cfg())
                    .and_then(move |socket, _| PnetConfig::new(psk).handshake(socket))
                    .upgrade(Version::V1Lazy)
                    .authenticate(noise)
                    .multiplex(yamux::Config::default()))
            })
            .map_err(setup)?
            .with_dns()
            .map_err(setup)?
            .with_relay_client(noise::Config::new, yamux::Config::default)
            .map_err(setup)?
            .with_behaviour(behaviour)
            .map_err(setup)?
            .with_swarm_config(|c| c.with_idle_connection_timeout(idle))
            .build();
        return Ok(swarm);
    }

    let builder = SwarmBuilder::with_existing_identity(key)
        .with_tokio()
        .with_tcp(tcp_cfg(), noise::Config::new, yamux::Config::default)
        .map_err(setup)?;
    if cfg.enable_quic {
        Ok(builder
            .with_quic()
            .with_dns()
            .map_err(setup)?
            .with_relay_client(noise::Config::new, yamux::Config::default)
            .map_err(setup)?
            .with_behaviour(behaviour)
            .map_err(setup)?
            .with_swarm_config(|c| c.with_idle_connection_timeout(idle))
            .build())
    } else {
        Ok(builder
            .with_dns()
            .map_err(setup)?
            .with_relay_client(noise::Config::new, yamux::Config::default)
            .map_err(setup)?
            .with_behaviour(behaviour)
            .map_err(setup)?
            .with_swarm_config(|c| c.with_idle_connection_timeout(idle))
            .build())
    }
}
