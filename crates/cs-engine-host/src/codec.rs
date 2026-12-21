//! Pure codec for the engine pipe protocol (`docs/engine-ipc.md`, v1).
//!
//! No I/O happens here: the functions turn requests and responses into
//! frames and back, enforcing every rule of the document. Both the host
//! client and the mock engine use this module, and it is fuzzed.

use cs_proto::tensor::{DType, Tensor, expected_len};
use cs_proto::wire::{Reader, WireError, Writer};

/// Frame magic, bytes `CSE1`.
pub const MAGIC: u32 = 0x3145_5343;
/// Protocol version.
pub const VERSION: u16 = 1;
/// Header length.
pub const HEADER_LEN: usize = 24;
/// Engine default and maximum `--max-frame`.
pub const DEFAULT_MAX_FRAME: u32 = 268_435_456;
/// Smallest `--max-frame` the engine accepts.
pub const MIN_MAX_FRAME: u32 = 4096;
/// Limit for `str` fields other than TOKENIZE text.
pub const MAX_STR: usize = 1 << 20;
/// Most backends listed in HELLO_OK.
pub const MAX_BACKENDS: usize = 64;
/// Most entries in one FORWARD_BATCH.
pub const MAX_BATCH_ENTRIES: usize = 64;
/// Longest error message the engine sends (ERROR, TENSOR_BATCH entries).
pub const MAX_ERROR_MESSAGE: usize = 1024;

/// Message types.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u16)]
pub enum MsgType {
    /// host -> engine
    Hello = 1,
    /// engine -> host
    HelloOk = 2,
    /// host -> engine
    Load = 3,
    /// engine -> host
    LoadOk = 4,
    /// host -> engine
    Tokenize = 5,
    /// engine -> host
    Tokens = 6,
    /// host -> engine
    Detokenize = 7,
    /// engine -> host
    Text = 8,
    /// host -> engine
    Embed = 9,
    /// engine -> host
    Tensor = 10,
    /// host -> engine
    OpenSession = 11,
    /// engine -> host
    Ok = 12,
    /// host -> engine
    Forward = 13,
    /// host -> engine
    Logits = 15,
    /// engine -> host
    LogitsOk = 16,
    /// host -> engine
    CloseSession = 17,
    /// host -> engine
    Stats = 19,
    /// engine -> host
    StatsOk = 20,
    /// host -> engine
    Shutdown = 21,
    /// host -> engine
    ForwardBatch = 23,
    /// engine -> host
    TensorBatch = 24,
    /// host -> engine
    OpenSessionRange = 25,
    /// engine -> host
    Error = 255,
}

impl MsgType {
    /// Parse a type number.
    pub fn from_u16(v: u16) -> Option<Self> {
        use MsgType::*;
        Some(match v {
            1 => Hello,
            2 => HelloOk,
            3 => Load,
            4 => LoadOk,
            5 => Tokenize,
            6 => Tokens,
            7 => Detokenize,
            8 => Text,
            9 => Embed,
            10 => Tensor,
            11 => OpenSession,
            12 => Ok,
            13 => Forward,
            15 => Logits,
            16 => LogitsOk,
            17 => CloseSession,
            19 => Stats,
            20 => StatsOk,
            21 => Shutdown,
            23 => ForwardBatch,
            24 => TensorBatch,
            25 => OpenSessionRange,
            255 => Error,
            _ => return None,
        })
    }
}

/// Engine error codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u32)]
pub enum EngineErrorCode {
    /// Malformed header; the engine exits.
    BadFrame = 1,
    /// Not valid in the current state.
    BadState = 2,
    /// Payload malformed or out of range.
    BadArg = 3,
    /// Wrong mode, unknown type, unsupported architecture.
    NotSupported = 4,
    /// Session, context or memory limit.
    Budget = 5,
    /// Engine failure; restart the engine.
    Internal = 6,
    /// Model file could not be read.
    Io = 7,
}

impl EngineErrorCode {
    /// Parse a code.
    pub fn from_u32(v: u32) -> Option<Self> {
        use EngineErrorCode::*;
        Some(match v {
            1 => BadFrame,
            2 => BadState,
            3 => BadArg,
            4 => NotSupported,
            5 => Budget,
            6 => Internal,
            7 => Io,
            _ => return None,
        })
    }
}

/// Codec failure. Any of these from the engine is a protocol violation.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CodecError {
    /// Bad magic.
    #[error("bad magic {0:#010x}")]
    BadMagic(u32),
    /// Bad version.
    #[error("bad version {0}")]
    BadVersion(u16),
    /// Reserved field not zero.
    #[error("reserved header field is {0}, must be 0")]
    Reserved(u32),
    /// Payload length above the limit.
    #[error("payload length {len} exceeds max frame {max}")]
    TooLarge {
        /// Declared length.
        len: u32,
        /// Limit.
        max: u32,
    },
    /// Unknown message type.
    #[error("unknown message type {0}")]
    UnknownType(u16),
    /// Type not valid in this direction.
    #[error("message type {0:?} not valid here")]
    WrongDirection(MsgType),
    /// Payload malformed.
    #[error("payload: {0}")]
    Payload(#[from] WireError),
}

/// A frame header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    /// Raw message type (validated by payload decoders).
    pub msg_type: u16,
    /// Host-chosen id echoed by the response.
    pub request_id: u64,
    /// Bytes that follow.
    pub payload_len: u32,
}

/// Encode a header.
pub fn encode_header(h: &Header) -> [u8; HEADER_LEN] {
    let mut b = [0u8; HEADER_LEN];
    b[0..4].copy_from_slice(&MAGIC.to_le_bytes());
    b[4..6].copy_from_slice(&VERSION.to_le_bytes());
    b[6..8].copy_from_slice(&h.msg_type.to_le_bytes());
    b[8..16].copy_from_slice(&h.request_id.to_le_bytes());
    b[16..20].copy_from_slice(&h.payload_len.to_le_bytes());
    b
}

/// Decode and validate a header against `max_frame`.
pub fn decode_header(b: &[u8; HEADER_LEN], max_frame: u32) -> Result<Header, CodecError> {
    let le32 = |o: usize| u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
    let magic = le32(0);
    if magic != MAGIC {
        return Err(CodecError::BadMagic(magic));
    }
    let version = u16::from_le_bytes([b[4], b[5]]);
    if version != VERSION {
        return Err(CodecError::BadVersion(version));
    }
    let reserved = le32(20);
    if reserved != 0 {
        return Err(CodecError::Reserved(reserved));
    }
    let payload_len = le32(16);
    if payload_len > max_frame {
        return Err(CodecError::TooLarge {
            len: payload_len,
            max: max_frame,
        });
    }
    let mut id = [0u8; 8];
    id.copy_from_slice(&b[8..16]);
    Ok(Header {
        msg_type: u16::from_le_bytes([b[6], b[7]]),
        request_id: u64::from_le_bytes(id),
        payload_len,
    })
}

/// Build a complete frame.
pub fn encode_frame(msg_type: MsgType, request_id: u64, payload: &[u8]) -> Vec<u8> {
    let h = Header {
        msg_type: msg_type as u16,
        request_id,
        payload_len: u32::try_from(payload.len()).unwrap_or(u32::MAX),
    };
    let mut out = Vec::with_capacity(HEADER_LEN + payload.len());
    out.extend_from_slice(&encode_header(&h));
    out.extend_from_slice(payload);
    out
}

/// Which part of the model a LOAD loads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadMode {
    /// Tokenizer, embedding and output head.
    Head,
    /// Blocks `[layer_start, layer_end)`.
    Blocks {
        /// First block.
        layer_start: u32,
        /// One past the last block.
        layer_end: u32,
    },
}

/// LOAD parameters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadParams {
    /// Head or block range.
    pub mode: LoadMode,
    /// Largest per-session context.
    pub n_ctx_max: u32,
    /// CPU threads (0 = auto).
    pub n_threads: u32,
    /// Session slots.
    pub max_sessions: u32,
    /// KV cache budget.
    pub kv_budget_bytes: u64,
    /// Path of the (slice) GGUF.
    pub model_path: String,
}

/// A host -> engine request.
#[derive(Debug, Clone, PartialEq)]
pub enum Request {
    /// HELLO.
    Hello,
    /// LOAD.
    Load(LoadParams),
    /// TOKENIZE.
    Tokenize {
        /// Prepend BOS.
        add_bos: bool,
        /// Parse special tokens.
        parse_special: bool,
        /// Text.
        text: String,
    },
    /// DETOKENIZE.
    Detokenize(Vec<i32>),
    /// EMBED.
    Embed(Vec<i32>),
    /// OPEN_SESSION.
    OpenSession {
        /// Host-chosen id.
        id: [u8; 16],
        /// Context to reserve.
        n_ctx: u32,
    },
    /// OPEN_SESSION_RANGE: a session over part of the loaded layers.
    OpenSessionRange {
        /// Host-chosen id.
        id: [u8; 16],
        /// Context to reserve.
        n_ctx: u32,
        /// First model layer the session runs.
        layer_start: u32,
        /// One past the last.
        layer_end: u32,
    },
    /// FORWARD.
    Forward {
        /// Session.
        id: [u8; 16],
        /// Position of the first row.
        pos: u32,
        /// Input hidden states.
        tensor: Tensor,
    },
    /// FORWARD_BATCH: several sessions' steps in one request.
    ForwardBatch(Vec<BatchEntry>),
    /// LOGITS.
    Logits {
        /// Only the last row.
        only_last: bool,
        /// Final hidden states.
        tensor: Tensor,
    },
    /// CLOSE_SESSION.
    CloseSession([u8; 16]),
    /// STATS.
    Stats,
    /// SHUTDOWN.
    Shutdown,
}

/// One FORWARD_BATCH entry.
#[derive(Debug, Clone, PartialEq)]
pub struct BatchEntry {
    /// Session.
    pub id: [u8; 16],
    /// Position of the first row.
    pub pos: u32,
    /// Input hidden states.
    pub tensor: Tensor,
}

/// One TENSOR_BATCH entry.
#[derive(Debug, Clone, PartialEq)]
pub enum BatchResult {
    /// The entry's output.
    Ok(Tensor),
    /// The entry failed; its session is unchanged.
    Err {
        /// Code (never BAD_FRAME).
        code: EngineErrorCode,
        /// Message.
        message: String,
    },
}

/// HELLO_OK contents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelloInfo {
    /// Protocol version (must be 1).
    pub protocol_version: u16,
    /// Engine build version.
    pub engine_version: String,
    /// Pinned llama.cpp version.
    pub llama_cpp_version: String,
    /// Compute backends available.
    pub backends: Vec<String>,
}

/// LOAD_OK contents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelInfo {
    /// Architecture name.
    pub arch: String,
    /// Blocks in the full model.
    pub n_layer: u32,
    /// Hidden size.
    pub n_embd: u32,
    /// Attention heads.
    pub n_head: u32,
    /// KV heads.
    pub n_head_kv: u32,
    /// FFN width.
    pub n_ff: u32,
    /// Vocabulary size.
    pub n_vocab: u32,
    /// Training context.
    pub n_ctx_train: u32,
    /// BOS token.
    pub bos: i32,
    /// EOS token.
    pub eos: i32,
    /// Bytes of weights loaded.
    pub weights_bytes: u64,
}

/// LOGITS_OK contents.
#[derive(Debug, Clone, PartialEq)]
pub struct Logits {
    /// Rows.
    pub n_rows: u32,
    /// Columns.
    pub n_vocab: u32,
    /// Row-major values.
    pub values: Vec<f32>,
}

impl Logits {
    /// One row.
    pub fn row(&self, i: u32) -> Option<&[f32]> {
        let n = self.n_vocab as usize;
        let s = (i as usize).checked_mul(n)?;
        self.values.get(s..s + n)
    }
}

/// STATS_OK contents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stats {
    /// Open sessions.
    pub sessions: u32,
    /// KV cache bytes in use.
    pub kv_bytes_used: u64,
    /// KV cache budget.
    pub kv_bytes_budget: u64,
    /// Requests served.
    pub requests_served: u64,
}

/// An engine -> host response.
#[derive(Debug, Clone, PartialEq)]
pub enum Response {
    /// HELLO_OK.
    HelloOk(HelloInfo),
    /// LOAD_OK.
    LoadOk(ModelInfo),
    /// TOKENS.
    Tokens(Vec<i32>),
    /// TEXT.
    Text(Vec<u8>),
    /// TENSOR.
    Tensor(Tensor),
    /// OK.
    Ok,
    /// LOGITS_OK.
    LogitsOk(Logits),
    /// STATS_OK.
    StatsOk(Stats),
    /// TENSOR_BATCH.
    TensorBatch(Vec<BatchResult>),
    /// ERROR.
    Error {
        /// Code.
        code: EngineErrorCode,
        /// Message.
        message: String,
    },
}

fn put_tensor(w: &mut Writer, t: &Tensor) {
    w.u8(t.dtype() as u8)
        .u8(0)
        .u8(0)
        .u8(0)
        .u32(t.n_tokens())
        .u32(t.n_embd());
    w.raw(t.data());
}

/// Read a tensor that must end exactly at the end of the payload.
fn get_tensor(r: &mut Reader<'_>) -> Result<Tensor, WireError> {
    get_tensor_in(r, true)
}

/// Read a tensor; with `last`, it must end exactly at the end of the
/// payload, otherwise more data may follow (batch entries).
fn get_tensor_in(r: &mut Reader<'_>, last: bool) -> Result<Tensor, WireError> {
    let d = r.u8()?;
    let dtype = DType::from_u8(d).ok_or(WireError::UnknownVariant {
        field: "tensor.dtype",
        value: u64::from(d),
    })?;
    for _ in 0..3 {
        r.zero_u8("tensor.pad")?;
    }
    let n_tokens = r.u32()?;
    let n_embd = r.u32()?;
    let len = expected_len(dtype, n_tokens, n_embd).ok_or(WireError::Invalid {
        field: "tensor",
        reason: "shape out of range",
    })?;
    if if last {
        r.remaining() != len
    } else {
        r.remaining() < len
    } {
        return Err(WireError::Invalid {
            field: "tensor",
            reason: "data length does not match n_tokens * n_embd * element size",
        });
    }
    let data = r.take(len)?.to_vec();
    Ok(Tensor::new(dtype, n_tokens, n_embd, data)?)
}

fn put_ids(w: &mut Writer, ids: &[i32]) {
    w.count(ids.len());
    for i in ids {
        w.i32(*i);
    }
}

fn get_ids(r: &mut Reader<'_>) -> Result<Vec<i32>, WireError> {
    let n = r.count("ids", usize::MAX / 4, 4)?;
    (0..n).map(|_| r.i32()).collect()
}

fn get_flag(r: &mut Reader<'_>, field: &'static str) -> Result<bool, WireError> {
    r.bool(field)
}

fn pad(r: &mut Reader<'_>, n: usize) -> Result<(), WireError> {
    for _ in 0..n {
        r.zero_u8("pad")?;
    }
    Ok(())
}

impl Request {
    /// Message type.
    pub fn msg_type(&self) -> MsgType {
        match self {
            Request::Hello => MsgType::Hello,
            Request::Load(_) => MsgType::Load,
            Request::Tokenize { .. } => MsgType::Tokenize,
            Request::Detokenize(_) => MsgType::Detokenize,
            Request::Embed(_) => MsgType::Embed,
            Request::OpenSession { .. } => MsgType::OpenSession,
            Request::OpenSessionRange { .. } => MsgType::OpenSessionRange,
            Request::Forward { .. } => MsgType::Forward,
            Request::ForwardBatch(_) => MsgType::ForwardBatch,
            Request::Logits { .. } => MsgType::Logits,
            Request::CloseSession(_) => MsgType::CloseSession,
            Request::Stats => MsgType::Stats,
            Request::Shutdown => MsgType::Shutdown,
        }
    }

    /// The response type that signals success.
    pub fn success_type(&self) -> MsgType {
        match self {
            Request::Hello => MsgType::HelloOk,
            Request::Load(_) => MsgType::LoadOk,
            Request::Tokenize { .. } => MsgType::Tokens,
            Request::Detokenize(_) => MsgType::Text,
            Request::Embed(_) | Request::Forward { .. } => MsgType::Tensor,
            Request::ForwardBatch(_) => MsgType::TensorBatch,
            Request::Logits { .. } => MsgType::LogitsOk,
            Request::Stats => MsgType::StatsOk,
            Request::OpenSession { .. }
            | Request::OpenSessionRange { .. }
            | Request::CloseSession(_)
            | Request::Shutdown => MsgType::Ok,
        }
    }

    /// Encode the payload.
    pub fn encode_payload(&self) -> Vec<u8> {
        let mut w = Writer::new();
        match self {
            Request::Hello | Request::Stats | Request::Shutdown => {}
            Request::Load(p) => {
                let (mode, s, e) = match p.mode {
                    LoadMode::Head => (0, 0, 0),
                    LoadMode::Blocks {
                        layer_start,
                        layer_end,
                    } => (1, layer_start, layer_end),
                };
                w.u8(mode).u8(0).u8(0).u8(0);
                w.u32(s)
                    .u32(e)
                    .u32(p.n_ctx_max)
                    .u32(p.n_threads)
                    .u32(p.max_sessions)
                    .u64(p.kv_budget_bytes)
                    .str(&p.model_path);
            }
            Request::Tokenize {
                add_bos,
                parse_special,
                text,
            } => {
                w.bool(*add_bos).bool(*parse_special).u8(0).u8(0).str(text);
            }
            Request::Detokenize(ids) | Request::Embed(ids) => put_ids(&mut w, ids),
            Request::OpenSession { id, n_ctx } => {
                w.raw(id).u32(*n_ctx);
            }
            Request::OpenSessionRange {
                id,
                n_ctx,
                layer_start,
                layer_end,
            } => {
                w.raw(id).u32(*n_ctx).u32(*layer_start).u32(*layer_end);
            }
            Request::Forward { id, pos, tensor } => {
                w.raw(id).u32(*pos);
                put_tensor(&mut w, tensor);
            }
            Request::ForwardBatch(entries) => {
                w.count(entries.len());
                for e in entries {
                    w.raw(&e.id).u32(e.pos);
                    put_tensor(&mut w, &e.tensor);
                }
            }
            Request::Logits { only_last, tensor } => {
                w.bool(*only_last).u8(0).u8(0).u8(0);
                put_tensor(&mut w, tensor);
            }
            Request::CloseSession(id) => {
                w.raw(id);
            }
        }
        w.into_bytes()
    }

    /// Encode a full frame.
    pub fn encode_frame(&self, request_id: u64) -> Vec<u8> {
        encode_frame(self.msg_type(), request_id, &self.encode_payload())
    }

    /// Decode a request payload (engine side; used by the mock and fuzzing).
    /// `max_frame` bounds TOKENIZE text.
    pub fn decode(msg_type: u16, payload: &[u8], max_frame: u32) -> Result<Self, CodecError> {
        let t = MsgType::from_u16(msg_type).ok_or(CodecError::UnknownType(msg_type))?;
        let mut r = Reader::new(payload);
        let req = match t {
            MsgType::Hello => Request::Hello,
            MsgType::Stats => Request::Stats,
            MsgType::Shutdown => Request::Shutdown,
            MsgType::Load => {
                let mode = r.u8()?;
                pad(&mut r, 3)?;
                let layer_start = r.u32()?;
                let layer_end = r.u32()?;
                let mode = match mode {
                    0 => LoadMode::Head,
                    1 => LoadMode::Blocks {
                        layer_start,
                        layer_end,
                    },
                    v => {
                        return Err(WireError::UnknownVariant {
                            field: "load.mode",
                            value: u64::from(v),
                        }
                        .into());
                    }
                };
                Request::Load(LoadParams {
                    mode,
                    n_ctx_max: r.u32()?,
                    n_threads: r.u32()?,
                    max_sessions: r.u32()?,
                    kv_budget_bytes: r.u64()?,
                    model_path: r.str("model_path", MAX_STR)?.to_owned(),
                })
            }
            MsgType::Tokenize => {
                let add_bos = get_flag(&mut r, "add_bos")?;
                let parse_special = get_flag(&mut r, "parse_special")?;
                pad(&mut r, 2)?;
                Request::Tokenize {
                    add_bos,
                    parse_special,
                    text: r.str("text", max_frame as usize)?.to_owned(),
                }
            }
            MsgType::Detokenize => Request::Detokenize(get_ids(&mut r)?),
            MsgType::Embed => Request::Embed(get_ids(&mut r)?),
            MsgType::OpenSession => Request::OpenSession {
                id: r.array()?,
                n_ctx: r.u32()?,
            },
            MsgType::OpenSessionRange => Request::OpenSessionRange {
                id: r.array()?,
                n_ctx: r.u32()?,
                layer_start: r.u32()?,
                layer_end: r.u32()?,
            },
            MsgType::Forward => Request::Forward {
                id: r.array()?,
                pos: r.u32()?,
                tensor: get_tensor(&mut r)?,
            },
            MsgType::Logits => {
                let only_last = get_flag(&mut r, "only_last")?;
                pad(&mut r, 3)?;
                Request::Logits {
                    only_last,
                    tensor: get_tensor(&mut r)?,
                }
            }
            MsgType::ForwardBatch => {
                let n = r.u32()? as usize;
                if n == 0 || n > MAX_BATCH_ENTRIES {
                    return Err(WireError::Invalid {
                        field: "forward_batch.n_entries",
                        reason: "must be in 1..=64",
                    }
                    .into());
                }
                let mut entries = Vec::with_capacity(n);
                for i in 0..n {
                    entries.push(BatchEntry {
                        id: r.array()?,
                        pos: r.u32()?,
                        tensor: get_tensor_in(&mut r, i + 1 == n)?,
                    });
                }
                Request::ForwardBatch(entries)
            }
            MsgType::CloseSession => Request::CloseSession(r.array()?),
            other => return Err(CodecError::WrongDirection(other)),
        };
        r.finish()?;
        Ok(req)
    }
}

impl Response {
    /// Message type.
    pub fn msg_type(&self) -> MsgType {
        match self {
            Response::HelloOk(_) => MsgType::HelloOk,
            Response::LoadOk(_) => MsgType::LoadOk,
            Response::Tokens(_) => MsgType::Tokens,
            Response::Text(_) => MsgType::Text,
            Response::Tensor(_) => MsgType::Tensor,
            Response::Ok => MsgType::Ok,
            Response::LogitsOk(_) => MsgType::LogitsOk,
            Response::StatsOk(_) => MsgType::StatsOk,
            Response::TensorBatch(_) => MsgType::TensorBatch,
            Response::Error { .. } => MsgType::Error,
        }
    }

    /// Encode the payload.
    pub fn encode_payload(&self) -> Vec<u8> {
        let mut w = Writer::new();
        match self {
            Response::HelloOk(h) => {
                w.u16(h.protocol_version)
                    .str(&h.engine_version)
                    .str(&h.llama_cpp_version)
                    .count(h.backends.len());
                for b in &h.backends {
                    w.str(b);
                }
            }
            Response::LoadOk(m) => {
                w.str(&m.arch)
                    .u32(m.n_layer)
                    .u32(m.n_embd)
                    .u32(m.n_head)
                    .u32(m.n_head_kv)
                    .u32(m.n_ff)
                    .u32(m.n_vocab)
                    .u32(m.n_ctx_train)
                    .i32(m.bos)
                    .i32(m.eos)
                    .u64(m.weights_bytes);
            }
            Response::Tokens(ids) => put_ids(&mut w, ids),
            Response::Text(b) => {
                w.bytes(b);
            }
            Response::Tensor(t) => put_tensor(&mut w, t),
            Response::Ok => {}
            Response::LogitsOk(l) => {
                w.u32(l.n_rows).u32(l.n_vocab);
                for v in &l.values {
                    w.f32(*v);
                }
            }
            Response::StatsOk(s) => {
                w.u32(s.sessions)
                    .u64(s.kv_bytes_used)
                    .u64(s.kv_bytes_budget)
                    .u64(s.requests_served);
            }
            Response::TensorBatch(results) => {
                w.count(results.len());
                for e in results {
                    match e {
                        BatchResult::Ok(t) => {
                            w.u32(0);
                            put_tensor(&mut w, t);
                        }
                        BatchResult::Err { code, message } => {
                            w.u32(*code as u32).str(message);
                        }
                    }
                }
            }
            Response::Error { code, message } => {
                w.u32(*code as u32).str(message);
            }
        }
        w.into_bytes()
    }

    /// Encode a full frame.
    pub fn encode_frame(&self, request_id: u64) -> Vec<u8> {
        encode_frame(self.msg_type(), request_id, &self.encode_payload())
    }

    /// Decode a response payload strictly.
    pub fn decode(msg_type: u16, payload: &[u8]) -> Result<Self, CodecError> {
        let t = MsgType::from_u16(msg_type).ok_or(CodecError::UnknownType(msg_type))?;
        let mut r = Reader::new(payload);
        let resp = match t {
            MsgType::HelloOk => {
                let protocol_version = r.u16()?;
                let engine_version = r.str("engine_version", MAX_STR)?.to_owned();
                let llama_cpp_version = r.str("llama_cpp_version", MAX_STR)?.to_owned();
                let n = r.count("backends", MAX_BACKENDS, 4)?;
                let mut backends = Vec::with_capacity(n);
                for _ in 0..n {
                    backends.push(r.str("backend", MAX_STR)?.to_owned());
                }
                Response::HelloOk(HelloInfo {
                    protocol_version,
                    engine_version,
                    llama_cpp_version,
                    backends,
                })
            }
            MsgType::LoadOk => Response::LoadOk(ModelInfo {
                arch: r.str("arch", MAX_STR)?.to_owned(),
                n_layer: r.u32()?,
                n_embd: r.u32()?,
                n_head: r.u32()?,
                n_head_kv: r.u32()?,
                n_ff: r.u32()?,
                n_vocab: r.u32()?,
                n_ctx_train: r.u32()?,
                bos: r.i32()?,
                eos: r.i32()?,
                weights_bytes: r.u64()?,
            }),
            MsgType::Tokens => Response::Tokens(get_ids(&mut r)?),
            MsgType::Text => Response::Text(r.bytes("text", usize::MAX)?.to_vec()),
            MsgType::Tensor => Response::Tensor(get_tensor(&mut r)?),
            MsgType::Ok => Response::Ok,
            MsgType::LogitsOk => {
                let n_rows = r.u32()?;
                let n_vocab = r.u32()?;
                let n = (n_rows as usize)
                    .checked_mul(n_vocab as usize)
                    .filter(|n| n.checked_mul(4) == Some(r.remaining()))
                    .ok_or(WireError::Invalid {
                        field: "logits",
                        reason: "data length does not match n_rows * n_vocab",
                    })?;
                if n == 0 {
                    return Err(WireError::Invalid {
                        field: "logits",
                        reason: "empty",
                    }
                    .into());
                }
                let mut values = Vec::with_capacity(n);
                for _ in 0..n {
                    values.push(r.f32("logits")?);
                }
                Response::LogitsOk(Logits {
                    n_rows,
                    n_vocab,
                    values,
                })
            }
            MsgType::StatsOk => Response::StatsOk(Stats {
                sessions: r.u32()?,
                kv_bytes_used: r.u64()?,
                kv_bytes_budget: r.u64()?,
                requests_served: r.u64()?,
            }),
            MsgType::TensorBatch => {
                let n = r.u32()? as usize;
                if n == 0 || n > MAX_BATCH_ENTRIES {
                    return Err(WireError::Invalid {
                        field: "tensor_batch.n_entries",
                        reason: "must be in 1..=64",
                    }
                    .into());
                }
                let mut results = Vec::with_capacity(n);
                for i in 0..n {
                    let status = r.u32()?;
                    if status == 0 {
                        results.push(BatchResult::Ok(get_tensor_in(&mut r, i + 1 == n)?));
                        continue;
                    }
                    let code = EngineErrorCode::from_u32(status)
                        .filter(|c| *c != EngineErrorCode::BadFrame)
                        .ok_or(WireError::UnknownVariant {
                            field: "tensor_batch.status",
                            value: u64::from(status),
                        })?;
                    results.push(BatchResult::Err {
                        code,
                        message: r.str("tensor_batch.message", MAX_ERROR_MESSAGE)?.to_owned(),
                    });
                }
                Response::TensorBatch(results)
            }
            MsgType::Error => {
                let c = r.u32()?;
                let code = EngineErrorCode::from_u32(c).ok_or(WireError::UnknownVariant {
                    field: "error.code",
                    value: u64::from(c),
                })?;
                Response::Error {
                    code,
                    message: r.str("error.message", MAX_STR)?.to_owned(),
                }
            }
            other => return Err(CodecError::WrongDirection(other)),
        };
        r.finish()?;
        Ok(resp)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_layout_matches_doc() {
        let h = Header {
            msg_type: 13,
            request_id: 0x0102_0304_0506_0708,
            payload_len: 5,
        };
        let b = encode_header(&h);
        assert_eq!(&b[0..4], b"CSE1");
        assert_eq!(&b[4..6], &[1, 0]);
        assert_eq!(&b[6..8], &[13, 0]);
        assert_eq!(&b[8..16], &[8, 7, 6, 5, 4, 3, 2, 1]);
        assert_eq!(&b[16..20], &[5, 0, 0, 0]);
        assert_eq!(&b[20..24], &[0; 4]);
        assert_eq!(decode_header(&b, 10), Ok(h));
    }

    #[test]
    fn header_rejections() {
        let good = encode_header(&Header {
            msg_type: 1,
            request_id: 1,
            payload_len: 100,
        });
        let mut b = good;
        b[0] = b'X';
        assert!(matches!(
            decode_header(&b, 1000),
            Err(CodecError::BadMagic(_))
        ));
        let mut b = good;
        b[4] = 2;
        assert_eq!(decode_header(&b, 1000), Err(CodecError::BadVersion(2)));
        let mut b = good;
        b[23] = 1;
        assert!(matches!(
            decode_header(&b, 1000),
            Err(CodecError::Reserved(_))
        ));
        assert!(matches!(
            decode_header(&good, 99),
            Err(CodecError::TooLarge { .. })
        ));
    }

    #[test]
    fn tensor_must_end_payload() {
        let t = Tensor::from_f32(1, 2, &[1.0, 2.0]).unwrap();
        let r = Response::Tensor(t);
        let mut p = r.encode_payload();
        assert_eq!(p.len(), 12 + 8);
        assert_eq!(Response::decode(10, &p).unwrap(), r);
        p.push(0);
        assert!(Response::decode(10, &p).is_err());
        p.truncate(p.len() - 2);
        assert!(Response::decode(10, &p).is_err());
    }

    #[test]
    fn tensor_pad_must_be_zero() {
        let t = Tensor::from_f32(1, 1, &[1.0]).unwrap();
        let mut p = Response::Tensor(t).encode_payload();
        p[2] = 1;
        assert!(Response::decode(10, &p).is_err());
    }

    #[test]
    fn non_finite_rejected() {
        let mut p = Response::Tensor(Tensor::from_f32(1, 1, &[1.0]).unwrap()).encode_payload();
        p[12..16].copy_from_slice(&f32::INFINITY.to_le_bytes());
        assert!(Response::decode(10, &p).is_err());
        let l = Response::LogitsOk(Logits {
            n_rows: 1,
            n_vocab: 1,
            values: vec![f32::NAN],
        });
        assert!(Response::decode(16, &l.encode_payload()).is_err());
    }

    #[test]
    fn direction_enforced() {
        assert!(matches!(
            Response::decode(MsgType::Hello as u16, &[]),
            Err(CodecError::WrongDirection(MsgType::Hello))
        ));
        assert!(matches!(
            Request::decode(MsgType::Ok as u16, &[], 4096),
            Err(CodecError::WrongDirection(MsgType::Ok))
        ));
        assert!(matches!(
            Response::decode(14, &[]),
            Err(CodecError::UnknownType(14))
        ));
    }

    #[test]
    fn load_layout() {
        let r = Request::Load(LoadParams {
            mode: LoadMode::Blocks {
                layer_start: 2,
                layer_end: 5,
            },
            n_ctx_max: 4096,
            n_threads: 0,
            max_sessions: 8,
            kv_budget_bytes: 1 << 30,
            model_path: "/m.gguf".into(),
        });
        let p = r.encode_payload();
        assert_eq!(p.len(), 4 + 4 * 5 + 8 + 4 + 7);
        assert_eq!(&p[..4], &[1, 0, 0, 0]);
        assert_eq!(Request::decode(3, &p, 4096).unwrap(), r);
    }
}
