//! Test double for `cs-engine`: speaks the pipe protocol exactly, with fake
//! math. Never used in production.
//!
//! Model: `n_layer` 8, `n_embd` 16, `n_vocab` 260 (token `b + 3` is byte
//! `b`; 1 = BOS, 2 = EOS). EMBED row for token `t` is `t + 0.01 * j`.
//! FORWARD adds the number of loaded blocks to every element; FORWARD_BATCH
//! does the same per entry and answers TENSOR_BATCH. LOGITS gives
//! `-(|mean(row) - v|)` for column `v`, so argmax is `round(mean(row))`.
//!
//! Fault injection: `--mock-fault NAME` where NAME is one of `hang-forward`,
//! `crash-forward`, `bad-magic`, `wrong-id`, `wrong-shape`, `nan`,
//! `oversize`, `wrong-type`, `internal-forward`, `slow-hello`. Forward
//! faults also apply to FORWARD_BATCH.

use std::collections::HashMap;
use std::io::{Read, Write};

use cs_engine_host::codec::{
    self, BatchResult, DEFAULT_MAX_FRAME, EngineErrorCode, HEADER_LEN, Header, HelloInfo, LoadMode,
    Logits, ModelInfo, MsgType, Request, Response, Stats, encode_header,
};
use cs_proto::{DType, Tensor};

const N_LAYER: u32 = 8;
const N_EMBD: u32 = 16;
const N_VOCAB: u32 = 260;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Fault {
    None,
    HangForward,
    CrashForward,
    BadMagic,
    WrongId,
    WrongShape,
    Nan,
    Oversize,
    WrongType,
    InternalForward,
    SlowHello,
}

struct State {
    max_frame: u32,
    fault: Fault,
    loaded: Option<(LoadMode, u32, u32, u64)>, // mode, n_ctx_max, max_sessions, kv budget
    sessions: HashMap<[u8; 16], (u32, u32, u32)>, // n_ctx, len, layers run
    served: u64,
}

fn f32_to_f16(x: f32) -> u16 {
    let b = x.to_bits();
    let sign = ((b >> 16) & 0x8000) as u16;
    let exp = ((b >> 23) & 0xff) as i32 - 127 + 15;
    let mant = b & 0x7f_ffff;
    if exp <= 0 {
        return sign; // flush tiny values to zero
    }
    if exp >= 0x1f {
        return sign | 0x7bff; // clamp to max finite
    }
    sign | ((exp as u16) << 10) | ((mant >> 13) as u16)
}

fn err(code: EngineErrorCode, m: &str) -> Response {
    Response::Error {
        code,
        message: m.to_owned(),
    }
}

fn add_scalar(t: &Tensor, k: f32) -> Tensor {
    let vals: Vec<f32> = t.to_f32().iter().map(|v| v + k).collect();
    match t.dtype() {
        DType::F32 => {
            Tensor::from_f32(t.n_tokens(), t.n_embd(), &vals).unwrap_or_else(|_| t.clone())
        }
        DType::F16 => {
            let data = vals
                .iter()
                .flat_map(|v| f32_to_f16(*v).to_le_bytes())
                .collect();
            Tensor::new(DType::F16, t.n_tokens(), t.n_embd(), data).unwrap_or_else(|_| t.clone())
        }
    }
}

/// Faults that hit every forward request (FORWARD and FORWARD_BATCH).
fn forward_fault(f: Fault) -> Option<Response> {
    match f {
        Fault::HangForward => loop {
            std::thread::sleep(std::time::Duration::from_secs(3600));
        },
        Fault::CrashForward => std::process::exit(3),
        Fault::InternalForward => Some(err(EngineErrorCode::Internal, "simulated")),
        _ => None,
    }
}

/// One FORWARD step with the engine's validation; a rejected step leaves
/// the session unchanged.
fn forward_one(
    st: &mut State,
    id: [u8; 16],
    pos: u32,
    tensor: &Tensor,
) -> Result<Tensor, Response> {
    if !matches!(st.loaded, Some((LoadMode::Blocks { .. }, ..))) {
        return Err(err(EngineErrorCode::BadState, "not loaded in blocks mode"));
    }
    if tensor.n_embd() != N_EMBD {
        return Err(err(EngineErrorCode::BadArg, "n_embd"));
    }
    let Some((n_ctx, len, nb)) = st.sessions.get_mut(&id) else {
        return Err(err(EngineErrorCode::BadState, "unknown session"));
    };
    if pos > *len {
        return Err(err(EngineErrorCode::BadArg, "pos beyond session length"));
    }
    let end = pos + tensor.n_tokens();
    if end > *n_ctx {
        return Err(err(EngineErrorCode::Budget, "context full"));
    }
    *len = end;
    Ok(add_scalar(tensor, *nb as f32))
}

fn handle(st: &mut State, req: Request) -> Response {
    let blocks = |st: &State| match st.loaded {
        Some((
            LoadMode::Blocks {
                layer_start,
                layer_end,
            },
            ..,
        )) => Some(layer_end - layer_start),
        _ => None,
    };
    let head = |st: &State| matches!(st.loaded, Some((LoadMode::Head, ..)));
    match req {
        Request::Hello => {
            if st.fault == Fault::SlowHello {
                std::thread::sleep(std::time::Duration::from_secs(30));
            }
            Response::HelloOk(HelloInfo {
                protocol_version: 1,
                engine_version: "mock-0.1".into(),
                llama_cpp_version: "none".into(),
                backends: vec!["CPU".into()],
            })
        }
        Request::Load(p) => {
            if st.loaded.is_some() {
                return err(EngineErrorCode::BadState, "already loaded");
            }
            let Ok(meta) = std::fs::metadata(&p.model_path) else {
                return err(EngineErrorCode::Io, "cannot open model");
            };
            if let LoadMode::Blocks {
                layer_start,
                layer_end,
            } = p.mode
                && (layer_start >= layer_end || layer_end > N_LAYER)
            {
                return err(EngineErrorCode::BadArg, "bad layer range");
            }
            st.loaded = Some((p.mode, p.n_ctx_max, p.max_sessions, p.kv_budget_bytes));
            Response::LoadOk(ModelInfo {
                arch: "mock".into(),
                n_layer: N_LAYER,
                n_embd: N_EMBD,
                n_head: 4,
                n_head_kv: 2,
                n_ff: 32,
                n_vocab: N_VOCAB,
                n_ctx_train: 512,
                bos: 1,
                eos: 2,
                weights_bytes: meta.len(),
            })
        }
        Request::Tokenize { add_bos, text, .. } => {
            if !head(st) {
                return err(EngineErrorCode::NotSupported, "not head mode");
            }
            let mut v: Vec<i32> = if add_bos { vec![1] } else { vec![] };
            v.extend(text.bytes().map(|b| i32::from(b) + 3));
            Response::Tokens(v)
        }
        Request::Detokenize(ids) => {
            if !head(st) {
                return err(EngineErrorCode::NotSupported, "not head mode");
            }
            if ids.iter().any(|&i| i < 0 || i as u32 >= N_VOCAB) {
                return err(EngineErrorCode::BadArg, "id out of range");
            }
            Response::Text(
                ids.iter()
                    .filter(|&&i| i >= 3)
                    .map(|&i| (i - 3) as u8)
                    .collect(),
            )
        }
        Request::Embed(ids) => {
            if !head(st) {
                return err(EngineErrorCode::NotSupported, "not head mode");
            }
            if ids.is_empty() || ids.iter().any(|&i| i < 0 || i as u32 >= N_VOCAB) {
                return err(EngineErrorCode::BadArg, "bad ids");
            }
            let mut v = Vec::new();
            for &t in &ids {
                for j in 0..N_EMBD {
                    v.push(t as f32 + 0.01 * j as f32);
                }
            }
            match Tensor::from_f32(ids.len() as u32, N_EMBD, &v) {
                Ok(t) => Response::Tensor(t),
                Err(_) => err(EngineErrorCode::Internal, "embed"),
            }
        }
        Request::OpenSession { .. } | Request::OpenSessionRange { .. } => {
            let (id, n_ctx, range) = match req {
                Request::OpenSession { id, n_ctx } => (id, n_ctx, None),
                Request::OpenSessionRange {
                    id,
                    n_ctx,
                    layer_start,
                    layer_end,
                } => (id, n_ctx, Some((layer_start, layer_end))),
                _ => return err(EngineErrorCode::Internal, "unreachable"),
            };
            let Some((_, n_ctx_max, max_sessions, _)) = st.loaded else {
                return err(EngineErrorCode::BadState, "not loaded");
            };
            let Some((
                LoadMode::Blocks {
                    layer_start,
                    layer_end,
                },
                ..,
            )) = st.loaded
            else {
                return err(EngineErrorCode::NotSupported, "not blocks mode");
            };
            let loaded = (layer_start, layer_end);
            let (a, b) = range.unwrap_or(loaded);
            if a >= b || a < loaded.0 || b > loaded.1 {
                return err(EngineErrorCode::BadArg, "layers outside the loaded range");
            }
            if n_ctx == 0 || n_ctx > n_ctx_max {
                return err(EngineErrorCode::BadArg, "n_ctx");
            }
            if st.sessions.contains_key(&id) {
                return err(EngineErrorCode::BadState, "session exists");
            }
            if st.sessions.len() as u32 >= max_sessions {
                return err(EngineErrorCode::Budget, "too many sessions");
            }
            st.sessions.insert(id, (n_ctx, 0, b - a));
            Response::Ok
        }
        Request::Forward { id, pos, tensor } => {
            if blocks(st).is_none() {
                return err(EngineErrorCode::BadState, "not loaded in blocks mode");
            }
            if let Some(r) = forward_fault(st.fault) {
                return r;
            }
            match forward_one(st, id, pos, &tensor) {
                Ok(out) if st.fault == Fault::WrongShape => {
                    let n = out.n_tokens() + 1;
                    Response::Tensor(
                        Tensor::from_f32(n, N_EMBD, &vec![0.0; (n * N_EMBD) as usize])
                            .unwrap_or(out),
                    )
                }
                Ok(out) => Response::Tensor(out),
                Err(e) => e,
            }
        }
        Request::ForwardBatch(entries) => {
            if blocks(st).is_none() {
                return err(EngineErrorCode::BadState, "not loaded in blocks mode");
            }
            if let Some(r) = forward_fault(st.fault) {
                return r;
            }
            eprintln!(
                "cs-engine: debug: forward batch of {} entries",
                entries.len()
            );
            let mut seen = std::collections::HashSet::new();
            let results = entries
                .into_iter()
                .map(|e| {
                    let r = if seen.insert(e.id) {
                        forward_one(st, e.id, e.pos, &e.tensor)
                    } else {
                        Err(err(
                            EngineErrorCode::BadArg,
                            "session appears more than once",
                        ))
                    };
                    match r {
                        Ok(t) => BatchResult::Ok(t),
                        Err(Response::Error { code, message }) => {
                            BatchResult::Err { code, message }
                        }
                        Err(_) => BatchResult::Err {
                            code: EngineErrorCode::Internal,
                            message: "mock".into(),
                        },
                    }
                })
                .collect();
            Response::TensorBatch(results)
        }
        Request::Logits { only_last, tensor } => {
            if !head(st) {
                return err(EngineErrorCode::NotSupported, "not head mode");
            }
            if tensor.n_embd() != N_EMBD {
                return err(EngineErrorCode::BadArg, "n_embd");
            }
            let all = tensor.to_f32();
            let rows: Vec<&[f32]> = all.chunks(N_EMBD as usize).collect();
            let sel: Vec<&[f32]> = if only_last {
                rows.last().map(|r| vec![*r]).unwrap_or_default()
            } else {
                rows
            };
            let mut values = Vec::new();
            for r in &sel {
                let mean = r.iter().sum::<f32>() / r.len() as f32;
                for v in 0..N_VOCAB {
                    values.push(-(mean - v as f32).abs());
                }
            }
            Response::LogitsOk(Logits {
                n_rows: sel.len() as u32,
                n_vocab: N_VOCAB,
                values,
            })
        }
        Request::CloseSession(id) => match st.sessions.remove(&id) {
            Some(_) => Response::Ok,
            None => err(EngineErrorCode::BadState, "unknown session"),
        },
        Request::Stats => Response::StatsOk(Stats {
            sessions: st.sessions.len() as u32,
            kv_bytes_used: st
                .sessions
                .values()
                .map(|(_, l, _)| u64::from(*l) * 1024)
                .sum(),
            kv_bytes_budget: st.loaded.map_or(0, |l| l.3),
            requests_served: st.served,
        }),
        Request::Shutdown => Response::Ok,
    }
}

fn write_all(out: &mut impl Write, b: &[u8]) {
    if out.write_all(b).and_then(|()| out.flush()).is_err() {
        std::process::exit(1);
    }
}

fn main() {
    let mut st = State {
        max_frame: DEFAULT_MAX_FRAME,
        fault: Fault::None,
        loaded: None,
        sessions: HashMap::new(),
        served: 0,
    };
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--sandbox" => {}
            "--max-frame" => {
                i += 1;
                st.max_frame = args
                    .get(i)
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(DEFAULT_MAX_FRAME);
            }
            "--log-level" => i += 1,
            "--mock-fault" => {
                i += 1;
                st.fault = match args.get(i).map(String::as_str) {
                    Some("hang-forward") => Fault::HangForward,
                    Some("crash-forward") => Fault::CrashForward,
                    Some("bad-magic") => Fault::BadMagic,
                    Some("wrong-id") => Fault::WrongId,
                    Some("wrong-shape") => Fault::WrongShape,
                    Some("nan") => Fault::Nan,
                    Some("oversize") => Fault::Oversize,
                    Some("wrong-type") => Fault::WrongType,
                    Some("internal-forward") => Fault::InternalForward,
                    Some("slow-hello") => Fault::SlowHello,
                    _ => {
                        eprintln!("cs-engine: error: unknown fault");
                        std::process::exit(64);
                    }
                };
            }
            a => {
                eprintln!("cs-engine: error: unknown argument {a}");
                std::process::exit(64);
            }
        }
        i += 1;
    }
    eprintln!("cs-engine: info: mock engine started");
    let stdin = std::io::stdin();
    let mut input = stdin.lock();
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    loop {
        let mut hb = [0u8; HEADER_LEN];
        if input.read_exact(&mut hb).is_err() {
            std::process::exit(0); // host closed the pipe
        }
        let h = match codec::decode_header(&hb, st.max_frame) {
            Ok(h) => h,
            Err(e) => {
                let id = u64::from_le_bytes(hb[8..16].try_into().unwrap_or([0; 8]));
                write_all(
                    &mut out,
                    &err(EngineErrorCode::BadFrame, &e.to_string()).encode_frame(id),
                );
                std::process::exit(2);
            }
        };
        let mut payload = vec![0u8; h.payload_len as usize];
        if input.read_exact(&mut payload).is_err() {
            std::process::exit(2);
        }
        st.served += 1;
        let resp = match Request::decode(h.msg_type, &payload, st.max_frame) {
            Ok(req) => {
                let is_fwd = matches!(req, Request::Forward { .. } | Request::ForwardBatch(_));
                let shutdown = matches!(req, Request::Shutdown);
                let r = handle(&mut st, req);
                if shutdown {
                    write_all(&mut out, &r.encode_frame(h.request_id));
                    eprintln!("cs-engine: info: shutting down");
                    std::process::exit(0);
                }
                if is_fwd {
                    match st.fault {
                        Fault::BadMagic => {
                            let mut f = r.encode_frame(h.request_id);
                            f[0] = b'X';
                            write_all(&mut out, &f);
                            continue;
                        }
                        Fault::WrongId => {
                            write_all(&mut out, &r.encode_frame(h.request_id + 1));
                            continue;
                        }
                        Fault::Oversize => {
                            let hdr = encode_header(&Header {
                                msg_type: MsgType::Tensor as u16,
                                request_id: h.request_id,
                                payload_len: st.max_frame + 1,
                            });
                            write_all(&mut out, &hdr);
                            continue;
                        }
                        Fault::WrongType => {
                            write_all(&mut out, &Response::Ok.encode_frame(h.request_id));
                            continue;
                        }
                        Fault::Nan => {
                            let mut f = r.encode_frame(h.request_id);
                            let n = f.len();
                            if n >= 4 {
                                f[n - 4..].copy_from_slice(&f32::NAN.to_le_bytes());
                            }
                            write_all(&mut out, &f);
                            continue;
                        }
                        _ => {}
                    }
                }
                r
            }
            Err(e) => {
                let code = match e {
                    codec::CodecError::UnknownType(_) | codec::CodecError::WrongDirection(_) => {
                        EngineErrorCode::NotSupported
                    }
                    _ => EngineErrorCode::BadArg,
                };
                err(code, &e.to_string())
            }
        };
        write_all(&mut out, &resp.encode_frame(h.request_id));
    }
}
