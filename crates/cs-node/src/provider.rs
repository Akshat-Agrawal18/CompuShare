//! Provider service: serves one block range of one model to the network.
//!
//! Every request is validated before it reaches the engine:
//!
//! - sessions: manifest and layer range must match exactly what is served,
//!   `n_ctx` must fit the per-session limit, and per-peer, global session and
//!   total-context budgets must have room;
//! - forward: the session must exist, belong to the requesting peer and
//!   predate the last engine restart; `step` must be the next expected one;
//!   the tensor's dtype must match the session and `n_embd` the model; `pos`
//!   must not exceed the session length and `pos + n_tokens` must fit
//!   `n_ctx`.
//!
//! Network session ids are random and distinct from the engine session ids,
//! so peers never name engine state directly. Idle sessions are evicted.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use cs_net::{InboundHandler, PeerId, PeerInfo};
use cs_proto::announce::{MAX_RECORD_TTL_SECS, ProviderRecord, SignedProviderRecord};
use cs_proto::chunk::{ChunkRequest, ChunkResponse};
use cs_proto::ed25519_dalek::SigningKey;
use cs_proto::forward::{ForwardRequest, ForwardResponse};
use cs_proto::session::{MAX_SESSION_CTX, SessionRequest, SessionResponse};
use cs_proto::{
    Backend, DType, ErrorCode, ErrorMsg, LayerRange, ManifestId, PeerKey, SessionId, SwarmId,
};
use serde::Serialize;
use tokio::sync::Mutex;

use crate::chunks::ChunkServer;
use crate::engine::{BlockEngine, EngineFailure};
use crate::random_bytes;

/// Provider limits.
#[derive(Debug, Clone)]
pub struct ProviderConfig {
    /// Model served.
    pub manifest_id: ManifestId,
    /// Blocks served.
    pub layers: LayerRange,
    /// Compute backend (advertised).
    pub backend: Backend,
    /// Session slots in total.
    pub max_sessions: u32,
    /// Session slots one peer may hold.
    pub max_sessions_per_peer: u32,
    /// Largest `n_ctx` per session.
    pub n_ctx_max: u32,
    /// Sum of `n_ctx` over all open sessions (a proxy for KV memory).
    pub total_ctx_budget: u64,
    /// Sessions idle this long are closed.
    pub idle_timeout: Duration,
    /// Lifetime of signed records.
    pub record_ttl: Duration,
}

impl ProviderConfig {
    /// Defaults for a range.
    pub fn new(manifest_id: ManifestId, layers: LayerRange, n_ctx_max: u32) -> Self {
        Self {
            manifest_id,
            layers,
            backend: Backend::Cpu,
            max_sessions: 8,
            max_sessions_per_peer: 2,
            n_ctx_max,
            total_ctx_budget: u64::from(n_ctx_max) * 8,
            idle_timeout: Duration::from_secs(300),
            record_ttl: Duration::from_secs(600),
        }
    }
}

/// Counters, all monotonic except `sessions_open`.
#[derive(Debug, Default)]
pub struct ProviderMetrics {
    /// Sessions currently open.
    pub sessions_open: AtomicU64,
    /// Sessions opened.
    pub sessions_opened: AtomicU64,
    /// Session opens refused (budget, mismatch, draining).
    pub sessions_refused: AtomicU64,
    /// Sessions closed by idle eviction.
    pub sessions_evicted: AtomicU64,
    /// Successful forward steps.
    pub forwards_ok: AtomicU64,
    /// Forward steps refused by validation.
    pub forwards_rejected: AtomicU64,
    /// Forward steps that failed in the engine.
    pub forwards_failed: AtomicU64,
    /// Token rows processed.
    pub tokens_processed: AtomicU64,
    /// Engine restarts observed.
    pub engine_restarts: AtomicU64,
    /// Chunks served.
    pub chunks_served: AtomicU64,
}

/// A point-in-time copy of [`ProviderMetrics`].
#[derive(Debug, Clone, Copy, Default, Serialize, PartialEq, Eq)]
pub struct MetricsSnapshot {
    /// See [`ProviderMetrics`].
    pub sessions_open: u64,
    /// See [`ProviderMetrics`].
    pub sessions_opened: u64,
    /// See [`ProviderMetrics`].
    pub sessions_refused: u64,
    /// See [`ProviderMetrics`].
    pub sessions_evicted: u64,
    /// See [`ProviderMetrics`].
    pub forwards_ok: u64,
    /// See [`ProviderMetrics`].
    pub forwards_rejected: u64,
    /// See [`ProviderMetrics`].
    pub forwards_failed: u64,
    /// See [`ProviderMetrics`].
    pub tokens_processed: u64,
    /// See [`ProviderMetrics`].
    pub engine_restarts: u64,
    /// See [`ProviderMetrics`].
    pub chunks_served: u64,
}

impl ProviderMetrics {
    /// Copy the counters.
    pub fn snapshot(&self) -> MetricsSnapshot {
        let g = |a: &AtomicU64| a.load(Ordering::Relaxed);
        MetricsSnapshot {
            sessions_open: g(&self.sessions_open),
            sessions_opened: g(&self.sessions_opened),
            sessions_refused: g(&self.sessions_refused),
            sessions_evicted: g(&self.sessions_evicted),
            forwards_ok: g(&self.forwards_ok),
            forwards_rejected: g(&self.forwards_rejected),
            forwards_failed: g(&self.forwards_failed),
            tokens_processed: g(&self.tokens_processed),
            engine_restarts: g(&self.engine_restarts),
            chunks_served: g(&self.chunks_served),
        }
    }
}

fn inc(a: &AtomicU64) {
    a.fetch_add(1, Ordering::Relaxed);
}

#[derive(Debug)]
struct Session {
    owner: PeerId,
    engine_id: [u8; 16],
    n_ctx: u32,
    dtype: DType,
    len: u32,
    next_step: u64,
    in_flight: bool,
    generation: u64,
    last_used: Instant,
}

#[derive(Debug, Default)]
struct Sessions {
    map: HashMap<SessionId, Session>,
}

impl Sessions {
    fn count_for(&self, peer: &PeerId) -> u32 {
        self.map.values().filter(|s| s.owner == *peer).count() as u32
    }

    fn ctx_in_use(&self) -> u64 {
        self.map.values().map(|s| u64::from(s.n_ctx)).sum()
    }
}

/// Serves `/compushare/2/session`, `/compushare/2/forward` and
/// `/compushare/2/chunk`.
pub struct ProviderService {
    cfg: ProviderConfig,
    engine: Arc<dyn BlockEngine>,
    sessions: Mutex<Sessions>,
    metrics: ProviderMetrics,
    draining: AtomicBool,
    seq: AtomicU64,
    /// Measured tokens per second (single session decode), f32 bits.
    throughput_bits: AtomicU64,
    chunks: Option<ChunkServer>,
}

impl std::fmt::Debug for ProviderService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderService")
            .field("cfg", &self.cfg)
            .field("metrics", &self.metrics.snapshot())
            .finish()
    }
}

fn err(code: ErrorCode, m: impl Into<String>) -> ErrorMsg {
    ErrorMsg::new(code, m)
}

impl ProviderService {
    /// A service over a loaded engine. `chunks` serves model data to peers.
    pub fn new(
        cfg: ProviderConfig,
        engine: Arc<dyn BlockEngine>,
        chunks: Option<ChunkServer>,
    ) -> Result<Self, String> {
        let shape = engine.shape();
        if cfg.layers.end() > shape.n_layer {
            return Err(format!(
                "layers {}..{} exceed the model's {} layers",
                cfg.layers.start(),
                cfg.layers.end(),
                shape.n_layer
            ));
        }
        if cfg.n_ctx_max == 0 || cfg.n_ctx_max > MAX_SESSION_CTX {
            return Err("n_ctx_max out of range".into());
        }
        Ok(Self {
            cfg,
            engine,
            sessions: Mutex::new(Sessions::default()),
            metrics: ProviderMetrics::default(),
            draining: AtomicBool::new(false),
            // Start sequence numbers at the current time so that a restarted
            // provider's records replace its older ones.
            seq: AtomicU64::new(cs_net::unix_now().saturating_mul(1000)),
            throughput_bits: AtomicU64::new(0),
            chunks,
        })
    }

    /// Configuration.
    pub fn config(&self) -> &ProviderConfig {
        &self.cfg
    }

    /// Counters.
    pub fn metrics(&self) -> &ProviderMetrics {
        &self.metrics
    }

    fn throughput(&self) -> f32 {
        f64::from_bits(self.throughput_bits.load(Ordering::Relaxed)) as f32
    }

    fn observe_throughput(&self, rows: u32, took: Duration) {
        // Only single-row (decode) steps measure decode throughput.
        if rows != 1 || took.is_zero() {
            return;
        }
        let tps = 1.0 / took.as_secs_f64();
        let old = f64::from_bits(self.throughput_bits.load(Ordering::Relaxed));
        let new = if old == 0.0 {
            tps
        } else {
            old * 0.9 + tps * 0.1
        };
        self.throughput_bits.store(
            new.min(f64::from(cs_proto::announce::MAX_THROUGHPUT))
                .to_bits(),
            Ordering::Relaxed,
        );
    }

    /// Build and sign this provider's current record.
    pub async fn signed_record(
        &self,
        swarm_id: SwarmId,
        key: &SigningKey,
    ) -> Result<SignedProviderRecord, String> {
        let open = self.sessions.lock().await.map.len() as u32;
        let free = if self.draining.load(Ordering::Relaxed) {
            0
        } else {
            self.cfg.max_sessions.saturating_sub(open)
        };
        let now = cs_net::unix_now();
        let ttl = self.cfg.record_ttl.as_secs().clamp(1, MAX_RECORD_TTL_SECS);
        let rec = ProviderRecord {
            swarm_id,
            peer: PeerKey(key.verifying_key().to_bytes()),
            manifest_id: self.cfg.manifest_id,
            layers: self.cfg.layers,
            backend: self.cfg.backend,
            throughput_tps: self.throughput(),
            free_sessions: free,
            max_sessions: self.cfg.max_sessions,
            n_ctx_max: self.cfg.n_ctx_max,
            issued_at: now,
            expires_at: now + ttl,
            seq: self.seq.fetch_add(1, Ordering::Relaxed),
        };
        SignedProviderRecord::sign(rec, key).map_err(|e| e.to_string())
    }

    async fn open(
        &self,
        peer: &PeerInfo,
        manifest_id: ManifestId,
        layers: LayerRange,
        n_ctx: u32,
        dtype: DType,
    ) -> SessionResponse {
        let refuse = |e: ErrorMsg| {
            inc(&self.metrics.sessions_refused);
            SessionResponse::Error(e)
        };
        if self.draining.load(Ordering::Relaxed) {
            return refuse(err(ErrorCode::Busy, "provider is shutting down"));
        }
        if manifest_id != self.cfg.manifest_id {
            return refuse(err(ErrorCode::NotFound, "model not served here"));
        }
        if layers != self.cfg.layers {
            return refuse(err(
                ErrorCode::NotFound,
                "exactly the served layer range must be requested",
            ));
        }
        if n_ctx == 0 || n_ctx > self.cfg.n_ctx_max {
            return refuse(err(
                ErrorCode::Budget,
                format!("n_ctx must be in 1..={}", self.cfg.n_ctx_max),
            ));
        }
        let (net_id, engine_id) = match (random_bytes::<16>(), random_bytes::<16>()) {
            (Ok(a), Ok(b)) => (SessionId(a), b),
            _ => return refuse(err(ErrorCode::Internal, "random source failed")),
        };
        // Reserve under the lock so concurrent opens cannot overshoot budgets.
        {
            let mut s = self.sessions.lock().await;
            if s.map.len() as u32 >= self.cfg.max_sessions {
                return refuse(err(ErrorCode::Busy, "no free sessions"));
            }
            if s.count_for(&peer.peer_id) >= self.cfg.max_sessions_per_peer {
                return refuse(err(ErrorCode::Busy, "too many sessions for this peer"));
            }
            if s.ctx_in_use() + u64::from(n_ctx) > self.cfg.total_ctx_budget {
                return refuse(err(ErrorCode::Busy, "context budget exhausted"));
            }
            s.map.insert(
                net_id,
                Session {
                    owner: peer.peer_id,
                    engine_id,
                    n_ctx,
                    dtype,
                    len: 0,
                    next_step: 0,
                    in_flight: true,
                    generation: self.engine.generation(),
                    last_used: Instant::now(),
                },
            );
        }
        match self.engine.open_session(engine_id, n_ctx).await {
            Ok(()) => {
                let mut s = self.sessions.lock().await;
                if let Some(x) = s.map.get_mut(&net_id) {
                    x.in_flight = false;
                    x.generation = self.engine.generation();
                }
                inc(&self.metrics.sessions_opened);
                self.metrics
                    .sessions_open
                    .store(s.map.len() as u64, Ordering::Relaxed);
                tracing::debug!(peer = %peer.peer_id, session = %net_id, n_ctx, "session opened");
                SessionResponse::Opened {
                    session_id: net_id,
                    n_ctx,
                    idle_timeout_ms: u32::try_from(self.cfg.idle_timeout.as_millis())
                        .unwrap_or(u32::MAX),
                }
            }
            Err(e) => {
                self.sessions.lock().await.map.remove(&net_id);
                refuse(match e {
                    EngineFailure::Budget(m) => err(ErrorCode::Busy, m),
                    EngineFailure::Crashed(_) => err(ErrorCode::Internal, "engine failure"),
                    other => err(ErrorCode::Internal, other.to_string()),
                })
            }
        }
    }

    async fn close(&self, peer: &PeerInfo, id: SessionId) -> SessionResponse {
        let engine_id = {
            let mut s = self.sessions.lock().await;
            match s.map.get(&id) {
                Some(x) if x.owner == peer.peer_id => {}
                _ => return SessionResponse::Error(err(ErrorCode::NotFound, "no such session")),
            }
            let x = s.map.remove(&id);
            self.metrics
                .sessions_open
                .store(s.map.len() as u64, Ordering::Relaxed);
            x.map(|x| (x.engine_id, x.generation))
        };
        if let Some((eid, generation)) = engine_id
            && generation == self.engine.generation()
            && let Err(e) = self.engine.close_session(eid).await
        {
            tracing::debug!(error = %e, "engine close_session failed");
        }
        SessionResponse::Closed { session_id: id }
    }

    async fn forward_step(&self, peer: &PeerInfo, req: ForwardRequest) -> ForwardResponse {
        let reject = |e: ErrorMsg| {
            inc(&self.metrics.forwards_rejected);
            ForwardResponse::Error(e)
        };
        let shape = self.engine.shape();
        let t = &req.tensor;
        if t.n_embd() != shape.n_embd {
            return reject(err(
                ErrorCode::BadRequest,
                format!("n_embd must be {}", shape.n_embd),
            ));
        }
        let rows = t.n_tokens();
        let engine_id = {
            let mut s = self.sessions.lock().await;
            let gen_now = self.engine.generation();
            let Some(x) = s.map.get_mut(&req.session_id) else {
                return reject(err(ErrorCode::NotFound, "no such session"));
            };
            if x.owner != peer.peer_id {
                // Do not reveal that the session exists.
                return reject(err(ErrorCode::NotFound, "no such session"));
            }
            if x.generation != gen_now {
                s.map.remove(&req.session_id);
                return reject(err(ErrorCode::Expired, "session lost in an engine restart"));
            }
            if x.in_flight {
                return reject(err(
                    ErrorCode::BadState,
                    "a step is already in flight for this session",
                ));
            }
            if req.step != x.next_step {
                return reject(err(
                    ErrorCode::BadState,
                    format!("expected step {}", x.next_step),
                ));
            }
            if t.dtype() != x.dtype {
                return reject(err(
                    ErrorCode::BadRequest,
                    "dtype differs from the session's",
                ));
            }
            if req.pos > x.len {
                return reject(err(
                    ErrorCode::BadRequest,
                    "pos is beyond the session length",
                ));
            }
            match req.pos.checked_add(rows) {
                Some(end) if end <= x.n_ctx => {}
                _ => return reject(err(ErrorCode::Budget, "session context exhausted")),
            }
            x.in_flight = true;
            x.next_step += 1;
            x.last_used = Instant::now();
            x.engine_id
        };
        let started = Instant::now();
        let res = self.engine.forward(engine_id, req.pos, t).await;
        let took = started.elapsed();
        let mut s = self.sessions.lock().await;
        match res {
            Ok(out)
                if out.n_tokens() == rows
                    && out.n_embd() == shape.n_embd
                    && out.dtype() == t.dtype() =>
            {
                if let Some(x) = s.map.get_mut(&req.session_id) {
                    x.in_flight = false;
                    x.len = req.pos + rows;
                    x.last_used = Instant::now();
                }
                drop(s);
                inc(&self.metrics.forwards_ok);
                self.metrics
                    .tokens_processed
                    .fetch_add(u64::from(rows), Ordering::Relaxed);
                self.observe_throughput(rows, took);
                ForwardResponse::Ok {
                    step: req.step,
                    tensor: out,
                }
            }
            Ok(_) => {
                // The engine host already validates shapes; treat as a crash.
                s.map.remove(&req.session_id);
                inc(&self.metrics.forwards_failed);
                ForwardResponse::Error(err(ErrorCode::Internal, "engine returned a bad shape"))
            }
            Err(e) => {
                inc(&self.metrics.forwards_failed);
                let msg = match &e {
                    EngineFailure::Crashed(_) => {
                        inc(&self.metrics.engine_restarts);
                        // Every session is gone after a restart.
                        s.map.clear();
                        err(ErrorCode::Internal, "engine failure; session lost")
                    }
                    EngineFailure::Budget(m) => {
                        s.map.remove(&req.session_id);
                        err(ErrorCode::Budget, m.clone())
                    }
                    EngineFailure::BadRequest(m) | EngineFailure::BadState(m) => {
                        // The engine's KV state for this session is now unknown.
                        s.map.remove(&req.session_id);
                        err(ErrorCode::BadState, m.clone())
                    }
                };
                self.metrics
                    .sessions_open
                    .store(s.map.len() as u64, Ordering::Relaxed);
                ForwardResponse::Error(msg)
            }
        }
    }

    /// Close sessions idle longer than the timeout. Returns how many.
    pub async fn evict_idle(&self) -> usize {
        let cutoff = self.cfg.idle_timeout;
        let gen_now = self.engine.generation();
        let victims: Vec<([u8; 16], u64)> = {
            let mut s = self.sessions.lock().await;
            let ids: Vec<SessionId> = s
                .map
                .iter()
                .filter(|(_, x)| {
                    !x.in_flight && (x.last_used.elapsed() >= cutoff || x.generation != gen_now)
                })
                .map(|(id, _)| *id)
                .collect();
            let v = ids
                .iter()
                .filter_map(|id| s.map.remove(id))
                .map(|x| (x.engine_id, x.generation))
                .collect();
            self.metrics
                .sessions_open
                .store(s.map.len() as u64, Ordering::Relaxed);
            v
        };
        for (eid, generation) in &victims {
            inc(&self.metrics.sessions_evicted);
            if *generation == gen_now
                && let Err(e) = self.engine.close_session(*eid).await
            {
                tracing::debug!(error = %e, "closing idle session failed");
            }
        }
        victims.len()
    }

    /// Drop every session of a peer (it disconnected or lost membership).
    pub async fn drop_peer(&self, peer: &PeerId) {
        let victims: Vec<[u8; 16]> = {
            let mut s = self.sessions.lock().await;
            let ids: Vec<SessionId> = s
                .map
                .iter()
                .filter(|(_, x)| x.owner == *peer && !x.in_flight)
                .map(|(id, _)| *id)
                .collect();
            let v = ids
                .iter()
                .filter_map(|id| s.map.remove(id))
                .map(|x| x.engine_id)
                .collect();
            self.metrics
                .sessions_open
                .store(s.map.len() as u64, Ordering::Relaxed);
            v
        };
        for eid in victims {
            let _ = self.engine.close_session(eid).await;
        }
    }

    /// Stop admitting sessions, wait up to `grace` for in-flight steps, then
    /// close every session and stop the engine.
    pub async fn shutdown(&self, grace: Duration) {
        self.draining.store(true, Ordering::Relaxed);
        let deadline = Instant::now() + grace;
        loop {
            let busy = self.sessions.lock().await.map.values().any(|x| x.in_flight);
            if !busy || Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let all: Vec<[u8; 16]> = {
            let mut s = self.sessions.lock().await;
            let v = s.map.drain().map(|(_, x)| x.engine_id).collect();
            self.metrics.sessions_open.store(0, Ordering::Relaxed);
            v
        };
        for eid in all {
            let _ = self.engine.close_session(eid).await;
        }
        self.engine.shutdown().await;
    }

    /// Whether the service is draining.
    pub fn is_draining(&self) -> bool {
        self.draining.load(Ordering::Relaxed)
    }
}

/// Handler adapter so a provider can be handed to [`cs_net::Network::start`]
/// before it exists (the network must run while the model is placed and
/// loaded).
#[derive(Debug, Default)]
pub struct HandlerSlot {
    inner: std::sync::RwLock<Option<Arc<ProviderService>>>,
    chunks: std::sync::RwLock<Option<ChunkServer>>,
}

impl HandlerSlot {
    /// An empty slot (answers `NotFound` until filled).
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Install the provider.
    pub fn set(&self, p: Arc<ProviderService>) {
        if let Ok(mut g) = self.inner.write() {
            *g = Some(p);
        }
    }

    /// Serve model data even without a provider (e.g. a seeding node).
    pub fn set_chunks(&self, c: ChunkServer) {
        if let Ok(mut g) = self.chunks.write() {
            *g = Some(c);
        }
    }

    fn get(&self) -> Option<Arc<ProviderService>> {
        self.inner.read().ok().and_then(|g| g.clone())
    }

    fn chunk_server(&self) -> Option<ChunkServer> {
        self.chunks.read().ok().and_then(|g| g.clone())
    }
}

#[async_trait]
impl InboundHandler for ProviderService {
    async fn session(&self, peer: PeerInfo, req: SessionRequest) -> SessionResponse {
        match req {
            SessionRequest::Open {
                manifest_id,
                layers,
                n_ctx,
                dtype,
            } => self.open(&peer, manifest_id, layers, n_ctx, dtype).await,
            SessionRequest::Close { session_id } => self.close(&peer, session_id).await,
        }
    }

    async fn forward(&self, peer: PeerInfo, req: ForwardRequest) -> ForwardResponse {
        self.forward_step(&peer, req).await
    }

    async fn chunk(&self, _peer: PeerInfo, req: ChunkRequest) -> ChunkResponse {
        match &self.chunks {
            Some(c) => {
                let r = c.serve(&req).await;
                if matches!(r, ChunkResponse::Data(_)) {
                    inc(&self.metrics.chunks_served);
                }
                r
            }
            None => ChunkResponse::Error(err(ErrorCode::NotFound, "no model data served")),
        }
    }

    fn peer_gone(&self, _peer: &PeerId) {
        // Sessions survive short disconnects (the consumer may reconnect);
        // idle eviction reclaims them otherwise.
    }
}

#[async_trait]
impl InboundHandler for HandlerSlot {
    async fn session(&self, peer: PeerInfo, req: SessionRequest) -> SessionResponse {
        match self.get() {
            Some(p) => InboundHandler::session(&*p, peer, req).await,
            None => SessionResponse::Error(err(ErrorCode::NotFound, "not serving yet")),
        }
    }

    async fn forward(&self, peer: PeerInfo, req: ForwardRequest) -> ForwardResponse {
        match self.get() {
            Some(p) => InboundHandler::forward(&*p, peer, req).await,
            None => ForwardResponse::Error(err(ErrorCode::NotFound, "not serving yet")),
        }
    }

    async fn chunk(&self, peer: PeerInfo, req: ChunkRequest) -> ChunkResponse {
        if let Some(p) = self.get()
            && p.chunks.is_some()
        {
            return InboundHandler::chunk(&*p, peer, req).await;
        }
        match self.chunk_server() {
            Some(c) => c.serve(&req).await,
            None => ChunkResponse::Error(err(ErrorCode::NotFound, "no model data served")),
        }
    }
}

/// Run idle eviction every few seconds until the service drains.
pub async fn run_evictor(p: Arc<ProviderService>) {
    let every = (p.cfg.idle_timeout / 4).clamp(Duration::from_millis(200), Duration::from_secs(15));
    while !p.is_draining() {
        tokio::time::sleep(every).await;
        let n = p.evict_idle().await;
        if n > 0 {
            tracing::info!(n, "evicted idle sessions");
        }
    }
}

/// Re-sign and publish the provider's record every `every` until the
/// service drains.
pub async fn run_announcer(
    p: Arc<ProviderService>,
    net: cs_net::NetHandle,
    key: SigningKey,
    every: Duration,
) {
    while !p.is_draining() {
        match p.signed_record(net.swarm_id(), &key).await {
            Ok(r) => {
                if net.set_local_records(vec![r]).await.is_err() {
                    break;
                }
            }
            Err(e) => tracing::error!(error = %e, "cannot sign provider record"),
        }
        tokio::time::sleep(every).await;
    }
    let _ = net.set_local_records(Vec::new()).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::BlockShape;
    use cs_proto::Tensor;

    /// Adds 1.0 per block; tracks sessions like the real engine.
    #[derive(Default)]
    struct FakeBlocks {
        sessions: std::sync::Mutex<HashMap<[u8; 16], u32>>,
        fail_next: AtomicBool,
        generation: AtomicU64,
    }

    #[async_trait]
    impl BlockEngine for FakeBlocks {
        fn shape(&self) -> BlockShape {
            BlockShape {
                n_layer: 8,
                n_embd: 4,
            }
        }
        fn generation(&self) -> u64 {
            self.generation.load(Ordering::SeqCst)
        }
        async fn open_session(&self, id: [u8; 16], n_ctx: u32) -> Result<(), EngineFailure> {
            self.sessions.lock().unwrap().insert(id, n_ctx);
            Ok(())
        }
        async fn forward(
            &self,
            id: [u8; 16],
            _pos: u32,
            input: &Tensor,
        ) -> Result<Tensor, EngineFailure> {
            if self.fail_next.swap(false, Ordering::SeqCst) {
                self.generation.fetch_add(1, Ordering::SeqCst);
                self.sessions.lock().unwrap().clear();
                return Err(EngineFailure::Crashed("boom".into()));
            }
            if !self.sessions.lock().unwrap().contains_key(&id) {
                return Err(EngineFailure::BadState("unknown".into()));
            }
            let v: Vec<f32> = input.to_f32().iter().map(|x| x + 4.0).collect();
            Ok(Tensor::from_f32(input.n_tokens(), input.n_embd(), &v).unwrap())
        }
        async fn close_session(&self, id: [u8; 16]) -> Result<(), EngineFailure> {
            self.sessions.lock().unwrap().remove(&id);
            Ok(())
        }
        async fn shutdown(&self) {}
    }

    fn peer(n: u8) -> PeerInfo {
        let k = cs_identity::Keypair::from_seed(&[n; 32]);
        let pk = k.public_key().to_peer_key();
        PeerInfo {
            peer_id: cs_net::peer_id_from_key(&pk).unwrap(),
            key: pk,
            role: None,
            ip_prefix: None,
        }
    }

    fn svc() -> (Arc<FakeBlocks>, ProviderService) {
        let e = Arc::new(FakeBlocks::default());
        let mut cfg = ProviderConfig::new(ManifestId([1; 32]), LayerRange::new(0, 4).unwrap(), 64);
        cfg.max_sessions = 3;
        cfg.max_sessions_per_peer = 2;
        cfg.total_ctx_budget = 150;
        (e.clone(), ProviderService::new(cfg, e, None).unwrap())
    }

    fn open_req(n_ctx: u32) -> SessionRequest {
        SessionRequest::Open {
            manifest_id: ManifestId([1; 32]),
            layers: LayerRange::new(0, 4).unwrap(),
            n_ctx,
            dtype: DType::F32,
        }
    }

    async fn open(s: &ProviderService, p: &PeerInfo, n_ctx: u32) -> Result<SessionId, ErrorMsg> {
        match InboundHandler::session(s, p.clone(), open_req(n_ctx)).await {
            SessionResponse::Opened { session_id, .. } => Ok(session_id),
            SessionResponse::Error(e) => Err(e),
            other => panic!("{other:?}"),
        }
    }

    fn fwd(id: SessionId, step: u64, pos: u32, rows: u32, n_embd: u32) -> ForwardRequest {
        ForwardRequest {
            session_id: id,
            step,
            pos,
            tensor: Tensor::from_f32(rows, n_embd, &vec![1.0; (rows * n_embd) as usize]).unwrap(),
        }
    }

    async fn run(s: &ProviderService, p: &PeerInfo, r: ForwardRequest) -> Result<Tensor, ErrorMsg> {
        match InboundHandler::forward(s, p.clone(), r).await {
            ForwardResponse::Ok { tensor, .. } => Ok(tensor),
            ForwardResponse::Error(e) => Err(e),
        }
    }

    #[tokio::test]
    async fn forward_happy_path_and_validation() {
        let (_e, s) = svc();
        let a = peer(1);
        let id = open(&s, &a, 8).await.unwrap();
        let out = run(&s, &a, fwd(id, 0, 0, 3, 4)).await.unwrap();
        assert_eq!(out.to_f32(), vec![5.0; 12]);
        // Wrong step.
        assert_eq!(
            run(&s, &a, fwd(id, 5, 3, 1, 4)).await.unwrap_err().code,
            ErrorCode::BadState
        );
        // Wrong n_embd.
        assert_eq!(
            run(&s, &a, fwd(id, 1, 3, 1, 5)).await.unwrap_err().code,
            ErrorCode::BadRequest
        );
        // pos beyond length.
        assert_eq!(
            run(&s, &a, fwd(id, 1, 4, 1, 4)).await.unwrap_err().code,
            ErrorCode::BadRequest
        );
        // Context overflow.
        assert_eq!(
            run(&s, &a, fwd(id, 1, 3, 6, 4)).await.unwrap_err().code,
            ErrorCode::Budget
        );
        // Another peer cannot use the session.
        assert_eq!(
            run(&s, &peer(2), fwd(id, 1, 3, 1, 4))
                .await
                .unwrap_err()
                .code,
            ErrorCode::NotFound
        );
        // Rewind (failover replay / regeneration) is allowed.
        run(&s, &a, fwd(id, 1, 0, 2, 4)).await.unwrap();
        run(&s, &a, fwd(id, 2, 2, 1, 4)).await.unwrap();
        let m = s.metrics().snapshot();
        assert_eq!(m.forwards_ok, 3);
        assert_eq!(m.forwards_rejected, 5);
        assert_eq!(m.tokens_processed, 6);
    }

    #[tokio::test]
    async fn session_budgets() {
        let (_e, s) = svc();
        let (a, b) = (peer(1), peer(2));
        // Wrong range / manifest.
        let bad = SessionRequest::Open {
            manifest_id: ManifestId([1; 32]),
            layers: LayerRange::new(0, 3).unwrap(),
            n_ctx: 8,
            dtype: DType::F32,
        };
        assert!(
            matches!(InboundHandler::session(&s, a.clone(), bad).await, SessionResponse::Error(e) if e.code == ErrorCode::NotFound)
        );
        assert_eq!(open(&s, &a, 65).await.unwrap_err().code, ErrorCode::Budget);
        open(&s, &a, 50).await.unwrap();
        open(&s, &a, 50).await.unwrap();
        assert_eq!(
            open(&s, &a, 10).await.unwrap_err().code,
            ErrorCode::Busy,
            "per-peer limit"
        );
        assert_eq!(
            open(&s, &b, 60).await.unwrap_err().code,
            ErrorCode::Busy,
            "ctx budget"
        );
        open(&s, &b, 50).await.unwrap();
        assert_eq!(
            open(&s, &peer(3), 1).await.unwrap_err().code,
            ErrorCode::Busy,
            "global limit"
        );
        let rec = s
            .signed_record(SwarmId([0; 32]), &SigningKey::from_bytes(&[5; 32]))
            .await
            .unwrap();
        assert_eq!(rec.record_unverified().free_sessions, 0);
    }

    #[tokio::test]
    async fn close_and_idle_eviction() {
        let (e, mut s) = svc();
        s.cfg.idle_timeout = Duration::from_millis(0);
        let a = peer(1);
        let id = open(&s, &a, 8).await.unwrap();
        // Only the owner may close.
        assert!(matches!(
            InboundHandler::session(&s, peer(2), SessionRequest::Close { session_id: id }).await,
            SessionResponse::Error(_)
        ));
        assert_eq!(s.evict_idle().await, 1);
        assert!(e.sessions.lock().unwrap().is_empty());
        assert_eq!(
            run(&s, &a, fwd(id, 0, 0, 1, 4)).await.unwrap_err().code,
            ErrorCode::NotFound
        );
    }

    #[tokio::test]
    async fn engine_crash_drops_sessions() {
        let (e, s) = svc();
        let a = peer(1);
        let id = open(&s, &a, 8).await.unwrap();
        let id2 = open(&s, &a, 8).await.unwrap();
        e.fail_next.store(true, Ordering::SeqCst);
        assert_eq!(
            run(&s, &a, fwd(id, 0, 0, 1, 4)).await.unwrap_err().code,
            ErrorCode::Internal
        );
        assert_eq!(
            run(&s, &a, fwd(id2, 0, 0, 1, 4)).await.unwrap_err().code,
            ErrorCode::NotFound
        );
        assert_eq!(s.metrics().snapshot().engine_restarts, 1);
        // New sessions work again.
        let id3 = open(&s, &a, 8).await.unwrap();
        run(&s, &a, fwd(id3, 0, 0, 1, 4)).await.unwrap();
    }

    #[tokio::test]
    async fn shutdown_refuses_new_sessions() {
        let (e, s) = svc();
        let a = peer(1);
        open(&s, &a, 8).await.unwrap();
        s.shutdown(Duration::from_millis(10)).await;
        assert!(e.sessions.lock().unwrap().is_empty());
        assert_eq!(open(&s, &a, 8).await.unwrap_err().code, ErrorCode::Busy);
    }
}
