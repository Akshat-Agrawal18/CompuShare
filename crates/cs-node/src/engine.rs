//! Engine abstractions.
//!
//! [`BlockEngine`] runs a contiguous range of transformer blocks (provider
//! side); [`HeadEngine`] holds the tokenizer, embedding and output head
//! (consumer side). Both are implemented over the sandboxed `cs-engine`
//! process ([`ProcessBlocks`], [`ProcessHead`]) and can be replaced by fakes
//! in tests.

use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use cs_engine_host::{BatchEntry, Engine, EngineError, EngineErrorCode, ModelInfo};
use cs_proto::Tensor;
use tokio::sync::Mutex;

/// Why an engine call failed, reduced to what callers act on.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EngineFailure {
    /// Session, context or memory limit.
    #[error("engine budget exceeded: {0}")]
    Budget(String),
    /// The request was invalid (the caller's fault).
    #[error("engine rejected the request: {0}")]
    BadRequest(String),
    /// The request is not valid now (e.g. unknown session).
    #[error("engine state: {0}")]
    BadState(String),
    /// The engine crashed, hung or broke the protocol. It has been restarted
    /// (if possible) and every session it held is gone.
    #[error("engine failure: {0}")]
    Crashed(String),
}

impl From<EngineError> for EngineFailure {
    fn from(e: EngineError) -> Self {
        match &e {
            EngineError::Engine { code, message } => match code {
                EngineErrorCode::Budget => EngineFailure::Budget(message.clone()),
                EngineErrorCode::BadArg | EngineErrorCode::NotSupported => {
                    EngineFailure::BadRequest(message.clone())
                }
                EngineErrorCode::BadState => EngineFailure::BadState(message.clone()),
                _ => EngineFailure::Crashed(e.to_string()),
            },
            EngineError::InvalidRequest(m) => EngineFailure::BadRequest(m.clone()),
            _ => EngineFailure::Crashed(e.to_string()),
        }
    }
}

/// Shape of a loaded block range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockShape {
    /// Layers in the whole model.
    pub n_layer: u32,
    /// Hidden size.
    pub n_embd: u32,
}

/// One session's step in a batch.
#[derive(Debug, Clone)]
pub struct BatchStep {
    /// Engine session.
    pub id: [u8; 16],
    /// Position of the first row.
    pub pos: u32,
    /// Input hidden states.
    pub input: Tensor,
}

/// A block-range engine.
#[async_trait]
pub trait BlockEngine: Send + Sync + 'static {
    /// Model shape.
    fn shape(&self) -> BlockShape;
    /// Incremented every time the engine restarts; sessions opened under an
    /// older generation are gone.
    fn generation(&self) -> u64;
    /// Whether the engine takes hidden states of this dtype. The pipe
    /// protocol carries f32 and f16, and `cs-engine` accepts both.
    fn accepts_dtype(&self, dtype: cs_proto::DType) -> bool {
        matches!(dtype, cs_proto::DType::F32 | cs_proto::DType::F16)
    }
    /// Open a KV session over every loaded layer.
    async fn open_session(&self, id: [u8; 16], n_ctx: u32) -> Result<(), EngineFailure>;
    /// Open a KV session over `layers` only, which lie inside the loaded
    /// range: its forwards run just those layers. Engines that cannot do
    /// this refuse, and the provider then serves only its exact range.
    async fn open_session_range(
        &self,
        id: [u8; 16],
        n_ctx: u32,
        layers: cs_proto::LayerRange,
    ) -> Result<(), EngineFailure> {
        let _ = (id, n_ctx);
        Err(EngineFailure::BadRequest(format!(
            "this engine cannot run only layers {}..{}",
            layers.start(),
            layers.end()
        )))
    }
    /// Run the blocks.
    async fn forward(
        &self,
        id: [u8; 16],
        pos: u32,
        input: &Tensor,
    ) -> Result<Tensor, EngineFailure>;
    /// Run several sessions' steps (distinct sessions), one result per step
    /// in order, each with [`BlockEngine::forward`]'s semantics. Engines
    /// that can compute them together override this; the default runs them
    /// one after the other.
    async fn forward_batch(&self, steps: &[BatchStep]) -> Vec<Result<Tensor, EngineFailure>> {
        let mut out = Vec::with_capacity(steps.len());
        for s in steps {
            out.push(self.forward(s.id, s.pos, &s.input).await);
        }
        out
    }
    /// Close a KV session.
    async fn close_session(&self, id: [u8; 16]) -> Result<(), EngineFailure>;
    /// Stop the engine.
    async fn shutdown(&self);
}

/// What the consumer needs to know about the head.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeadInfo {
    /// Layers in the model.
    pub n_layer: u32,
    /// Hidden size.
    pub n_embd: u32,
    /// Vocabulary size.
    pub n_vocab: u32,
    /// Training context length.
    pub n_ctx_train: u32,
    /// Beginning-of-sequence token.
    pub bos: i32,
    /// End-of-sequence token.
    pub eos: i32,
}

impl From<&ModelInfo> for HeadInfo {
    fn from(m: &ModelInfo) -> Self {
        Self {
            n_layer: m.n_layer,
            n_embd: m.n_embd,
            n_vocab: m.n_vocab,
            n_ctx_train: m.n_ctx_train,
            bos: m.bos,
            eos: m.eos,
        }
    }
}

/// Tokenizer, embedding and output head.
#[async_trait]
pub trait HeadEngine: Send + Sync + 'static {
    /// Model facts.
    fn info(&self) -> HeadInfo;
    /// Text to token ids.
    async fn tokenize(
        &self,
        text: &str,
        add_bos: bool,
        parse_special: bool,
    ) -> Result<Vec<i32>, EngineFailure>;
    /// Token ids to raw bytes (may end mid UTF-8 sequence).
    async fn detokenize(&self, ids: &[i32]) -> Result<Vec<u8>, EngineFailure>;
    /// Token embeddings, f32 `[ids.len(), n_embd]`.
    async fn embed(&self, ids: &[i32]) -> Result<Tensor, EngineFailure>;
    /// Logits of the last row of `hidden`.
    async fn logits_last(&self, hidden: &Tensor) -> Result<Vec<f32>, EngineFailure>;
    /// Logits of every row of `hidden`, one `n_vocab` row after another.
    async fn logits_all(&self, hidden: &Tensor) -> Result<Vec<f32>, EngineFailure>;
}

struct Proc {
    engine: Mutex<Engine>,
    info: ModelInfo,
    generation: AtomicU64,
}

impl Proc {
    fn new(engine: Engine) -> Result<Self, EngineFailure> {
        let info = engine
            .model_info()
            .cloned()
            .ok_or_else(|| EngineFailure::BadState("engine has no model loaded".into()))?;
        Ok(Self {
            engine: Mutex::new(engine),
            info,
            generation: AtomicU64::new(0),
        })
    }

    /// Map an error; restart the engine if it died.
    async fn fail(&self, eng: &mut Engine, e: EngineError) -> EngineFailure {
        let fatal = e.is_fatal() || eng.is_dead();
        let f = EngineFailure::from(e);
        if fatal {
            self.generation.fetch_add(1, Ordering::SeqCst);
            tracing::error!(error = %f, "engine failed; restarting");
            if let Err(re) = eng.restart().await {
                tracing::error!(error = %re, "engine restart failed");
            }
            return EngineFailure::Crashed(f.to_string());
        }
        f
    }
}

/// A block-range engine process.
pub struct ProcessBlocks {
    p: Proc,
}

impl std::fmt::Debug for ProcessBlocks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProcessBlocks")
            .field("info", &self.p.info)
            .finish()
    }
}

impl ProcessBlocks {
    /// Wrap an engine that has completed a blocks-mode LOAD.
    pub fn new(engine: Engine) -> Result<Self, EngineFailure> {
        Ok(Self {
            p: Proc::new(engine)?,
        })
    }

    /// Model information from LOAD_OK.
    pub fn model_info(&self) -> &ModelInfo {
        &self.p.info
    }
}

#[async_trait]
impl BlockEngine for ProcessBlocks {
    fn shape(&self) -> BlockShape {
        BlockShape {
            n_layer: self.p.info.n_layer,
            n_embd: self.p.info.n_embd,
        }
    }

    fn generation(&self) -> u64 {
        self.p.generation.load(Ordering::SeqCst)
    }

    async fn open_session(&self, id: [u8; 16], n_ctx: u32) -> Result<(), EngineFailure> {
        let mut e = self.p.engine.lock().await;
        match e.open_session(id, n_ctx).await {
            Ok(()) => Ok(()),
            Err(err) => Err(self.p.fail(&mut e, err).await),
        }
    }

    async fn open_session_range(
        &self,
        id: [u8; 16],
        n_ctx: u32,
        layers: cs_proto::LayerRange,
    ) -> Result<(), EngineFailure> {
        let mut e = self.p.engine.lock().await;
        match e
            .open_session_range(id, n_ctx, layers.start(), layers.end())
            .await
        {
            Ok(()) => Ok(()),
            Err(err) => Err(self.p.fail(&mut e, err).await),
        }
    }

    async fn forward(
        &self,
        id: [u8; 16],
        pos: u32,
        input: &Tensor,
    ) -> Result<Tensor, EngineFailure> {
        let mut e = self.p.engine.lock().await;
        match e.forward(id, pos, input).await {
            Ok(t) => Ok(t),
            Err(err) => Err(self.p.fail(&mut e, err).await),
        }
    }

    async fn forward_batch(&self, steps: &[BatchStep]) -> Vec<Result<Tensor, EngineFailure>> {
        if let [s] = steps {
            return vec![self.forward(s.id, s.pos, &s.input).await];
        }
        let mut out = Vec::with_capacity(steps.len());
        let mut e = self.p.engine.lock().await;
        let mut crashed: Option<EngineFailure> = None;
        for chunk in steps.chunks(cs_engine_host::codec::MAX_BATCH_ENTRIES) {
            if let Some(f) = &crashed {
                // A restart dropped every session: the rest fail the same way.
                out.extend(chunk.iter().map(|_| Err(f.clone())));
                continue;
            }
            let entries: Vec<BatchEntry> = chunk
                .iter()
                .map(|s| BatchEntry {
                    id: s.id,
                    pos: s.pos,
                    tensor: s.input.clone(),
                })
                .collect();
            match e.forward_batch(&entries).await {
                Ok(results) => {
                    out.extend(results.into_iter().map(|r| r.map_err(EngineFailure::from)))
                }
                Err(err) => {
                    let f = self.p.fail(&mut e, err).await;
                    out.extend(chunk.iter().map(|_| Err(f.clone())));
                    if matches!(f, EngineFailure::Crashed(_)) {
                        crashed = Some(f);
                    }
                }
            }
        }
        out
    }

    async fn close_session(&self, id: [u8; 16]) -> Result<(), EngineFailure> {
        let mut e = self.p.engine.lock().await;
        match e.close_session(id).await {
            Ok(()) => Ok(()),
            Err(err) => Err(self.p.fail(&mut e, err).await),
        }
    }

    async fn shutdown(&self) {
        let mut e = self.p.engine.lock().await;
        e.kill("shutdown").await;
    }
}

/// A head-mode engine process.
pub struct ProcessHead {
    p: Proc,
}

impl std::fmt::Debug for ProcessHead {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProcessHead")
            .field("info", &self.p.info)
            .finish()
    }
}

impl ProcessHead {
    /// Wrap an engine that has completed a head-mode LOAD.
    pub fn new(engine: Engine) -> Result<Self, EngineFailure> {
        Ok(Self {
            p: Proc::new(engine)?,
        })
    }
}

#[async_trait]
impl HeadEngine for ProcessHead {
    fn info(&self) -> HeadInfo {
        HeadInfo::from(&self.p.info)
    }

    async fn tokenize(
        &self,
        text: &str,
        add_bos: bool,
        parse_special: bool,
    ) -> Result<Vec<i32>, EngineFailure> {
        let mut e = self.p.engine.lock().await;
        match e.tokenize(text, add_bos, parse_special).await {
            Ok(t) => Ok(t),
            Err(err) => Err(self.p.fail(&mut e, err).await),
        }
    }

    async fn detokenize(&self, ids: &[i32]) -> Result<Vec<u8>, EngineFailure> {
        let mut e = self.p.engine.lock().await;
        match e.detokenize(ids).await {
            Ok(t) => Ok(t),
            Err(err) => Err(self.p.fail(&mut e, err).await),
        }
    }

    async fn embed(&self, ids: &[i32]) -> Result<Tensor, EngineFailure> {
        let mut e = self.p.engine.lock().await;
        match e.embed(ids).await {
            Ok(t) => Ok(t),
            Err(err) => Err(self.p.fail(&mut e, err).await),
        }
    }

    async fn logits_last(&self, hidden: &Tensor) -> Result<Vec<f32>, EngineFailure> {
        let mut e = self.p.engine.lock().await;
        match e.logits(hidden, true).await {
            Ok(l) => Ok(l.values),
            Err(err) => Err(self.p.fail(&mut e, err).await),
        }
    }

    async fn logits_all(&self, hidden: &Tensor) -> Result<Vec<f32>, EngineFailure> {
        let mut e = self.p.engine.lock().await;
        match e.logits(hidden, false).await {
            Ok(l) => Ok(l.values),
            Err(err) => Err(self.p.fail(&mut e, err).await),
        }
    }
}
