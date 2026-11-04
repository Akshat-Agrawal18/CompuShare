//! End-to-end tests: several `compushare` processes on localhost forming a
//! private swarm, using the mock engine (`cs-engine-mock`).
//!
//! The mock model has 8 layers and `n_embd` 16; token `b + 3` is byte `b`.
//! Embedding a token puts its id in every column, each block adds 1, and the
//! output head picks `round(mean(row))`, so through all 8 layers the next
//! token is always `t + 8`. Greedy decoding of `"A"` (token 68) therefore
//! yields tokens 76, 84, 92, 100, 108, i.e. the text `"IQYai"`.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use cs_models::gguf::{GgmlType, GgufBuilder, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};

const BIN: &str = env!("CARGO_BIN_EXE_compushare");
const EXPECTED: &str = "IQYai";

fn mock_engine() -> PathBuf {
    static P: OnceLock<PathBuf> = OnceLock::new();
    P.get_or_init(|| {
        let dir = Path::new(BIN).parent().unwrap().to_path_buf();
        let p = dir.join(if cfg!(windows) {
            "cs-engine-mock.exe"
        } else {
            "cs-engine-mock"
        });
        if !p.is_file() {
            let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
            let st = std::process::Command::new(cargo)
                .args(["build", "-p", "cs-engine-host", "--bin", "cs-engine-mock"])
                .status()
                .unwrap();
            assert!(st.success(), "building cs-engine-mock failed");
        }
        assert!(p.is_file(), "no mock engine at {}", p.display());
        p
    })
    .clone()
}

/// A GGUF with the mock model's shape (the mock never reads the weights).
fn tiny_gguf(path: &Path) {
    const E: u64 = 16;
    const V: u64 = 260;
    let f32s = |n: u64| vec![0u8; (n * 4) as usize];
    let mut b = GgufBuilder::new()
        .kv("general.architecture", Value::String("llama".into()))
        .kv("general.name", Value::String("tiny".into()))
        .kv("llama.block_count", Value::U32(8))
        .kv("llama.embedding_length", Value::U32(E as u32))
        .kv("llama.attention.head_count", Value::U32(2))
        .kv("llama.feed_forward_length", Value::U32(32))
        .kv("llama.context_length", Value::U32(512))
        .kv("llama.vocab_size", Value::U32(V as u32))
        .tensor("token_embd.weight", GgmlType::F32, &[E, V], f32s(E * V));
    for l in 0..8 {
        b = b
            .tensor(
                &format!("blk.{l}.attn_norm.weight"),
                GgmlType::F32,
                &[E],
                f32s(E),
            )
            .tensor(
                &format!("blk.{l}.ffn_down.weight"),
                GgmlType::F32,
                &[E, 4],
                f32s(E * 4),
            );
    }
    let bytes = b
        .tensor("output_norm.weight", GgmlType::F32, &[E], f32s(E))
        .tensor("output.weight", GgmlType::F32, &[E, V], f32s(E * V))
        .build()
        .unwrap();
    std::fs::write(path, bytes).unwrap();
}

struct Node {
    home: tempfile::TempDir,
}

impl Node {
    fn new() -> Self {
        let n = Self {
            home: tempfile::tempdir().unwrap(),
        };
        let out = n.run_ok(&["init"]);
        assert!(out.contains("Node key:"), "{out}");
        n
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(BIN);
        c.arg("--home")
            .arg(self.home.path())
            .args(args)
            .env("CS_ENGINE_BIN", mock_engine())
            .env("RUST_LOG", "info,libp2p=warn")
            .stdin(Stdio::null())
            .kill_on_drop(true);
        c
    }

    /// Run to completion with a timeout; returns (success, stdout, stderr).
    async fn run(&self, args: &[&str], timeout: Duration) -> (bool, String, String) {
        let out = tokio::time::timeout(timeout, self.cmd(args).output())
            .await
            .unwrap_or_else(|_| panic!("compushare {args:?} timed out"))
            .unwrap();
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    fn run_ok(&self, args: &[&str]) -> String {
        let out = std::process::Command::new(BIN)
            .arg("--home")
            .arg(self.home.path())
            .args(args)
            .env("CS_ENGINE_BIN", mock_engine())
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let (so, se) = (
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        assert!(
            out.status.success(),
            "compushare {args:?} failed:\n{so}\n{se}"
        );
        so.into_owned()
    }

    fn node_key(&self) -> String {
        let s = self.run_ok(&["status"]);
        field(&s, "Node key:")
    }

    fn spawn(&self, args: &[&str]) -> Daemon {
        let mut child = self
            .cmd(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let log = Arc::new(Mutex::new(String::new()));
        for pipe in [
            Box::new(child.stdout.take().unwrap()) as Box<dyn tokio::io::AsyncRead + Unpin + Send>,
            Box::new(child.stderr.take().unwrap()),
        ] {
            let log = log.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(pipe).lines();
                while let Ok(Some(l)) = lines.next_line().await {
                    let mut g = log.lock().unwrap();
                    g.push_str(&l);
                    g.push('\n');
                }
            });
        }
        Daemon {
            child,
            log,
            home: self.home.path().to_path_buf(),
        }
    }
}

fn field(s: &str, name: &str) -> String {
    s.lines()
        .find_map(|l| l.strip_prefix(name))
        .unwrap_or_else(|| panic!("no {name:?} in:\n{s}"))
        .trim()
        .to_owned()
}

struct Daemon {
    child: Child,
    log: Arc<Mutex<String>>,
    home: PathBuf,
}

impl Daemon {
    fn log(&self) -> String {
        self.log.lock().unwrap().clone()
    }

    async fn wait_for(&mut self, needle: &str, timeout: Duration) {
        let deadline = tokio::time::Instant::now() + timeout;
        while !self.log().contains(needle) {
            if let Ok(Some(st)) = self.child.try_wait() {
                panic!("process exited ({st}) before {needle:?}:\n{}", self.log());
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for {needle:?}:\n{}",
                self.log()
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    async fn addr(&mut self) -> String {
        let f = self.home.join("data").join("run").join("addrs");
        for _ in 0..200 {
            if let Ok(s) = std::fs::read_to_string(&f)
                && let Some(l) = s.lines().find(|l| l.contains("/tcp/"))
            {
                return l.to_owned();
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("no address file:\n{}", self.log());
    }
}

const LOCAL: &str = "/ip4/127.0.0.1/tcp/0";

/// Admin + publisher, a second provider, a consumer and an outsider.
struct Swarm {
    dir: tempfile::TempDir,
    admin: Node,
    provider: Node,
    consumer: Node,
}

fn csm(dir: &Path) -> String {
    dir.join("tiny.csm").to_string_lossy().into_owned()
}

impl Swarm {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let gguf = dir.path().join("tiny.gguf");
        tiny_gguf(&gguf);
        let gguf = gguf.to_string_lossy().into_owned();
        let admin = Node::new();
        admin.run_ok(&["swarm", "create", "--name", "e2e"]);
        admin.run_ok(&["models", "add", &gguf, "--name", "tiny"]);
        let signed = admin.run_ok(&[
            "models",
            "sign",
            &gguf,
            "--name",
            "tiny",
            "--out",
            &csm(dir.path()),
        ]);
        let pubkey = signed
            .trim()
            .rsplit("publisher key ")
            .next()
            .unwrap()
            .trim_end_matches('.')
            .to_owned();
        let provider = Node::new();
        let consumer = Node::new();
        for (n, role) in [(&provider, "provider"), (&consumer, "consumer")] {
            let inv = admin.run_ok(&["swarm", "invite", "--key", &n.node_key(), "--role", role]);
            n.run_ok(&["swarm", "join", inv.trim()]);
            n.run_ok(&["models", "trust", "admin", &pubkey]);
            n.run_ok(&["models", "add", &csm(dir.path())]);
        }
        Self {
            dir,
            admin,
            provider,
            consumer,
        }
    }

    /// Start both providers; returns them and the bootstrap address.
    async fn start(&self) -> (Daemon, Daemon, String) {
        let mut a = self
            .admin
            .spawn(&["provide", "--layers", "0..4", "--listen", LOCAL]);
        a.wait_for("Provider ready", Duration::from_secs(60)).await;
        let boot = a.addr().await;
        // The second provider holds only the manifest: it downloads its
        // blocks from the admin over the chunk protocol.
        let mut b = self.provider.spawn(&[
            "provide",
            "--layers",
            "4..8",
            "--listen",
            LOCAL,
            "--bootstrap",
            &boot,
        ]);
        b.wait_for("Provider ready", Duration::from_secs(90)).await;
        (a, b, boot)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn private_swarm_chat_round_trip_and_outsider_rejected() {
    let s = Swarm::new();
    let (a, b, boot) = s.start().await;

    // Member consumer: full chat round trip through both providers, with
    // the head downloaded from peers.
    let (ok, out, err) = s
        .consumer
        .run(
            &[
                "chat",
                "--prompt",
                "A",
                "--raw",
                "--temperature",
                "0",
                "--max-tokens",
                "5",
                "--listen",
                LOCAL,
                "--bootstrap",
                &boot,
                "--verbose",
            ],
            Duration::from_secs(120),
        )
        .await;
    assert!(
        ok,
        "chat failed:\nstdout: {out}\nstderr: {err}\nadmin:\n{}\nprovider:\n{}",
        a.log(),
        b.log()
    );
    assert_eq!(out.trim(), EXPECTED, "stderr: {err}");
    assert!(err.contains("5 new tokens"), "{err}");

    // Outsider: a node from a different swarm is refused by the members and
    // gets nothing (no peers, so no model data and no route).
    let outsider = Node::new();
    outsider.run_ok(&["swarm", "create", "--name", "other"]);
    let pubkey = s.admin.run_ok(&[
        "models",
        "sign",
        &s.dir.path().join("tiny.gguf").to_string_lossy(),
        "--name",
        "tiny",
        "--out",
        &csm(s.dir.path()),
    ]);
    let pubkey = pubkey
        .trim()
        .rsplit("publisher key ")
        .next()
        .unwrap()
        .trim_end_matches('.')
        .to_owned();
    outsider.run_ok(&["models", "trust", "admin", &pubkey]);
    outsider.run_ok(&["models", "add", &csm(s.dir.path())]);
    let (ok, out, err) = outsider
        .run(
            &[
                "chat",
                "--prompt",
                "A",
                "--raw",
                "--max-tokens",
                "5",
                "--listen",
                LOCAL,
                "--bootstrap",
                &boot,
            ],
            Duration::from_secs(120),
        )
        .await;
    assert!(!ok, "outsider chat succeeded: {out}");
    assert!(!out.contains(EXPECTED));
    assert!(
        err.contains("nowhere to download") || err.contains("no route"),
        "{err}"
    );
    let outsider_peer = field(&outsider.run_ok(&["status"]), "Peer id:");
    assert!(
        a.log().contains("peer rejected") && a.log().contains(&outsider_peer),
        "admin did not log the rejection of {outsider_peer}:\n{}",
        a.log()
    );
    drop((a, b));
}

async fn http(
    port: u16,
    token: Option<&str>,
    method: &str,
    path: &str,
    body: &str,
) -> (u16, String) {
    let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    let auth = token
        .map(|t| format!("Authorization: Bearer {t}\r\n"))
        .unwrap_or_default();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\n{auth}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    s.write_all(req.as_bytes()).await.unwrap();
    let mut buf = String::new();
    s.read_to_string(&mut buf).await.unwrap();
    let code = buf.split_whitespace().nth(1).unwrap().parse().unwrap();
    (code, buf)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn openai_api_through_the_swarm() {
    let s = Swarm::new();
    let (a, b, boot) = s.start().await;
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let mut api = s.consumer.spawn(&[
        "serve",
        "--port",
        &port.to_string(),
        "--listen",
        LOCAL,
        "--bootstrap",
        &boot,
    ]);
    api.wait_for("OpenAI-compatible API", Duration::from_secs(90))
        .await;
    let token =
        std::fs::read_to_string(s.consumer.home.path().join("config").join("api.token")).unwrap();
    let token = token.trim();

    let (code, _) = http(port, None, "GET", "/v1/models", "").await;
    assert_eq!(code, 401);
    let (code, _) = http(port, Some("wrong"), "GET", "/v1/models", "").await;
    assert_eq!(code, 401);
    let (code, body) = http(port, Some(token), "GET", "/v1/models", "").await;
    assert_eq!(code, 200, "{body}");
    assert!(body.contains("\"tiny\""), "{body}");

    let req =
        r#"{"model":"tiny","prompt":"A","max_tokens":5,"temperature":0,"repetition_penalty":1.0}"#;
    let (code, body) = http(port, Some(token), "POST", "/v1/completions", req).await;
    assert_eq!(code, 200, "{body}\n{}", api.log());
    assert!(body.contains(EXPECTED), "{body}");
    assert!(body.contains("\"completion_tokens\":5"), "{body}");

    let req = r#"{"prompt":"A","max_tokens":5,"temperature":0,"stream":true}"#;
    let (code, body) = http(port, Some(token), "POST", "/v1/completions", req).await;
    assert_eq!(code, 200, "{body}");
    assert!(body.contains("text/event-stream"), "{body}");
    assert!(body.contains("[DONE]"), "{body}");
    for ch in ["\"I\"", "\"Q\"", "\"Y\"", "\"a\"", "\"i\""] {
        assert!(body.contains(ch), "missing {ch} in {body}");
    }

    let req = r#"{"model":"tiny","messages":[{"role":"user","content":"hi"}],"max_tokens":3,"temperature":0}"#;
    let (code, body) = http(port, Some(token), "POST", "/v1/chat/completions", req).await;
    assert_eq!(code, 200, "{body}");
    assert!(
        body.contains("chat.completion") && body.contains("\"assistant\""),
        "{body}"
    );

    let (code, _) = http(
        port,
        Some(token),
        "POST",
        "/v1/completions",
        r#"{"model":"nope","prompt":"A"}"#,
    )
    .await;
    assert_eq!(code, 404);
    let (code, _) = http(
        port,
        Some(token),
        "POST",
        "/v1/completions",
        r#"{"prompt":"A","temperature":-1}"#,
    )
    .await;
    assert_eq!(code, 400);
    drop((a, b, api));
}

/// Real engine and model: set `CS_ENGINE_BIN` to a built `cs-engine` and
/// `CS_TEST_MODEL` to a small GGUF, then run with `--ignored`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs CS_ENGINE_BIN and CS_TEST_MODEL"]
async fn real_engine_round_trip() {
    let (Ok(engine), Ok(model)) = (
        std::env::var("CS_ENGINE_BIN"),
        std::env::var("CS_TEST_MODEL"),
    ) else {
        eprintln!("skipping: CS_ENGINE_BIN and CS_TEST_MODEL are not set");
        return;
    };
    let run_ok = |home: &Path, args: &[&str]| {
        let out = std::process::Command::new(BIN)
            .arg("--home")
            .arg(home)
            .args(args)
            .env("CS_ENGINE_BIN", &engine)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let admin = tempfile::tempdir().unwrap();
    let user = tempfile::tempdir().unwrap();
    run_ok(admin.path(), &["init"]);
    run_ok(user.path(), &["init"]);
    run_ok(admin.path(), &["swarm", "create", "--name", "real"]);
    run_ok(
        admin.path(),
        &["models", "add", &model, "--name", "test-model"],
    );
    let key = field(&run_ok(user.path(), &["status"]), "Node key:");
    let inv = run_ok(admin.path(), &["swarm", "invite", "--key", &key]);
    run_ok(user.path(), &["swarm", "join", inv.trim()]);
    run_ok(
        user.path(),
        &["models", "add", &model, "--name", "test-model"],
    );
    let mut p = Command::new(BIN)
        .arg("--home")
        .arg(admin.path())
        .args(["provide", "--listen", LOCAL])
        .env("CS_ENGINE_BIN", &engine)
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(p.stdout.take().unwrap()).lines();
    while let Some(l) = lines.next_line().await.unwrap() {
        if l.contains("Provider ready") {
            break;
        }
    }
    let boot = std::fs::read_to_string(admin.path().join("data/run/addrs")).unwrap();
    let boot = boot.lines().next().unwrap().to_owned();
    let out = Command::new(BIN)
        .arg("--home")
        .arg(user.path())
        .args([
            "chat",
            "--prompt",
            "The capital of France is",
            "--raw",
            "--temperature",
            "0",
            "--max-tokens",
            "8",
        ])
        .args(["--listen", LOCAL, "--bootstrap", &boot])
        .env("CS_ENGINE_BIN", &engine)
        .output()
        .await
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(!text.trim().is_empty());
    eprintln!("real engine output: {text}");
    let _ = p.kill().await;
}
