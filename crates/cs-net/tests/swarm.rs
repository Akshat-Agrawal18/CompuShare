//! Several nodes in one process on loopback: membership gating, revocation,
//! record discovery and request round trips.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use cs_identity::{Keypair, PreSharedKey, RevocationList, Role, SwarmAuthority};
use cs_net::{
    InboundHandler, Multiaddr, NetConfig, NetEvent, NetHandle, Network, NoHandler, PeerInfo,
    PrivateSwarm, SwarmMode,
};
use cs_proto::announce::{ProviderRecord, SignedProviderRecord};
use cs_proto::session::{SessionRequest, SessionResponse};
use cs_proto::{Backend, LayerRange, ManifestId, SessionId};

fn now() -> u64 {
    cs_net::unix_now()
}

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

fn private(
    auth: &SwarmAuthority,
    k: &Keypair,
    role: Role,
    serial: u64,
    psk: Option<PreSharedKey>,
) -> SwarmMode {
    let cert = auth
        .issue(k.public_key(), role, now() - 3600, now() + 86_400, serial)
        .unwrap();
    SwarmMode::Private(Box::new(PrivateSwarm {
        anchor: auth.anchor(),
        cert,
        psk,
        revocations: None,
    }))
}

async fn start(
    k: &Keypair,
    mode: SwarmMode,
    boot: Vec<Multiaddr>,
    h: Arc<dyn InboundHandler>,
) -> (NetHandle, Multiaddr) {
    let mut cfg = NetConfig::localhost(mode);
    cfg.bootstrap = boot;
    cfg.timeouts.auth = Duration::from_secs(3);
    let n = Network::start(k, cfg, h).await.unwrap();
    let a = n.wait_listen_addrs(Duration::from_secs(5)).await.unwrap()[0].clone();
    let full = a.with(libp2p::multiaddr::Protocol::P2p(n.local_peer_id()));
    (n, full)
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

async fn private_swarm(psk: Option<PreSharedKey>) {
    let auth = SwarmAuthority::new(Keypair::from_seed(&[1; 32]));
    let (ka, kb, kc) = (
        Keypair::from_seed(&[2; 32]),
        Keypair::from_seed(&[3; 32]),
        Keypair::from_seed(&[4; 32]),
    );
    let (a, a_addr) = start(
        &ka,
        private(&auth, &ka, Role::Provider, 1, psk.clone()),
        vec![],
        Arc::new(Echo),
    )
    .await;
    let (b, _) = start(
        &kb,
        private(&auth, &kb, Role::Consumer, 2, psk.clone()),
        vec![a_addr.clone()],
        Arc::new(NoHandler),
    )
    .await;
    b.ready(a.local_peer_id()).await.unwrap();
    // Session round trip.
    let r = b.session(a.local_peer_id(), open_req()).await.unwrap();
    assert!(matches!(r, SessionResponse::Opened { n_ctx: 64, .. }));
    // Record discovery: provider publishes, consumer finds via DHT + query.
    a.set_local_records(vec![record(&ka, a.swarm_id())])
        .await
        .unwrap();
    let found = b.find_records(ManifestId([3; 32])).await;
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].peer_id, a.local_peer_id());
    assert!(found[0].ip_prefix.as_deref() == Some("127.0.0.0/24"));
    // A consumer's records are ignored (role cannot provide).
    b.set_local_records(vec![record(&kb, b.swarm_id())])
        .await
        .unwrap();
    // Non-member from another swarm is refused by both.
    let other = SwarmAuthority::new(Keypair::from_seed(&[9; 32]));
    let mode_c = private(&other, &kc, Role::Admin, 1, psk.clone());
    let (c, _) = start(&kc, mode_c, vec![], Arc::new(NoHandler)).await;
    c.add_address(a.local_peer_id(), a_addr.clone())
        .await
        .unwrap();
    assert!(c.ready(a.local_peer_id()).await.is_err());
    assert!(c.session(a.local_peer_id(), open_req()).await.is_err());
    let peers = a.ready_peers().await.unwrap();
    assert!(peers.iter().all(|(p, _)| *p != c.local_peer_id()));
    assert!(
        a.records(None).await.unwrap().is_empty(),
        "consumer records must be ignored"
    );
    for n in [a, b, c] {
        n.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn private_swarm_gates_members() {
    private_swarm(None).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn private_swarm_with_pnet() {
    private_swarm(Some(PreSharedKey::from_bytes([5; 32]))).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cert_for_other_key_is_rejected() {
    // A node presents a valid certificate issued to someone else.
    let auth = SwarmAuthority::new(Keypair::from_seed(&[1; 32]));
    let (ka, kb, thief) = (
        Keypair::from_seed(&[2; 32]),
        Keypair::from_seed(&[3; 32]),
        Keypair::from_seed(&[6; 32]),
    );
    let (a, a_addr) = start(
        &ka,
        private(&auth, &ka, Role::Provider, 1, None),
        vec![],
        Arc::new(Echo),
    )
    .await;
    let stolen = auth
        .issue(
            kb.public_key(),
            Role::Provider,
            now() - 3600,
            now() + 86_400,
            2,
        )
        .unwrap();
    let mode = SwarmMode::Private(Box::new(PrivateSwarm {
        anchor: auth.anchor(),
        cert: stolen,
        psk: None,
        revocations: None,
    }));
    let mut ev = a.subscribe();
    let (t, _) = start(&thief, mode, vec![a_addr], Arc::new(NoHandler)).await;
    assert!(t.ready(a.local_peer_id()).await.is_err());
    let rejected = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(NetEvent::PeerRejected { peer, .. }) = ev.recv().await {
                return peer;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(rejected, t.local_peer_id());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn revocation_spreads_and_disconnects() {
    let auth = SwarmAuthority::new(Keypair::from_seed(&[1; 32]));
    let (ka, kb, kc) = (
        Keypair::from_seed(&[2; 32]),
        Keypair::from_seed(&[3; 32]),
        Keypair::from_seed(&[4; 32]),
    );
    let (a, a_addr) = start(
        &ka,
        private(&auth, &ka, Role::Provider, 1, None),
        vec![],
        Arc::new(Echo),
    )
    .await;
    let (b, _) = start(
        &kb,
        private(&auth, &kb, Role::Consumer, 2, None),
        vec![a_addr.clone()],
        Arc::new(NoHandler),
    )
    .await;
    b.ready(a.local_peer_id()).await.unwrap();
    // The admin revokes serial 2 and a third member brings the list along.
    let rl = RevocationList::new(auth.swarm_id(), 1, cs_net::unix_now(), vec![2], vec![]).unwrap();
    let srl = auth.sign_revocations(rl).unwrap();
    let cert_c = auth
        .issue(
            kc.public_key(),
            Role::Admin,
            now() - 3600,
            now() + 86_400,
            3,
        )
        .unwrap();
    let mode_c = SwarmMode::Private(Box::new(PrivateSwarm {
        anchor: auth.anchor(),
        cert: cert_c,
        psk: None,
        revocations: Some(srl),
    }));
    let mut ev = a.subscribe();
    let (c, _) = start(&kc, mode_c, vec![a_addr], Arc::new(NoHandler)).await;
    c.ready(a.local_peer_id()).await.unwrap();
    let updated = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(NetEvent::RevocationsUpdated(_)) = ev.recv().await {
                return true;
            }
        }
    })
    .await
    .unwrap();
    assert!(updated);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let peers = a.ready_peers().await.unwrap();
    assert!(
        peers.iter().all(|(p, _)| *p != b.local_peer_id()),
        "revoked member still ready"
    );
    assert!(b.session(a.local_peer_id(), open_req()).await.is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn public_mode_needs_no_cert() {
    let (ka, kb) = (Keypair::from_seed(&[2; 32]), Keypair::from_seed(&[3; 32]));
    let (a, a_addr) = start(&ka, SwarmMode::Public, vec![], Arc::new(Echo)).await;
    let (b, _) = start(&kb, SwarmMode::Public, vec![a_addr], Arc::new(NoHandler)).await;
    let r = b.session(a.local_peer_id(), open_req()).await.unwrap();
    assert!(matches!(r, SessionResponse::Opened { .. }));
    a.set_local_records(vec![record(&ka, a.swarm_id())])
        .await
        .unwrap();
    assert_eq!(b.find_records(ManifestId([3; 32])).await.len(), 1);
}

async fn rejected_within(
    ev: &mut tokio::sync::broadcast::Receiver<NetEvent>,
    who: cs_net::PeerId,
) -> bool {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match ev.recv().await {
                Ok(NetEvent::PeerRejected { peer, .. }) if peer == who => return,
                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(_) => std::future::pending::<()>().await,
            }
        }
    })
    .await
    .is_ok()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn non_member_is_rejected_on_both_sides() {
    // Both sides send their hello at once; whichever verdict lands first
    // must not cut the connection before the other side has reached its
    // own verdict. Repeat to give the race a chance to show.
    let auth = SwarmAuthority::new(Keypair::from_seed(&[1; 32]));
    let other = SwarmAuthority::new(Keypair::from_seed(&[9; 32]));
    for i in 0..8u8 {
        let (ka, kc) = (
            Keypair::from_seed(&[20 + i; 32]),
            Keypair::from_seed(&[40 + i; 32]),
        );
        let (a, a_addr) = start(
            &ka,
            private(&auth, &ka, Role::Admin, 1, None),
            vec![],
            Arc::new(Echo),
        )
        .await;
        let mut a_ev = a.subscribe();
        let mut cfg = NetConfig::localhost(private(&other, &kc, Role::Admin, 1, None));
        cfg.timeouts.auth = Duration::from_secs(3);
        let c = Network::start(&kc, cfg, Arc::new(NoHandler)).await.unwrap();
        let mut c_ev = c.subscribe();
        c.add_address(a.local_peer_id(), a_addr).await.unwrap();
        assert!(c.ready(a.local_peer_id()).await.is_err());
        assert!(
            rejected_within(&mut a_ev, c.local_peer_id()).await,
            "round {i}: the member never refused the outsider"
        );
        assert!(
            rejected_within(&mut c_ev, a.local_peer_id()).await,
            "round {i}: the outsider never saw the refusal"
        );
        a.shutdown().await;
        c.shutdown().await;
    }
}

/// A peer dialed over TCP and QUIC at once can see two connections, one of
/// which closes right away. The handshake must complete on the other.
#[tokio::test(flavor = "multi_thread")]
async fn membership_completes_when_one_of_two_connections_closes() {
    const PEERS: u64 = 24;
    let auth = SwarmAuthority::new(Keypair::from_seed(&[1; 32]));
    let both = |mode| {
        let mut cfg = NetConfig::localhost(mode);
        cfg.enable_quic = true;
        cfg.listen
            .push("/ip4/127.0.0.1/udp/0/quic-v1".parse().unwrap());
        cfg.timeouts.auth = Duration::from_secs(10);
        cfg
    };
    let hub_key = Keypair::generate().unwrap();
    let cfg = both(private(&auth, &hub_key, Role::Provider, 1, None));
    let hub = Network::start(&hub_key, cfg, Arc::new(NoHandler))
        .await
        .unwrap();
    let mut addrs = Vec::new();
    while addrs.len() < 2 {
        tokio::time::sleep(Duration::from_millis(20)).await;
        addrs = hub.listen_addrs().await.unwrap();
    }

    let mut peers = Vec::new();
    for i in 0..PEERS {
        let k = Keypair::generate().unwrap();
        let cfg = both(private(&auth, &k, Role::Provider, 2 + i, None));
        let n = Network::start(&k, cfg, Arc::new(NoHandler)).await.unwrap();
        for a in &addrs {
            n.add_address(hub.local_peer_id(), a.clone()).await.unwrap();
        }
        peers.push(n);
    }
    let waits = peers.iter().map(|n| {
        let (hub, n) = (hub.clone(), n.clone());
        async move {
            n.ready(hub.local_peer_id()).await.unwrap();
            tokio::time::timeout(Duration::from_secs(8), hub.ready(n.local_peer_id()))
                .await
                .is_ok_and(|r| r.is_ok())
        }
    });
    let results = futures::future::join_all(waits).await;
    let stuck = results.iter().filter(|ok| !**ok).count();
    assert_eq!(stuck, 0, "{stuck} of {PEERS} handshakes stayed half done");
}
