//! Reaching nodes that cannot be dialed: relaying, hole punching and
//! redialing, on loopback. `tools/nat_testbed.sh` covers real NAT.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use cs_identity::{Keypair, Role, SwarmAuthority};
use cs_net::{
    InboundHandler, Multiaddr, NetConfig, NetHandle, Network, NoHandler, PeerInfo, PrivateSwarm,
    SwarmMode,
};
use cs_proto::announce::{ProviderRecord, SignedProviderRecord};
use cs_proto::session::{SessionRequest, SessionResponse};
use cs_proto::{Backend, LayerRange, ManifestId, SessionId};

struct Echo;

#[async_trait]
impl InboundHandler for Echo {
    async fn session(&self, _peer: PeerInfo, req: SessionRequest) -> SessionResponse {
        match req {
            SessionRequest::Close { session_id } => SessionResponse::Closed { session_id },
            SessionRequest::Open { n_ctx, .. } => SessionResponse::Opened {
                session_id: SessionId([7; 16]),
                n_ctx,
                idle_timeout_ms: 1000,
            },
        }
    }
}

struct Swarm {
    auth: SwarmAuthority,
}

impl Swarm {
    fn new() -> Self {
        Self {
            auth: SwarmAuthority::new(Keypair::from_seed(&[1; 32])),
        }
    }

    fn config(&self, k: &Keypair, role: Role) -> NetConfig {
        let now = cs_net::unix_now();
        let cert = self
            .auth
            .issue(k.public_key(), role, now - 3600, now + 86_400, 1)
            .unwrap();
        let mut c = NetConfig::localhost(SwarmMode::Private(Box::new(PrivateSwarm {
            anchor: self.auth.anchor(),
            cert,
            psk: None,
            revocations: None,
        })));
        c.timeouts.auth = Duration::from_secs(3);
        c.timeouts.redial = Duration::from_secs(1);
        c.timeouts.relay_retry = Duration::from_secs(1);
        c
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn loopback(port: u16) -> Multiaddr {
    format!("/ip4/127.0.0.1/tcp/{port}").parse().unwrap()
}

fn with_peer(a: Multiaddr, n: &NetHandle) -> Multiaddr {
    a.with(libp2p::multiaddr::Protocol::P2p(n.local_peer_id()))
}

fn quic(port: u16) -> Multiaddr {
    format!("/ip4/127.0.0.1/udp/{port}/quic-v1")
        .parse()
        .unwrap()
}

fn is_quic(a: &Multiaddr) -> bool {
    a.iter()
        .any(|p| matches!(p, libp2p::multiaddr::Protocol::QuicV1))
}

/// A member that relays for the others, and its bootstrap address.
async fn relay_node(swarm: &Swarm, seed: u8) -> (NetHandle, Multiaddr) {
    relay_node_at(swarm, seed, loopback(free_port())).await
}

async fn relay_node_at(swarm: &Swarm, seed: u8, addr: Multiaddr) -> (NetHandle, Multiaddr) {
    let k = Keypair::from_seed(&[seed; 32]);
    let mut c = swarm.config(&k, Role::Admin);
    c.enable_quic = is_quic(&addr);
    c.listen = vec![addr.clone()];
    c.relay_server = true;
    // Stands in for a public address: the relay only serves once it has one.
    c.external_addresses = vec![addr.clone()];
    let n = Network::start(&k, c, Arc::new(NoHandler)).await.unwrap();
    n.wait_listen_addrs(Duration::from_secs(5)).await.unwrap();
    let full = with_peer(addr, &n);
    (n, full)
}

async fn node(
    swarm: &Swarm,
    seed: u8,
    role: Role,
    boot: &Multiaddr,
    listen: bool,
    handler: Arc<dyn InboundHandler>,
) -> (NetHandle, Keypair) {
    let k = Keypair::from_seed(&[seed; 32]);
    let mut c = swarm.config(&k, role);
    c.bootstrap = vec![boot.clone()];
    if is_quic(boot) {
        c.enable_quic = true;
        c.listen = vec![quic(0)];
    }
    if !listen {
        c.listen.clear();
    }
    let n = Network::start(&k, c, handler).await.unwrap();
    (n, k)
}

async fn eventually(what: &str, mut check: impl AsyncFnMut() -> bool) {
    for _ in 0..300 {
        if check().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for {what}");
}

fn record(k: &Keypair, swarm: cs_proto::SwarmId) -> SignedProviderRecord {
    let now = cs_net::unix_now();
    SignedProviderRecord::sign(
        ProviderRecord {
            swarm_id: swarm,
            peer: k.public_key().to_peer_key(),
            manifest_id: ManifestId([3; 32]),
            layers: LayerRange::new(0, 8).unwrap(),
            backend: Backend::Cpu,
            throughput_tps: 5.0,
            free_sessions: 2,
            max_sessions: 2,
            n_ctx_max: 512,
            issued_at: now,
            expires_at: now + 600,
            seq: 1,
        },
        k.signing_key(),
    )
    .unwrap()
}

fn open_req() -> SessionRequest {
    SessionRequest::Open {
        manifest_id: ManifestId([3; 32]),
        layers: LayerRange::new(0, 8).unwrap(),
        n_ctx: 64,
        dtype: cs_proto::DType::F32,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nodes_that_cannot_be_dialed_talk_through_a_relay() {
    let swarm = Swarm::new();
    let (relay, boot) = relay_node(&swarm, 2).await;
    // Neither listens, so there is nothing to dial and nothing to punch to.
    let (a, ka) = node(&swarm, 3, Role::Provider, &boot, false, Arc::new(Echo)).await;
    eventually("a relay slot", async || {
        a.reachability().await.unwrap().relays == vec![relay.local_peer_id()]
    })
    .await;
    a.set_local_records(vec![record(&ka, a.swarm_id())])
        .await
        .unwrap();
    let (c, _) = node(&swarm, 4, Role::Consumer, &boot, false, Arc::new(NoHandler)).await;
    c.ready(relay.local_peer_id()).await.unwrap();
    // Found through the DHT and reached through the relay.
    let mut found = Vec::new();
    eventually("the provider's record", async || {
        found = c.find_records(ManifestId([3; 32])).await;
        !found.is_empty()
    })
    .await;
    assert_eq!(found[0].peer_id, a.local_peer_id());
    // The relay's address says nothing about the provider's network.
    assert_eq!(found[0].ip_prefix, None);
    let r = c.session(a.local_peer_id(), open_req()).await.unwrap();
    assert!(matches!(r, SessionResponse::Opened { n_ctx: 64, .. }));
    let p = c.paths(a.local_peer_id()).await.unwrap();
    assert!(p.relayed > 0 && p.direct == 0, "{p:?}");
    for n in [a, c, relay] {
        n.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_direct_connection_replaces_the_relayed_one() {
    let swarm = Swarm::new();
    // QUIC, which real nodes punch holes with. Over TCP on loopback this never
    // got a direct connection on Windows; the NAT testbed covers TCP punching
    // on Linux.
    let port = std::net::UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let (relay, boot) = relay_node_at(&swarm, 2, quic(port)).await;
    let (a, _) = node(&swarm, 3, Role::Provider, &boot, true, Arc::new(Echo)).await;
    eventually("a relay slot", async || {
        !a.reachability().await.unwrap().relays.is_empty()
    })
    .await;
    let (c, _) = node(&swarm, 4, Role::Consumer, &boot, true, Arc::new(NoHandler)).await;
    c.ready(relay.local_peer_id()).await.unwrap();
    // The consumer knows no address of the provider but the relayed one.
    c.ready(a.local_peer_id()).await.unwrap();
    let r = c.session(a.local_peer_id(), open_req()).await.unwrap();
    assert!(matches!(r, SessionResponse::Opened { .. }));
    eventually("only direct connections", async || {
        let p = c.paths(a.local_peer_id()).await.unwrap();
        p.direct > 0 && p.relayed == 0
    })
    .await;
    // Nothing was lost on the way: the peers are still members to each other.
    let r = c.session(a.local_peer_id(), open_req()).await.unwrap();
    assert!(matches!(r, SessionResponse::Opened { .. }));
    for n in [a, c, relay] {
        n.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_relay_serves_only_members() {
    let swarm = Swarm::new();
    let (relay, boot) = relay_node(&swarm, 2).await;
    // A node without membership asks for a slot as soon as it connects.
    let mut cfg = NetConfig::localhost(SwarmMode::Public);
    cfg.relays = vec![boot.clone()];
    cfg.timeouts.relay_retry = Duration::from_millis(200);
    let k = Keypair::from_seed(&[5; 32]);
    let outsider = Network::start(&k, cfg, Arc::new(NoHandler)).await.unwrap();
    eventually("a connection", async || {
        !outsider.ready_peers().await.unwrap().is_empty()
    })
    .await;
    for _ in 0..20 {
        assert!(outsider.reachability().await.unwrap().relays.is_empty());
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    outsider.shutdown().await;
    relay.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bootstrap_peer_that_starts_later_is_found() {
    let swarm = Swarm::new();
    let k = Keypair::from_seed(&[2; 32]);
    let addr = loopback(free_port());
    let id = cs_net::libp2p_keypair(&k).unwrap().public().to_peer_id();
    let boot = addr.clone().with(libp2p::multiaddr::Protocol::P2p(id));
    let (a, _) = node(&swarm, 3, Role::Provider, &boot, true, Arc::new(Echo)).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut c = swarm.config(&k, Role::Admin);
    c.listen = vec![addr];
    let late = Network::start(&k, c, Arc::new(NoHandler)).await.unwrap();
    eventually("the late bootstrap peer", async || {
        a.ready_peers().await.unwrap().iter().any(|(p, _)| *p == id)
    })
    .await;
    a.shutdown().await;
    late.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_peer_still_being_dialed_can_be_waited_for() {
    let swarm = Swarm::new();
    let (relay, boot) = relay_node(&swarm, 2).await;
    // Listening makes the second dial reuse the first one's port, which
    // Windows and macOS refuse. That must not fail the wait.
    let (a, _) = node(&swarm, 3, Role::Provider, &boot, true, Arc::new(Echo)).await;
    a.ready(relay.local_peer_id()).await.unwrap();
    a.shutdown().await;
    relay.shutdown().await;
}
