//! Local OpenAI-compatible API (`compushare serve`).
//!
//! Binds to loopback only. Every request needs `Authorization: Bearer
//! <token>`, where the token is the one `compushare init` wrote; it is
//! compared in constant time. Concurrent generations are capped.

use std::convert::Infallible;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use axum::Router;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use cs_node::chat::{ChatMessage, ChatTemplate, PromptPart};
use cs_node::pipeline::{
    FinishReason, GenEvent, GenSummary, GenerateParams, Pipeline, PipelineError,
};
use cs_node::sampling::SamplingParams;
use cs_node::stats::LocalStats;
use futures::Stream;
use serde::Deserialize;
use serde_json::{Value, json};
use subtle::ConstantTimeEq;
use tokio::sync::{Semaphore, mpsc};
use tokio_stream::wrappers::ReceiverStream;
use zeroize::Zeroizing;

/// Largest request body.
const MAX_BODY: usize = 4 * 1024 * 1024;
/// Longest wait for a free generation slot.
const QUEUE_WAIT: Duration = Duration::from_secs(60);

/// Shared server state.
pub struct ApiState {
    /// The pipeline.
    pub pipeline: Arc<Pipeline>,
    /// Model name as listed.
    pub model_name: String,
    /// Manifest id (hex).
    pub model_id: String,
    /// Chat template.
    pub template: ChatTemplate,
    /// Bearer token.
    pub token: Zeroizing<String>,
    /// Generation slots.
    pub slots: Arc<Semaphore>,
    /// Peer stats, saved after each request.
    pub stats: Arc<LocalStats>,
}

impl std::fmt::Debug for ApiState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApiState")
            .field("model_name", &self.model_name)
            .finish_non_exhaustive()
    }
}

/// Build the router.
pub fn router(state: Arc<ApiState>) -> Router {
    Router::new()
        .route("/v1/models", get(models))
        .route("/v1/chat/completions", post(chat_completions))
        .route("/v1/completions", post(completions))
        .layer(middleware::from_fn_with_state(state.clone(), auth))
        .layer(DefaultBodyLimit::max(MAX_BODY))
        .with_state(state)
}

/// Serve on `127.0.0.1:port` until `shutdown` resolves.
pub async fn serve(
    state: Arc<ApiState>,
    port: u16,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> Result<()> {
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("binding {addr}"))?;
    println!(
        "OpenAI-compatible API on http://{} (Bearer token in the api token file).",
        listener.local_addr()?
    );
    axum::serve(listener, router(state))
        .with_graceful_shutdown(shutdown)
        .await?;
    Ok(())
}

/// Constant-time token check.
pub fn token_ok(headers: &HeaderMap, token: &str) -> bool {
    let Some(v) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    let Some(given) = v.strip_prefix("Bearer ").map(str::trim) else {
        return false;
    };
    !token.is_empty() && bool::from(given.as_bytes().ct_eq(token.as_bytes()))
}

async fn auth(State(s): State<Arc<ApiState>>, req: Request, next: Next) -> Response {
    if token_ok(req.headers(), &s.token) {
        next.run(req).await
    } else {
        err(
            StatusCode::UNAUTHORIZED,
            "invalid_api_key",
            "missing or wrong bearer token",
        )
    }
}

/// A request error, rendered as an OpenAI-style error body.
struct ApiError(StatusCode, &'static str, String);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        err(self.0, self.1, &self.2)
    }
}

fn err(code: StatusCode, kind: &str, msg: &str) -> Response {
    (
        code,
        axum::Json(json!({"error": {"message": msg, "type": kind, "code": kind}})),
    )
        .into_response()
}

async fn models(State(s): State<Arc<ApiState>>) -> Response {
    axum::Json(json!({
        "object": "list",
        "data": [{"id": s.model_name, "object": "model", "created": 0, "owned_by": "compushare", "manifest_id": s.model_id}],
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
struct CommonParams {
    model: Option<String>,
    max_tokens: Option<u32>,
    max_completion_tokens: Option<u32>,
    temperature: Option<f32>,
    top_p: Option<f32>,
    top_k: Option<u32>,
    min_p: Option<f32>,
    repetition_penalty: Option<f32>,
    seed: Option<u64>,
    stop: Option<Value>,
    #[serde(default)]
    stream: bool,
    n: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct ChatBody {
    messages: Vec<RawMessage>,
    #[serde(flatten)]
    common: CommonParams,
}

#[derive(Debug, Deserialize)]
struct RawMessage {
    role: String,
    #[serde(default)]
    content: Value,
}

#[derive(Debug, Deserialize)]
struct CompletionBody {
    prompt: Value,
    #[serde(flatten)]
    common: CommonParams,
}

fn content_text(v: &Value) -> Result<String, String> {
    match v {
        Value::Null => Ok(String::new()),
        Value::String(s) => Ok(s.clone()),
        Value::Array(parts) => {
            let mut out = String::new();
            for p in parts {
                match (
                    p.get("type").and_then(Value::as_str),
                    p.get("text").and_then(Value::as_str),
                ) {
                    (Some("text"), Some(t)) => out.push_str(t),
                    _ => return Err("only text content parts are supported".into()),
                }
            }
            Ok(out)
        }
        _ => Err("message content must be a string or an array of text parts".into()),
    }
}

fn stops(v: &Option<Value>) -> Result<Vec<String>, String> {
    match v {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::String(s)) => Ok(vec![s.clone()]),
        Some(Value::Array(a)) if a.len() <= 8 => a
            .iter()
            .map(|x| {
                x.as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| "stop must be strings".to_owned())
            })
            .collect(),
        _ => Err("stop must be a string or up to 8 strings".into()),
    }
}

impl ApiState {
    fn check_model(&self, m: &Option<String>) -> Result<(), ApiError> {
        match m {
            None => Ok(()),
            Some(m)
                if *m == self.model_name
                    || (m.len() >= 8 && self.model_id.starts_with(&m.to_ascii_lowercase())) =>
            {
                Ok(())
            }
            Some(m) => Err(ApiError(
                StatusCode::NOT_FOUND,
                "model_not_found",
                format!("model {m:?} is not served here; see /v1/models"),
            )),
        }
    }

    fn params(
        &self,
        c: &CommonParams,
        extra_stops: Vec<String>,
        parse_special: bool,
    ) -> Result<GenerateParams, ApiError> {
        let bad = |m: String| ApiError(StatusCode::BAD_REQUEST, "invalid_request_error", m);
        if c.n.is_some_and(|n| n != 1) {
            return Err(bad("only n = 1 is supported".into()));
        }
        let mut sp = SamplingParams::default();
        if let Some(t) = c.temperature {
            sp.temperature = t;
        }
        if let Some(v) = c.top_p {
            sp.top_p = v;
        }
        if let Some(v) = c.top_k {
            sp.top_k = v;
        }
        if let Some(v) = c.min_p {
            sp.min_p = v;
        }
        if let Some(v) = c.repetition_penalty {
            sp.repetition_penalty = v;
        }
        sp.seed = c.seed;
        sp.validate().map_err(bad)?;
        let mut stop = stops(&c.stop).map_err(bad)?;
        stop.extend(extra_stops);
        let max_tokens = c.max_completion_tokens.or(c.max_tokens).unwrap_or(256);
        if max_tokens == 0 || max_tokens > self.pipeline.context_limit() {
            return Err(bad(format!(
                "max_tokens must be 1..={}",
                self.pipeline.context_limit()
            )));
        }
        Ok(GenerateParams {
            max_tokens,
            sampling: sp,
            stop,
            add_bos: true,
            parse_special,
        })
    }
}

async fn chat_completions(
    State(s): State<Arc<ApiState>>,
    body: Result<axum::Json<ChatBody>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let axum::Json(b) = match body {
        Ok(b) => b,
        Err(e) => {
            return err(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                &e.body_text(),
            );
        }
    };
    if let Err(r) = s.check_model(&b.common.model) {
        return r.into_response();
    }
    let mut msgs = Vec::with_capacity(b.messages.len());
    for m in &b.messages {
        if !matches!(
            m.role.as_str(),
            "system" | "user" | "assistant" | "developer"
        ) {
            return err(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                &format!("unsupported role {:?}", m.role),
            );
        }
        match content_text(&m.content) {
            Ok(c) => msgs.push(ChatMessage {
                role: if m.role == "developer" {
                    "system".into()
                } else {
                    m.role.clone()
                },
                content: c,
            }),
            Err(e) => return err(StatusCode::BAD_REQUEST, "invalid_request_error", &e),
        }
    }
    if msgs.is_empty() {
        return err(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "messages is empty",
        );
    }
    let prompt = s.template.render_parts(&msgs);
    let params = match s.params(
        &b.common,
        s.template.stops(),
        s.template.uses_special_tokens(),
    ) {
        Ok(p) => p,
        Err(r) => return r.into_response(),
    };
    run(s, prompt, params, b.common.stream, true).await
}

async fn completions(
    State(s): State<Arc<ApiState>>,
    body: Result<axum::Json<CompletionBody>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let axum::Json(b) = match body {
        Ok(b) => b,
        Err(e) => {
            return err(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                &e.body_text(),
            );
        }
    };
    if let Err(r) = s.check_model(&b.common.model) {
        return r.into_response();
    }
    let prompt = match &b.prompt {
        Value::String(p) => p.clone(),
        Value::Array(a) if a.len() == 1 && a[0].is_string() => {
            a[0].as_str().unwrap_or_default().to_owned()
        }
        _ => {
            return err(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                "prompt must be one string",
            );
        }
    };
    let params = match s.params(&b.common, Vec::new(), false) {
        Ok(p) => p,
        Err(r) => return r.into_response(),
    };
    run(
        s,
        vec![PromptPart::plain(prompt)],
        params,
        b.common.stream,
        false,
    )
    .await
}

enum Out {
    Text(String),
    Done(Result<GenSummary, PipelineError>),
}

fn finish_str(f: FinishReason) -> &'static str {
    match f {
        FinishReason::Stop | FinishReason::Cancelled => "stop",
        FinishReason::Length => "length",
    }
}

fn pipeline_status(e: &PipelineError) -> (StatusCode, &'static str) {
    match e {
        PipelineError::ContextTooLong { .. } | PipelineError::InvalidParams(_) => {
            (StatusCode::BAD_REQUEST, "invalid_request_error")
        }
        PipelineError::NoRoute(_) | PipelineError::Providers(_) => {
            (StatusCode::SERVICE_UNAVAILABLE, "providers_unavailable")
        }
        PipelineError::Engine(_) => (StatusCode::INTERNAL_SERVER_ERROR, "engine_error"),
    }
}

fn start(
    s: Arc<ApiState>,
    prompt: Vec<PromptPart>,
    params: GenerateParams,
    permit: tokio::sync::OwnedSemaphorePermit,
) -> mpsc::Receiver<Out> {
    let (out_tx, out_rx) = mpsc::channel(64);
    tokio::spawn(async move {
        let _permit = permit;
        let (gtx, mut grx) = mpsc::channel::<GenEvent>(64);
        let fwd_tx = out_tx.clone();
        let forward = async move {
            // Returning drops `grx`, which tells the pipeline to stop: also
            // when the client leaves while there is no text to send.
            loop {
                let text = tokio::select! {
                    _ = fwd_tx.closed() => break,
                    e = grx.recv() => e,
                };
                let Some(GenEvent::Text(t)) = text else { break };
                if fwd_tx.send(Out::Text(t)).await.is_err() {
                    break;
                }
            }
        };
        let (res, ()) = tokio::join!(s.pipeline.generate_parts(&prompt, &params, gtx), forward);
        if let Err(e) = &res {
            tracing::warn!(error = %e, "generation failed");
        }
        let _ = out_tx.send(Out::Done(res)).await;
        let st = s.stats.clone();
        let _ = tokio::task::spawn_blocking(move || st.save()).await;
    });
    out_rx
}

async fn run(
    s: Arc<ApiState>,
    prompt: Vec<PromptPart>,
    params: GenerateParams,
    stream: bool,
    chat: bool,
) -> Response {
    let permit = match tokio::time::timeout(QUEUE_WAIT, s.slots.clone().acquire_owned()).await {
        Ok(Ok(p)) => p,
        _ => {
            return err(
                StatusCode::TOO_MANY_REQUESTS,
                "rate_limit_exceeded",
                "all generation slots are busy",
            );
        }
    };
    let id = format!(
        "{}-{}",
        if chat { "chatcmpl" } else { "cmpl" },
        hex::encode(cs_identity_random())
    );
    let created = cs_net::unix_now();
    let model = s.model_name.clone();
    let rx = start(s, prompt, params, permit);
    if stream {
        return Sse::new(sse_stream(rx, id, created, model, chat))
            .keep_alive(KeepAlive::default())
            .into_response();
    }
    let mut rx = rx;
    let mut text = String::new();
    let summary = loop {
        match rx.recv().await {
            Some(Out::Text(t)) => text.push_str(&t),
            Some(Out::Done(r)) => break r,
            None => {
                return err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal_error",
                    "generation stopped",
                );
            }
        }
    };
    let sum = match summary {
        Ok(s) => s,
        Err(e) => {
            let (c, k) = pipeline_status(&e);
            return err(c, k, &e.to_string());
        }
    };
    let usage = json!({
        "prompt_tokens": sum.prompt_tokens,
        "completion_tokens": sum.completion_tokens,
        "total_tokens": sum.prompt_tokens + sum.completion_tokens,
    });
    let choice = if chat {
        json!({"index": 0, "message": {"role": "assistant", "content": text}, "finish_reason": finish_str(sum.finish)})
    } else {
        json!({"index": 0, "text": text, "finish_reason": finish_str(sum.finish), "logprobs": null})
    };
    axum::Json(json!({
        "id": id,
        "object": if chat { "chat.completion" } else { "text_completion" },
        "created": created,
        "model": model,
        "choices": [choice],
        "usage": usage,
    }))
    .into_response()
}

fn cs_identity_random() -> [u8; 12] {
    let mut b = [0u8; 12];
    // An id collision only makes logs ambiguous; zeros are acceptable on
    // the (practically impossible) failure path.
    let _ = getrandom::fill(&mut b);
    b
}

fn sse_stream(
    rx: mpsc::Receiver<Out>,
    id: String,
    created: u64,
    model: String,
    chat: bool,
) -> impl Stream<Item = Result<Event, Infallible>> {
    use futures::StreamExt;
    let object = if chat {
        "chat.completion.chunk"
    } else {
        "text_completion"
    };
    let mut first = chat;
    let chunk = move |delta: Option<&str>, finish: Option<&str>, first: bool| -> Value {
        let choice = if chat {
            let mut d = serde_json::Map::new();
            if first {
                d.insert("role".into(), "assistant".into());
            }
            if let Some(t) = delta {
                d.insert("content".into(), t.into());
            }
            json!({"index": 0, "delta": d, "finish_reason": finish})
        } else {
            json!({"index": 0, "text": delta.unwrap_or(""), "finish_reason": finish, "logprobs": null})
        };
        json!({"id": id, "object": object, "created": created, "model": model, "choices": [choice]})
    };
    ReceiverStream::new(rx)
        .map(move |o| {
            let ev = match o {
                Out::Text(t) => {
                    let v = chunk(Some(&t), None, first);
                    first = false;
                    vec![Event::default().data(v.to_string())]
                }
                Out::Done(Ok(sum)) => vec![
                    Event::default()
                        .data(chunk(None, Some(finish_str(sum.finish)), first).to_string()),
                    Event::default().data("[DONE]"),
                ],
                Out::Done(Err(e)) => {
                    let (_, k) = pipeline_status(&e);
                    vec![
                        Event::default().data(
                            json!({"error": {"message": e.to_string(), "type": k}}).to_string(),
                        ),
                        Event::default().data("[DONE]"),
                    ]
                }
            };
            futures::stream::iter(ev.into_iter().map(Ok))
        })
        .flatten()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn bearer_check() {
        let mut h = HeaderMap::new();
        assert!(!token_ok(&h, "secret"));
        h.insert(header::AUTHORIZATION, "Bearer secret".parse().unwrap());
        assert!(token_ok(&h, "secret"));
        assert!(!token_ok(&h, "secreT"));
        assert!(!token_ok(&h, ""));
        h.insert(header::AUTHORIZATION, "Basic secret".parse().unwrap());
        assert!(!token_ok(&h, "secret"));
    }

    #[test]
    fn content_and_stops() {
        assert_eq!(content_text(&json!("hi")).unwrap(), "hi");
        assert_eq!(
            content_text(&json!([{"type": "text", "text": "a"}, {"type": "text", "text": "b"}]))
                .unwrap(),
            "ab"
        );
        assert!(content_text(&json!([{"type": "image_url"}])).is_err());
        assert_eq!(stops(&Some(json!("x"))).unwrap(), vec!["x"]);
        assert!(stops(&Some(json!([1]))).is_err());
    }
}
