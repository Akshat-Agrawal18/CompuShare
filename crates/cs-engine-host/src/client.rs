//! Spawning and talking to a `cs-engine` process.

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

use cs_proto::{DType, Tensor};

use crate::codec::{
    self, BatchEntry, BatchResult, CodecError, DEFAULT_MAX_FRAME, EngineErrorCode, HEADER_LEN,
    HelloInfo, LoadMode, LoadParams, Logits, MIN_MAX_FRAME, ModelInfo, MsgType, Request, Response,
    Stats,
};

/// Environment variables passed through to the engine by default. The
/// engine gets a cleared environment otherwise.
pub const DEFAULT_ENV_ALLOWLIST: &[&str] = &[
    "PATH",
    "LD_LIBRARY_PATH",
    "DYLD_LIBRARY_PATH",
    "CUDA_VISIBLE_DEVICES",
    "HIP_VISIBLE_DEVICES",
    "ROCR_VISIBLE_DEVICES",
    "GPU_DEVICE_ORDINAL",
    "VK_ICD_FILENAMES",
    "GGML_VK_VISIBLE_DEVICES",
    "TMPDIR",
];

/// How to run the engine.
#[derive(Debug, Clone)]
pub struct EngineConfig {
    /// Path of the `cs-engine` binary.
    pub binary: PathBuf,
    /// Pass `--sandbox`.
    pub sandbox: bool,
    /// Frame limit, passed as `--max-frame` and enforced on responses
    /// (clamped to `MIN_MAX_FRAME..=DEFAULT_MAX_FRAME`).
    pub max_frame: u32,
    /// `--log-level` value, if any.
    pub log_level: Option<String>,
    /// Timeout for HELLO and every request except LOAD.
    pub request_timeout: Duration,
    /// Timeout for LOAD.
    pub load_timeout: Duration,
    /// Time to wait for a clean exit after SHUTDOWN.
    pub shutdown_timeout: Duration,
    /// Environment variable names copied from this process.
    pub env_allowlist: Vec<String>,
    /// Extra arguments appended after the standard ones.
    pub extra_args: Vec<OsString>,
}

impl EngineConfig {
    /// Defaults for a binary path.
    pub fn new(binary: impl Into<PathBuf>) -> Self {
        Self {
            binary: binary.into(),
            sandbox: true,
            max_frame: DEFAULT_MAX_FRAME,
            log_level: None,
            request_timeout: Duration::from_secs(120),
            load_timeout: Duration::from_secs(900),
            shutdown_timeout: Duration::from_secs(5),
            env_allowlist: DEFAULT_ENV_ALLOWLIST
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            extra_args: Vec::new(),
        }
    }

    fn frame_limit(&self) -> u32 {
        self.max_frame.clamp(MIN_MAX_FRAME, DEFAULT_MAX_FRAME)
    }
}

/// Engine client errors.
#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    /// The binary could not be started.
    #[error("spawn {}: {source}", path.display())]
    Spawn {
        /// Binary.
        path: PathBuf,
        /// Cause.
        #[source]
        source: std::io::Error,
    },
    /// The engine answered with ERROR. Fatal codes (BAD_FRAME, INTERNAL)
    /// also kill the engine.
    #[error("engine error {code:?}: {message}")]
    Engine {
        /// Code.
        code: EngineErrorCode,
        /// Message from the engine (for logs only).
        message: String,
    },
    /// The engine broke the protocol; it was killed.
    #[error("engine protocol violation (engine killed): {0}")]
    Protocol(String),
    /// The engine did not answer in time; it was killed.
    #[error("engine request {0:?} timed out (engine killed)")]
    Timeout(MsgType),
    /// Pipe I/O failed or the engine exited; it was killed.
    #[error("engine I/O failure (engine killed): {0}")]
    Io(String),
    /// The engine is no longer usable; call [`Engine::restart`].
    #[error("engine is dead: {0}")]
    Dead(String),
    /// The request was rejected by the host before sending.
    #[error("invalid request: {0}")]
    InvalidRequest(String),
}

impl EngineError {
    /// Whether the engine process is gone after this error.
    pub fn is_fatal(&self) -> bool {
        match self {
            EngineError::Engine { code, .. } => {
                matches!(code, EngineErrorCode::BadFrame | EngineErrorCode::Internal)
            }
            EngineError::InvalidRequest(_) => false,
            _ => true,
        }
    }
}

/// A running engine process with a typed request API.
///
/// Methods take `&mut self`, so one request is in flight at a time, as the
/// protocol requires. Any timeout, I/O failure or protocol violation kills
/// the process; afterwards every call returns [`EngineError::Dead`] until
/// [`Engine::restart`] succeeds.
#[derive(Debug)]
pub struct Engine {
    cfg: EngineConfig,
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    stdout: Option<ChildStdout>,
    next_id: u64,
    dead: Option<String>,
    hello: Option<HelloInfo>,
    load: Option<LoadParams>,
    model: Option<ModelInfo>,
    /// Job object holding the current process; closing it kills the engine.
    #[cfg(windows)]
    job: Option<crate::winjob::EngineJob>,
}

fn forward_stderr(stderr: tokio::process::ChildStderr, pid: Option<u32>) {
    tokio::spawn(async move {
        let mut r = stderr;
        let mut buf = vec![0u8; 8192];
        let mut line: Vec<u8> = Vec::new();
        const MAX_LINE: usize = 4096;
        let mut limit = LineLimit::new(std::time::Instant::now());
        loop {
            let n = match r.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            for &b in &buf[..n] {
                if b == b'\n' {
                    limit.emit(&line, pid, std::time::Instant::now());
                    line.clear();
                } else if line.len() < MAX_LINE {
                    line.push(b);
                }
            }
        }
        if !line.is_empty() {
            limit.emit(&line, pid, std::time::Instant::now());
        }
        limit.flush(pid);
    });
}

/// Token bucket for engine log lines, so a misbehaving engine cannot
/// flood the node's log.
struct LineLimit {
    tokens: f64,
    last: std::time::Instant,
    dropped: u64,
}

impl LineLimit {
    const PER_SEC: f64 = 50.0;
    const BURST: f64 = 200.0;

    fn new(now: std::time::Instant) -> Self {
        Self {
            tokens: Self::BURST,
            last: now,
            dropped: 0,
        }
    }

    fn allow(&mut self, now: std::time::Instant) -> bool {
        let dt = now.saturating_duration_since(self.last).as_secs_f64();
        self.last = now;
        self.tokens = (self.tokens + dt * Self::PER_SEC).min(Self::BURST);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }

    fn emit(&mut self, raw: &[u8], pid: Option<u32>, now: std::time::Instant) {
        if self.allow(now) {
            self.flush(pid);
            log_line(raw, pid);
        } else {
            self.dropped += 1;
        }
    }

    fn flush(&mut self, pid: Option<u32>) {
        if self.dropped > 0 {
            tracing::warn!(target: "cs_engine", pid, suppressed = self.dropped, "engine log lines suppressed");
            self.dropped = 0;
        }
    }
}

/// Replace control characters (ANSI escapes, C1 codes, carriage returns)
/// so engine output cannot rewrite the terminal or forge log lines.
fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() && c != '\t' { '?' } else { c })
        .collect()
}

fn log_line(raw: &[u8], pid: Option<u32>) {
    let s = String::from_utf8_lossy(raw);
    let s = sanitize(s.trim_end_matches('\r'));
    let s = s.as_str();
    let body = s.strip_prefix("cs-engine: ").unwrap_or(s);
    let (level, msg) = match body.split_once(": ") {
        Some((l, m))
            if ["error", "warn", "warning", "info", "debug", "trace"]
                .contains(&l.to_ascii_lowercase().as_str()) =>
        {
            (l.to_ascii_lowercase(), m)
        }
        _ => ("info".to_owned(), body),
    };
    match level.as_str() {
        "error" => tracing::error!(target: "cs_engine", pid, "{msg}"),
        "warn" | "warning" => tracing::warn!(target: "cs_engine", pid, "{msg}"),
        "debug" => tracing::debug!(target: "cs_engine", pid, "{msg}"),
        "trace" => tracing::trace!(target: "cs_engine", pid, "{msg}"),
        _ => tracing::info!(target: "cs_engine", pid, "{msg}"),
    }
}

impl Engine {
    /// Spawn the engine and complete the HELLO handshake.
    pub async fn spawn(cfg: EngineConfig) -> Result<Self, EngineError> {
        let mut e = Self {
            cfg,
            child: None,
            stdin: None,
            stdout: None,
            next_id: 1,
            dead: Some("not started".into()),
            hello: None,
            load: None,
            model: None,
            #[cfg(windows)]
            job: None,
        };
        e.start().await?;
        Ok(e)
    }

    async fn start(&mut self) -> Result<(), EngineError> {
        let mut cmd = Command::new(&self.cfg.binary);
        if self.cfg.sandbox {
            cmd.arg("--sandbox");
        }
        cmd.arg("--max-frame")
            .arg(self.cfg.frame_limit().to_string());
        if let Some(l) = &self.cfg.log_level {
            cmd.arg("--log-level").arg(l);
        }
        cmd.args(&self.cfg.extra_args);
        cmd.env_clear();
        for k in &self.cfg.env_allowlist {
            if let Some(v) = std::env::var_os(k) {
                cmd.env(k, v);
            }
        }
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = cmd.spawn().map_err(|source| EngineError::Spawn {
            path: self.cfg.binary.clone(),
            source,
        })?;
        let pid = child.id();
        #[cfg(windows)]
        {
            let job = child
                .raw_handle()
                .ok_or_else(|| std::io::Error::other("child has no process handle"))
                .and_then(|h| crate::winjob::EngineJob::assign(h, self.cfg.sandbox));
            match job {
                Ok(j) => self.job = Some(j),
                Err(source) => {
                    let _ = child.start_kill();
                    let _ = child.wait().await;
                    return Err(EngineError::Spawn {
                        path: self.cfg.binary.clone(),
                        source,
                    });
                }
            }
        }
        let (Some(stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            let _ = child.start_kill();
            return Err(EngineError::Io("child pipes missing".into()));
        };
        forward_stderr(stderr, pid);
        tracing::info!(binary = %self.cfg.binary.display(), pid, "engine started");
        self.child = Some(child);
        self.stdin = Some(stdin);
        self.stdout = Some(stdout);
        self.dead = None;
        self.next_id = 1;
        self.model = None;
        match self.call(Request::Hello).await? {
            Response::HelloOk(h) => {
                if h.protocol_version != codec::VERSION {
                    return Err(self
                        .violation(format!("engine speaks protocol {}", h.protocol_version))
                        .await);
                }
                tracing::info!(engine = %h.engine_version, llama_cpp = %h.llama_cpp_version, backends = ?h.backends, "engine hello");
                self.hello = Some(h);
                Ok(())
            }
            other => Err(self
                .violation(format!("unexpected HELLO reply {other:?}"))
                .await),
        }
    }

    /// HELLO_OK from the current process.
    pub fn hello_info(&self) -> Option<&HelloInfo> {
        self.hello.as_ref()
    }

    /// LOAD_OK from the current process, once loaded.
    pub fn model_info(&self) -> Option<&ModelInfo> {
        self.model.as_ref()
    }

    /// Whether the engine is unusable.
    pub fn is_dead(&self) -> bool {
        self.dead.is_some()
    }

    /// OS process id, while running.
    pub fn pid(&self) -> Option<u32> {
        self.child.as_ref().and_then(Child::id)
    }

    /// Send HELLO again (a liveness check).
    pub async fn hello(&mut self) -> Result<HelloInfo, EngineError> {
        match self.call(Request::Hello).await? {
            Response::HelloOk(h) => Ok(h),
            other => Err(self.unexpected(other).await),
        }
    }

    /// Load a model slice. Accepted once per process.
    pub async fn load(&mut self, p: LoadParams) -> Result<ModelInfo, EngineError> {
        if self.model.is_some() {
            return Err(EngineError::InvalidRequest("already loaded".into()));
        }
        if let LoadMode::Blocks {
            layer_start,
            layer_end,
        } = p.mode
            && layer_start >= layer_end
        {
            return Err(EngineError::InvalidRequest("empty layer range".into()));
        }
        match self.call(Request::Load(p.clone())).await? {
            Response::LoadOk(m) => {
                if m.n_embd == 0
                    || m.n_embd > cs_proto::tensor::MAX_N_EMBD
                    || m.n_vocab == 0
                    || m.n_layer == 0
                {
                    return Err(self.violation(format!("implausible LOAD_OK {m:?}")).await);
                }
                if let LoadMode::Blocks { layer_end, .. } = p.mode
                    && layer_end > m.n_layer
                {
                    return Err(self
                        .violation("LOAD_OK n_layer smaller than loaded range".into())
                        .await);
                }
                tracing::info!(arch = %m.arch, n_layer = m.n_layer, n_embd = m.n_embd, weights = m.weights_bytes, "engine loaded model");
                self.model = Some(m.clone());
                self.load = Some(p);
                Ok(m)
            }
            other => Err(self.unexpected(other).await),
        }
    }

    fn require_model(&self) -> Result<&ModelInfo, EngineError> {
        self.model
            .as_ref()
            .ok_or_else(|| EngineError::InvalidRequest("no model loaded".into()))
    }

    fn check_ids(&self, ids: &[i32]) -> Result<(), EngineError> {
        let m = self.require_model()?;
        if ids.is_empty() {
            return Err(EngineError::InvalidRequest("no tokens".into()));
        }
        if ids.iter().any(|&t| t < 0 || t as u32 >= m.n_vocab) {
            return Err(EngineError::InvalidRequest("token id out of range".into()));
        }
        Ok(())
    }

    /// Tokenize text (head mode).
    pub async fn tokenize(
        &mut self,
        text: &str,
        add_bos: bool,
        parse_special: bool,
    ) -> Result<Vec<i32>, EngineError> {
        let n_vocab = self.require_model()?.n_vocab;
        let req = Request::Tokenize {
            add_bos,
            parse_special,
            text: text.to_owned(),
        };
        match self.call(req).await? {
            Response::Tokens(t) => {
                if t.iter().any(|&x| x < 0 || x as u32 >= n_vocab) {
                    return Err(self
                        .violation("TOKENS contains an id outside the vocabulary".into())
                        .await);
                }
                Ok(t)
            }
            other => Err(self.unexpected(other).await),
        }
    }

    /// Detokenize ids into raw bytes (may end mid UTF-8 sequence).
    pub async fn detokenize(&mut self, ids: &[i32]) -> Result<Vec<u8>, EngineError> {
        self.check_ids(ids)?;
        match self.call(Request::Detokenize(ids.to_vec())).await? {
            Response::Text(t) => Ok(t),
            other => Err(self.unexpected(other).await),
        }
    }

    /// Token embeddings (head mode): an f32 `[ids.len(), n_embd]` tensor.
    pub async fn embed(&mut self, ids: &[i32]) -> Result<Tensor, EngineError> {
        self.check_ids(ids)?;
        let n_embd = self.require_model()?.n_embd;
        match self.call(Request::Embed(ids.to_vec())).await? {
            Response::Tensor(t) => {
                if t.n_tokens() as usize != ids.len()
                    || t.n_embd() != n_embd
                    || t.dtype() != DType::F32
                {
                    return Err(self.violation(format!("EMBED returned {t:?}")).await);
                }
                Ok(t)
            }
            other => Err(self.unexpected(other).await),
        }
    }

    /// Open a KV session (blocks mode).
    pub async fn open_session(&mut self, id: [u8; 16], n_ctx: u32) -> Result<(), EngineError> {
        let max = self.load.as_ref().map_or(0, |l| l.n_ctx_max);
        if n_ctx == 0 || n_ctx > max {
            return Err(EngineError::InvalidRequest(format!(
                "n_ctx must be in 1..={max}"
            )));
        }
        match self.call(Request::OpenSession { id, n_ctx }).await? {
            Response::Ok => Ok(()),
            other => Err(self.unexpected(other).await),
        }
    }

    /// Open a KV session over model layers `layer_start..layer_end` only,
    /// which must lie inside the loaded range (blocks mode). Its forwards
    /// run just those layers.
    pub async fn open_session_range(
        &mut self,
        id: [u8; 16],
        n_ctx: u32,
        layer_start: u32,
        layer_end: u32,
    ) -> Result<(), EngineError> {
        let max = self.load.as_ref().map_or(0, |l| l.n_ctx_max);
        if n_ctx == 0 || n_ctx > max {
            return Err(EngineError::InvalidRequest(format!(
                "n_ctx must be in 1..={max}"
            )));
        }
        let loaded = match self.load.as_ref().map(|l| l.mode) {
            Some(LoadMode::Blocks {
                layer_start,
                layer_end,
            }) => Some((layer_start, layer_end)),
            _ => None,
        };
        if layer_start >= layer_end || loaded.is_none_or(|(a, b)| layer_start < a || layer_end > b)
        {
            return Err(EngineError::InvalidRequest(format!(
                "layers {layer_start}..{layer_end} are outside the loaded range"
            )));
        }
        let req = Request::OpenSessionRange {
            id,
            n_ctx,
            layer_start,
            layer_end,
        };
        match self.call(req).await? {
            Response::Ok => Ok(()),
            other => Err(self.unexpected(other).await),
        }
    }

    fn check_hidden(&self, t: &Tensor) -> Result<(), EngineError> {
        let m = self.require_model()?;
        if t.n_embd() != m.n_embd {
            return Err(EngineError::InvalidRequest(format!(
                "tensor n_embd {} != model n_embd {}",
                t.n_embd(),
                m.n_embd
            )));
        }
        Ok(())
    }

    /// Run blocks over `tensor` starting at position `pos`.
    pub async fn forward(
        &mut self,
        id: [u8; 16],
        pos: u32,
        tensor: &Tensor,
    ) -> Result<Tensor, EngineError> {
        self.check_hidden(tensor)?;
        if pos.checked_add(tensor.n_tokens()).is_none() {
            return Err(EngineError::InvalidRequest(
                "pos + n_tokens overflows".into(),
            ));
        }
        let (n, d, e) = (tensor.n_tokens(), tensor.dtype(), tensor.n_embd());
        let req = Request::Forward {
            id,
            pos,
            tensor: tensor.clone(),
        };
        match self.call(req).await? {
            Response::Tensor(t) => {
                if t.n_tokens() != n || t.dtype() != d || t.n_embd() != e {
                    return Err(self.violation(format!("FORWARD returned {t:?}")).await);
                }
                Ok(t)
            }
            other => Err(self.unexpected(other).await),
        }
    }

    /// Run several sessions' steps in one FORWARD_BATCH (blocks mode). The
    /// outer error is for the whole request (the engine may have died); the
    /// inner results are per entry, in order, with FORWARD's semantics: a
    /// failed entry leaves its session unchanged. A per-entry INTERNAL is
    /// fatal: the engine is killed and the whole call fails.
    pub async fn forward_batch(
        &mut self,
        entries: &[BatchEntry],
    ) -> Result<Vec<Result<Tensor, EngineError>>, EngineError> {
        if entries.is_empty() || entries.len() > codec::MAX_BATCH_ENTRIES {
            return Err(EngineError::InvalidRequest(format!(
                "a batch has 1..={} entries",
                codec::MAX_BATCH_ENTRIES
            )));
        }
        for (i, e) in entries.iter().enumerate() {
            self.check_hidden(&e.tensor)?;
            if e.pos.checked_add(e.tensor.n_tokens()).is_none() {
                return Err(EngineError::InvalidRequest(
                    "pos + n_tokens overflows".into(),
                ));
            }
            if entries[..i].iter().any(|o| o.id == e.id) {
                return Err(EngineError::InvalidRequest(
                    "a session appears twice in one batch".into(),
                ));
            }
        }
        let req = Request::ForwardBatch(entries.to_vec());
        let results = match self.call(req).await? {
            Response::TensorBatch(r) => r,
            other => return Err(self.unexpected(other).await),
        };
        if results.len() != entries.len() {
            return Err(self
                .violation(format!(
                    "TENSOR_BATCH has {} entries for {}",
                    results.len(),
                    entries.len()
                ))
                .await);
        }
        let mut out = Vec::with_capacity(results.len());
        for (e, r) in entries.iter().zip(results) {
            match r {
                BatchResult::Ok(t) => {
                    let want = &e.tensor;
                    if t.n_tokens() != want.n_tokens()
                        || t.dtype() != want.dtype()
                        || t.n_embd() != want.n_embd()
                    {
                        return Err(self
                            .violation(format!("FORWARD_BATCH returned {t:?} for {want:?}"))
                            .await);
                    }
                    out.push(Ok(t));
                }
                BatchResult::Err { code, message } => {
                    let err = EngineError::Engine { code, message };
                    if err.is_fatal() {
                        tracing::error!(error = %err, "fatal engine error in a batch entry");
                        self.kill(&err.to_string()).await;
                        return Err(err);
                    }
                    out.push(Err(err));
                }
            }
        }
        Ok(out)
    }

    /// Apply the output head (head mode).
    pub async fn logits(
        &mut self,
        tensor: &Tensor,
        only_last: bool,
    ) -> Result<Logits, EngineError> {
        self.check_hidden(tensor)?;
        let n_vocab = self.require_model()?.n_vocab;
        let rows = if only_last { 1 } else { tensor.n_tokens() };
        let req = Request::Logits {
            only_last,
            tensor: tensor.clone(),
        };
        match self.call(req).await? {
            Response::LogitsOk(l) => {
                if l.n_rows != rows || l.n_vocab != n_vocab {
                    return Err(self
                        .violation(format!(
                            "LOGITS_OK is {}x{}, expected {rows}x{n_vocab}",
                            l.n_rows, l.n_vocab
                        ))
                        .await);
                }
                Ok(l)
            }
            other => Err(self.unexpected(other).await),
        }
    }

    /// Close a KV session.
    pub async fn close_session(&mut self, id: [u8; 16]) -> Result<(), EngineError> {
        match self.call(Request::CloseSession(id)).await? {
            Response::Ok => Ok(()),
            other => Err(self.unexpected(other).await),
        }
    }

    /// Engine counters.
    pub async fn stats(&mut self) -> Result<Stats, EngineError> {
        match self.call(Request::Stats).await? {
            Response::StatsOk(s) => Ok(s),
            other => Err(self.unexpected(other).await),
        }
    }

    /// Ask the engine to exit and wait for it; kills it if it does not
    /// exit in time.
    pub async fn shutdown(mut self) -> Result<ExitStatus, EngineError> {
        let r = self.call(Request::Shutdown).await;
        self.stdin = None;
        let Some(mut child) = self.child.take() else {
            // A failed SHUTDOWN already reaped the engine: report why.
            return Err(r
                .err()
                .unwrap_or_else(|| EngineError::Dead("no process".into())));
        };
        let waited = tokio::time::timeout(self.cfg.shutdown_timeout, child.wait()).await;
        let status = match waited {
            Ok(s) => s.map_err(|e| EngineError::Io(e.to_string()))?,
            Err(_) => {
                tracing::warn!("engine did not exit after SHUTDOWN; killing");
                let _ = child.start_kill();
                child
                    .wait()
                    .await
                    .map_err(|e| EngineError::Io(e.to_string()))?
            }
        };
        match r {
            Ok(Response::Ok) => Ok(status),
            Ok(other) => Err(EngineError::Protocol(format!(
                "unexpected SHUTDOWN reply {other:?}"
            ))),
            Err(e) => Err(e),
        }
    }

    /// Kill the current process (if any), start a new one and repeat the
    /// last successful LOAD. Sessions do not survive a restart.
    pub async fn restart(&mut self) -> Result<Option<ModelInfo>, EngineError> {
        self.kill("restart requested").await;
        self.start().await?;
        match self.load.clone() {
            Some(p) => Ok(Some(self.load(p).await?)),
            None => Ok(None),
        }
    }

    /// Kill the process now. Further calls return [`EngineError::Dead`].
    pub async fn kill(&mut self, reason: &str) {
        self.stdin = None;
        self.stdout = None;
        if let Some(mut c) = self.child.take() {
            let _ = c.start_kill();
            match c.wait().await {
                Ok(s) => tracing::warn!(reason, status = %s, "engine killed"),
                Err(e) => tracing::warn!(reason, error = %e, "engine kill failed"),
            }
        }
        if self.dead.is_none() {
            self.dead = Some(reason.to_owned());
        }
    }

    async fn violation(&mut self, msg: String) -> EngineError {
        tracing::error!(error = %msg, "engine protocol violation");
        self.kill(&format!("protocol violation: {msg}")).await;
        EngineError::Protocol(msg)
    }

    async fn unexpected(&mut self, r: Response) -> EngineError {
        self.violation(format!("unexpected response {:?}", r.msg_type()))
            .await
    }

    async fn exit_status_note(&mut self) -> String {
        if let Some(c) = self.child.as_mut() {
            // Give a just-exited process a moment to be reaped.
            if let Ok(Ok(s)) = tokio::time::timeout(Duration::from_millis(200), c.wait()).await {
                return format!(" (engine exited: {s})");
            }
        }
        String::new()
    }

    /// Send one request and read its response. ERROR responses become
    /// [`EngineError::Engine`]; everything else wrong kills the engine.
    async fn call(&mut self, req: Request) -> Result<Response, EngineError> {
        if let Some(reason) = &self.dead {
            return Err(EngineError::Dead(reason.clone()));
        }
        let max = self.cfg.frame_limit();
        let payload = req.encode_payload();
        if payload.len() > max as usize {
            return Err(EngineError::InvalidRequest(format!(
                "request payload {} bytes exceeds max frame {max}",
                payload.len()
            )));
        }
        let ty = req.msg_type();
        let want = req.success_type();
        let id = self.next_id;
        self.next_id += 1;
        let timeout = if ty == MsgType::Load {
            self.cfg.load_timeout
        } else {
            self.cfg.request_timeout
        };
        let frame = codec::encode_frame(ty, id, &payload);
        drop(payload);

        let io = async {
            let (Some(stdin), Some(stdout)) = (self.stdin.as_mut(), self.stdout.as_mut()) else {
                return Err(Fail::Io("pipes closed".into()));
            };
            stdin
                .write_all(&frame)
                .await
                .map_err(|e| Fail::Io(format!("write: {e}")))?;
            stdin
                .flush()
                .await
                .map_err(|e| Fail::Io(format!("flush: {e}")))?;
            let mut hb = [0u8; HEADER_LEN];
            stdout
                .read_exact(&mut hb)
                .await
                .map_err(|e| Fail::Io(format!("read header: {e}")))?;
            let h = codec::decode_header(&hb, max).map_err(Fail::Codec)?;
            let mut body = vec![0u8; h.payload_len as usize];
            stdout
                .read_exact(&mut body)
                .await
                .map_err(|e| Fail::Io(format!("read payload: {e}")))?;
            Ok((h, body))
        };
        let (h, body) = match tokio::time::timeout(timeout, io).await {
            Err(_) => {
                self.kill(&format!("{ty:?} timed out")).await;
                return Err(EngineError::Timeout(ty));
            }
            Ok(Err(Fail::Io(m))) => {
                let note = self.exit_status_note().await;
                let msg = format!("{m}{note}");
                self.kill(&msg).await;
                return Err(EngineError::Io(msg));
            }
            Ok(Err(Fail::Codec(e))) => {
                return Err(self.violation(format!("bad response header: {e}")).await);
            }
            Ok(Ok(x)) => x,
        };
        if h.request_id != id {
            return Err(self
                .violation(format!("response id {} for request {id}", h.request_id))
                .await);
        }
        let resp = match Response::decode(h.msg_type, &body) {
            Ok(r) => r,
            Err(e @ CodecError::UnknownType(_)) | Err(e @ CodecError::WrongDirection(_)) => {
                return Err(self.violation(format!("{e}")).await);
            }
            Err(e) => {
                return Err(self
                    .violation(format!("bad {:?} payload: {e}", h.msg_type))
                    .await);
            }
        };
        match resp {
            Response::Error { code, message } => {
                let err = EngineError::Engine { code, message };
                if err.is_fatal() {
                    tracing::error!(error = %err, "fatal engine error");
                    self.kill(&err.to_string()).await;
                } else {
                    tracing::debug!(error = %err, "engine rejected request");
                }
                Err(err)
            }
            r if r.msg_type() == want => Ok(r),
            r => Err(self
                .violation(format!("{:?} answered with {:?}", ty, r.msg_type()))
                .await),
        }
    }
}

enum Fail {
    Io(String),
    Codec(CodecError),
}

#[cfg(test)]
mod log_tests {
    use super::*;

    #[test]
    fn control_chars_are_replaced() {
        assert_eq!(sanitize("a\x1b[2Jb\u{9b}c\td"), "a?[2Jb?c\td");
    }

    #[test]
    fn line_flood_is_capped() {
        let t0 = std::time::Instant::now();
        let mut l = LineLimit::new(t0);
        let ok = (0..1000).filter(|_| l.allow(t0)).count();
        assert_eq!(ok, LineLimit::BURST as usize);
        // One second later about PER_SEC more lines pass.
        let t1 = t0 + std::time::Duration::from_secs(1);
        let ok = (0..1000).filter(|_| l.allow(t1)).count();
        assert_eq!(ok, LineLimit::PER_SEC as usize);
    }
}
