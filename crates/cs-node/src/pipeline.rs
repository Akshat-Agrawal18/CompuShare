//! The consumer pipeline.
//!
//! The head engine runs locally (tokenize, embed, logits). Hidden states go
//! through a chain of providers chosen by [`crate::route`]. Every hop keeps
//! the inputs it was sent, so that:
//!
//! - **failover**: when a provider errors or times out, a replacement for
//!   the same range gets a new session and the hop's inputs are replayed
//!   from `pos = 0`; if no provider serves that exact range, the whole route
//!   is replanned and every token so far is replayed through the new chain;
//! - **audit**: on a random fraction of steps a second provider for the same
//!   range recomputes the step (catching up on inputs it has not seen) and
//!   the outputs are compared with a relative tolerance. On a mismatch both
//!   are recorded and the less trusted one is never used again; if that is
//!   the primary, the auditor (already in sync) takes over the hop.
//!
//! Three things keep the network from being the bottleneck:
//!
//! - **16-bit activations.** Hidden states cross the network as f16 by
//!   default, half the bytes of f32. If a value does not fit in f16 the
//!   run switches to f32 and replays; nothing is clipped.
//! - **Pipelined prefill.** With two or more hops the prompt is cut into
//!   chunks, and while hop 2 works on chunk 1, hop 1 already works on chunk
//!   2. The chain then costs about as much as its slowest hop, not the sum.
//! - **Sessions open in parallel** on every hop of a route.
//! - **Direct forwarding.** With two or more hops a step is handed from
//!   provider to provider (`/compushare/2/relay`) instead of coming back to
//!   the consumer between hops: the consumer uploads each hidden state once
//!   and the step costs about half a round trip per hop instead of a whole
//!   one. Every provider still reports its output to the consumer, so
//!   audits, failover and replay work as before; on any problem with a hand-off
//!   the step continues hop by hop the old way. See [`relayed`].

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use cs_net::{NetError, NetHandle, PeerId, RecordInfo};
use cs_proto::forward::{ForwardRequest, ForwardResponse, MAX_FORWARD_TENSOR_BYTES};
use cs_proto::relay::{RelayRequest, RelayResponse};
use cs_proto::session::{SessionRequest, SessionResponse};
use cs_proto::tensor::MAX_N_TOKENS;
use cs_proto::{DType, ErrorCode, LayerRange, ManifestId, SessionId, Tensor};
use serde::Serialize;
use tokio::sync::mpsc;

use crate::engine::{EngineFailure, HeadEngine};
use crate::route::{self, RouteConfig, RouteRequest};
use crate::sampling::{Rng, Sampler, SamplingParams};
use crate::speculative::{self, DraftModel, DraftSession};
use crate::stats::LocalStats;
use crate::text::{StopMatcher, Utf8Stream};

/// The network as the pipeline sees it.
#[async_trait]
pub trait Transport: Send + Sync + 'static {
    /// Verified records for a model.
    async fn find_records(&self, manifest: ManifestId) -> Vec<RecordInfo>;
    /// Session request.
    async fn session(&self, peer: PeerId, req: SessionRequest)
    -> Result<SessionResponse, NetError>;
    /// Forward request.
    async fn forward(&self, peer: PeerId, req: ForwardRequest)
    -> Result<ForwardResponse, NetError>;
    /// Relay request (direct forwarding). A transport without it fails, and
    /// the pipeline goes on hop by hop.
    async fn relay(&self, peer: PeerId, req: RelayRequest) -> Result<RelayResponse, NetError> {
        let _ = req;
        Err(NetError::Request {
            peer,
            reason: "relaying is not supported".into(),
        })
    }
}

#[async_trait]
impl Transport for NetHandle {
    async fn find_records(&self, manifest: ManifestId) -> Vec<RecordInfo> {
        NetHandle::find_records(self, manifest).await
    }
    async fn session(
        &self,
        peer: PeerId,
        req: SessionRequest,
    ) -> Result<SessionResponse, NetError> {
        NetHandle::session(self, peer, req).await
    }
    async fn forward(
        &self,
        peer: PeerId,
        req: ForwardRequest,
    ) -> Result<ForwardResponse, NetError> {
        NetHandle::forward(self, peer, req).await
    }
    async fn relay(&self, peer: PeerId, req: RelayRequest) -> Result<RelayResponse, NetError> {
        NetHandle::relay(self, peer, req).await
    }
}

/// Pipeline settings.
#[derive(Debug, Clone)]
pub struct PipelineConfig {
    /// Model.
    pub manifest_id: ManifestId,
    /// Route planner weights.
    pub route: RouteConfig,
    /// Fraction of steps audited (0 disables).
    pub audit_rate: f64,
    /// Largest accepted `‖a − b‖ / ‖a‖` between primary and auditor.
    pub audit_tolerance: f32,
    /// Failovers allowed in one generation.
    pub max_failovers: u32,
    /// Timeout for one hop's step.
    pub step_timeout: Duration,
    /// Most tokens per forward request during prefill.
    pub prefill_chunk: u32,
    /// Overlap prompt chunks across hops when the route has several.
    pub pipelined_prefill: bool,
    /// Smallest chunk the pipelined prefill cuts a prompt into.
    pub pipeline_min_chunk: u32,
    /// Element type of hidden states on the network. `F16` halves the
    /// bytes; a run falls back to `F32` if a value does not fit.
    pub wire_dtype: DType,
    /// Let providers hand each step straight to the next provider (see
    /// [`relayed`]). Off: every hop is a round trip from the consumer.
    pub direct_forwarding: bool,
    /// Hard cap on context.
    pub max_context: u32,
}

impl PipelineConfig {
    /// Defaults for a model; audits on (set `audit_rate` to 0 for private
    /// swarms if wanted).
    pub fn new(manifest_id: ManifestId) -> Self {
        Self {
            manifest_id,
            route: RouteConfig::default(),
            audit_rate: 0.05,
            audit_tolerance: 0.02,
            max_failovers: 8,
            step_timeout: Duration::from_secs(120),
            prefill_chunk: 512,
            pipelined_prefill: true,
            pipeline_min_chunk: 32,
            wire_dtype: DType::F16,
            direct_forwarding: true,
            max_context: 8192,
        }
    }
}

/// One generation request.
#[derive(Debug, Clone)]
pub struct GenerateParams {
    /// Most new tokens.
    pub max_tokens: u32,
    /// Sampling.
    pub sampling: SamplingParams,
    /// Stop sequences.
    pub stop: Vec<String>,
    /// Prepend BOS when tokenizing.
    pub add_bos: bool,
    /// Let the tokenizer parse special tokens in the prompt.
    pub parse_special: bool,
}

impl Default for GenerateParams {
    fn default() -> Self {
        Self {
            max_tokens: 256,
            sampling: SamplingParams::default(),
            stop: Vec::new(),
            add_bos: true,
            parse_special: false,
        }
    }
}

/// Why generation ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FinishReason {
    /// A stop sequence or end-of-sequence token.
    Stop,
    /// `max_tokens` or the context limit.
    Length,
    /// The receiver went away.
    Cancelled,
}

/// What happened during a generation.
#[derive(Debug, Clone, Serialize)]
pub struct GenSummary {
    /// Prompt tokens.
    pub prompt_tokens: u32,
    /// Generated tokens.
    pub completion_tokens: u32,
    /// Generated token ids (end-of-sequence excluded).
    pub completion_ids: Vec<i32>,
    /// Why it ended.
    pub finish: FinishReason,
    /// Hops replaced.
    pub failovers: u32,
    /// Steps audited.
    pub audits: u32,
    /// Audits that disagreed.
    pub audit_mismatches: u32,
    /// Final route: peer and layers.
    pub route: Vec<(String, u32, u32)>,
    /// Draft tokens proposed (speculative decoding; 0 without a draft).
    pub draft_proposed: u32,
    /// Draft tokens the main model accepted.
    pub draft_accepted: u32,
    /// Element type the hidden states ended up travelling in: `f16` or
    /// `f32`.
    pub wire_dtype: &'static str,
    /// Bytes of hidden states sent to providers.
    pub bytes_sent: u64,
    /// Bytes of hidden states received from providers.
    pub bytes_received: u64,
    /// Time from the start to the first sampled token, ms (route planning,
    /// session opens and prefill).
    pub prefill_ms: f64,
    /// Time spent generating after the first token, ms.
    pub decode_ms: f64,
    /// Steps that went through the whole route by direct forwarding.
    pub relayed_steps: u32,
    /// Steps that started relayed and finished hop by hop.
    pub relay_fallbacks: u32,
}

/// Streamed output.
#[derive(Debug, Clone)]
pub enum GenEvent {
    /// Generated text.
    Text(String),
}

/// Generation failures.
#[derive(Debug, thiserror::Error)]
pub enum PipelineError {
    /// No chain of providers covers the model.
    #[error("no route: {0}")]
    NoRoute(String),
    /// The prompt does not fit.
    #[error("prompt has {prompt} tokens; the context limit is {limit}")]
    ContextTooLong {
        /// Prompt tokens.
        prompt: u32,
        /// Limit.
        limit: u32,
    },
    /// Bad request parameters.
    #[error("invalid parameters: {0}")]
    InvalidParams(String),
    /// The local head engine failed.
    #[error("local engine: {0}")]
    Engine(#[from] EngineFailure),
    /// Providers kept failing.
    #[error("providers failed: {0}")]
    Providers(String),
}

/// The consumer.
pub struct Pipeline {
    head: Arc<dyn HeadEngine>,
    net: Arc<dyn Transport>,
    stats: Arc<LocalStats>,
    cfg: PipelineConfig,
    draft: Option<Arc<DraftModel>>,
}

impl std::fmt::Debug for Pipeline {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pipeline").field("cfg", &self.cfg).finish()
    }
}

#[derive(Debug)]
enum HopError {
    /// No replacement for this range: plan a new route.
    Replan,
    /// A value does not fit in f16: redo the run's sessions in f32.
    Widen,
    Fatal(PipelineError),
}

impl From<PipelineError> for HopError {
    fn from(e: PipelineError) -> Self {
        HopError::Fatal(e)
    }
}

#[derive(Debug, Clone)]
struct Hop {
    info: RecordInfo,
    /// Layers this hop runs (inside `info.record.layers`).
    layers: LayerRange,
    session: SessionId,
    step: u64,
    /// Inputs sent so far: (pos, tensor), contiguous from 0.
    history: Vec<(u32, Tensor)>,
}

#[derive(Debug)]
struct Auditor {
    info: RecordInfo,
    session: SessionId,
    step: u64,
    len: u32,
}

struct Run<'a> {
    p: &'a Pipeline,
    records: Vec<RecordInfo>,
    hops: Vec<Hop>,
    auditors: Vec<Option<Auditor>>,
    exclude: HashSet<PeerId>,
    n_layer: u32,
    n_ctx: u32,
    rng: Rng,
    failovers: u32,
    audits: u32,
    mismatches: u32,
    /// Sessions to close at the end: (peer, session).
    opened: Vec<(PeerId, SessionId)>,
    /// This generation's draft session (speculative decoding).
    draft_session: Option<DraftSession>,
    draft_proposed: u32,
    draft_accepted: u32,
    /// Element type of this run's sessions.
    dtype: DType,
    bytes_sent: AtomicU64,
    bytes_received: AtomicU64,
    relayed_steps: u32,
    relay_fallbacks: u32,
    /// Fallbacks that point at relaying itself (a hand-off that did not
    /// arrive, a provider that does not relay); past a few the run stops
    /// relaying.
    relay_strikes: u32,
}

/// Why a provider call failed.
#[derive(Debug)]
struct CallError {
    why: String,
    /// The provider's own error code, when it answered with an error.
    code: Option<ErrorCode>,
}

impl CallError {
    fn local(why: impl Into<String>) -> Self {
        Self {
            why: why.into(),
            code: None,
        }
    }
}

/// How a pipelined prefill ended.
enum Prefilled {
    /// Every chunk went through every hop; the last chunk's output.
    Done(Tensor),
    /// It stopped early. This many leading tokens are through every hop;
    /// the caller goes on one chunk at a time from there.
    Upto(usize),
}

fn rel_diff(a: &Tensor, b: &Tensor) -> f32 {
    let (x, y) = (a.to_f32(), b.to_f32());
    if x.len() != y.len() {
        return f32::INFINITY;
    }
    let mut num = 0f64;
    let mut den = 0f64;
    for (p, q) in x.iter().zip(&y) {
        let d = f64::from(*p) - f64::from(*q);
        num += d * d;
        den += f64::from(*p) * f64::from(*p);
    }
    (num.sqrt() / den.sqrt().max(1e-9)) as f32
}

impl Pipeline {
    /// A pipeline over a head engine and a transport.
    pub fn new(
        head: Arc<dyn HeadEngine>,
        net: Arc<dyn Transport>,
        stats: Arc<LocalStats>,
        cfg: PipelineConfig,
    ) -> Self {
        Self {
            head,
            net,
            stats,
            cfg,
            draft: None,
        }
    }

    /// Use a local draft model for speculative decoding (checked against
    /// this pipeline's head with [`DraftModel::new`]).
    pub fn with_draft(mut self, draft: Arc<DraftModel>) -> Self {
        self.draft = Some(draft);
        self
    }

    /// The draft model, if any.
    pub fn draft(&self) -> Option<&Arc<DraftModel>> {
        self.draft.as_ref()
    }

    /// The head engine.
    pub fn head(&self) -> &Arc<dyn HeadEngine> {
        &self.head
    }

    /// Configuration.
    pub fn config(&self) -> &PipelineConfig {
        &self.cfg
    }

    /// Context limit for prompts plus generated tokens.
    pub fn context_limit(&self) -> u32 {
        let t = self.head.info().n_ctx_train;
        if t == 0 {
            self.cfg.max_context
        } else {
            t.min(self.cfg.max_context)
        }
    }

    /// Tokenize `prompt` and generate.
    pub async fn generate_text(
        &self,
        prompt: &str,
        params: &GenerateParams,
        tx: mpsc::Sender<GenEvent>,
    ) -> Result<GenSummary, PipelineError> {
        let ids = self
            .head
            .tokenize(prompt, params.add_bos, params.parse_special)
            .await?;
        self.generate(ids, params, tx).await
    }

    /// Tokenize a rendered chat prompt part by part and generate. Only
    /// `special` parts may contain control tokens, and only when
    /// `params.parse_special` is set; message text is always plain.
    pub async fn generate_parts(
        &self,
        parts: &[crate::chat::PromptPart],
        params: &GenerateParams,
        tx: mpsc::Sender<GenEvent>,
    ) -> Result<GenSummary, PipelineError> {
        let mut ids = Vec::new();
        let mut first = true;
        for p in parts.iter().filter(|p| !p.text.is_empty()) {
            ids.extend(
                self.head
                    .tokenize(
                        &p.text,
                        params.add_bos && first,
                        params.parse_special && p.special,
                    )
                    .await?,
            );
            first = false;
        }
        self.generate(ids, params, tx).await
    }

    /// Generate from prompt token ids, streaming text to `tx`.
    pub async fn generate(
        &self,
        prompt: Vec<i32>,
        params: &GenerateParams,
        tx: mpsc::Sender<GenEvent>,
    ) -> Result<GenSummary, PipelineError> {
        params
            .sampling
            .validate()
            .map_err(PipelineError::InvalidParams)?;
        if prompt.is_empty() {
            return Err(PipelineError::InvalidParams("empty prompt".into()));
        }
        let info = self.head.info();
        let limit = self.context_limit();
        let plen = u32::try_from(prompt.len()).unwrap_or(u32::MAX);
        if plen >= limit {
            return Err(PipelineError::ContextTooLong {
                prompt: plen,
                limit,
            });
        }
        let max_new = params.max_tokens.min(limit - plen).max(1);
        let mut run = Run {
            p: self,
            records: Vec::new(),
            hops: Vec::new(),
            auditors: Vec::new(),
            exclude: HashSet::new(),
            n_layer: info.n_layer,
            n_ctx: plen + max_new,
            rng: Rng::from_entropy(),
            failovers: 0,
            audits: 0,
            mismatches: 0,
            opened: Vec::new(),
            draft_session: None,
            draft_proposed: 0,
            draft_accepted: 0,
            dtype: self.cfg.wire_dtype,
            bytes_sent: AtomicU64::new(0),
            bytes_received: AtomicU64::new(0),
            relayed_steps: 0,
            relay_fallbacks: 0,
            relay_strikes: 0,
        };
        let res = run.generate(prompt, params, max_new, &tx).await;
        run.close_all().await;
        if let (Some(d), Some(sess)) = (&self.draft, run.draft_session.take()) {
            d.close(sess).await;
        }
        if let (Some(d), Ok(sum)) = (&self.draft, &res)
            && sum.draft_proposed > 0
        {
            let total = d.stats();
            tracing::info!(
                proposed = sum.draft_proposed,
                accepted = sum.draft_accepted,
                rate = f64::from(sum.draft_accepted) / f64::from(sum.draft_proposed),
                overall_rate = total.acceptance_rate(),
                k = total.k,
                "speculative decoding"
            );
        }
        if let Err(e) = self.stats.save() {
            tracing::warn!(error = %e, "cannot save peer stats");
        }
        res
    }
}

impl Run<'_> {
    fn rows_per_request(&self) -> usize {
        let n_embd = self.p.head.info().n_embd.max(1) as usize;
        let by_bytes = MAX_FORWARD_TENSOR_BYTES / (n_embd * DType::F32.size());
        (self.p.cfg.prefill_chunk as usize)
            .min(by_bytes)
            .min(MAX_N_TOKENS as usize)
            .max(1)
    }

    async fn generate(
        &mut self,
        prompt: Vec<i32>,
        params: &GenerateParams,
        max_new: u32,
        tx: &mpsc::Sender<GenEvent>,
    ) -> Result<GenSummary, PipelineError> {
        let head = self.p.head.clone();
        let info = head.info();
        let started = Instant::now();
        self.records = self.p.net.find_records(self.p.cfg.manifest_id).await;
        self.plan_and_open().await?;

        let mut tokens = prompt;
        let prompt_tokens = tokens.len() as u32;
        let mut hidden = self.prefill(&tokens).await?;

        let mut sampler = Sampler::new(params.sampling.clone());
        let mut utf8 = Utf8Stream::new();
        let mut stops = StopMatcher::new(params.stop.clone());
        let mut completion = 0u32;
        let mut draft_rng = Rng::new(0);
        if let Some(d) = &self.p.draft
            && max_new > 1
        {
            match d.open(self.n_ctx).await {
                Ok(sess) => {
                    self.draft_session = Some(sess);
                    // Derived from the sampler, so a seed fixes the output.
                    draft_rng = Rng::new(sampler.rng().next_u64() ^ 0x5bd1_e995_7f4a_7c15);
                }
                Err(e) => {
                    tracing::warn!(error = %e, "cannot open a draft session; not speculating")
                }
            }
        }
        let mut logits = head.logits_last(&hidden).await?;
        // Tokens chosen but not yet emitted.
        let mut next = vec![sampler.sample(&mut logits, &tokens)];
        let prefill_ms = started.elapsed().as_secs_f64() * 1000.0;
        let decode_started = Instant::now();
        let finish = 'decode: loop {
            // Stop for a gone receiver even while no text is ready to send.
            if tx.is_closed() {
                break FinishReason::Cancelled;
            }
            for tok in next.drain(..) {
                if tok == info.eos {
                    break 'decode FinishReason::Stop;
                }
                tokens.push(tok);
                completion += 1;
                let piece = head.detokenize(&[tok]).await?;
                let (out, stopped) = stops.push(&utf8.push(&piece));
                if !out.is_empty() && tx.send(GenEvent::Text(out)).await.is_err() {
                    break 'decode FinishReason::Cancelled;
                }
                if stopped {
                    break 'decode FinishReason::Stop;
                }
                if completion >= max_new {
                    break 'decode FinishReason::Length;
                }
            }
            // The last token is chosen; the swarm has seen everything before it.
            let pos = tokens.len() - 1;
            let last = tokens[pos];
            let room = (max_new - completion) as usize;
            if let Some(out) = self
                .speculate(&tokens, room, params, &mut sampler, &mut draft_rng)
                .await?
            {
                next = out;
                continue;
            }
            hidden = self.step(pos as u32, &[last], &tokens).await?;
            let mut logits = head.logits_last(&hidden).await?;
            next.push(sampler.sample(&mut logits, &tokens));
        };
        if finish != FinishReason::Cancelled {
            let (rest, _) = stops.push(&utf8.finish());
            let rest = if finish == FinishReason::Stop && rest.is_empty() {
                rest
            } else {
                rest + &stops.finish()
            };
            if !rest.is_empty() {
                let _ = tx.send(GenEvent::Text(rest)).await;
            }
        }
        Ok(GenSummary {
            prompt_tokens,
            completion_tokens: completion,
            completion_ids: tokens[prompt_tokens as usize..].to_vec(),
            finish,
            failovers: self.failovers,
            audits: self.audits,
            audit_mismatches: self.mismatches,
            route: self
                .hops
                .iter()
                .map(|h| (h.info.peer_id.to_string(), h.layers.start(), h.layers.end()))
                .collect(),
            draft_proposed: self.draft_proposed,
            draft_accepted: self.draft_accepted,
            wire_dtype: match self.dtype {
                DType::F16 => "f16",
                DType::F32 => "f32",
            },
            bytes_sent: self.bytes_sent.load(Ordering::Relaxed),
            bytes_received: self.bytes_received.load(Ordering::Relaxed),
            prefill_ms,
            decode_ms: decode_started.elapsed().as_secs_f64() * 1000.0,
            relayed_steps: self.relayed_steps,
            relay_fallbacks: self.relay_fallbacks,
        })
    }

    /// One speculative step after `tokens` (whose last token the swarm has
    /// not seen): draft up to `room - 1` tokens, check them all in one pass
    /// and return the tokens to emit. `None` when there is no draft (no
    /// model, no room, or the draft engine failed, which turns speculation
    /// off for the rest of this generation).
    async fn speculate(
        &mut self,
        tokens: &[i32],
        room: usize,
        params: &GenerateParams,
        sampler: &mut Sampler,
        draft_rng: &mut Rng,
    ) -> Result<Option<Vec<i32>>, PipelineError> {
        let (Some(d), Some(sess)) = (self.p.draft.clone(), self.draft_session.as_mut()) else {
            return Ok(None);
        };
        let k = (d.k() as usize).min(room.saturating_sub(1));
        if k == 0 {
            return Ok(None);
        }
        let info = self.p.head.info();
        let drafts = match d
            .propose(sess, tokens, k, &params.sampling, info.eos, draft_rng)
            .await
        {
            Ok(v) if !v.is_empty() => v,
            Ok(_) => return Ok(None),
            Err(e) => {
                tracing::warn!(error = %e, "draft model failed; continuing without speculation");
                if let Some(s) = self.draft_session.take() {
                    d.close(s).await;
                }
                return Ok(None);
            }
        };
        let pos = tokens.len() - 1;
        let mut ids = Vec::with_capacity(drafts.len() + 1);
        ids.push(tokens[pos]);
        ids.extend(drafts.iter().map(|(t, _)| *t));
        let hidden = self.step(pos as u32, &ids, tokens).await?;
        let mut flat = self.p.head.logits_all(&hidden).await?;
        let nv = info.n_vocab as usize;
        if nv == 0 || flat.len() != ids.len() * nv {
            return Err(PipelineError::Engine(EngineFailure::BadState(format!(
                "head returned {} logits for {} rows",
                flat.len(),
                ids.len()
            ))));
        }
        let mut history = tokens.to_vec();
        let mut targets = Vec::with_capacity(ids.len());
        for (i, row) in flat.chunks_mut(nv).enumerate() {
            if i > 0 {
                history.push(ids[i]);
            }
            targets.push(params.sampling.dist(row, &history));
        }
        let (out, accepted) = speculative::verify(&drafts, &targets, sampler.rng());
        d.record(drafts.len(), accepted);
        self.draft_proposed += drafts.len() as u32;
        self.draft_accepted += accepted as u32;
        tracing::debug!(proposed = drafts.len(), accepted, "speculative step");
        Ok(Some(out))
    }

    fn route_request(&self) -> RouteRequest<'_> {
        RouteRequest {
            manifest_id: self.p.cfg.manifest_id,
            n_layer: self.n_layer,
            n_ctx: self.n_ctx,
            exclude: &self.exclude,
        }
    }

    fn charge_failover(&mut self, why: &str) -> Result<(), PipelineError> {
        self.failovers += 1;
        if self.failovers > self.p.cfg.max_failovers {
            return Err(PipelineError::Providers(format!(
                "too many failovers (last: {why})"
            )));
        }
        Ok(())
    }

    /// Plan a route over the known records and open a session on every hop.
    async fn plan_and_open(&mut self) -> Result<(), PipelineError> {
        let mut refreshed = false;
        loop {
            let plan = route::plan(
                &self.records,
                &self.route_request(),
                &self.p.stats,
                &self.p.cfg.route,
            );
            let Some(plan) = plan else {
                if !refreshed {
                    refreshed = true;
                    self.records = self.p.net.find_records(self.p.cfg.manifest_id).await;
                    continue;
                }
                return Err(PipelineError::NoRoute(format!(
                    "no chain of providers covers layers 0..{} with context {} ({} usable records)",
                    self.n_layer,
                    self.n_ctx,
                    self.records.len()
                )));
            };
            // Open every hop's session at once: one round trip for the
            // whole route instead of one per hop.
            let opens = futures::future::join_all(
                plan.iter().map(|h| self.open_session(&h.info, h.layers)),
            )
            .await;
            let mut hops = Vec::with_capacity(plan.len());
            let mut failed = false;
            for (h, r) in plan.into_iter().zip(opens) {
                match r {
                    Ok(session) => {
                        self.opened.push((h.info.peer_id, session));
                        hops.push(Hop {
                            info: h.info,
                            layers: h.layers,
                            session,
                            step: 0,
                            history: Vec::new(),
                        });
                    }
                    Err(why) => {
                        tracing::info!(peer = %h.info.peer_id, %why, "cannot open session; replanning");
                        self.exclude.insert(h.info.peer_id);
                        failed = true;
                    }
                }
            }
            if failed {
                for h in &hops {
                    self.close_session(h.info.peer_id, h.session).await;
                }
                self.charge_failover("session open failed")?;
                continue;
            }
            tracing::info!(
                route = ?hops.iter().map(|h| (h.info.peer_id.to_string(), h.layers.start(), h.layers.end())).collect::<Vec<_>>(),
                "route planned"
            );
            self.auditors = (0..hops.len()).map(|_| None).collect();
            self.hops = hops;
            return Ok(());
        }
    }

    /// Open a session for `layers` on a provider. The caller records it
    /// in `opened`.
    async fn open_session(
        &self,
        info: &RecordInfo,
        layers: LayerRange,
    ) -> Result<SessionId, String> {
        let req = SessionRequest::Open {
            manifest_id: self.p.cfg.manifest_id,
            layers,
            n_ctx: self.n_ctx,
            dtype: self.dtype,
        };
        let t = self.p.cfg.step_timeout;
        match tokio::time::timeout(t, self.p.net.session(info.peer_id, req)).await {
            Ok(Ok(SessionResponse::Opened {
                session_id, n_ctx, ..
            })) if n_ctx == self.n_ctx => Ok(session_id),
            Ok(Ok(SessionResponse::Opened { .. })) => {
                self.p.stats.failure(&info.peer_id);
                Err("provider granted a different context".into())
            }
            Ok(Ok(SessionResponse::Error(e))) => {
                if e.code != ErrorCode::Busy {
                    self.p.stats.failure(&info.peer_id);
                }
                Err(e.to_string())
            }
            Ok(Ok(other)) => {
                self.p.stats.failure(&info.peer_id);
                Err(format!("unexpected response {other:?}"))
            }
            Ok(Err(e)) => {
                self.p.stats.failure(&info.peer_id);
                Err(e.to_string())
            }
            Err(_) => {
                self.p.stats.failure(&info.peer_id);
                Err("timeout".into())
            }
        }
    }

    async fn close_session(&self, peer: PeerId, session_id: SessionId) {
        let f = self
            .p
            .net
            .session(peer, SessionRequest::Close { session_id });
        let _ = tokio::time::timeout(Duration::from_secs(5), f).await;
    }

    async fn close_all(&mut self) {
        let all = std::mem::take(&mut self.opened);
        let futs = all.into_iter().map(|(p, s)| self.close_session(p, s));
        futures::future::join_all(futs).await;
    }

    /// Open a session and remember it for the final cleanup.
    async fn open_tracked(
        &mut self,
        info: &RecordInfo,
        layers: LayerRange,
    ) -> Result<SessionId, String> {
        let id = self.open_session(info, layers).await?;
        self.opened.push((info.peer_id, id));
        Ok(id)
    }

    /// Embed `ids` in this run's wire dtype.
    async fn embed_wire(&self, ids: &[i32]) -> Result<Tensor, HopError> {
        let x = self
            .p
            .head
            .embed(ids)
            .await
            .map_err(|e| HopError::Fatal(e.into()))?;
        x.convert(self.dtype).ok_or(HopError::Widen)
    }

    /// Switch this run to f32 hidden states. The sessions were opened for
    /// f16, so the caller replans and replays.
    fn widen(&mut self) -> Result<(), PipelineError> {
        if self.dtype == DType::F32 {
            return Err(PipelineError::Providers(
                "a provider keeps rejecting valid f32 hidden states".into(),
            ));
        }
        tracing::info!("a hidden state does not fit in f16; continuing this run in f32");
        self.dtype = DType::F32;
        Ok(())
    }

    /// Run the whole prompt through the chain and return the hidden state
    /// of its last chunk, as f32.
    async fn prefill(&mut self, tokens: &[i32]) -> Result<Tensor, PipelineError> {
        let max_chunk = self.rows_per_request();
        let mut pos = 0usize;
        let hops = self.hops.len();
        if self.p.cfg.pipelined_prefill && hops >= 2 {
            // About two chunks per hop keeps every hop busy most of the
            // time without paying for many tiny requests.
            let chunk = tokens
                .len()
                .div_ceil(2 * hops)
                .max(self.p.cfg.pipeline_min_chunk.max(1) as usize)
                .min(max_chunk);
            if tokens.len() > chunk {
                // Streamed through the route provider to provider when
                // relaying, else overlapped round trips.
                let r = if self.relay_on() {
                    self.prefill_relayed(tokens, chunk).await
                } else {
                    self.prefill_pipelined(tokens, chunk).await
                };
                match r {
                    Ok(Prefilled::Done(h)) => return Ok(h),
                    Ok(Prefilled::Upto(done)) => pos = done,
                    Err(HopError::Fatal(e)) => return Err(e),
                    Err(HopError::Replan) => {
                        self.replan_and_replay(&[]).await?;
                    }
                    Err(HopError::Widen) => {
                        self.widen()?;
                        self.replan_and_replay(&[]).await?;
                    }
                }
            }
        }
        let mut hidden = None;
        while pos < tokens.len() {
            let end = (pos + max_chunk).min(tokens.len());
            hidden = Some(self.step(pos as u32, &tokens[pos..end], tokens).await?);
            pos = end;
        }
        hidden.ok_or_else(|| PipelineError::InvalidParams("empty prompt".into()))
    }

    /// Prefill with the hops overlapped: in every round each hop that has
    /// an input runs it, all at once, and then every output moves one hop
    /// down the chain. Hop 1 is on chunk `c + 1` while hop 2 is on chunk
    /// `c`, so the prompt takes about `chunks + hops - 1` rounds instead of
    /// `chunks * hops` calls one after the other.
    ///
    /// Each hop still sees its chunks in order, with the same step and
    /// position checks, and audits run on the same random fraction of
    /// steps. On any failure the hop is failed over as usual and this
    /// returns how far the prompt got through the whole chain; chunks that
    /// earlier hops had already taken beyond that point are sent again,
    /// which rolls their caches back.
    async fn prefill_pipelined(
        &mut self,
        tokens: &[i32],
        chunk: usize,
    ) -> Result<Prefilled, HopError> {
        let n_hops = self.hops.len();
        let n_chunks = tokens.len().div_ceil(chunk);
        let bounds = |c: usize| (c * chunk, ((c + 1) * chunk).min(tokens.len()));
        // stage[i]: the chunk waiting to enter hop i, with its input.
        let mut stage: Vec<Option<(usize, Tensor)>> = (0..n_hops).map(|_| None).collect();
        let mut next_chunk = 0usize;
        let mut done = 0usize;
        loop {
            if next_chunk < n_chunks && stage[0].is_none() {
                let (a, b) = bounds(next_chunk);
                stage[0] = Some((next_chunk, self.embed_wire(&tokens[a..b]).await?));
                next_chunk += 1;
            }
            let calls: Vec<(usize, usize, ForwardRequest)> = stage
                .iter()
                .enumerate()
                .filter_map(|(i, st)| {
                    let (c, x) = st.as_ref()?;
                    let hop = &self.hops[i];
                    Some((
                        i,
                        *c,
                        ForwardRequest {
                            session_id: hop.session,
                            step: hop.step,
                            pos: bounds(*c).0 as u32,
                            tensor: x.clone(),
                        },
                    ))
                })
                .collect();
            let results = futures::future::join_all(
                calls
                    .iter()
                    .map(|(i, _, req)| self.call(self.hops[*i].info.peer_id, req.clone())),
            )
            .await;
            // Book every answer first, so each hop's history matches what
            // its provider holds; then deal with the first failure.
            let mut outs: Vec<Option<(usize, Tensor)>> = (0..n_hops).map(|_| None).collect();
            let mut failed: Option<(usize, CallError)> = None;
            for ((i, c, req), r) in calls.into_iter().zip(results) {
                let peer = self.hops[i].info.peer_id;
                match r {
                    Ok((out, ms)) => {
                        self.p.stats.success(&peer, ms);
                        self.record_step(i, req.pos, req.tensor);
                        outs[i] = Some((c, out));
                    }
                    Err(e) => {
                        if failed.is_none() {
                            failed = Some((i, e));
                        } else {
                            // Left for the one-at-a-time path to meet again.
                            tracing::info!(%peer, why = %e.why, "provider step failed during pipelined prefill");
                        }
                    }
                }
            }
            if let Some((i, e)) = failed {
                if self.wants_widen(&e) {
                    return Err(HopError::Widen);
                }
                let peer = self.hops[i].info.peer_id;
                tracing::warn!(%peer, why = %e.why, "provider step failed; failing over");
                self.p.stats.failure(&peer);
                self.exclude.insert(peer);
                self.charge_failover(&e.why)?;
                self.failover(i).await?;
                return Ok(Prefilled::Upto(done));
            }
            // Audits, in hop order, on the same fraction of steps as ever.
            for (i, slot) in outs.iter_mut().enumerate() {
                let Some((c, out)) = slot.take() else {
                    continue;
                };
                let pos = bounds(c).0 as u32;
                let out = if self.audit_due() {
                    match self.audit(i, pos, &out).await {
                        None => out,
                        Some(AuditOutcome::Replace(better)) => better,
                        Some(AuditOutcome::Redo) => {
                            self.charge_failover("unresolved audit mismatch")?;
                            self.failover(i).await?;
                            return Ok(Prefilled::Upto(done));
                        }
                    }
                } else {
                    out
                };
                *slot = Some((c, out));
            }
            // Move everything one hop down the chain.
            for i in (0..n_hops).rev() {
                stage[i] = None;
                let Some((c, out)) = outs[i].take() else {
                    continue;
                };
                if i + 1 < n_hops {
                    stage[i + 1] = Some((c, out));
                } else {
                    done = bounds(c).1;
                    if c + 1 == n_chunks {
                        return out
                            .convert(DType::F32)
                            .map(Prefilled::Done)
                            .ok_or(HopError::Widen);
                    }
                }
            }
        }
    }

    /// Whether this step is audited.
    fn audit_due(&mut self) -> bool {
        self.p.cfg.audit_rate > 0.0 && self.rng.next_f64() < self.p.cfg.audit_rate
    }

    /// Whether a failed call means "this does not fit in f16". The engine
    /// refuses to answer in f16 when a result would overflow, and the
    /// provider reports that as a bad request. Nobody is at fault, so the
    /// run moves to f32 once instead of blaming the provider.
    fn wants_widen(&self, e: &CallError) -> bool {
        self.dtype == DType::F16 && e.code == Some(ErrorCode::BadRequest)
    }

    /// Book a successful step on hop `i`.
    fn record_step(&mut self, i: usize, pos: u32, input: Tensor) {
        let hop = &mut self.hops[i];
        hop.step += 1;
        // Rows at or after `pos` were rejected (regeneration, speculative
        // drafts or a restarted prefill): history keeps only accepted rows.
        truncate_history(&mut hop.history, pos);
        hop.history.push((pos, input));
        if let Some(a) = self.auditors[i].as_mut() {
            a.len = a.len.min(pos);
        }
    }

    /// Embed `ids` (at `pos`) and run them through the chain. `tokens` is
    /// every token so far, used to replay after a replan. Returns f32.
    async fn step(
        &mut self,
        pos: u32,
        ids: &[i32],
        tokens: &[i32],
    ) -> Result<Tensor, PipelineError> {
        loop {
            let r = match self.embed_wire(ids).await {
                Ok(x) => self.run_chain(pos, x).await,
                Err(e) => Err(e),
            };
            match r {
                Ok(h) => match h.convert(DType::F32) {
                    Some(h) => return Ok(h),
                    None => {
                        return Err(PipelineError::Providers(
                            "hidden state cannot be widened".into(),
                        ));
                    }
                },
                Err(HopError::Fatal(e)) => return Err(e),
                Err(HopError::Replan) => self.replan_and_replay(&tokens[..pos as usize]).await?,
                Err(HopError::Widen) => {
                    self.widen()?;
                    self.replan_and_replay(&tokens[..pos as usize]).await?;
                }
            }
        }
    }

    async fn run_chain(&mut self, pos: u32, x: Tensor) -> Result<Tensor, HopError> {
        if self.relay_on() {
            return self.run_chain_relayed(pos, x).await;
        }
        self.run_chain_from(0, pos, x).await
    }

    /// Run hops `from..` one at a time, each a round trip from here.
    async fn run_chain_from(
        &mut self,
        from: usize,
        pos: u32,
        mut x: Tensor,
    ) -> Result<Tensor, HopError> {
        for i in from..self.hops.len() {
            x = self.hop_forward(i, pos, x).await?;
        }
        Ok(x)
    }

    async fn replan_and_replay(&mut self, done: &[i32]) -> Result<(), PipelineError> {
        let old: Vec<(PeerId, SessionId)> = self
            .hops
            .iter()
            .map(|h| (h.info.peer_id, h.session))
            .collect();
        futures::future::join_all(old.into_iter().map(|(p, s)| self.close_session(p, s))).await;
        for a in std::mem::take(&mut self.auditors).into_iter().flatten() {
            self.close_session(a.info.peer_id, a.session).await;
        }
        self.records = self.p.net.find_records(self.p.cfg.manifest_id).await;
        self.plan_and_open().await?;
        let chunk = self.rows_per_request();
        let mut pos = 0usize;
        while pos < done.len() {
            let end = (pos + chunk).min(done.len());
            let r = match self.embed_wire(&done[pos..end]).await {
                Ok(x) => self.run_chain(pos as u32, x).await,
                Err(e) => Err(e),
            };
            match r {
                Ok(_) => pos = end,
                Err(HopError::Fatal(e)) => return Err(e),
                Err(HopError::Replan) => return Box::pin(self.replan_and_replay(done)).await,
                Err(HopError::Widen) => {
                    self.widen()?;
                    return Box::pin(self.replan_and_replay(done)).await;
                }
            }
        }
        Ok(())
    }

    /// Send one request to one provider and check the answer.
    async fn call(&self, peer: PeerId, req: ForwardRequest) -> Result<(Tensor, f64), CallError> {
        let started = Instant::now();
        let t = self.p.cfg.step_timeout;
        self.bytes_sent
            .fetch_add(req.tensor.data().len() as u64, Ordering::Relaxed);
        let r = tokio::time::timeout(t, self.p.net.forward(peer, req.clone())).await;
        let ms = started.elapsed().as_secs_f64() * 1000.0;
        match r {
            Err(_) => Err(CallError::local("timeout")),
            Ok(Err(e)) => Err(CallError::local(e.to_string())),
            Ok(Ok(resp)) => {
                if let Err(m) = resp.check_matches(&req) {
                    return Err(CallError::local(format!("bad response: {m}")));
                }
                match resp {
                    ForwardResponse::Ok { tensor, .. } => {
                        self.bytes_received
                            .fetch_add(tensor.data().len() as u64, Ordering::Relaxed);
                        Ok((tensor, ms))
                    }
                    ForwardResponse::Error(e) => Err(CallError {
                        why: e.to_string(),
                        code: Some(e.code),
                    }),
                }
            }
        }
    }

    async fn hop_forward(&mut self, i: usize, pos: u32, x: Tensor) -> Result<Tensor, HopError> {
        loop {
            let hop = &self.hops[i];
            let peer = hop.info.peer_id;
            let req = ForwardRequest {
                session_id: hop.session,
                step: hop.step,
                pos,
                tensor: x.clone(),
            };
            match self.call(peer, req).await {
                Ok((out, ms)) => {
                    self.p.stats.success(&peer, ms);
                    self.record_step(i, pos, x.clone());
                    if self.audit_due() {
                        match self.audit(i, pos, &out).await {
                            None => {}
                            Some(AuditOutcome::Replace(better)) => return Ok(better),
                            Some(AuditOutcome::Redo) => {
                                // Neither side could be shown wrong: both are
                                // out of this run; recompute on someone else.
                                self.charge_failover("unresolved audit mismatch")?;
                                self.failover(i).await?;
                                continue;
                            }
                        }
                    }
                    return Ok(out);
                }
                Err(e) => {
                    if self.wants_widen(&e) {
                        return Err(HopError::Widen);
                    }
                    let why = e.why;
                    tracing::warn!(%peer, layers = ?(self.hops[i].layers.start(), self.hops[i].layers.end()), %why, "provider step failed; failing over");
                    self.p.stats.failure(&peer);
                    self.exclude.insert(peer);
                    self.charge_failover(&why)?;
                    self.failover(i).await?;
                }
            }
        }
    }

    /// Replace hop `i` with another provider for the same range and replay
    /// its inputs.
    async fn failover(&mut self, i: usize) -> Result<(), HopError> {
        loop {
            let current = self.hops[i].info.clone();
            let layers = self.hops[i].layers;
            // An auditor in sync for this hop is the cheapest replacement.
            if let Some(a) = self.auditors[i].take()
                && !self.exclude.contains(&a.info.peer_id)
            {
                let caught_up = self.hops[i]
                    .history
                    .last()
                    .is_none_or(|(p, t)| a.len == p + t.n_tokens());
                if caught_up {
                    let hop = &mut self.hops[i];
                    hop.info = a.info;
                    hop.session = a.session;
                    hop.step = a.step;
                    return Ok(());
                }
                self.auditors[i] = Some(a);
            }
            let Some(rep) = route::replacement(
                &self.records,
                layers,
                &current.peer_id,
                &self.route_request(),
                &self.p.stats,
                &self.p.cfg.route,
            ) else {
                return Err(HopError::Replan);
            };
            let session = match self.open_tracked(&rep, layers).await {
                Ok(s) => s,
                Err(why) => {
                    tracing::info!(peer = %rep.peer_id, %why, "replacement refused");
                    self.exclude.insert(rep.peer_id);
                    continue;
                }
            };
            let history = self.hops[i].history.clone();
            let mut step = 0u64;
            let mut ok = true;
            for (p, t) in history {
                let req = ForwardRequest {
                    session_id: session,
                    step,
                    pos: p,
                    tensor: t,
                };
                match self.call(rep.peer_id, req).await {
                    Ok((_, ms)) => {
                        self.p.stats.success(&rep.peer_id, ms);
                        step += 1;
                    }
                    Err(e) => {
                        let why = e.why;
                        tracing::info!(peer = %rep.peer_id, %why, "replay failed");
                        self.p.stats.failure(&rep.peer_id);
                        self.exclude.insert(rep.peer_id);
                        ok = false;
                        break;
                    }
                }
            }
            if !ok {
                self.close_session(rep.peer_id, session).await;
                self.charge_failover("replay failed")?;
                continue;
            }
            tracing::info!(old = %current.peer_id, new = %rep.peer_id, "hop replaced");
            let hop = &mut self.hops[i];
            hop.info = rep;
            hop.session = session;
            hop.step = step;
            return Ok(());
        }
    }

    /// Recompute the step just done on hop `i` with another provider.
    /// Returns `None` when the audit passed or was inconclusive.
    async fn audit(&mut self, i: usize, pos: u32, primary_out: &Tensor) -> Option<AuditOutcome> {
        let primary = self.hops[i].info.clone();
        let layers = self.hops[i].layers;
        if self.auditors[i].as_ref().is_some_and(|a| {
            self.exclude.contains(&a.info.peer_id) || self.p.stats.is_distrusted(&a.info.peer_id)
        }) && let Some(a) = self.auditors[i].take()
        {
            self.close_session(a.info.peer_id, a.session).await;
        }
        if self.auditors[i].is_none() {
            let rep = route::replacement(
                &self.records,
                layers,
                &primary.peer_id,
                &self.route_request(),
                &self.p.stats,
                &self.p.cfg.route,
            )?;
            let session = self.open_tracked(&rep, layers).await.ok()?;
            self.auditors[i] = Some(Auditor {
                info: rep,
                session,
                step: 0,
                len: 0,
            });
        }
        let mut a = self.auditors[i].take()?;
        let history = self.hops[i].history.clone();
        let mut out_a = None;
        let from = a.len;
        for (p, t) in history.iter().filter(|(p, _)| *p >= from) {
            let req = ForwardRequest {
                session_id: a.session,
                step: a.step,
                pos: *p,
                tensor: t.clone(),
            };
            match self.call(a.info.peer_id, req).await {
                Ok((o, _)) => {
                    a.step += 1;
                    a.len = p + t.n_tokens();
                    if *p == pos {
                        out_a = Some(o);
                    }
                }
                Err(e) => {
                    let why = e.why;
                    tracing::info!(peer = %a.info.peer_id, %why, "auditor failed");
                    self.p.stats.failure(&a.info.peer_id);
                    self.close_session(a.info.peer_id, a.session).await;
                    return None;
                }
            }
        }
        let out_a = out_a?;
        self.audits += 1;
        let tol = self.p.cfg.audit_tolerance;
        let d = rel_diff(primary_out, &out_a);
        if d <= tol {
            self.p.stats.audit_passed(&primary.peer_id);
            self.p.stats.audit_passed(&a.info.peer_id);
            self.auditors[i] = Some(a);
            return None;
        }
        self.mismatches += 1;
        tracing::warn!(primary = %primary.peer_id, auditor = %a.info.peer_id, diff = d, "audit mismatch");
        // One disagreement does not say who is wrong. Ask a third provider
        // when there is one; a loser only ever loses this run, and is
        // distrusted for good only after repeated confirmed losses.
        if let Some(t) = self.tiebreak(i, pos, &primary, &a.info).await {
            let primary_ok = rel_diff(&t, primary_out) <= tol;
            let auditor_ok = rel_diff(&t, &out_a) <= tol;
            match (primary_ok, auditor_ok) {
                (true, false) => {
                    tracing::warn!(auditor = %a.info.peer_id, "tiebreak: auditor was wrong");
                    self.p.stats.audit_passed(&primary.peer_id);
                    self.p.stats.audit_lost(&a.info.peer_id);
                    self.exclude.insert(a.info.peer_id);
                    self.close_session(a.info.peer_id, a.session).await;
                    return None;
                }
                (false, true) => {
                    tracing::warn!(primary = %primary.peer_id, "tiebreak: primary was wrong");
                    self.p.stats.audit_lost(&primary.peer_id);
                    self.p.stats.audit_passed(&a.info.peer_id);
                    self.exclude.insert(primary.peer_id);
                    // The auditor is in sync and takes over the hop.
                    let hop = &mut self.hops[i];
                    hop.info = a.info;
                    hop.session = a.session;
                    hop.step = a.step;
                    return Some(AuditOutcome::Replace(out_a));
                }
                _ => {}
            }
        }
        // Unresolved: both leave this run, with a strike that is not saved.
        self.p.stats.strike(&primary.peer_id);
        self.p.stats.strike(&a.info.peer_id);
        self.exclude.insert(primary.peer_id);
        self.exclude.insert(a.info.peer_id);
        self.close_session(a.info.peer_id, a.session).await;
        Some(AuditOutcome::Redo)
    }

    /// Run hop `i`'s inputs up to `pos` on a provider that is neither the
    /// primary nor the auditor and return its output for `pos`.
    async fn tiebreak(
        &mut self,
        i: usize,
        pos: u32,
        primary: &RecordInfo,
        auditor: &RecordInfo,
    ) -> Option<Tensor> {
        let mut ex = self.exclude.clone();
        ex.insert(auditor.peer_id);
        let req = RouteRequest {
            manifest_id: self.p.cfg.manifest_id,
            n_layer: self.n_layer,
            n_ctx: self.n_ctx,
            exclude: &ex,
        };
        let layers = self.hops[i].layers;
        let rep = route::replacement(
            &self.records,
            layers,
            &primary.peer_id,
            &req,
            &self.p.stats,
            &self.p.cfg.route,
        )?;
        let session = self.open_tracked(&rep, layers).await.ok()?;
        let history = self.hops[i].history.clone();
        let mut out = None;
        for (step, (p, t)) in (0u64..).zip(history) {
            let req = ForwardRequest {
                session_id: session,
                step,
                pos: p,
                tensor: t,
            };
            match self.call(rep.peer_id, req).await {
                Ok((o, ms)) => {
                    self.p.stats.success(&rep.peer_id, ms);
                    if p == pos {
                        out = Some(o);
                    }
                }
                Err(e) => {
                    let why = e.why;
                    tracing::info!(peer = %rep.peer_id, %why, "tiebreak provider failed");
                    self.p.stats.failure(&rep.peer_id);
                    break;
                }
            }
        }
        self.close_session(rep.peer_id, session).await;
        out
    }
}

/// Drop every history row at or after `pos`.
fn truncate_history(h: &mut Vec<(u32, Tensor)>, pos: u32) {
    h.retain(|(p, _)| *p < pos);
    if let Some((p, t)) = h.last_mut()
        && *p + t.n_tokens() > pos
    {
        let keep = pos - *p;
        let row = t.data().len() / t.n_tokens() as usize;
        if let Ok(cut) = Tensor::new(
            t.dtype(),
            keep,
            t.n_embd(),
            t.data()[..row * keep as usize].to_vec(),
        ) {
            *t = cut;
        }
    }
}

/// What an audit decided, when it decided anything.
enum AuditOutcome {
    /// The primary was wrong; use this output (the auditor took over).
    Replace(Tensor),
    /// Unresolved mismatch: both sides were excluded; redo the step.
    Redo,
}

/// Layers of a route, for display.
pub fn describe_route(route: &[(String, u32, u32)]) -> String {
    route
        .iter()
        .map(|(p, a, b)| {
            let short: String = p
                .chars()
                .rev()
                .take(8)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            format!("…{short}[{a}..{b})")
        })
        .collect::<Vec<_>>()
        .join(" → ")
}

pub mod relayed;

#[cfg(test)]
mod tests;
