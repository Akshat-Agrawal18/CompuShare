//! Provider service: serves one block range of one model to the network.
//!
//! Every request is validated before it reaches the engine:
//!
//! - sessions: the manifest must be the one served and the layer range a
//!   contiguous part of the served range (a session over part of it runs
//!   only those layers), `n_ctx` must fit the per-session limit, and per-peer, global session and
//!   total-context budgets must have room;
//! - forward: the session must exist, belong to the requesting peer and
//!   predate the last engine restart; `step` must be the next expected one;
//!   the tensor's dtype must match the session and `n_embd` the model; `pos`
//!   must not exceed the session length and `pos + n_tokens` must fit
//!   `n_ctx`.
//!
//! Network session ids are random and distinct from the engine session ids,
//! so peers never name engine state directly. Idle sessions are evicted.
//!
//! Validated steps go through a small scheduler: steps of different
//! sessions that arrive while the engine is busy, or within
//! [`ProviderConfig::batch_window`] of each other, run as one engine batch
//! (`FORWARD_BATCH`) of up to [`ProviderConfig::batch_max_rows`] rows. Each
//! batch takes the oldest waiting step first and then one step per peer in
//! turn, so a peer with many sessions cannot crowd others out; per-peer row
//! budgets are charged before a step is queued, exactly as without
//! batching.
//!
//! Steps may also arrive over `/compushare/2/relay`, with their input handed
//! over by the previous provider of the route and their output handed on to
//! the next one; see [`relay`].

use std::collections::{HashMap, VecDeque};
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
    Tensor,
};
use serde::Serialize;
use tokio::sync::{Mutex, Notify, oneshot};

use crate::chunks::ChunkServer;
use crate::engine::{BatchStep, BlockEngine, EngineFailure};
use crate::random_bytes;

pub mod relay;
use cs_proto::relay::{RelayRequest, RelayResponse};
pub use relay::RelayLink;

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
    /// Most token rows in one forward request. Keep one request well inside
    /// the engine's request timeout on this hardware; consumers send at most
    /// 512 rows per request by default.
    pub max_rows_per_forward: u32,
    /// Token rows one peer may send per second, averaged (token bucket).
    pub peer_rows_per_sec: f64,
    /// Burst size of that bucket, in rows.
    pub peer_rows_burst: f64,
    /// How long the first step of a batch waits for steps of other
    /// sessions, when other sessions were active recently. Zero batches only
    /// the steps that queue up while the engine is busy.
    pub batch_window: Duration,
    /// Most token rows in one engine batch (a single larger step still runs,
    /// alone).
    pub batch_max_rows: u32,
    /// How long a relayed step waits for the previous provider's output.
    pub relay_wait: Duration,
    /// How long a hand-off that arrived before its step waits for it.
    pub relay_pass_wait: Duration,
    /// How long handing an output to the next provider may take.
    pub relay_pass_timeout: Duration,
}

/// Default for [`ProviderConfig::max_rows_per_forward`].
pub const DEFAULT_MAX_ROWS_PER_FORWARD: u32 = 512;
/// Default for [`ProviderConfig::batch_window`].
pub const DEFAULT_BATCH_WINDOW: Duration = Duration::from_millis(2);
/// Default for [`ProviderConfig::batch_max_rows`].
pub const DEFAULT_BATCH_MAX_ROWS: u32 = 512;
/// Most sessions in one engine batch (the engine computes up to 16 in one
/// graph).
pub const BATCH_MAX_ENTRIES: usize = 16;
/// A session counts as active (worth waiting for) this long after a step.
const ACTIVE_FOR: Duration = Duration::from_secs(1);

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
            max_rows_per_forward: DEFAULT_MAX_ROWS_PER_FORWARD,
            peer_rows_per_sec: 256.0,
            // A full prompt plus one failover replay of it.
            peer_rows_burst: f64::from(n_ctx_max.max(1)) * 2.0,
            batch_window: DEFAULT_BATCH_WINDOW,
            batch_max_rows: DEFAULT_BATCH_MAX_ROWS,
            relay_wait: Duration::from_secs(300),
            relay_pass_wait: Duration::from_secs(15),
            relay_pass_timeout: Duration::from_secs(120),
        }
    }
}

/// Per-peer token bucket over forwarded rows.
#[derive(Debug, Clone, Copy)]
struct RowBucket {
    tokens: f64,
    last: Instant,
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
    /// Engine batches that held more than one session's step.
    pub forward_batches: AtomicU64,
    /// Steps that ran in such batches.
    pub batched_steps: AtomicU64,
    /// Steps that arrived over `/compushare/2/relay`.
    pub relay_steps: AtomicU64,
    /// Outputs handed to the next provider.
    pub relay_handoffs: AtomicU64,
    /// Hand-offs to the next provider that failed.
    pub relay_handoff_failures: AtomicU64,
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
    /// See [`ProviderMetrics`].
    pub forward_batches: u64,
    /// See [`ProviderMetrics`].
    pub batched_steps: u64,
    /// See [`ProviderMetrics`].
    pub relay_steps: u64,
    /// See [`ProviderMetrics`].
    pub relay_handoffs: u64,
    /// See [`ProviderMetrics`].
    pub relay_handoff_failures: u64,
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
            forward_batches: g(&self.forward_batches),
            batched_steps: g(&self.batched_steps),
            relay_steps: g(&self.relay_steps),
            relay_handoffs: g(&self.relay_handoffs),
            relay_handoff_failures: g(&self.relay_handoff_failures),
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

/// Serves `/compushare/2/session`, `/compushare/2/forward`,
/// `/compushare/2/relay` and `/compushare/2/chunk`.
pub struct ProviderService {
    cfg: ProviderConfig,
    engine: Arc<dyn BlockEngine>,
    sessions: Mutex<Sessions>,
    metrics: Arc<ProviderMetrics>,
    batcher: Arc<Batcher>,
    /// Highest engine generation whose restart was counted.
    restarts_seen: AtomicU64,
    draining: AtomicBool,
    seq: AtomicU64,
    /// Measured tokens per second (single session decode), f32 bits.
    throughput_bits: AtomicU64,
    chunks: Option<ChunkServer>,
    /// Row budget per peer.
    rows: std::sync::Mutex<HashMap<PeerId, RowBucket>>,
    /// Peers whose connections closed, with the time; their sessions not
    /// used since are dropped.
    gone: std::sync::Mutex<HashMap<PeerId, Instant>>,
    /// Relayed steps and hand-offs waiting for each other.
    rendezvous: std::sync::Mutex<relay::Rendezvous>,
    /// How hand-offs reach other providers (none: relayed steps still run,
    /// but every hand-off fails).
    relay_link: std::sync::RwLock<Option<Arc<dyn RelayLink>>>,
    /// Woken whenever a step of any session finished.
    step_done: Notify,
}

/// Most peers with a row bucket; beyond this the oldest buckets are dropped
/// (which only ever makes the limiter more permissive).
const MAX_ROW_BUCKETS: usize = 4096;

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
        let metrics = Arc::new(ProviderMetrics::default());
        let batcher = Arc::new(Batcher {
            engine: engine.clone(),
            metrics: metrics.clone(),
            window: cfg.batch_window,
            max_rows: cfg.batch_max_rows.max(1),
            queue: std::sync::Mutex::new(Queue::default()),
            arrived: Notify::new(),
        });
        Ok(Self {
            restarts_seen: AtomicU64::new(engine.generation()),
            cfg,
            engine,
            sessions: Mutex::new(Sessions::default()),
            metrics,
            batcher,
            draining: AtomicBool::new(false),
            // Start sequence numbers at the current time so that a restarted
            // provider's records replace its older ones.
            seq: AtomicU64::new(cs_net::unix_now().saturating_mul(1000)),
            throughput_bits: AtomicU64::new(0),
            chunks,
            rows: std::sync::Mutex::new(HashMap::new()),
            gone: std::sync::Mutex::new(HashMap::new()),
            rendezvous: std::sync::Mutex::new(relay::Rendezvous::default()),
            relay_link: std::sync::RwLock::new(None),
            step_done: Notify::new(),
        })
    }

    /// Take `rows` from `peer`'s row budget. False when it is spent.
    fn take_rows(&self, peer: &PeerId, rows: u32) -> bool {
        let Ok(mut m) = self.rows.lock() else {
            return true;
        };
        let now = Instant::now();
        let (rate, burst) = (
            self.cfg.peer_rows_per_sec.max(0.0),
            self.cfg.peer_rows_burst.max(1.0),
        );
        if !m.contains_key(peer)
            && m.len() >= MAX_ROW_BUCKETS
            && let Some(old) = m.iter().min_by_key(|(_, b)| b.last).map(|(p, _)| *p)
        {
            m.remove(&old);
        }
        let b = m.entry(*peer).or_insert(RowBucket {
            tokens: burst,
            last: now,
        });
        let dt = now.saturating_duration_since(b.last).as_secs_f64();
        b.tokens = (b.tokens + dt * rate).min(burst);
        b.last = now;
        let need = f64::from(rows);
        if b.tokens >= need {
            b.tokens -= need;
            true
        } else {
            false
        }
    }

    /// Close an engine session unless the engine restarted since it was
    /// opened (a restart already dropped it).
    async fn close_engine_session(&self, eid: [u8; 16], generation: u64) {
        if generation == self.engine.generation()
            && let Err(e) = self.engine.close_session(eid).await
        {
            tracing::debug!(error = %e, "engine close_session failed");
        }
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
        if !self.cfg.layers.covers(&layers) {
            return refuse(err(
                ErrorCode::NotFound,
                format!(
                    "layers {}..{} are not all served here ({}..{} are)",
                    layers.start(),
                    layers.end(),
                    self.cfg.layers.start(),
                    self.cfg.layers.end()
                ),
            ));
        }
        if n_ctx == 0 || n_ctx > self.cfg.n_ctx_max {
            return refuse(err(
                ErrorCode::Budget,
                format!("n_ctx must be in 1..={}", self.cfg.n_ctx_max),
            ));
        }
        if !self.engine.accepts_dtype(dtype) {
            return refuse(err(
                ErrorCode::Unsupported,
                format!("dtype {dtype:?} is not supported by this engine"),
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
        // A session may cover any contiguous part of the served range, so
        // providers whose ranges overlap can still be chained.
        let opened = if layers == self.cfg.layers {
            self.engine.open_session(engine_id, n_ctx).await
        } else {
            self.engine
                .open_session_range(engine_id, n_ctx, layers)
                .await
        };
        match opened {
            Ok(()) => {
                let mut s = self.sessions.lock().await;
                let Some(x) = s.map.get_mut(&net_id) else {
                    // A crash or shutdown dropped the reservation meanwhile.
                    drop(s);
                    let _ = self.engine.close_session(engine_id).await;
                    return refuse(err(ErrorCode::Internal, "session lost while opening"));
                };
                x.in_flight = false;
                x.generation = self.engine.generation();
                inc(&self.metrics.sessions_opened);
                self.metrics
                    .sessions_open
                    .store(s.map.len() as u64, Ordering::Relaxed);
                tracing::info!(peer = %peer.peer_id, session = %net_id, n_ctx, "session opened");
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
                    EngineFailure::BadRequest(m) if layers != self.cfg.layers => {
                        err(ErrorCode::Unsupported, m)
                    }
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
        if let Some((eid, generation)) = engine_id {
            self.close_engine_session(eid, generation).await;
        }
        SessionResponse::Closed { session_id: id }
    }

    async fn forward_step(&self, peer: &PeerInfo, req: ForwardRequest) -> ForwardResponse {
        let r = self.forward_step_inner(peer, req).await;
        // Relayed steps waiting their turn look again.
        self.step_done.notify_waiters();
        r
    }

    async fn forward_step_inner(&self, peer: &PeerInfo, req: ForwardRequest) -> ForwardResponse {
        let reject = |e: ErrorMsg| {
            inc(&self.metrics.forwards_rejected);
            ForwardResponse::Error(e)
        };
        let shape = self.engine.shape();
        let t = &req.tensor;
        let rows = t.n_tokens();
        if let Err(e) = self.check_size(rows, t.n_embd()) {
            return reject(e);
        }
        let ((engine_id, generation), others) = {
            let mut s = self.sessions.lock().await;
            let gen_now = self.engine.generation();
            let s = &mut *s;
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
            if !self.take_rows(&peer.peer_id, rows) {
                return reject(err(
                    ErrorCode::RateLimited,
                    "row budget for this peer is spent; retry later",
                ));
            }
            x.in_flight = true;
            x.next_step += 1;
            x.last_used = Instant::now();
            let ids = (x.engine_id, x.generation);
            // Wait for company only when another session may send soon.
            let others = s.map.iter().any(|(id, o)| {
                *id != req.session_id && !o.in_flight && o.last_used.elapsed() < ACTIVE_FOR
            });
            (ids, others)
        };
        let step = BatchStep {
            id: engine_id,
            pos: req.pos,
            input: t.clone(),
        };
        let (res, took) = self.batcher.submit(peer.peer_id, step, others).await;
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
                // The engine host already validates shapes; drop the session
                // and free its engine state.
                s.map.remove(&req.session_id);
                self.metrics
                    .sessions_open
                    .store(s.map.len() as u64, Ordering::Relaxed);
                drop(s);
                inc(&self.metrics.forwards_failed);
                self.close_engine_session(engine_id, generation).await;
                ForwardResponse::Error(err(ErrorCode::Internal, "engine returned a bad shape"))
            }
            Err(e) => {
                inc(&self.metrics.forwards_failed);
                let (msg, close) = match &e {
                    EngineFailure::Crashed(_) => {
                        // Every step of a batch sees the same restart.
                        let g = self.engine.generation();
                        if self.restarts_seen.fetch_max(g, Ordering::SeqCst) < g {
                            inc(&self.metrics.engine_restarts);
                        }
                        // A restart loses every older session. Without one
                        // (a failed batch entry) the engine still holds them
                        // all: drop and close only this one.
                        let restarted = g != generation;
                        if restarted {
                            s.map.retain(|_, x| x.generation == g);
                        } else {
                            s.map.remove(&req.session_id);
                        }
                        (
                            err(ErrorCode::Internal, "engine failure; session lost"),
                            !restarted,
                        )
                    }
                    EngineFailure::Budget(m) => {
                        s.map.remove(&req.session_id);
                        (err(ErrorCode::Budget, m.clone()), true)
                    }
                    EngineFailure::BadRequest(m) | EngineFailure::BadState(m) => {
                        // The engine's KV state for this session is now unknown.
                        s.map.remove(&req.session_id);
                        (err(ErrorCode::BadState, m.clone()), true)
                    }
                };
                self.metrics
                    .sessions_open
                    .store(s.map.len() as u64, Ordering::Relaxed);
                drop(s);
                if close {
                    // The engine still holds the session (and its KV slot);
                    // without this every such failure leaks one slot.
                    self.close_engine_session(engine_id, generation).await;
                }
                ForwardResponse::Error(msg)
            }
        }
    }

    /// Limits on one step's input, whatever route it arrives by.
    fn check_size(&self, rows: u32, n_embd: u32) -> Result<(), ErrorMsg> {
        let want = self.engine.shape().n_embd;
        if n_embd != want {
            return Err(err(ErrorCode::BadRequest, format!("n_embd must be {want}")));
        }
        if rows > self.cfg.max_rows_per_forward {
            return Err(err(
                ErrorCode::Budget,
                format!(
                    "at most {} rows per forward request",
                    self.cfg.max_rows_per_forward
                ),
            ));
        }
        Ok(())
    }

    /// Close sessions idle longer than the timeout. Returns how many.
    pub async fn evict_idle(&self) -> usize {
        let cutoff = self.cfg.idle_timeout;
        let gen_now = self.engine.generation();
        let gone: HashMap<PeerId, Instant> = self
            .gone
            .lock()
            .map(|mut g| std::mem::take(&mut *g))
            .unwrap_or_default();
        let victims: Vec<([u8; 16], u64)> = {
            let mut s = self.sessions.lock().await;
            let ids: Vec<SessionId> = s
                .map
                .iter()
                .filter(|(_, x)| {
                    let left = gone.get(&x.owner).is_some_and(|at| x.last_used <= *at);
                    !x.in_flight
                        && (left || x.last_used.elapsed() >= cutoff || x.generation != gen_now)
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
            self.close_engine_session(*eid, *generation).await;
        }
        victims.len()
    }

    /// Drop every session of a peer (it disconnected or lost membership).
    pub async fn drop_peer(&self, peer: &PeerId) {
        let victims: Vec<([u8; 16], u64)> = {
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
                .map(|x| (x.engine_id, x.generation))
                .collect();
            self.metrics
                .sessions_open
                .store(s.map.len() as u64, Ordering::Relaxed);
            v
        };
        for (eid, generation) in victims {
            self.close_engine_session(eid, generation).await;
        }
    }

    /// Note that a peer's connections closed. Its sessions that are not used
    /// again are dropped at the next eviction pass (or right away through
    /// [`HandlerSlot`]).
    pub fn mark_gone(&self, peer: &PeerId) {
        if let Ok(mut g) = self.gone.lock() {
            if g.len() >= MAX_ROW_BUCKETS {
                g.clear();
            }
            g.insert(*peer, Instant::now());
        }
        // The row bucket stays: reconnecting must not refill it.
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

/// A queued step and where its result goes.
struct Job {
    peer: PeerId,
    step: BatchStep,
    tx: oneshot::Sender<(Result<Tensor, EngineFailure>, Duration)>,
}

#[derive(Default)]
struct Queue {
    jobs: VecDeque<Job>,
    /// A drain task is running.
    running: bool,
}

/// Collects concurrent steps into engine batches.
struct Batcher {
    engine: Arc<dyn BlockEngine>,
    metrics: Arc<ProviderMetrics>,
    window: Duration,
    max_rows: u32,
    queue: std::sync::Mutex<Queue>,
    arrived: Notify,
}

/// Which queued steps (peer, rows) go into the next batch, as indices in
/// queue order: the oldest step always (so nothing starves), then rounds of
/// one step per peer in arrival order while they fit `max_rows` and
/// `max_entries`.
fn pick_batch(jobs: &[(PeerId, u32)], max_rows: u32, max_entries: usize) -> Vec<usize> {
    let Some((first_peer, first_rows)) = jobs.first() else {
        return Vec::new();
    };
    let mut taken = vec![false; jobs.len()];
    taken[0] = true;
    let mut picked = vec![0];
    let mut rows = *first_rows;
    let mut per_peer: HashMap<PeerId, usize> = HashMap::from([(*first_peer, 1)]);
    'rounds: for round in 0..jobs.len() {
        for (i, (peer, n)) in jobs.iter().enumerate() {
            if picked.len() >= max_entries {
                break 'rounds;
            }
            let c = per_peer.get(peer).copied().unwrap_or(0);
            if taken[i] || c != round || rows.saturating_add(*n) > max_rows {
                continue;
            }
            taken[i] = true;
            picked.push(i);
            rows += n;
            per_peer.insert(*peer, c + 1);
        }
    }
    picked.sort_unstable();
    picked
}

impl Batcher {
    /// Queue a step and wait for its result and the engine time it took.
    /// `wait`: the first step of a batch may wait for others.
    async fn submit(
        self: &Arc<Self>,
        peer: PeerId,
        step: BatchStep,
        wait: bool,
    ) -> (Result<Tensor, EngineFailure>, Duration) {
        let (tx, rx) = oneshot::channel();
        let start = match self.queue.lock() {
            Ok(mut q) => {
                q.jobs.push_back(Job { peer, step, tx });
                !std::mem::replace(&mut q.running, true)
            }
            Err(_) => {
                return (
                    Err(EngineFailure::Crashed("batch queue poisoned".into())),
                    Duration::ZERO,
                );
            }
        };
        if start {
            // A task, so that a caller that goes away cannot strand the
            // steps of others.
            tokio::spawn(self.clone().drain(wait));
        } else {
            self.arrived.notify_one();
        }
        rx.await.unwrap_or_else(|_| {
            (
                Err(EngineFailure::Crashed("batch scheduler stopped".into())),
                Duration::ZERO,
            )
        })
    }

    fn queued(&self) -> (usize, u32) {
        self.queue.lock().map_or((0, 0), |q| {
            (
                q.jobs.len(),
                q.jobs.iter().map(|j| j.step.input.n_tokens()).sum(),
            )
        })
    }

    async fn drain(self: Arc<Self>, wait: bool) {
        if wait && !self.window.is_zero() {
            let deadline = tokio::time::Instant::now() + self.window;
            loop {
                let (n, rows) = self.queued();
                if n >= BATCH_MAX_ENTRIES || rows >= self.max_rows {
                    break;
                }
                if tokio::time::timeout_at(deadline, self.arrived.notified())
                    .await
                    .is_err()
                {
                    break;
                }
            }
        }
        loop {
            let batch: Vec<Job> = {
                let Ok(mut q) = self.queue.lock() else { return };
                if q.jobs.is_empty() {
                    q.running = false;
                    return;
                }
                let shape: Vec<(PeerId, u32)> = q
                    .jobs
                    .iter()
                    .map(|j| (j.peer, j.step.input.n_tokens()))
                    .collect();
                let pick = pick_batch(&shape, self.max_rows, BATCH_MAX_ENTRIES);
                let mut rest = VecDeque::with_capacity(q.jobs.len() - pick.len());
                let mut out = Vec::with_capacity(pick.len());
                for (i, j) in q.jobs.drain(..).enumerate() {
                    if pick.binary_search(&i).is_ok() {
                        out.push(j);
                    } else {
                        rest.push_back(j);
                    }
                }
                q.jobs = rest;
                out
            };
            let (steps, txs): (Vec<BatchStep>, Vec<_>) =
                batch.into_iter().map(|j| (j.step, j.tx)).unzip();
            if steps.len() > 1 {
                inc(&self.metrics.forward_batches);
                self.metrics
                    .batched_steps
                    .fetch_add(steps.len() as u64, Ordering::Relaxed);
            }
            let started = Instant::now();
            let mut results = self.engine.forward_batch(&steps).await;
            let took = started.elapsed();
            results.resize_with(steps.len(), || {
                Err(EngineFailure::Crashed(
                    "engine returned too few results".into(),
                ))
            });
            for (tx, r) in txs.into_iter().zip(results) {
                let _ = tx.send((r, took));
            }
            // Steps that queued during the compute go next, without waiting.
        }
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

    async fn relay(&self, peer: PeerInfo, req: RelayRequest) -> RelayResponse {
        ProviderService::relay(self, &peer, req).await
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

    fn peer_gone(&self, peer: &PeerId) {
        // Sessions the peer does not use again are dropped by the next
        // eviction pass.
        self.mark_gone(peer);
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

    async fn relay(&self, peer: PeerInfo, req: RelayRequest) -> RelayResponse {
        match self.get() {
            Some(p) => InboundHandler::relay(&*p, peer, req).await,
            None => RelayResponse::Error(err(ErrorCode::NotFound, "not serving yet")),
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

    fn peer_gone(&self, peer: &PeerId) {
        let Some(p) = self.get() else {
            return;
        };
        p.mark_gone(peer);
        // Free its sessions now rather than at the next eviction tick.
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move {
                p.evict_idle().await;
            });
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

    mod relay;

    /// Adds 1.0 per block; tracks sessions like the real engine.
    #[derive(Default)]
    struct FakeBlocks {
        sessions: std::sync::Mutex<HashMap<[u8; 16], u32>>,
        /// Layers per session opened over part of the range.
        ranges: std::sync::Mutex<HashMap<[u8; 16], LayerRange>>,
        /// Refuse sessions over part of the range.
        no_ranges: AtomicBool,
        fail_next: AtomicBool,
        /// Session opens take a while.
        slow_open: AtomicBool,
        /// Next forward fails like an engine failure without a restart.
        internal_next: AtomicBool,
        /// Next forward fails with BAD_ARG (e.g. a non-finite result).
        bad_next: AtomicBool,
        /// Refuse f16 sessions.
        no_f16: AtomicBool,
        generation: AtomicU64,
        /// Sizes of the forward_batch calls.
        batches: std::sync::Mutex<Vec<usize>>,
    }

    /// Engine-side session limit of the fake, like `max_sessions` in LOAD.
    const FAKE_ENGINE_SESSIONS: usize = 3;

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
        fn accepts_dtype(&self, dtype: DType) -> bool {
            dtype == DType::F32 || !self.no_f16.load(Ordering::SeqCst)
        }
        async fn open_session(&self, id: [u8; 16], n_ctx: u32) -> Result<(), EngineFailure> {
            if self.slow_open.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            let mut s = self.sessions.lock().unwrap();
            if s.len() >= FAKE_ENGINE_SESSIONS {
                return Err(EngineFailure::Budget("max_sessions".into()));
            }
            s.insert(id, n_ctx);
            Ok(())
        }
        async fn open_session_range(
            &self,
            id: [u8; 16],
            n_ctx: u32,
            layers: LayerRange,
        ) -> Result<(), EngineFailure> {
            if self.no_ranges.load(Ordering::SeqCst) {
                return Err(EngineFailure::BadRequest("no partial ranges".into()));
            }
            self.open_session(id, n_ctx).await?;
            self.ranges.lock().unwrap().insert(id, layers);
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
            if self.internal_next.swap(false, Ordering::SeqCst) {
                return Err(EngineFailure::Crashed("batch entry".into()));
            }
            if !self.sessions.lock().unwrap().contains_key(&id) {
                return Err(EngineFailure::BadState("unknown".into()));
            }
            if self.bad_next.swap(false, Ordering::SeqCst) {
                return Err(EngineFailure::BadRequest("result is not finite".into()));
            }
            let add = self
                .ranges
                .lock()
                .unwrap()
                .get(&id)
                .map_or(4.0, |r| r.len() as f32);
            let v: Vec<f32> = input.to_f32().iter().map(|x| x + add).collect();
            Ok(Tensor::from_f32(input.n_tokens(), input.n_embd(), &v).unwrap())
        }
        async fn forward_batch(&self, steps: &[BatchStep]) -> Vec<Result<Tensor, EngineFailure>> {
            self.batches.lock().unwrap().push(steps.len());
            let mut out = Vec::new();
            for st in steps {
                out.push(self.forward(st.id, st.pos, &st.input).await);
            }
            out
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
        // A range that reaches outside the served one.
        let bad = SessionRequest::Open {
            manifest_id: ManifestId([1; 32]),
            layers: LayerRange::new(0, 5).unwrap(),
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
    async fn a_failure_without_restart_drops_only_its_session() {
        let (e, s) = svc();
        let a = peer(1);
        let id = open(&s, &a, 8).await.unwrap();
        let other = open(&s, &a, 8).await.unwrap();
        e.internal_next.store(true, Ordering::SeqCst);
        assert_eq!(
            run(&s, &a, fwd(id, 0, 0, 1, 4)).await.unwrap_err().code,
            ErrorCode::Internal
        );
        assert_eq!(e.sessions.lock().unwrap().len(), 1, "engine slot freed");
        run(&s, &a, fwd(other, 0, 0, 1, 4)).await.unwrap();
    }

    #[tokio::test]
    async fn an_open_that_lost_its_reservation_is_undone() {
        let (e, s) = svc();
        e.slow_open.store(true, Ordering::SeqCst);
        let a = peer(1);
        let (opened, ()) = tokio::join!(open(&s, &a, 8), s.shutdown(Duration::ZERO));
        assert_eq!(opened.unwrap_err().code, ErrorCode::Internal);
        assert!(e.sessions.lock().unwrap().is_empty());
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

    fn filled(id: SessionId, step: u64, pos: u32, rows: u32, v: f32) -> ForwardRequest {
        ForwardRequest {
            session_id: id,
            step,
            pos,
            tensor: Tensor::from_f32(rows, 4, &vec![v; (rows * 4) as usize]).unwrap(),
        }
    }

    #[tokio::test]
    async fn concurrent_sessions_are_batched() {
        let e = Arc::new(FakeBlocks::default());
        let mut cfg = ProviderConfig::new(ManifestId([1; 32]), LayerRange::new(0, 4).unwrap(), 64);
        cfg.max_sessions = 3;
        cfg.total_ctx_budget = 192;
        cfg.batch_window = Duration::from_millis(200);
        let s = Arc::new(ProviderService::new(cfg, e.clone(), None).unwrap());
        let (a, b) = (peer(1), peer(2));
        let ids = [
            open(&s, &a, 16).await.unwrap(),
            open(&s, &a, 16).await.unwrap(),
            open(&s, &b, 16).await.unwrap(),
        ];
        let owners = [&a, &a, &b];
        // Three sessions step at once: one engine batch, each gets its own
        // rows back (input value k + 4 blocks).
        let futs = (0..3).map(|k| {
            let (s, p, id) = (s.clone(), owners[k].clone(), ids[k]);
            async move { run(&s, &p, filled(id, 0, 0, 1 + k as u32, k as f32 * 10.0)).await }
        });
        let outs = futures::future::join_all(futs).await;
        for (k, o) in outs.into_iter().enumerate() {
            let t = o.unwrap();
            assert_eq!(t.n_tokens(), 1 + k as u32);
            assert!(t.to_f32().iter().all(|v| *v == k as f32 * 10.0 + 4.0));
        }
        assert_eq!(*e.batches.lock().unwrap(), vec![3]);
        let m = s.metrics().snapshot();
        assert_eq!(
            (m.forward_batches, m.batched_steps, m.forwards_ok),
            (1, 3, 3)
        );
        // Sessions advanced normally: the next steps continue at the new length.
        let futs = (0..3).map(|k| {
            let (s, p, id) = (s.clone(), owners[k].clone(), ids[k]);
            async move { run(&s, &p, filled(id, 1, 1 + k as u32, 1, 1.0)).await }
        });
        for o in futures::future::join_all(futs).await {
            assert_eq!(o.unwrap().to_f32(), vec![5.0; 4]);
        }
        // A lone session does not wait for the window.
        let e2 = Arc::new(FakeBlocks::default());
        let mut cfg = ProviderConfig::new(ManifestId([1; 32]), LayerRange::new(0, 4).unwrap(), 64);
        cfg.batch_window = Duration::from_secs(30);
        let s2 = ProviderService::new(cfg, e2.clone(), None).unwrap();
        let id = open(&s2, &a, 8).await.unwrap();
        let t0 = Instant::now();
        run(&s2, &a, fwd(id, 0, 0, 1, 4)).await.unwrap();
        assert!(t0.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn batch_picking_is_fair_and_bounded() {
        let (a, b, c) = (PeerId::random(), PeerId::random(), PeerId::random());
        // Peer a queued four steps before b and c queued one each.
        let q = [(a, 1), (a, 1), (a, 1), (a, 1), (b, 1), (c, 1)];
        // Room for three: the oldest, then one per other peer.
        assert_eq!(pick_batch(&q, 3, 16), vec![0, 4, 5]);
        assert_eq!(pick_batch(&q, 100, 4), vec![0, 1, 4, 5]);
        assert_eq!(pick_batch(&q, 100, 16), vec![0, 1, 2, 3, 4, 5]);
        // The oldest step always runs, even when larger than the cap.
        assert_eq!(pick_batch(&[(b, 900), (a, 1)], 512, 16), vec![0]);
        // Steps that do not fit are skipped, smaller later ones still go.
        assert_eq!(
            pick_batch(&[(a, 300), (b, 300), (c, 100)], 512, 16),
            vec![0, 2]
        );
        assert!(pick_batch(&[], 10, 10).is_empty());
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
    async fn failed_forwards_free_engine_sessions() {
        let (e, s) = svc();
        let a = peer(1);
        // Far more rounds than the engine has slots: each failure must
        // release its engine session.
        for _ in 0..(FAKE_ENGINE_SESSIONS * 4) {
            let id = open(&s, &a, 8).await.expect("open after failures");
            e.bad_next.store(true, Ordering::SeqCst);
            assert_eq!(
                run(&s, &a, fwd(id, 0, 0, 1, 4)).await.unwrap_err().code,
                ErrorCode::BadState
            );
        }
        assert!(e.sessions.lock().unwrap().is_empty());
        let id = open(&s, &a, 8).await.unwrap();
        run(&s, &a, fwd(id, 0, 0, 1, 4)).await.unwrap();
    }

    #[tokio::test]
    async fn unsupported_dtype_refused_at_open() {
        let (e, s) = svc();
        e.no_f16.store(true, Ordering::SeqCst);
        let req = SessionRequest::Open {
            manifest_id: ManifestId([1; 32]),
            layers: LayerRange::new(0, 4).unwrap(),
            n_ctx: 8,
            dtype: DType::F16,
        };
        assert!(matches!(
            InboundHandler::session(&s, peer(1), req).await,
            SessionResponse::Error(e) if e.code == ErrorCode::Unsupported
        ));
        assert!(e.sessions.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn sessions_over_part_of_the_served_range() {
        let (e, s) = svc();
        let a = peer(1);
        let part = |x: u32, y: u32| SessionRequest::Open {
            manifest_id: ManifestId([1; 32]),
            layers: LayerRange::new(x, y).unwrap(),
            n_ctx: 8,
            dtype: DType::F32,
        };
        // Reaching outside the served 0..4 is refused before the engine.
        assert!(matches!(
            InboundHandler::session(&s, a.clone(), part(2, 5)).await,
            SessionResponse::Error(e) if e.code == ErrorCode::NotFound
        ));
        assert!(e.sessions.lock().unwrap().is_empty());
        // Layers 1..3 only: the engine runs two layers, not four.
        let SessionResponse::Opened { session_id, .. } =
            InboundHandler::session(&s, a.clone(), part(1, 3)).await
        else {
            panic!("not opened");
        };
        let out = run(&s, &a, fwd(session_id, 0, 0, 1, 4)).await.unwrap();
        assert_eq!(out.to_f32(), vec![3.0; 4]);
        // The whole range still goes through the plain open.
        let whole = open(&s, &a, 8).await.unwrap();
        let out = run(&s, &a, fwd(whole, 0, 0, 1, 4)).await.unwrap();
        assert_eq!(out.to_f32(), vec![5.0; 4]);
        assert_eq!(e.ranges.lock().unwrap().len(), 1);

        // An engine that cannot do it: refused as unsupported, nothing leaks.
        let (e, s) = svc();
        e.no_ranges.store(true, Ordering::SeqCst);
        assert!(matches!(
            InboundHandler::session(&s, a.clone(), part(1, 3)).await,
            SessionResponse::Error(e) if e.code == ErrorCode::Unsupported
        ));
        assert!(e.sessions.lock().unwrap().is_empty());
        assert_eq!(s.sessions.lock().await.map.len(), 0);
        open(&s, &a, 8).await.unwrap();
    }

    #[tokio::test]
    async fn row_limits() {
        let e = Arc::new(FakeBlocks::default());
        let mut cfg = ProviderConfig::new(ManifestId([1; 32]), LayerRange::new(0, 4).unwrap(), 64);
        cfg.max_rows_per_forward = 16;
        cfg.peer_rows_per_sec = 0.0;
        cfg.peer_rows_burst = 24.0;
        let s = ProviderService::new(cfg, e, None).unwrap();
        let a = peer(1);
        let id = open(&s, &a, 64).await.unwrap();
        // Too many rows in one request.
        assert_eq!(
            run(&s, &a, fwd(id, 0, 0, 17, 4)).await.unwrap_err().code,
            ErrorCode::Budget
        );
        run(&s, &a, fwd(id, 0, 0, 16, 4)).await.unwrap();
        // 8 rows left in the bucket.
        assert_eq!(
            run(&s, &a, fwd(id, 1, 16, 9, 4)).await.unwrap_err().code,
            ErrorCode::RateLimited
        );
        run(&s, &a, fwd(id, 1, 16, 8, 4)).await.unwrap();
        // Another peer has its own bucket.
        let b = peer(2);
        let id_b = open(&s, &b, 64).await.unwrap();
        run(&s, &b, fwd(id_b, 0, 0, 16, 4)).await.unwrap();
    }

    #[tokio::test]
    async fn peer_gone_frees_its_sessions() {
        let (e, s) = svc();
        let (a, b) = (peer(1), peer(2));
        let ida = open(&s, &a, 8).await.unwrap();
        let idb = open(&s, &b, 8).await.unwrap();
        InboundHandler::peer_gone(&s, &a.peer_id);
        s.evict_idle().await;
        assert_eq!(e.sessions.lock().unwrap().len(), 1);
        assert_eq!(
            run(&s, &a, fwd(ida, 0, 0, 1, 4)).await.unwrap_err().code,
            ErrorCode::NotFound
        );
        run(&s, &b, fwd(idb, 0, 0, 1, 4)).await.unwrap();
        // A session opened after the peer came back is kept.
        let ida2 = open(&s, &a, 8).await.unwrap();
        s.evict_idle().await;
        run(&s, &a, fwd(ida2, 0, 0, 1, 4)).await.unwrap();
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
