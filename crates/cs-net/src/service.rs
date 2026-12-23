//! The swarm task and its handle.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use cs_identity::{Member, Role, SignedRevocationList};
use cs_proto::announce::{AnnounceRequest, AnnounceResponse, MAX_RECORDS, SignedProviderRecord};
use cs_proto::chunk::{ChunkRequest, ChunkResponse};
use cs_proto::forward::{ForwardRequest, ForwardResponse};
use cs_proto::relay::{RelayRequest, RelayResponse};
use cs_proto::session::{SessionRequest, SessionResponse};
use cs_proto::{ErrorCode, ErrorMsg, ManifestId, PeerKey, SwarmId};
use futures::StreamExt;
use libp2p::autonat::NatStatus;
use libp2p::core::ConnectedPoint;
use libp2p::core::transport::ListenerId;
use libp2p::kad::{self, QueryId, RecordKey};
use libp2p::multiaddr::Protocol;
use libp2p::request_response::{self as rr, InboundRequestId, OutboundRequestId, ResponseChannel};
use libp2p::swarm::dial_opts::{DialOpts, PeerCondition};
use libp2p::swarm::{ConnectionId, DialError, SwarmEvent};
use libp2p::{Multiaddr, PeerId, Swarm, dcutr, identify, ping};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, broadcast, mpsc, oneshot};

use crate::auth::{AuthRequest, AuthResponse, Gate};
use crate::behaviour::{Behaviour, BehaviourEvent, build_swarm};
use crate::config::{NetConfig, SwarmMode};
use crate::keys::{key_from_peer_id, libp2p_keypair};
use crate::ratelimit::{Rate, RateLimiter};
use crate::reach::{Reach, ReachConfig, circuit_base, is_global, is_loopback, is_relayed};
use crate::records::{RecordBook, RecordInfo, ip_prefix, manifest_key, public_swarm_id, range_key};
use crate::{NetError, unix_now};

/// Who sent an inbound request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerInfo {
    /// libp2p peer id (authenticated by Noise).
    pub peer_id: PeerId,
    /// The peer's Ed25519 node key.
    pub key: PeerKey,
    /// Role from its membership certificate (private swarms only).
    pub role: Option<Role>,
    /// Network prefix of its connection.
    pub ip_prefix: Option<String>,
}

/// Serves inbound session, forward, relay and chunk requests. Only called for
/// peers that passed the membership check (private swarms) and the rate
/// limiter.
#[async_trait::async_trait]
pub trait InboundHandler: Send + Sync + 'static {
    /// `/compushare/2/session`.
    async fn session(&self, _peer: PeerInfo, _req: SessionRequest) -> SessionResponse {
        SessionResponse::Error(ErrorMsg::new(
            ErrorCode::NotFound,
            "this node does not serve layers",
        ))
    }
    /// `/compushare/2/forward`.
    async fn forward(&self, _peer: PeerInfo, _req: ForwardRequest) -> ForwardResponse {
        ForwardResponse::Error(ErrorMsg::new(
            ErrorCode::NotFound,
            "this node does not serve layers",
        ))
    }
    /// `/compushare/2/relay`.
    async fn relay(&self, _peer: PeerInfo, _req: RelayRequest) -> RelayResponse {
        RelayResponse::Error(ErrorMsg::new(
            ErrorCode::NotFound,
            "this node does not serve layers",
        ))
    }
    /// `/compushare/2/chunk`.
    async fn chunk(&self, _peer: PeerInfo, _req: ChunkRequest) -> ChunkResponse {
        ChunkResponse::Error(ErrorMsg::new(
            ErrorCode::NotFound,
            "this node does not serve model data",
        ))
    }
    /// A peer's last connection closed or it lost membership.
    fn peer_gone(&self, _peer: &PeerId) {}
}

/// Handler for nodes that only consume.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoHandler;

impl InboundHandler for NoHandler {}

/// How others can reach this node.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Reachability {
    /// It has a public address (configured, or confirmed by AutoNAT).
    pub public: bool,
    /// Relays that hold a slot for it.
    pub relays: Vec<PeerId>,
}

/// The established connections to one peer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PeerPaths {
    /// Connections straight to the peer.
    pub direct: usize,
    /// Connections through a relay.
    pub relayed: usize,
}

/// Things that happened on the network.
#[derive(Debug, Clone)]
pub enum NetEvent {
    /// A connection to a new peer was established.
    PeerConnected(PeerId),
    /// A peer passed the membership check (or connected, in public mode).
    PeerReady {
        /// Peer.
        peer: PeerId,
        /// Its role (private swarms).
        role: Option<Role>,
    },
    /// A peer failed the membership check and was disconnected.
    PeerRejected {
        /// Peer.
        peer: PeerId,
        /// Why (for logs).
        reason: String,
    },
    /// A peer's last connection closed.
    PeerDisconnected(PeerId),
    /// A newer revocation list was accepted; persist it.
    RevocationsUpdated(Box<SignedRevocationList>),
    /// Now listening on an address.
    NewListenAddr(Multiaddr),
    /// A relay holds a slot for this node: others can reach it there.
    RelayReserved(PeerId),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Proto {
    Auth,
    Session,
    Forward,
    Relay,
    Chunk,
    /// Bytes served over `/compushare/2/chunk`.
    ChunkBytes,
    Announce,
}

/// A request that has not been answered yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Exchange {
    In(Proto, InboundRequestId),
    Out(Proto, OutboundRequestId),
}

/// A connection must be confirmed direct, and the peer ready, this long
/// before the relayed connection it replaces is closed, so that whatever was
/// last written to the relayed one is on its way.
const SETTLE: Duration = Duration::from_millis(500);
/// Membership handshakes sent again on another connection, per peer.
const MAX_AUTH_RETRIES: u8 = 3;

type Reply<T> = oneshot::Sender<Result<T, NetError>>;

/// A pending DHT provider lookup: peers found so far and where to send them.
type ProviderQuery = (HashSet<PeerId>, Option<oneshot::Sender<HashSet<PeerId>>>);

enum Command {
    Ready {
        peer: PeerId,
        reply: Reply<()>,
    },
    AddAddress {
        peer: PeerId,
        addr: Multiaddr,
    },
    Session {
        peer: PeerId,
        req: SessionRequest,
        reply: Reply<SessionResponse>,
    },
    Forward {
        peer: PeerId,
        req: ForwardRequest,
        reply: Reply<ForwardResponse>,
    },
    Relay {
        peer: PeerId,
        req: RelayRequest,
        reply: Reply<RelayResponse>,
    },
    Chunk {
        peer: PeerId,
        req: ChunkRequest,
        reply: Reply<ChunkResponse>,
    },
    AnnounceQuery {
        peer: PeerId,
        manifest: Option<ManifestId>,
        reply: Reply<usize>,
    },
    GetProviders {
        key: RecordKey,
        reply: oneshot::Sender<HashSet<PeerId>>,
    },
    SetLocalRecords {
        records: Vec<SignedProviderRecord>,
    },
    Records {
        manifest: Option<ManifestId>,
        reply: oneshot::Sender<Vec<RecordInfo>>,
    },
    ReadyPeers {
        reply: oneshot::Sender<Vec<(PeerId, Option<Role>)>>,
    },
    ListenAddrs {
        reply: oneshot::Sender<Vec<Multiaddr>>,
    },
    Reachability {
        reply: oneshot::Sender<Reachability>,
    },
    Paths {
        peer: PeerId,
        reply: oneshot::Sender<PeerPaths>,
    },
    Disconnect {
        peer: PeerId,
    },
    Shutdown {
        reply: oneshot::Sender<()>,
    },
}

enum InboundReply {
    Session(ResponseChannel<SessionResponse>, SessionResponse),
    Forward(ResponseChannel<ForwardResponse>, ForwardResponse),
    Relay(ResponseChannel<RelayResponse>, RelayResponse),
    Chunk(ResponseChannel<ChunkResponse>, ChunkResponse),
}

#[derive(Debug, Clone)]
enum AuthState {
    /// Waiting for the membership handshake.
    Pending { since: Instant },
    /// Accepted member.
    Member(Member),
    /// Public network: no membership.
    Public,
    /// Failed; being disconnected.
    Rejected { at: Instant },
}

#[derive(Debug)]
struct PeerState {
    conns: usize,
    ip_prefix: Option<String>,
    auth: AuthState,
    auth_sent: bool,
    /// Handshakes sent again because their connection closed under them.
    auth_retries: u8,
    listen_addrs: Vec<Multiaddr>,
    /// We verified their certificate.
    verified: Option<Member>,
    /// They accepted ours (their response to our auth request was Ok).
    accepted_us: bool,
    ready_since: Option<Instant>,
    /// Connections through a relay.
    relayed: Vec<ConnectionId>,
    /// Connections straight to the peer.
    direct: Vec<ConnectionId>,
    /// Since when the peer has been heard on a direct connection, which
    /// shows that its end of it is up.
    direct_heard: Option<Instant>,
    /// The address we dialed directly, if we did.
    dialed: Option<Multiaddr>,
    /// It is on this machine.
    local: bool,
}

impl PeerState {
    fn ready(&self) -> bool {
        matches!(self.auth, AuthState::Member(_) | AuthState::Public)
    }

    fn role(&self) -> Option<Role> {
        match &self.auth {
            AuthState::Member(m) => Some(m.role),
            _ => None,
        }
    }
}

/// Starts the network.
#[derive(Debug)]
pub struct Network;

/// Cheap, cloneable handle to the network task.
#[derive(Debug, Clone)]
pub struct NetHandle {
    tx: mpsc::Sender<Command>,
    local: PeerId,
    swarm_id: SwarmId,
    events: broadcast::Sender<NetEvent>,
    ready_timeout: Duration,
    query_timeout: Duration,
    announce_timeout: Duration,
}

impl Network {
    /// Build the swarm, start listening and dialing, and spawn the swarm
    /// task. Must be called inside a Tokio runtime.
    pub async fn start(
        node_key: &cs_identity::Keypair,
        cfg: NetConfig,
        handler: Arc<dyn InboundHandler>,
    ) -> Result<NetHandle, NetError> {
        let key = libp2p_keypair(node_key)?;
        let local = key.public().to_peer_id();
        let mut swarm = build_swarm(key, &cfg)?;
        for a in &cfg.listen {
            if let Err(e) = swarm.listen_on(a.clone()) {
                tracing::warn!(addr = %a, error = %e, "cannot listen");
            }
        }
        let gate = match &cfg.mode {
            SwarmMode::Private(p) => Some(
                Gate::new(
                    p.anchor,
                    p.cert.clone(),
                    p.revocations.clone(),
                    cfg.cert_skew_secs,
                )
                .map_err(|e| NetError::Setup(format!("own membership: {e}")))?,
            ),
            SwarmMode::Public => None,
        };
        let swarm_id = gate.as_ref().map_or_else(public_swarm_id, Gate::swarm_id);
        for a in &cfg.external_addresses {
            swarm.add_external_address(a.clone());
        }
        let reach = Reach::new(ReachConfig {
            local,
            bootstrap: &cfg.bootstrap,
            relays: &cfg.relays,
            auto_relay: cfg.auto_relay,
            configured_public: !cfg.external_addresses.is_empty(),
            retry: cfg.timeouts.relay_retry,
            redial_every: cfg.timeouts.redial,
        });
        let mut in_flight = HashMap::new();
        for a in cfg.bootstrap.iter().chain(cfg.relays.iter()) {
            match peer_of(a) {
                Some(p) if p != local => {
                    swarm.add_peer_address(p, a.clone());
                    let opts = DialOpts::peer_id(p).addresses(vec![a.clone()]).build();
                    let id = opts.connection_id();
                    match swarm.dial(opts) {
                        Ok(()) => {
                            in_flight.insert(id, p);
                        }
                        Err(e) => {
                            tracing::warn!(addr = %a, error = %e, "cannot dial bootstrap peer");
                        }
                    }
                }
                Some(_) => {}
                None => {
                    tracing::warn!(addr = %a, "bootstrap address lacks /p2p/<peer id>; ignored")
                }
            }
        }
        let (tx, rx) = mpsc::channel(1024);
        let (replies_tx, replies_rx) = mpsc::channel(1024);
        let (events, _) = broadcast::channel(256);
        let handle = NetHandle {
            tx,
            local,
            swarm_id,
            events: events.clone(),
            ready_timeout: cfg.timeouts.auth + cfg.timeouts.dial + cfg.timeouts.punch,
            query_timeout: cfg.timeouts.kad_query,
            announce_timeout: cfg.timeouts.announce,
        };
        let inflight = Arc::new(Semaphore::new(cfg.limits.max_inbound_in_flight.max(1)));
        let st = State {
            swarm,
            gate,
            handler,
            peers: HashMap::new(),
            rate: RateLimiter::new(65_536),
            inflight,
            book: RecordBook::new(swarm_id),
            local_records: Vec::new(),
            provided: HashSet::new(),
            out_auth: HashMap::new(),
            out_session: HashMap::new(),
            out_forward: HashMap::new(),
            out_relay: HashMap::new(),
            out_chunk: HashMap::new(),
            out_announce: HashMap::new(),
            waiters: HashMap::new(),
            provider_queries: HashMap::new(),
            blocked_until: HashMap::new(),
            replies_tx,
            events,
            swarm_id,
            last_prune: Instant::now(),
            last_bootstrap: None,
            reach,
            dialing: HashMap::new(),
            in_flight,
            open: HashMap::new(),
            cfg,
        };
        tokio::spawn(st.run(rx, replies_rx));
        Ok(handle)
    }
}

impl NetHandle {
    /// This node's peer id.
    pub fn local_peer_id(&self) -> PeerId {
        self.local
    }

    /// The swarm id records are signed for.
    pub fn swarm_id(&self) -> SwarmId {
        self.swarm_id
    }

    /// Subscribe to network events.
    pub fn subscribe(&self) -> broadcast::Receiver<NetEvent> {
        self.events.subscribe()
    }

    async fn call<T>(&self, f: impl FnOnce(oneshot::Sender<T>) -> Command) -> Result<T, NetError> {
        let (tx, rx) = oneshot::channel();
        self.tx.send(f(tx)).await.map_err(|_| NetError::Stopped)?;
        rx.await.map_err(|_| NetError::Stopped)
    }

    /// Connect to `peer` (dialing known addresses if needed) and wait until
    /// it passed the membership check.
    pub async fn ready(&self, peer: PeerId) -> Result<(), NetError> {
        if peer == self.local {
            return Err(NetError::Dial {
                peer: peer.to_string(),
                reason: "cannot dial self".into(),
            });
        }
        match tokio::time::timeout(
            self.ready_timeout,
            self.call(|reply| Command::Ready { peer, reply }),
        )
        .await
        {
            Ok(r) => r?,
            Err(_) => Err(NetError::Timeout(peer)),
        }
    }

    /// Dial an address with `/p2p/<peer id>` and wait until the peer is
    /// ready. Returns its peer id.
    pub async fn dial(&self, addr: Multiaddr) -> Result<PeerId, NetError> {
        let peer = peer_of(&addr)
            .ok_or_else(|| NetError::Address(format!("{addr} lacks /p2p/<peer id>")))?;
        self.add_address(peer, addr).await?;
        self.ready(peer).await?;
        Ok(peer)
    }

    /// Remember an address for a peer.
    pub async fn add_address(&self, peer: PeerId, addr: Multiaddr) -> Result<(), NetError> {
        self.tx
            .send(Command::AddAddress { peer, addr })
            .await
            .map_err(|_| NetError::Stopped)
    }

    /// Open or close a session on a provider.
    pub async fn session(
        &self,
        peer: PeerId,
        req: SessionRequest,
    ) -> Result<SessionResponse, NetError> {
        self.ready(peer).await?;
        self.call(|reply| Command::Session { peer, req, reply })
            .await?
    }

    /// One forward step on a provider.
    pub async fn forward(
        &self,
        peer: PeerId,
        req: ForwardRequest,
    ) -> Result<ForwardResponse, NetError> {
        self.ready(peer).await?;
        self.call(|reply| Command::Forward { peer, req, reply })
            .await?
    }

    /// One relay message (a relayed step, a hand-off or a cancel).
    pub async fn relay(&self, peer: PeerId, req: RelayRequest) -> Result<RelayResponse, NetError> {
        self.ready(peer).await?;
        self.call(|reply| Command::Relay { peer, req, reply })
            .await?
    }

    /// Fetch a chunk of model data from a peer.
    pub async fn chunk(&self, peer: PeerId, req: ChunkRequest) -> Result<ChunkResponse, NetError> {
        self.ready(peer).await?;
        self.call(|reply| Command::Chunk { peer, req, reply })
            .await?
    }

    /// Ask a peer for its records; verified ones go into the record book.
    /// Returns how many were accepted.
    pub async fn query_records(
        &self,
        peer: PeerId,
        manifest: Option<ManifestId>,
    ) -> Result<usize, NetError> {
        self.ready(peer).await?;
        self.call(|reply| Command::AnnounceQuery {
            peer,
            manifest,
            reply,
        })
        .await?
    }

    /// Peers announcing any range of `manifest` in the DHT.
    pub async fn dht_providers(&self, manifest: &ManifestId) -> Vec<PeerId> {
        let key = manifest_key(&self.swarm_id, manifest);
        let fut = self.call(|reply| Command::GetProviders { key, reply });
        match tokio::time::timeout(self.query_timeout + Duration::from_secs(1), fut).await {
            Ok(Ok(s)) => s.into_iter().collect(),
            _ => Vec::new(),
        }
    }

    /// Find verified provider records for `manifest`: DHT announcements plus
    /// every ready peer are queried directly over `/compushare/2/announce`.
    pub async fn find_records(&self, manifest: ManifestId) -> Vec<RecordInfo> {
        let mut peers: HashSet<PeerId> = self.dht_providers(&manifest).await.into_iter().collect();
        tracing::debug!(count = peers.len(), "providers announced in the DHT");
        if let Ok(ready) = self.ready_peers().await {
            peers.extend(ready.into_iter().map(|(p, _)| p));
        }
        peers.remove(&self.local);
        let t = self.ready_timeout + self.announce_timeout;
        let queries = peers.into_iter().take(128).map(|p| async move {
            match tokio::time::timeout(t, self.query_records(p, Some(manifest))).await {
                Ok(Ok(n)) => tracing::debug!(peer = %p, records = n, "record query answered"),
                Ok(Err(e)) => tracing::debug!(peer = %p, error = %e, "record query failed"),
                Err(e) => tracing::debug!(peer = %p, error = %e, "record query timed out"),
            }
        });
        futures::future::join_all(queries).await;
        self.records(Some(manifest)).await.unwrap_or_default()
    }

    /// Verified records currently held.
    pub async fn records(&self, manifest: Option<ManifestId>) -> Result<Vec<RecordInfo>, NetError> {
        self.call(|reply| Command::Records { manifest, reply })
            .await
    }

    /// Replace this node's own signed records: served to queries, pushed to
    /// ready peers and announced in the DHT.
    pub async fn set_local_records(
        &self,
        records: Vec<SignedProviderRecord>,
    ) -> Result<(), NetError> {
        self.tx
            .send(Command::SetLocalRecords { records })
            .await
            .map_err(|_| NetError::Stopped)
    }

    /// Connected peers that passed the membership check, with roles.
    pub async fn ready_peers(&self) -> Result<Vec<(PeerId, Option<Role>)>, NetError> {
        self.call(|reply| Command::ReadyPeers { reply }).await
    }

    /// Addresses this node listens on.
    pub async fn listen_addrs(&self) -> Result<Vec<Multiaddr>, NetError> {
        self.call(|reply| Command::ListenAddrs { reply }).await
    }

    /// Whether and how others can reach this node.
    pub async fn reachability(&self) -> Result<Reachability, NetError> {
        self.call(|reply| Command::Reachability { reply }).await
    }

    /// The connections to `peer`, direct and relayed.
    pub async fn paths(&self, peer: PeerId) -> Result<PeerPaths, NetError> {
        self.call(|reply| Command::Paths { peer, reply }).await
    }

    /// Wait until the node listens on at least one address.
    pub async fn wait_listen_addrs(&self, timeout: Duration) -> Result<Vec<Multiaddr>, NetError> {
        let deadline = Instant::now() + timeout;
        loop {
            let a = self.listen_addrs().await?;
            if !a.is_empty() {
                return Ok(a);
            }
            if Instant::now() >= deadline {
                return Err(NetError::Setup("no listen address".into()));
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Close all connections to a peer.
    pub async fn disconnect(&self, peer: PeerId) -> Result<(), NetError> {
        self.tx
            .send(Command::Disconnect { peer })
            .await
            .map_err(|_| NetError::Stopped)
    }

    /// Stop the network task.
    pub async fn shutdown(&self) {
        let _ = self.call(|reply| Command::Shutdown { reply }).await;
    }
}

/// The peer id at the end of a multiaddr.
fn peer_of(a: &Multiaddr) -> Option<PeerId> {
    a.iter().last().and_then(|p| match p {
        Protocol::P2p(id) => Some(id),
        _ => None,
    })
}

fn rr_failure(peer: PeerId, e: &rr::OutboundFailure) -> NetError {
    match e {
        rr::OutboundFailure::Timeout => NetError::Timeout(peer),
        rr::OutboundFailure::DialFailure => NetError::Dial {
            peer: peer.to_string(),
            reason: "dial failure".into(),
        },
        other => NetError::Request {
            peer,
            reason: other.to_string(),
        },
    }
}

struct State {
    swarm: Swarm<Behaviour>,
    cfg: NetConfig,
    gate: Option<Gate>,
    handler: Arc<dyn InboundHandler>,
    peers: HashMap<PeerId, PeerState>,
    rate: RateLimiter<(PeerId, Proto)>,
    inflight: Arc<Semaphore>,
    book: RecordBook,
    local_records: Vec<SignedProviderRecord>,
    provided: HashSet<RecordKey>,
    out_auth: HashMap<OutboundRequestId, PeerId>,
    out_session: HashMap<OutboundRequestId, Reply<SessionResponse>>,
    out_forward: HashMap<OutboundRequestId, Reply<ForwardResponse>>,
    out_relay: HashMap<OutboundRequestId, Reply<RelayResponse>>,
    out_chunk: HashMap<OutboundRequestId, Reply<ChunkResponse>>,
    out_announce: HashMap<OutboundRequestId, (PeerId, Option<Reply<usize>>)>,
    waiters: HashMap<PeerId, Vec<Reply<()>>>,
    provider_queries: HashMap<QueryId, ProviderQuery>,
    blocked_until: HashMap<PeerId, Instant>,
    replies_tx: mpsc::Sender<InboundReply>,
    events: broadcast::Sender<NetEvent>,
    swarm_id: SwarmId,
    last_prune: Instant,
    last_bootstrap: Option<Instant>,
    reach: Reach,
    /// Our own dials in progress.
    dialing: HashMap<PeerId, ConnectionId>,
    /// Every outbound dial in progress, ours and the behaviours'.
    in_flight: HashMap<ConnectionId, PeerId>,
    /// Requests in flight, in either direction.
    open: HashMap<Exchange, PeerId>,
}

impl State {
    async fn run(
        mut self,
        mut rx: mpsc::Receiver<Command>,
        mut replies: mpsc::Receiver<InboundReply>,
    ) {
        let mut tick = tokio::time::interval(Duration::from_millis(500));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                ev = self.swarm.select_next_some() => self.on_swarm_event(ev),
                cmd = rx.recv() => match cmd {
                    Some(Command::Shutdown { reply }) => {
                        self.stop();
                        let _ = reply.send(());
                        break;
                    }
                    Some(c) => self.on_command(c),
                    None => {
                        self.stop();
                        break;
                    }
                },
                Some(r) = replies.recv() => self.on_reply(r),
                _ = tick.tick() => self.on_tick(),
            }
        }
        tracing::debug!("network task stopped");
    }

    fn stop(&mut self) {
        let peers: Vec<PeerId> = self.swarm.connected_peers().copied().collect();
        for p in peers {
            let _ = self.swarm.disconnect_peer_id(p);
        }
    }

    fn emit(&self, e: NetEvent) {
        let _ = self.events.send(e);
    }

    fn is_private(&self) -> bool {
        self.gate.is_some()
    }

    fn peer_ready(&self, peer: &PeerId) -> bool {
        self.peers.get(peer).is_some_and(PeerState::ready)
    }

    // ---- commands -------------------------------------------------------

    fn on_command(&mut self, c: Command) {
        match c {
            Command::Ready { peer, reply } => {
                if self.peer_ready(&peer) && !self.reach.waiting(&peer) {
                    let _ = reply.send(Ok(()));
                    return;
                }
                if self.blocked_until.contains_key(&peer) {
                    let _ = reply.send(Err(NetError::Unauthorized(peer)));
                    return;
                }
                if !self.swarm.is_connected(&peer)
                    && !self.dialing.contains_key(&peer)
                    && let Err(e) = self.dial(peer)
                {
                    let _ = reply.send(Err(NetError::Dial {
                        peer: peer.to_string(),
                        reason: e.to_string(),
                    }));
                    return;
                }
                self.waiters.entry(peer).or_default().push(reply);
            }
            Command::AddAddress { peer, addr } => self.swarm.add_peer_address(peer, addr),
            Command::Session { peer, req, reply } => {
                if !self.peer_ready(&peer) {
                    let _ = reply.send(Err(NetError::Unauthorized(peer)));
                    return;
                }
                let id = self.swarm.behaviour_mut().session.send_request(&peer, req);
                self.open.insert(Exchange::Out(Proto::Session, id), peer);
                self.out_session.insert(id, reply);
            }
            Command::Forward { peer, req, reply } => {
                if !self.peer_ready(&peer) {
                    let _ = reply.send(Err(NetError::Unauthorized(peer)));
                    return;
                }
                let id = self.swarm.behaviour_mut().forward.send_request(&peer, req);
                self.open.insert(Exchange::Out(Proto::Forward, id), peer);
                self.out_forward.insert(id, reply);
            }
            Command::Relay { peer, req, reply } => {
                if !self.peer_ready(&peer) {
                    let _ = reply.send(Err(NetError::Unauthorized(peer)));
                    return;
                }
                let id = self.swarm.behaviour_mut().relay.send_request(&peer, req);
                self.open.insert(Exchange::Out(Proto::Relay, id), peer);
                self.out_relay.insert(id, reply);
            }
            Command::Chunk { peer, req, reply } => {
                if !self.peer_ready(&peer) {
                    let _ = reply.send(Err(NetError::Unauthorized(peer)));
                    return;
                }
                let id = self.swarm.behaviour_mut().chunk.send_request(&peer, req);
                self.open.insert(Exchange::Out(Proto::Chunk, id), peer);
                self.out_chunk.insert(id, reply);
            }
            Command::AnnounceQuery {
                peer,
                manifest,
                reply,
            } => {
                if !self.peer_ready(&peer) {
                    let _ = reply.send(Err(NetError::Unauthorized(peer)));
                    return;
                }
                let id = self.swarm.behaviour_mut().announce.send_request(
                    &peer,
                    AnnounceRequest::Query {
                        manifest_id: manifest,
                    },
                );
                self.open.insert(Exchange::Out(Proto::Announce, id), peer);
                self.out_announce.insert(id, (peer, Some(reply)));
            }
            Command::GetProviders { key, reply } => {
                let id = self.swarm.behaviour_mut().kad.get_providers(key);
                self.provider_queries
                    .insert(id, (HashSet::new(), Some(reply)));
            }
            Command::SetLocalRecords { records } => self.set_local_records(records),
            Command::Records { manifest, reply } => {
                let now = unix_now();
                let v = self
                    .book
                    .records(manifest.as_ref(), now)
                    .into_iter()
                    .filter(|(_, p)| self.provider_allowed(p))
                    .map(|(record, peer_id)| RecordInfo {
                        ip_prefix: self.peers.get(&peer_id).and_then(|s| s.ip_prefix.clone()),
                        record,
                        peer_id,
                    })
                    .collect();
                let _ = reply.send(v);
            }
            Command::ReadyPeers { reply } => {
                let v = self
                    .peers
                    .iter()
                    .filter(|(_, s)| s.ready() && s.conns > 0)
                    .map(|(p, s)| (*p, s.role()))
                    .collect();
                let _ = reply.send(v);
            }
            Command::ListenAddrs { reply } => {
                let _ = reply.send(self.swarm.listeners().cloned().collect());
            }
            Command::Reachability { reply } => {
                let mut relays: Vec<PeerId> = self.reach.active_relays().collect();
                relays.sort();
                relays.dedup();
                let _ = reply.send(Reachability {
                    public: self.reach.is_public(),
                    relays,
                });
            }
            Command::Paths { peer, reply } => {
                let p = self
                    .peers
                    .get(&peer)
                    .map_or_else(PeerPaths::default, |s| PeerPaths {
                        direct: s.direct.len(),
                        relayed: s.relayed.len(),
                    });
                let _ = reply.send(p);
            }
            Command::Disconnect { peer } => {
                let _ = self.swarm.disconnect_peer_id(peer);
            }
            Command::Shutdown { .. } => {}
        }
    }

    fn set_local_records(&mut self, records: Vec<SignedProviderRecord>) {
        self.local_records = records;
        let keys: Vec<RecordKey> = self
            .local_records
            .iter()
            .flat_map(|r| {
                let r = r.record_unverified();
                [
                    manifest_key(&self.swarm_id, &r.manifest_id),
                    range_key(&self.swarm_id, &r.manifest_id, &r.layers),
                ]
            })
            .collect();
        let wanted: HashSet<RecordKey> = keys.into_iter().collect();
        for old in self
            .provided
            .difference(&wanted)
            .cloned()
            .collect::<Vec<_>>()
        {
            self.swarm.behaviour_mut().kad.stop_providing(&old);
        }
        for k in wanted
            .difference(&self.provided)
            .cloned()
            .collect::<Vec<_>>()
        {
            if let Err(e) = self.swarm.behaviour_mut().kad.start_providing(k) {
                tracing::warn!(error = %e, "cannot announce in the DHT");
            }
        }
        self.provided = wanted;
        let ready: Vec<PeerId> = self
            .peers
            .iter()
            .filter(|(_, s)| s.ready() && s.conns > 0)
            .map(|(p, _)| *p)
            .collect();
        for p in ready {
            self.push_records(p);
        }
    }

    fn push_records(&mut self, peer: PeerId) {
        if self.local_records.is_empty() {
            return;
        }
        let recs: Vec<_> = self
            .local_records
            .iter()
            .take(MAX_RECORDS)
            .cloned()
            .collect();
        let id = self
            .swarm
            .behaviour_mut()
            .announce
            .send_request(&peer, AnnounceRequest::Push(recs));
        self.open.insert(Exchange::Out(Proto::Announce, id), peer);
        self.out_announce.insert(id, (peer, None));
    }

    /// Whether records from `peer` may be used: any peer in public mode; a
    /// member allowed to provide in a private swarm.
    fn provider_allowed(&self, peer: &PeerId) -> bool {
        if !self.is_private() {
            return true;
        }
        self.peers
            .get(peer)
            .and_then(PeerState::role)
            .is_some_and(Role::may_provide)
    }

    // ---- inbound replies from handler tasks -------------------------------

    fn on_reply(&mut self, r: InboundReply) {
        let b = self.swarm.behaviour_mut();
        let failed = match r {
            InboundReply::Session(ch, resp) => b.session.send_response(ch, resp).is_err(),
            InboundReply::Forward(ch, resp) => b.forward.send_response(ch, resp).is_err(),
            InboundReply::Relay(ch, resp) => b.relay.send_response(ch, resp).is_err(),
            InboundReply::Chunk(ch, resp) => b.chunk.send_response(ch, resp).is_err(),
        };
        if failed {
            tracing::debug!("response channel closed before the handler finished");
        }
    }

    // ---- periodic housekeeping -------------------------------------------

    fn on_tick(&mut self) {
        let now = Instant::now();
        let unix = unix_now();
        let auth_timeout = self.cfg.timeouts.auth;
        let mut to_drop = Vec::new();
        let mut to_reject = Vec::new();
        for (p, s) in &self.peers {
            match &s.auth {
                AuthState::Pending { since }
                    if now.duration_since(*since) > auth_timeout && s.conns > 0 =>
                {
                    to_reject.push((*p, "membership handshake timed out".to_owned()));
                }
                AuthState::Rejected { at }
                    if now.duration_since(*at) > Duration::from_secs(1) && s.conns > 0 =>
                {
                    to_drop.push(*p);
                }
                AuthState::Member(m) => {
                    if let Some(g) = &self.gate
                        && !g.still_valid(m, unix)
                    {
                        to_reject.push((*p, "membership expired or revoked".to_owned()));
                    }
                }
                _ => {}
            }
        }
        for (p, why) in to_reject {
            self.reject(p, why);
        }
        for p in to_drop {
            // The grace period is over: both handshake directions have had
            // time to deliver their verdicts. Block (which also closes every
            // connection) until `blocked_until` expires.
            self.block_now(p);
            let _ = self.swarm.disconnect_peer_id(p);
        }
        let expired: Vec<PeerId> = self
            .blocked_until
            .iter()
            .filter(|(_, t)| now >= **t)
            .map(|(p, _)| *p)
            .collect();
        for p in expired {
            self.blocked_until.remove(&p);
            self.swarm.behaviour_mut().blocked.unblock_peer(p);
            if self.peers.get(&p).is_some_and(|s| s.conns == 0) {
                self.peers.remove(&p);
            }
        }
        // Waiters for peers that are neither connected nor connecting fail.
        let stale: Vec<PeerId> = self
            .waiters
            .keys()
            .filter(|p| !self.swarm.is_connected(p) && !self.peers.contains_key(p))
            .copied()
            .collect();
        for p in stale {
            // Give dials time: only fail once a dial error was seen (handled in
            // OutgoingConnectionError); here we just drop closed receivers.
            if let Some(v) = self.waiters.get_mut(&p) {
                v.retain(|w| !w.is_closed());
                if v.is_empty() {
                    self.waiters.remove(&p);
                }
            }
        }
        if now.duration_since(self.last_prune) > Duration::from_secs(30) {
            self.book.prune(unix);
            self.last_prune = now;
        }
        let due = self
            .last_bootstrap
            .is_none_or(|t| now.duration_since(t) > Duration::from_secs(300));
        if due
            && self.peers.values().any(PeerState::ready)
            && self.swarm.behaviour_mut().kad.bootstrap().is_ok()
        {
            self.last_bootstrap = Some(now);
        }
        self.maintain_reach(now);
    }

    // ---- reachability ------------------------------------------------------

    fn maintain_reach(&mut self, now: Instant) {
        for (p, addrs) in self.reach.seeds_due(now) {
            if self.swarm.is_connected(&p) || self.blocked_until.contains_key(&p) {
                continue;
            }
            let opts = DialOpts::peer_id(p).addresses(addrs).build();
            if let Err(e) = self.start_dial(p, opts) {
                tracing::debug!(peer = %p, error = %e, "cannot redial bootstrap peer");
            }
        }
        for id in self.reach.surplus() {
            tracing::info!("reachable directly; giving up a relay slot");
            self.swarm.remove_listener(id);
        }
        for (relay, addr) in self.reach.plan(now, &self.relay_candidates()) {
            match self.swarm.listen_on(circuit_base(&addr, relay)) {
                Ok(id) => self.reach.listening(id, relay),
                Err(e) => {
                    tracing::debug!(%relay, error = %e, "cannot listen through relay");
                    self.reach.refused(relay, now);
                }
            }
        }
        for p in self.reach.expired(now) {
            tracing::debug!(peer = %p, "no direct connection yet; using the relay");
            self.release(p);
        }
        let both: Vec<PeerId> = self
            .peers
            .iter()
            .filter(|(_, s)| !s.relayed.is_empty() && s.direct_heard.is_some())
            .map(|(p, _)| *p)
            .collect();
        for p in both {
            self.drop_relayed(p, now);
        }
    }

    /// Authenticated peers that can be reached directly and may relay, with
    /// an address for each: bootstrap and relay peers first.
    fn relay_candidates(&self) -> Vec<(PeerId, Multiaddr)> {
        let mut out: Vec<(bool, PeerId, Multiaddr)> = self
            .peers
            .iter()
            .filter(|(_, s)| s.ready() && !s.direct.is_empty())
            .filter_map(|(p, s)| match self.reach.seed_addr(p) {
                Some(a) => Some((false, *p, a.clone())),
                None => {
                    let a = s.dialed.as_ref().filter(|a| is_global(a))?;
                    Some((true, *p, a.clone()))
                }
            })
            .collect();
        out.sort_by_key(|(not_seed, p, _)| (*not_seed, *p));
        out.into_iter().map(|(_, p, a)| (p, a)).collect()
    }

    /// Dial `peer` at the addresses known for it and through our relays.
    fn dial(&mut self, peer: PeerId) -> Result<(), DialError> {
        let circuits = self.reach.circuit_addrs(peer, &self.relay_candidates());
        let opts = DialOpts::peer_id(peer)
            .condition(PeerCondition::Disconnected)
            .addresses(circuits)
            .extend_addresses_through_behaviour()
            .build();
        let id = opts.connection_id();
        match self.start_dial(peer, opts) {
            Ok(()) => {
                self.dialing.insert(peer, id);
                Ok(())
            }
            Err(DialError::DialPeerConditionFalse(_)) => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Start a dial and remember it until it connects or fails.
    fn start_dial(&mut self, peer: PeerId, opts: DialOpts) -> Result<(), DialError> {
        let id = opts.connection_id();
        self.swarm.dial(opts)?;
        self.in_flight.insert(id, peer);
        Ok(())
    }

    /// Let requests to a ready peer go ahead.
    fn release(&mut self, peer: PeerId) {
        self.reach.stop_waiting(&peer);
        if !self.peer_ready(&peer) {
            return;
        }
        if let Some(ws) = self.waiters.remove(&peer) {
            for w in ws {
                let _ = w.send(Ok(()));
            }
        }
    }

    /// Something arrived from `peer` on connection `id`.
    fn heard_on(&mut self, peer: PeerId, id: ConnectionId) {
        if let Some(s) = self.peers.get_mut(&peer)
            && s.direct.contains(&id)
            && s.direct_heard.is_none()
        {
            s.direct_heard = Some(Instant::now());
        }
    }

    /// Close the relayed connections a direct one has replaced, once nothing
    /// they might carry is in flight. Requests would otherwise keep being
    /// spread over both.
    fn drop_relayed(&mut self, peer: PeerId, now: Instant) {
        let Some(s) = self.peers.get(&peer) else {
            return;
        };
        let settled = |t: Option<Instant>| t.is_some_and(|t| now.duration_since(t) >= SETTLE);
        if !settled(s.direct_heard)
            || !settled(s.ready_since)
            || self.open.values().any(|p| *p == peer)
        {
            return;
        }
        for id in s.relayed.clone() {
            self.swarm.close_connection(id);
        }
    }

    /// Note a request or its answer, so that connections in use are not
    /// closed under it.
    fn track<Rq, Rs>(&mut self, proto: Proto, e: &rr::Event<Rq, Rs>) {
        match e {
            rr::Event::Message {
                peer,
                message: rr::Message::Request { request_id, .. },
                ..
            } => {
                self.open.insert(Exchange::In(proto, *request_id), *peer);
            }
            rr::Event::Message {
                message: rr::Message::Response { request_id, .. },
                ..
            }
            | rr::Event::OutboundFailure { request_id, .. } => {
                self.open.remove(&Exchange::Out(proto, *request_id));
            }
            rr::Event::ResponseSent { request_id, .. }
            | rr::Event::InboundFailure { request_id, .. } => {
                self.open.remove(&Exchange::In(proto, *request_id));
            }
        }
    }

    // ---- membership -------------------------------------------------------

    /// We accepted the peer's certificate (inbound handshake). It becomes
    /// ready once it has accepted ours too.
    fn peer_verified(&mut self, peer: PeerId, m: Member) {
        let Some(s) = self.peers.get_mut(&peer) else {
            return;
        };
        s.verified = Some(m.clone());
        // Before the auth response goes out: the peer may use the gated
        // protocols as soon as it has our `Ok`.
        self.open_gates(peer);
        let Some(s) = self.peers.get_mut(&peer) else {
            return;
        };
        if s.accepted_us {
            self.mark_ready(peer, Some(m));
        } else {
            // Their request arrived, so a connection works: if ours was
            // lost, ask now. Does nothing while one is in flight.
            self.send_auth(peer);
        }
    }

    /// The peer accepted our certificate and we accepted its.
    fn peer_accepted_us(&mut self, peer: PeerId, m: Member) {
        let Some(s) = self.peers.get_mut(&peer) else {
            return;
        };
        s.verified = Some(m.clone());
        s.accepted_us = true;
        self.open_gates(peer);
        self.mark_ready(peer, Some(m));
    }

    /// Let `peer` open streams for the gated protocols (Kademlia and the
    /// request protocols other than auth).
    fn open_gates(&mut self, peer: PeerId) {
        let b = self.swarm.behaviour_mut();
        b.kad.open(peer);
        b.session.open(peer);
        b.forward.open(peer);
        b.relay.open(peer);
        b.chunk.open(peer);
        b.announce.open(peer);
        if let Some(r) = b.relay_server.as_mut() {
            r.open(peer);
        }
    }

    fn close_gates(&mut self, peer: &PeerId) {
        let b = self.swarm.behaviour_mut();
        b.kad.close(peer);
        b.session.close(peer);
        b.forward.close(peer);
        b.relay.close(peer);
        b.chunk.close(peer);
        b.announce.close(peer);
        if let Some(r) = b.relay_server.as_mut() {
            r.close(peer);
        }
    }

    fn mark_ready(&mut self, peer: PeerId, member: Option<Member>) {
        let role = member.as_ref().map(|m| m.role);
        let Some(s) = self.peers.get_mut(&peer) else {
            return;
        };
        if s.ready() {
            return;
        }
        s.auth = match member {
            Some(m) => AuthState::Member(m),
            None => AuthState::Public,
        };
        s.ready_since = Some(Instant::now());
        // A relayed connection may be about to be replaced by a direct one.
        let relayed = !s.relayed.is_empty();
        let addrs = s.listen_addrs.clone();
        for a in addrs {
            self.swarm.behaviour_mut().kad.add_address(&peer, a);
        }
        tracing::info!(%peer, ?role, "peer ready");
        self.emit(NetEvent::PeerReady { peer, role });
        let punch = self.cfg.timeouts.punch;
        if !(relayed && self.reach.wait_for_direct(peer, Instant::now(), punch)) {
            self.release(peer);
        }
        self.push_records(peer);
    }

    fn reject(&mut self, peer: PeerId, reason: String) {
        tracing::warn!(%peer, %reason, "peer refused");
        if let Some(s) = self.peers.get_mut(&peer) {
            s.auth = AuthState::Rejected { at: Instant::now() };
            s.verified = None;
            s.accepted_us = false;
        }
        self.close_gates(&peer);
        self.swarm.behaviour_mut().kad.remove_peer(&peer);
        self.book.remove_peer(&peer);
        self.reach.stop_waiting(&peer);
        self.blocked_until
            .insert(peer, Instant::now() + self.cfg.reject_block);
        if let Some(ws) = self.waiters.remove(&peer) {
            for w in ws {
                let _ = w.send(Err(NetError::Unauthorized(peer)));
            }
        }
        self.handler.peer_gone(&peer);
        self.emit(NetEvent::PeerRejected { peer, reason });
        // The block closes connections; done after replying to any pending
        // auth request (the tick drops rejected peers after a second).
    }

    fn block_now(&mut self, peer: PeerId) {
        self.swarm.behaviour_mut().blocked.block_peer(peer);
    }

    fn verify_hello(
        &mut self,
        peer: PeerId,
        hello: &crate::auth::AuthHello,
    ) -> Result<Member, String> {
        let Some(gate) = self.gate.as_mut() else {
            return Err("not a private swarm".into());
        };
        let (res, updated) = gate.verify(&peer, hello, unix_now());
        if updated {
            if let Some(srl) = gate.own_hello().revocations.clone() {
                self.emit(NetEvent::RevocationsUpdated(Box::new(srl)));
            }
            self.recheck_members();
        }
        res.map_err(|e| e.to_string())
    }

    fn recheck_members(&mut self) {
        let Some(g) = &self.gate else {
            return;
        };
        let now = unix_now();
        let bad: Vec<PeerId> = self
            .peers
            .iter()
            .filter_map(|(p, s)| match &s.auth {
                AuthState::Member(m) if !g.still_valid(m, now) => Some(*p),
                _ => None,
            })
            .collect();
        for p in bad {
            self.reject(p, "revoked".into());
        }
    }

    fn send_auth(&mut self, peer: PeerId) {
        let Some(g) = &self.gate else {
            return;
        };
        let hello = g.own_hello().clone();
        if let Some(s) = self.peers.get_mut(&peer) {
            if s.auth_sent {
                return;
            }
            s.auth_sent = true;
        }
        let id = self
            .swarm
            .behaviour_mut()
            .auth
            .send_request(&peer, AuthRequest(hello));
        self.open.insert(Exchange::Out(Proto::Auth, id), peer);
        self.out_auth.insert(id, peer);
    }

    /// Admission for an inbound request: membership, then rate limit.
    fn admit(&mut self, peer: &PeerId, proto: Proto) -> Result<PeerInfo, ErrorMsg> {
        let Some(s) = self.peers.get(peer) else {
            return Err(ErrorMsg::new(ErrorCode::Unauthorized, "not connected"));
        };
        let serving_ok =
            s.ready() || (s.verified.is_some() && !matches!(s.auth, AuthState::Rejected { .. }));
        if self.is_private() && !serving_ok {
            return Err(ErrorMsg::new(
                ErrorCode::Unauthorized,
                "complete the membership handshake first",
            ));
        }
        let key = key_from_peer_id(peer)
            .ok_or_else(|| ErrorMsg::new(ErrorCode::Unauthorized, "peer id is not Ed25519"))?;
        let info = PeerInfo {
            peer_id: *peer,
            key,
            role: s.role(),
            ip_prefix: s.ip_prefix.clone(),
        };
        let r = self.rate_for(proto);
        if !self.rate.check(&(*peer, proto), r, Instant::now()) {
            return Err(ErrorMsg::new(ErrorCode::RateLimited, "too many requests"));
        }
        Ok(info)
    }

    fn rate_for(&self, p: Proto) -> Rate {
        let r = &self.cfg.limits.rates;
        match p {
            Proto::Auth => r.auth,
            Proto::Session => r.session,
            Proto::Forward => r.forward,
            Proto::Relay => r.relay,
            Proto::Chunk => r.chunk,
            Proto::ChunkBytes => r.chunk_bytes,
            Proto::Announce => r.announce,
        }
    }

    fn permit(&self) -> Option<OwnedSemaphorePermit> {
        self.inflight.clone().try_acquire_owned().ok()
    }

    // ---- swarm events -----------------------------------------------------

    fn on_swarm_event(&mut self, ev: SwarmEvent<BehaviourEvent>) {
        match ev {
            SwarmEvent::NewListenAddr {
                listener_id,
                address,
            } => {
                tracing::info!(%address, "listening");
                self.emit(NetEvent::NewListenAddr(address));
                self.on_reserved(listener_id);
            }
            SwarmEvent::ListenerClosed {
                listener_id,
                reason,
                ..
            } => {
                if let Some(relay) = self.reach.closed(listener_id, Instant::now()) {
                    tracing::debug!(%relay, ?reason, "no slot on this relay for now");
                }
            }
            SwarmEvent::Dialing {
                peer_id: Some(p),
                connection_id,
            } => {
                self.in_flight.insert(connection_id, p);
            }
            SwarmEvent::ConnectionEstablished {
                peer_id,
                connection_id,
                endpoint,
                ..
            } => {
                self.in_flight.remove(&connection_id);
                self.on_connected(peer_id, connection_id, &endpoint);
            }
            SwarmEvent::ConnectionClosed {
                peer_id,
                connection_id,
                num_established,
                ..
            } => {
                if num_established == 0 {
                    self.on_disconnected(peer_id);
                } else if let Some(s) = self.peers.get_mut(&peer_id) {
                    s.conns = num_established as usize;
                    s.relayed.retain(|c| *c != connection_id);
                    s.direct.retain(|c| *c != connection_id);
                    if s.direct.is_empty() {
                        s.direct_heard = None;
                    }
                    if s.relayed.is_empty() && self.reach.waiting(&peer_id) {
                        self.release(peer_id);
                    }
                }
            }
            SwarmEvent::OutgoingConnectionError {
                connection_id,
                peer_id: Some(p),
                error,
            } => {
                self.in_flight.remove(&connection_id);
                if self.dialing.get(&p) == Some(&connection_id) {
                    self.dialing.remove(&p);
                }
                // Another dial still in progress may yet connect, so only
                // the last failure says the peer cannot be reached. Dials of
                // one peer collide on macOS, where the second one fails.
                if !self.in_flight.values().any(|q| *q == p)
                    && !self.swarm.is_connected(&p)
                    && let Some(ws) = self.waiters.remove(&p)
                {
                    for w in ws {
                        let _ = w.send(Err(NetError::Dial {
                            peer: p.to_string(),
                            reason: error.to_string(),
                        }));
                    }
                }
            }
            SwarmEvent::Behaviour(b) => self.on_behaviour(b),
            _ => {}
        }
    }

    fn on_reserved(&mut self, listener: ListenerId) {
        if let Some(relay) = self.reach.accepted(listener) {
            tracing::info!(%relay, "reachable through this relay");
            self.emit(NetEvent::RelayReserved(relay));
        }
    }

    fn on_connected(&mut self, peer: PeerId, id: ConnectionId, endpoint: &ConnectedPoint) {
        self.dialing.remove(&peer);
        let addr = endpoint.get_remote_address().clone();
        let relayed = endpoint.is_relayed();
        if key_from_peer_id(&peer).is_none() {
            // Only Ed25519 identities can be CompuShare peers.
            let _ = self.swarm.disconnect_peer_id(peer);
            return;
        }
        let private = self.is_private();
        let s = self.peers.entry(peer).or_insert_with(|| PeerState {
            conns: 0,
            ip_prefix: None,
            auth: if private {
                AuthState::Pending {
                    since: Instant::now(),
                }
            } else {
                AuthState::Public
            },
            auth_sent: false,
            auth_retries: 0,
            listen_addrs: Vec::new(),
            verified: None,
            accepted_us: false,
            ready_since: None,
            relayed: Vec::new(),
            direct: Vec::new(),
            direct_heard: None,
            dialed: None,
            local: false,
        });
        s.conns += 1;
        if relayed {
            s.relayed.push(id);
        } else {
            // A relayed address would give the relay's network, not the
            // peer's.
            s.direct.push(id);
            self.reach.punched(&peer);
            s.ip_prefix = ip_prefix(&addr).or(s.ip_prefix.take());
            s.local |= is_loopback(&addr);
            if endpoint.is_dialer() && !is_relayed(&addr) {
                s.dialed = Some(addr);
            }
        }
        let first = s.conns == 1;
        if first {
            self.emit(NetEvent::PeerConnected(peer));
        }
        if private {
            if matches!(
                self.peers.get(&peer).map(|s| &s.auth),
                Some(AuthState::Rejected { .. })
            ) {
                let _ = self.swarm.disconnect_peer_id(peer);
                return;
            }
            let unverified: usize = self
                .peers
                .values()
                .filter(|s| s.verified.is_none() && !s.ready())
                .map(|s| s.conns)
                .sum();
            let this_unverified = self
                .peers
                .get(&peer)
                .is_some_and(|s| s.verified.is_none() && !s.ready());
            if this_unverified && unverified > self.cfg.limits.max_unverified_connections {
                tracing::debug!(%peer, unverified, "too many unverified connections; closing");
                let _ = self.swarm.disconnect_peer_id(peer);
                return;
            }
            self.send_auth(peer);
        } else if first {
            // Public mode: ready as soon as connected.
            if let Some(s) = self.peers.get_mut(&peer) {
                s.auth = AuthState::Pending {
                    since: Instant::now(),
                };
            }
            self.mark_ready(peer, None);
        }
    }

    fn on_disconnected(&mut self, peer: PeerId) {
        let blocked = self.blocked_until.contains_key(&peer);
        if blocked {
            if let Some(s) = self.peers.get_mut(&peer) {
                s.conns = 0;
                s.relayed.clear();
                s.direct.clear();
                s.direct_heard = None;
            }
        } else {
            self.peers.remove(&peer);
        }
        self.reach.stop_waiting(&peer);
        // Rate buckets are kept (the limiter is bounded): reconnecting must
        // not refill them.
        self.handler.peer_gone(&peer);
        self.emit(NetEvent::PeerDisconnected(peer));
        if let Some(ws) = self.waiters.remove(&peer) {
            for w in ws {
                let _ = w.send(Err(NetError::Dial {
                    peer: peer.to_string(),
                    reason: "connection closed".into(),
                }));
            }
        }
    }

    fn on_behaviour(&mut self, ev: BehaviourEvent) {
        match &ev {
            BehaviourEvent::Auth(e) => self.track(Proto::Auth, e),
            BehaviourEvent::Session(e) => self.track(Proto::Session, e),
            BehaviourEvent::Forward(e) => self.track(Proto::Forward, e),
            BehaviourEvent::Relay(e) => self.track(Proto::Relay, e),
            BehaviourEvent::Chunk(e) => self.track(Proto::Chunk, e),
            BehaviourEvent::Announce(e) => self.track(Proto::Announce, e),
            _ => {}
        }
        match ev {
            BehaviourEvent::Auth(e) => self.on_auth(e),
            BehaviourEvent::Session(e) => self.on_session(e),
            BehaviourEvent::Forward(e) => self.on_forward(e),
            BehaviourEvent::Relay(e) => self.on_relay(e),
            BehaviourEvent::Chunk(e) => self.on_chunk(e),
            BehaviourEvent::Announce(e) => self.on_announce(e),
            BehaviourEvent::Kad(e) => self.on_kad(e),
            BehaviourEvent::Identify(identify::Event::Received {
                connection_id,
                peer_id,
                info,
            }) => {
                self.heard_on(peer_id, connection_id);
                // Another machine's loopback address is our own machine:
                // keep them only for a peer we reach that way.
                let local = self.peers.get(&peer_id).is_some_and(|s| s.local);
                let addrs: Vec<Multiaddr> = info
                    .listen_addrs
                    .into_iter()
                    .filter(|a| local || !is_loopback(a))
                    .take(16)
                    .collect();
                for a in &addrs {
                    self.swarm.add_peer_address(peer_id, a.clone());
                }
                let ready = self.peer_ready(&peer_id);
                if let Some(s) = self.peers.get_mut(&peer_id) {
                    s.listen_addrs = addrs.clone();
                }
                if ready {
                    for a in addrs {
                        self.swarm.behaviour_mut().kad.add_address(&peer_id, a);
                    }
                }
            }
            BehaviourEvent::Ping(ping::Event {
                peer,
                connection,
                result: Ok(_),
            }) => self.heard_on(peer, connection),
            BehaviourEvent::Autonat(libp2p::autonat::Event::StatusChanged { old, new }) => {
                tracing::info!(?old, ?new, "NAT status changed");
                self.reach
                    .set_nat_public(matches!(&new, NatStatus::Public(a) if !is_relayed(a)));
            }
            BehaviourEvent::Dcutr(dcutr::Event {
                remote_peer_id,
                result,
            }) => match result {
                Ok(_) => tracing::info!(peer = %remote_peer_id, "direct connection established"),
                Err(e) => {
                    tracing::info!(peer = %remote_peer_id, error = %e, "using the relay");
                    self.reach.punch_failed(remote_peer_id, Instant::now());
                    if self.reach.waiting(&remote_peer_id) {
                        self.release(remote_peer_id);
                    }
                }
            },
            BehaviourEvent::RelayClient(e) => tracing::debug!(?e, "relay client"),
            _ => {}
        }
    }

    fn on_auth(&mut self, e: rr::Event<AuthRequest, AuthResponse>) {
        match e {
            rr::Event::Message { peer, message, .. } => match message {
                rr::Message::Request {
                    request, channel, ..
                } => {
                    let resp = if self.gate.is_none() {
                        AuthResponse::Error(ErrorMsg::new(ErrorCode::Unsupported, "public node"))
                    } else if !self.rate.check(
                        &(peer, Proto::Auth),
                        self.cfg.limits.rates.auth,
                        Instant::now(),
                    ) {
                        AuthResponse::Error(ErrorMsg::new(
                            ErrorCode::RateLimited,
                            "too many auth attempts",
                        ))
                    } else if matches!(
                        self.peers.get(&peer).map(|s| &s.auth),
                        Some(AuthState::Rejected { .. })
                    ) {
                        // Already refused (their verdict on us, or ours on
                        // them, arrived first); just answer.
                        AuthResponse::Error(ErrorMsg::new(
                            ErrorCode::Unauthorized,
                            "not a member of this swarm",
                        ))
                    } else {
                        match self.verify_hello(peer, &request.0) {
                            Ok(m) => {
                                self.peer_verified(peer, m);
                                match &self.gate {
                                    Some(g) => AuthResponse::Ok(Box::new(g.own_hello().clone())),
                                    None => AuthResponse::Error(ErrorMsg::new(
                                        ErrorCode::Internal,
                                        "no gate",
                                    )),
                                }
                            }
                            Err(why) => {
                                self.reject(peer, format!("inbound handshake: {why}"));
                                AuthResponse::Error(ErrorMsg::new(
                                    ErrorCode::Unauthorized,
                                    "not a member of this swarm",
                                ))
                            }
                        }
                    };
                    // A refusal is not followed by an immediate close: the
                    // tick closes rejected peers after a grace period, so
                    // this response and the peer's own verdict on us are
                    // both delivered (closing at once raced them and could
                    // leave one side unaware it had been refused).
                    let _ = self.swarm.behaviour_mut().auth.send_response(channel, resp);
                }
                rr::Message::Response {
                    request_id,
                    response,
                } => {
                    self.out_auth.remove(&request_id);
                    match response {
                        AuthResponse::Ok(h) => match self.verify_hello(peer, &h) {
                            Ok(m) => self.peer_accepted_us(peer, m),
                            Err(why) => {
                                self.reject(peer, format!("outbound handshake: {why}"));
                            }
                        },
                        AuthResponse::Error(e) => {
                            self.reject(peer, format!("peer refused us: {}", e.message));
                        }
                    }
                }
            },
            rr::Event::ResponseSent { .. } => {}
            rr::Event::OutboundFailure {
                peer,
                request_id,
                error,
                ..
            } => {
                self.out_auth.remove(&request_id);
                tracing::debug!(%peer, %error, "auth request failed");
                let lost = matches!(
                    error,
                    rr::OutboundFailure::ConnectionClosed | rr::OutboundFailure::Io(_)
                );
                let mut again = false;
                if let Some(s) = self.peers.get_mut(&peer) {
                    // Allow one more attempt on the next connection.
                    s.auth_sent = false;
                    // Two dials can leave two connections, one of which
                    // closes at once. If another is still up there may be no
                    // "next connection": ask again on the one that is.
                    again =
                        lost && s.conns > 0 && !s.accepted_us && s.auth_retries < MAX_AUTH_RETRIES;
                    if again {
                        s.auth_retries += 1;
                    }
                }
                if again {
                    self.send_auth(peer);
                }
            }
            rr::Event::InboundFailure { peer, error, .. } => {
                tracing::debug!(%peer, %error, "inbound auth failed");
            }
        }
    }

    fn on_session(&mut self, e: rr::Event<SessionRequest, SessionResponse>) {
        match e {
            rr::Event::Message { peer, message, .. } => match message {
                rr::Message::Request {
                    request, channel, ..
                } => match self.admit(&peer, Proto::Session) {
                    Err(err) => {
                        let _ = self
                            .swarm
                            .behaviour_mut()
                            .session
                            .send_response(channel, SessionResponse::Error(err));
                    }
                    Ok(info) => {
                        let Some(permit) = self.permit() else {
                            let _ = self.swarm.behaviour_mut().session.send_response(
                                channel,
                                SessionResponse::Error(ErrorMsg::new(
                                    ErrorCode::Busy,
                                    "node overloaded",
                                )),
                            );
                            return;
                        };
                        let h = self.handler.clone();
                        let tx = self.replies_tx.clone();
                        tokio::spawn(async move {
                            let r = h.session(info, request).await;
                            drop(permit);
                            let _ = tx.send(InboundReply::Session(channel, r)).await;
                        });
                    }
                },
                rr::Message::Response {
                    request_id,
                    response,
                } => {
                    if let Some(tx) = self.out_session.remove(&request_id) {
                        let _ = tx.send(Ok(response));
                    }
                }
            },
            rr::Event::OutboundFailure {
                peer,
                request_id,
                error,
                ..
            } => {
                if let Some(tx) = self.out_session.remove(&request_id) {
                    let _ = tx.send(Err(rr_failure(peer, &error)));
                }
            }
            rr::Event::InboundFailure { peer, error, .. } => {
                tracing::debug!(%peer, %error, "inbound session failed")
            }
            rr::Event::ResponseSent { .. } => {}
        }
    }

    fn on_forward(&mut self, e: rr::Event<ForwardRequest, ForwardResponse>) {
        match e {
            rr::Event::Message { peer, message, .. } => match message {
                rr::Message::Request {
                    request, channel, ..
                } => match self.admit(&peer, Proto::Forward) {
                    Err(err) => {
                        let _ = self
                            .swarm
                            .behaviour_mut()
                            .forward
                            .send_response(channel, ForwardResponse::Error(err));
                    }
                    Ok(info) => {
                        let Some(permit) = self.permit() else {
                            let _ = self.swarm.behaviour_mut().forward.send_response(
                                channel,
                                ForwardResponse::Error(ErrorMsg::new(
                                    ErrorCode::Busy,
                                    "node overloaded",
                                )),
                            );
                            return;
                        };
                        let h = self.handler.clone();
                        let tx = self.replies_tx.clone();
                        tokio::spawn(async move {
                            let r = h.forward(info, request).await;
                            drop(permit);
                            let _ = tx.send(InboundReply::Forward(channel, r)).await;
                        });
                    }
                },
                rr::Message::Response {
                    request_id,
                    response,
                } => {
                    if let Some(tx) = self.out_forward.remove(&request_id) {
                        let _ = tx.send(Ok(response));
                    }
                }
            },
            rr::Event::OutboundFailure {
                peer,
                request_id,
                error,
                ..
            } => {
                if let Some(tx) = self.out_forward.remove(&request_id) {
                    let _ = tx.send(Err(rr_failure(peer, &error)));
                }
            }
            rr::Event::InboundFailure { peer, error, .. } => {
                tracing::debug!(%peer, %error, "inbound forward failed")
            }
            rr::Event::ResponseSent { .. } => {}
        }
    }

    fn on_relay(&mut self, e: rr::Event<RelayRequest, RelayResponse>) {
        match e {
            rr::Event::Message { peer, message, .. } => match message {
                rr::Message::Request {
                    request, channel, ..
                } => match self.admit(&peer, Proto::Relay) {
                    Err(err) => {
                        let _ = self
                            .swarm
                            .behaviour_mut()
                            .relay
                            .send_response(channel, RelayResponse::Error(err));
                    }
                    Ok(info) => {
                        let Some(permit) = self.permit() else {
                            let _ = self.swarm.behaviour_mut().relay.send_response(
                                channel,
                                RelayResponse::Error(ErrorMsg::new(
                                    ErrorCode::Busy,
                                    "node overloaded",
                                )),
                            );
                            return;
                        };
                        let h = self.handler.clone();
                        let tx = self.replies_tx.clone();
                        tokio::spawn(async move {
                            let r = h.relay(info, request).await;
                            drop(permit);
                            let _ = tx.send(InboundReply::Relay(channel, r)).await;
                        });
                    }
                },
                rr::Message::Response {
                    request_id,
                    response,
                } => {
                    if let Some(tx) = self.out_relay.remove(&request_id) {
                        let _ = tx.send(Ok(response));
                    }
                }
            },
            rr::Event::OutboundFailure {
                peer,
                request_id,
                error,
                ..
            } => {
                if let Some(tx) = self.out_relay.remove(&request_id) {
                    let _ = tx.send(Err(rr_failure(peer, &error)));
                }
            }
            rr::Event::InboundFailure { peer, error, .. } => {
                tracing::debug!(%peer, %error, "inbound relay failed")
            }
            rr::Event::ResponseSent { .. } => {}
        }
    }

    fn on_chunk(&mut self, e: rr::Event<ChunkRequest, ChunkResponse>) {
        match e {
            rr::Event::Message { peer, message, .. } => match message {
                rr::Message::Request {
                    request, channel, ..
                } => match self.admit(&peer, Proto::Chunk).and_then(|info| {
                    let r = self.cfg.limits.rates.chunk_bytes;
                    if self.rate.check_n(
                        &(peer, Proto::ChunkBytes),
                        r,
                        Instant::now(),
                        f64::from(request.len),
                    ) {
                        Ok(info)
                    } else {
                        Err(ErrorMsg::new(
                            ErrorCode::RateLimited,
                            "chunk byte budget spent; retry later",
                        ))
                    }
                }) {
                    Err(err) => {
                        let _ = self
                            .swarm
                            .behaviour_mut()
                            .chunk
                            .send_response(channel, ChunkResponse::Error(err));
                    }
                    Ok(info) => {
                        let Some(permit) = self.permit() else {
                            let _ = self.swarm.behaviour_mut().chunk.send_response(
                                channel,
                                ChunkResponse::Error(ErrorMsg::new(
                                    ErrorCode::Busy,
                                    "node overloaded",
                                )),
                            );
                            return;
                        };
                        let h = self.handler.clone();
                        let tx = self.replies_tx.clone();
                        tokio::spawn(async move {
                            let r = h.chunk(info, request).await;
                            drop(permit);
                            let _ = tx.send(InboundReply::Chunk(channel, r)).await;
                        });
                    }
                },
                rr::Message::Response {
                    request_id,
                    response,
                } => {
                    if let Some(tx) = self.out_chunk.remove(&request_id) {
                        let _ = tx.send(Ok(response));
                    }
                }
            },
            rr::Event::OutboundFailure {
                peer,
                request_id,
                error,
                ..
            } => {
                if let Some(tx) = self.out_chunk.remove(&request_id) {
                    let _ = tx.send(Err(rr_failure(peer, &error)));
                }
            }
            rr::Event::InboundFailure { peer, error, .. } => {
                tracing::debug!(%peer, %error, "inbound chunk failed")
            }
            rr::Event::ResponseSent { .. } => {}
        }
    }

    fn accept_records(&mut self, peer: &PeerId, recs: Vec<SignedProviderRecord>) -> usize {
        if !self.provider_allowed(peer) {
            return 0;
        }
        let now = unix_now();
        let mut n = 0;
        for r in recs {
            match self.book.insert(r, peer, now) {
                Ok(_) => n += 1,
                Err(e) => tracing::debug!(%peer, error = %e, "record rejected"),
            }
        }
        n
    }

    fn on_announce(&mut self, e: rr::Event<AnnounceRequest, AnnounceResponse>) {
        match e {
            rr::Event::Message { peer, message, .. } => match message {
                rr::Message::Request {
                    request, channel, ..
                } => {
                    let resp = match self.admit(&peer, Proto::Announce) {
                        Err(err) => AnnounceResponse::Error(err),
                        Ok(_) => match request {
                            AnnounceRequest::Query { manifest_id } => AnnounceResponse::Records(
                                self.local_records
                                    .iter()
                                    .filter(|r| {
                                        manifest_id
                                            .is_none_or(|m| r.record_unverified().manifest_id == m)
                                    })
                                    .take(MAX_RECORDS)
                                    .cloned()
                                    .collect(),
                            ),
                            AnnounceRequest::Push(recs) => {
                                self.accept_records(&peer, recs);
                                AnnounceResponse::Ack
                            }
                        },
                    };
                    let _ = self
                        .swarm
                        .behaviour_mut()
                        .announce
                        .send_response(channel, resp);
                }
                rr::Message::Response {
                    request_id,
                    response,
                } => {
                    if let Some((p, reply)) = self.out_announce.remove(&request_id) {
                        let r = match response {
                            AnnounceResponse::Records(recs) => Ok(self.accept_records(&p, recs)),
                            AnnounceResponse::Ack => Ok(0),
                            AnnounceResponse::Error(e) => Err(NetError::Request {
                                peer: p,
                                reason: e.to_string(),
                            }),
                        };
                        if let Some(reply) = reply {
                            let _ = reply.send(r);
                        }
                    }
                }
            },
            rr::Event::OutboundFailure {
                peer,
                request_id,
                error,
                ..
            } => {
                if let Some((_, Some(reply))) = self.out_announce.remove(&request_id) {
                    let _ = reply.send(Err(rr_failure(peer, &error)));
                }
            }
            rr::Event::InboundFailure { peer, error, .. } => {
                tracing::debug!(%peer, %error, "inbound announce failed")
            }
            rr::Event::ResponseSent { .. } => {}
        }
    }

    fn on_kad(&mut self, e: kad::Event) {
        match e {
            kad::Event::OutboundQueryProgressed {
                id, result, step, ..
            } => match result {
                kad::QueryResult::GetProviders(r) => {
                    let done = match r {
                        Ok(kad::GetProvidersOk::FoundProviders { providers, .. }) => {
                            if let Some((set, _)) = self.provider_queries.get_mut(&id) {
                                set.extend(providers);
                            }
                            step.last
                        }
                        Ok(kad::GetProvidersOk::FinishedWithNoAdditionalRecord { .. }) => true,
                        Err(e) => {
                            tracing::debug!(error = %e, "provider lookup failed");
                            true
                        }
                    };
                    if done {
                        if let Some((set, Some(reply))) = self.provider_queries.remove(&id) {
                            let _ = reply.send(set);
                        }
                        if let Some(mut q) = self.swarm.behaviour_mut().kad.query_mut(&id) {
                            q.finish();
                        }
                    }
                }
                kad::QueryResult::StartProviding(Err(e))
                | kad::QueryResult::RepublishProvider(Err(e)) => {
                    tracing::debug!(error = %e, "DHT announcement incomplete");
                }
                _ => {}
            },
            // Announcements made before the DHT knew a bootstrap peer went
            // nowhere; make them again now that it does.
            kad::Event::RoutingUpdated {
                peer,
                is_new_peer: true,
                ..
            } if self.reach.is_seed(&peer) => {
                for k in self.provided.iter().cloned().collect::<Vec<_>>() {
                    if let Err(e) = self.swarm.behaviour_mut().kad.start_providing(k) {
                        tracing::debug!(error = %e, "cannot announce in the DHT");
                    }
                }
            }
            kad::Event::InboundRequest {
                request: kad::InboundRequest::AddProvider { record: Some(rec) },
            } => {
                let peer = rec.provider;
                if self.is_private() && !self.peer_ready(&peer) {
                    tracing::debug!(%peer, "DHT announcement from a peer not ready yet; ignored");
                } else if let Err(e) = self.swarm.behaviour_mut().kad.store_mut().add_provider(rec)
                {
                    tracing::debug!(error = %e, "provider record not stored");
                } else {
                    tracing::debug!(%peer, "DHT announcement stored");
                }
            }
            _ => {}
        }
    }
}

use libp2p::kad::store::RecordStore as _;
