//! Test fixtures: tiny generated GGUFs and a local HTTP range server with
//! fault injection.

#![allow(dead_code)]

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use cs_models::gguf::{GgmlType, GgufBuilder, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

pub const N_EMBD: u64 = 64;
pub const N_VOCAB: u64 = 32;

fn data(seed: u8, n: usize) -> Vec<u8> {
    (0..n)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
        .collect()
}

/// A llama-shaped GGUF with `n_layer` blocks and odd alignment-stressing
/// sizes.
pub fn tiny_llama(n_layer: u32) -> Vec<u8> {
    let mut b = GgufBuilder::new()
        .kv("general.architecture", Value::String("llama".into()))
        .kv("general.name", Value::String("tiny".into()))
        .kv("llama.block_count", Value::U32(n_layer))
        .kv("llama.embedding_length", Value::U32(N_EMBD as u32))
        .kv("llama.attention.head_count", Value::U32(4))
        .kv("llama.attention.head_count_kv", Value::U32(2))
        .kv("llama.feed_forward_length", Value::U32(128))
        .kv("llama.context_length", Value::U32(256))
        .kv(
            "tokenizer.ggml.tokens",
            Value::Array(
                8,
                (0..N_VOCAB)
                    .map(|i| Value::String(format!("t{i}")))
                    .collect(),
            ),
        )
        .kv(
            "tokenizer.ggml.scores",
            Value::Array(6, (0..N_VOCAB).map(|i| Value::F32(i as f32)).collect()),
        )
        .tensor(
            "token_embd.weight",
            GgmlType::F16,
            &[N_EMBD, N_VOCAB],
            data(1, (N_EMBD * N_VOCAB * 2) as usize),
        )
        .tensor("rope_freqs.weight", GgmlType::F32, &[8], data(2, 32));
    for l in 0..n_layer {
        let s = l as u8 * 10;
        b = b
            .tensor(
                &format!("blk.{l}.attn_norm.weight"),
                GgmlType::F32,
                &[N_EMBD],
                data(s + 3, (N_EMBD * 4) as usize),
            )
            .tensor(
                &format!("blk.{l}.attn_q.weight"),
                GgmlType::Q8_0,
                &[N_EMBD, N_EMBD],
                data(s + 4, (N_EMBD / 32 * 34 * N_EMBD) as usize),
            )
            .tensor(
                &format!("blk.{l}.ffn_down.weight"),
                GgmlType::F16,
                &[N_EMBD, 3],
                data(s + 5, (N_EMBD * 3 * 2) as usize),
            );
    }
    b.tensor(
        "output_norm.weight",
        GgmlType::F32,
        &[N_EMBD],
        data(7, (N_EMBD * 4) as usize),
    )
    .tensor(
        "output.weight",
        GgmlType::F16,
        &[N_EMBD, N_VOCAB],
        data(8, (N_EMBD * N_VOCAB * 2) as usize),
    )
    .build()
    .expect("build gguf")
}

/// How the test server misbehaves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    None,
    /// Respond 200 with the whole file.
    IgnoreRange,
    /// Flip one byte in every response.
    Corrupt,
    /// Return 503 for the first N requests.
    FailFirst(usize),
    /// Send one byte more than asked.
    ExtraByte,
    /// Report a different total size in Content-Range.
    WrongTotal,
}

pub struct Server {
    pub addr: SocketAddr,
    pub requests: Arc<AtomicUsize>,
}

impl Server {
    pub fn url(&self) -> String {
        format!("http://{}/model.gguf", self.addr)
    }
}

pub async fn serve(file: Arc<Vec<u8>>, fault: Fault) -> Server {
    let l = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = l.local_addr().expect("addr");
    let requests = Arc::new(AtomicUsize::new(0));
    let rq = requests.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = l.accept().await else {
                return;
            };
            let file = file.clone();
            let n = rq.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 1024];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match s.read(&mut tmp).await {
                        Ok(0) | Err(_) => return,
                        Ok(k) => buf.extend_from_slice(&tmp[..k]),
                    }
                }
                let req = String::from_utf8_lossy(&buf).to_string();
                let range = req.lines().find_map(|l| {
                    l.to_ascii_lowercase()
                        .strip_prefix("range: bytes=")
                        .map(str::to_owned)
                });
                let total = file.len();
                let resp = match (fault, range) {
                    (Fault::FailFirst(k), _) if n < k => {
                        b"HTTP/1.1 503 Busy\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            .to_vec()
                    }
                    (Fault::IgnoreRange, _) | (_, None) => {
                        let mut r = format!("HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nConnection: close\r\n\r\n").into_bytes();
                        r.extend_from_slice(&file);
                        r
                    }
                    (_, Some(rg)) => {
                        let (a, b) = rg.trim().split_once('-').expect("range");
                        let a: usize = a.parse().expect("a");
                        let b: usize = b.parse().expect("b");
                        let mut body = file[a..=b.min(total - 1)].to_vec();
                        let mut shown_total = total;
                        match fault {
                            Fault::Corrupt => body[0] ^= 0xff,
                            Fault::ExtraByte => body.push(0),
                            Fault::WrongTotal => shown_total += 1,
                            _ => {}
                        }
                        let mut r = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {a}-{b}/{shown_total}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        )
                        .into_bytes();
                        r.extend_from_slice(&body);
                        r
                    }
                };
                let _ = s.write_all(&resp).await;
                let _ = s.shutdown().await;
            });
        }
    });
    Server { addr, requests }
}
