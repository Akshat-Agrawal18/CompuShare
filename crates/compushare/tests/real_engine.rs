//! End-to-end tests with the real `cs-engine` and a real (tiny) GGUF.
//!
//! Ignored by default. Run with:
//!
//! ```text
//! CS_ENGINE_BIN=/path/to/cs-engine CS_TEST_MODEL=/path/to/tiny-f32.gguf \
//!     cargo test -p compushare --test real_engine -- --ignored
//! ```
//!
//! The model must have an even number of layers (it is split in half
//! between two providers). `tools/gen_tiny_model.py` makes suitable ones.
//!
//! The speculative decoding tests also need a draft model with the same
//! vocabulary (`CS_TEST_DRAFT_MODEL`, default `tiny-draft-f32.gguf` next to
//! the model) and one with another vocabulary (`CS_TEST_OTHER_VOCAB_MODEL`,
//! default `tiny-othervocab-f32.gguf`); they are skipped with a note when
//! those files do not exist.
//!
//! Every test checks that greedy tokens generated through the network are
//! identical to a local run of the same engine with the whole model in one
//! process (head plus all blocks). When `python3` with `gguf` and `numpy` is
//! available (or `CS_TEST_PYTHON` names an interpreter), they are also
//! checked against the independent NumPy reference in `tools/reference.py`,
//! for as long as its top-1 choice is unambiguous (F32/F16 models only).
//! Set `CS_TEST_REQUIRE_NUMPY=1` to make a missing Python a failure.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::path::{Path, PathBuf};
use std::time::Duration;

use common::{Daemon, LOCAL, Node};
use cs_engine_host::{Engine, EngineConfig, LoadMode, LoadParams};

const PROMPT: &str = "The quick brown fox";

struct Env {
    engine: PathBuf,
    model: PathBuf,
}

fn env() -> Env {
    let (Some(engine), Some(model)) = (
        std::env::var_os("CS_ENGINE_BIN"),
        std::env::var_os("CS_TEST_MODEL"),
    ) else {
        panic!(
            "set CS_ENGINE_BIN (a built cs-engine) and CS_TEST_MODEL (a small GGUF) to run this test"
        );
    };
    let e = Env {
        engine: PathBuf::from(engine),
        model: PathBuf::from(model),
    };
    assert!(
        e.engine.is_file(),
        "CS_ENGINE_BIN {} is not a file",
        e.engine.display()
    );
    assert!(
        e.model.is_file(),
        "CS_TEST_MODEL {} is not a file",
        e.model.display()
    );
    e
}

/// Greedy decoding in one process per role, no network: the head and all
/// blocks loaded from the original (unsliced) GGUF.
async fn local_reference(env: &Env, prompt: &str, max_tokens: usize) -> (Vec<i32>, Vec<i32>) {
    let spawn = || async {
        let mut c = EngineConfig::new(&env.engine);
        c.sandbox = true;
        Engine::spawn(c).await.unwrap()
    };
    let load = |mode| LoadParams {
        mode,
        n_ctx_max: 512,
        n_threads: 1,
        max_sessions: 1,
        kv_budget_bytes: 64 * 1024 * 1024,
        model_path: env.model.to_string_lossy().into_owned(),
    };
    let mut head = spawn().await;
    let info = head.load(load(LoadMode::Head)).await.unwrap();
    let mut blocks = spawn().await;
    blocks
        .load(load(LoadMode::Blocks {
            layer_start: 0,
            layer_end: info.n_layer,
        }))
        .await
        .unwrap();
    let prompt_ids = head.tokenize(prompt, true, false).await.unwrap();
    let sid = [7u8; 16];
    let n_ctx = (prompt_ids.len() + max_tokens + 1) as u32;
    blocks
        .open_session(sid, n_ctx.min(info.n_ctx_train))
        .await
        .unwrap();
    let mut out = Vec::new();
    let mut input = prompt_ids.clone();
    let mut pos = 0u32;
    while out.len() < max_tokens {
        let x = head.embed(&input).await.unwrap();
        let h = blocks.forward(sid, pos, &x).await.unwrap();
        pos += input.len() as u32;
        let lg = head.logits(&h, true).await.unwrap();
        let row = lg.row(lg.n_rows - 1).unwrap();
        // First maximum, like the consumer's sampler.
        let mut best = 0usize;
        for (i, &v) in row.iter().enumerate() {
            if v > row[best] {
                best = i;
            }
        }
        let tok = best as i32;
        if tok == info.eos {
            break;
        }
        out.push(tok);
        input = vec![tok];
    }
    let _ = head.shutdown().await;
    let _ = blocks.shutdown().await;
    (prompt_ids, out)
}

/// Whether every tensor is F32 or F16.
fn float_weights(model: &Path) -> bool {
    use cs_models::gguf::GgmlType;
    let mut f = std::fs::File::open(model).unwrap();
    let (g, _) = cs_models::gguf::read_header(&mut f).unwrap();
    g.tensors
        .iter()
        .all(|t| t.ggml_type == GgmlType::F32 || t.ggml_type == GgmlType::F16)
}

fn python() -> Option<String> {
    let py = std::env::var("CS_TEST_PYTHON").unwrap_or_else(|_| "python3".into());
    let ok = std::process::Command::new(&py)
        .args(["-c", "import gguf, numpy"])
        .output()
        .is_ok_and(|o| o.status.success());
    ok.then_some(py)
}

/// Check `got` against the NumPy reference while its top-1 margin is
/// clear. Returns how many tokens were compared, or `None` without Python.
fn numpy_check(env: &Env, prompt_ids: &[i32], got: &[i32]) -> Option<usize> {
    if !float_weights(&env.model) {
        // ggml quantizes activations for quantized matmuls; the float64
        // reference does not, so top-1 can differ even at clear margins.
        eprintln!("quantized model: NumPy reference check skipped");
        return None;
    }
    let Some(py) = python() else {
        assert!(
            std::env::var_os("CS_TEST_REQUIRE_NUMPY").is_none(),
            "CS_TEST_REQUIRE_NUMPY is set but python3 with gguf+numpy is not available"
        );
        eprintln!("python3 with gguf+numpy not found: NumPy reference check skipped");
        return None;
    };
    let tools = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tools");
    let script = r#"
import sys
import numpy as np
sys.path.insert(0, sys.argv[1])
import reference
m = reference.Model(sys.argv[2])
ids = [int(x) for x in sys.argv[4].split(",")]
for _ in range(int(sys.argv[3])):
    lg = m.full(ids)[-1]
    top = np.argsort(-lg)[:2]
    print(int(top[0]), float(lg[top[0]] - lg[top[1]]))
    ids.append(int(top[0]))
"#;
    let ids: Vec<String> = prompt_ids.iter().map(i32::to_string).collect();
    let out = std::process::Command::new(py)
        .arg("-c")
        .arg(script)
        .arg(&tools)
        .arg(&env.model)
        .arg(got.len().to_string())
        .arg(ids.join(","))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "reference.py failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mut checked = 0;
    for (i, l) in String::from_utf8_lossy(&out.stdout).lines().enumerate() {
        let mut it = l.split_whitespace();
        let tok: i32 = it.next().unwrap().parse().unwrap();
        let margin: f64 = it.next().unwrap().parse().unwrap();
        if margin < 1e-3 {
            // Near tie: float64 and the engine may legitimately differ.
            break;
        }
        assert_eq!(
            got[i], tok,
            "token {i} differs from tools/reference.py (margin {margin})"
        );
        checked += 1;
    }
    Some(checked)
}

/// Parse `[tokens: 1 2 3]` from `chat --verbose`.
fn tokens(stderr: &str) -> Vec<i32> {
    let l = stderr
        .lines()
        .find_map(|l| l.strip_prefix("[tokens:"))
        .unwrap_or_else(|| panic!("no token line in:\n{stderr}"));
    l.trim_end_matches(']')
        .split_whitespace()
        .map(|t| t.parse().unwrap())
        .collect()
}

fn failovers(stderr: &str) -> u32 {
    let i = stderr
        .find("failovers ")
        .unwrap_or_else(|| panic!("no summary in:\n{stderr}"));
    stderr[i + 10..]
        .split(|c: char| !c.is_ascii_digit())
        .next()
        .unwrap()
        .parse()
        .unwrap()
}

/// A node whose engine runs one CPU thread. The tests run up to five
/// engines at once; with the default (one thread per core each) ggml's
/// spinning thread pools starve each other and a token takes seconds.
fn real_node(engine: &Path) -> Node {
    let n = Node::new(engine);
    let p = n.home.path().join("config/config.toml");
    let cfg = std::fs::read_to_string(&p).unwrap();
    assert!(
        cfg.contains("threads = 0"),
        "unexpected config layout:\n{cfg}"
    );
    std::fs::write(&p, cfg.replacen("threads = 0", "threads = 1", 1)).unwrap();
    n
}

/// An admin that publishes the model and serves the first half, plus
/// member nodes that hold only the signed manifest.
struct RealSwarm {
    env: Env,
    _dir: tempfile::TempDir,
    admin: Node,
    members: Vec<Node>,
    consumer: Node,
    n_layer: u32,
}

impl RealSwarm {
    fn new(env: Env, providers: usize) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let model = env.model.to_string_lossy().into_owned();
        let csm = dir.path().join("model.csm").to_string_lossy().into_owned();
        let admin = real_node(&env.engine);
        admin.run_ok(&["swarm", "create", "--name", "real"]);
        let added = admin.run_ok(&["models", "add", &model, "--name", "tiny"]);
        let n_layer: u32 = added
            .split(" layers")
            .next()
            .and_then(|s| s.rsplit(' ').next())
            .and_then(|s| s.parse().ok())
            .unwrap_or_else(|| panic!("cannot read the layer count from {added:?}"));
        assert!(
            n_layer >= 2 && n_layer.is_multiple_of(2),
            "the test model needs an even layer count, has {n_layer}"
        );
        let signed = admin.run_ok(&["models", "sign", &model, "--name", "tiny", "--out", &csm]);
        let pubkey = signed
            .trim()
            .rsplit("publisher key ")
            .next()
            .unwrap()
            .trim_end_matches('.')
            .to_owned();
        let join = |role: &str| {
            let n = real_node(&env.engine);
            let inv = admin.run_ok(&["swarm", "invite", "--key", &n.node_key(), "--role", role]);
            n.run_ok(&["swarm", "join", inv.trim()]);
            n.run_ok(&["models", "trust", "admin", &pubkey]);
            n.run_ok(&["models", "add", &csm]);
            let cfg = std::fs::read_to_string(n.home.path().join("config/config.toml")).unwrap();
            assert!(
                cfg.contains("sandbox = true"),
                "engine sandbox must be on:\n{cfg}"
            );
            n
        };
        let members = (0..providers).map(|_| join("provider")).collect();
        let consumer = join("consumer");
        // These tests compare token for token with a local run, so hidden
        // states travel as f32. (f16, the default, rounds them, which can
        // flip a near-tie on a random test model.)
        set_wire_dtype(&consumer, "f32");
        Self {
            env,
            _dir: dir,
            admin,
            members,
            consumer,
            n_layer,
        }
    }

    fn half(&self) -> (String, String) {
        let h = self.n_layer / 2;
        (format!("0..{h}"), format!("{h}..{}", self.n_layer))
    }

    async fn start_admin(&self) -> (Daemon, String) {
        let (first, _) = self.half();
        let mut a = self
            .admin
            .spawn(&["provide", "--layers", &first, "--listen", LOCAL]);
        a.wait_for("Provider ready", Duration::from_secs(120)).await;
        let boot = a.addr().await;
        (a, boot)
    }

    async fn start_member(&self, i: usize, boot: &str) -> Daemon {
        let (_, second) = self.half();
        let mut d = self.members[i].spawn(&[
            "provide",
            "--layers",
            &second,
            "--listen",
            LOCAL,
            "--bootstrap",
            boot,
        ]);
        d.wait_for("Provider ready", Duration::from_secs(120)).await;
        // It had only the manifest: the blocks came over the network and
        // were sliced into their own GGUF.
        assert!(d.log().contains("built slice GGUF"), "{}", d.log());
        d
    }

    fn chat_args<'a>(&self, boot: &'a str, max_tokens: &'a str) -> Vec<&'a str> {
        vec![
            "chat",
            "--prompt",
            PROMPT,
            "--raw",
            "--temperature",
            "0",
            "--max-tokens",
            max_tokens,
            "--verbose",
            "--listen",
            LOCAL,
            "--bootstrap",
            boot,
        ]
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs CS_ENGINE_BIN and CS_TEST_MODEL"]
async fn real_engine_two_providers_match_local_run() {
    let s = RealSwarm::new(env(), 1);
    let (a, boot) = s.start_admin().await;
    let b = s.start_member(0, &boot).await;

    let n = 48;
    let (ok, out, err) = s
        .consumer
        .run(
            &s.chat_args(&boot, &n.to_string()),
            Duration::from_secs(180),
        )
        .await;
    assert!(
        ok,
        "chat failed:\n{out}\n{err}\nadmin:\n{}\nprovider:\n{}",
        a.log(),
        b.log()
    );
    assert!(!out.trim().is_empty(), "no text: {err}");
    let got = tokens(&err);
    assert!(!got.is_empty());

    let (prompt_ids, want) = local_reference(&s.env, PROMPT, n).await;
    assert_eq!(
        got, want,
        "network output differs from a local run of the same engine"
    );
    // Both halves were used.
    assert!(a.log().contains("session opened") && b.log().contains("session opened"));
    if let Some(k) = numpy_check(&s.env, &prompt_ids, &got) {
        eprintln!("matched tools/reference.py on {k} of {} tokens", got.len());
    }
    eprintln!("network output: {}", out.trim());
    let (dtype, f32_kib) = wire_report(&err);
    assert_eq!(dtype, "f32");

    // The default, f16: the real engine takes and returns f16 hidden
    // states, the same number of tokens comes out, and half the bytes
    // cross the network. Rounding to f16 may flip a near-tie on this
    // random model, so the tokens are reported, not compared.
    set_wire_dtype(&s.consumer, "f16");
    let (ok, out, err) = s
        .consumer
        .run(
            &s.chat_args(&boot, &n.to_string()),
            Duration::from_secs(180),
        )
        .await;
    assert!(ok, "f16 chat failed:\n{out}\n{err}");
    let half = tokens(&err);
    assert!(!half.is_empty());
    let (dtype, f16_kib) = wire_report(&err);
    assert_eq!(dtype, "f16");
    if half.len() == want.len() {
        assert!(
            f16_kib * 2 <= f32_kib + 2 && f16_kib > 0,
            "f16 sent {f16_kib} KiB, f32 sent {f32_kib} KiB"
        );
    }
    let same = half.iter().zip(&want).take_while(|(a, b)| a == b).count();
    eprintln!(
        "f16 hidden states: {same} of {} tokens equal the f32 run",
        want.len()
    );
}

/// Two providers whose ranges overlap and do not abut (0..n-1 and 1..n):
/// the route hands over inside the overlap, each engine runs only its part
/// of the layers, and the text equals a local run of the whole model.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs CS_ENGINE_BIN and CS_TEST_MODEL"]
async fn real_engine_overlapping_ranges_match_local_run() {
    let s = RealSwarm::new(env(), 1);
    assert!(s.n_layer >= 3, "needs at least 3 layers");
    let first = format!("0..{}", s.n_layer - 1);
    let second = format!("1..{}", s.n_layer);
    let mut a = s
        .admin
        .spawn(&["provide", "--layers", &first, "--listen", LOCAL]);
    a.wait_for("Provider ready", Duration::from_secs(120)).await;
    let boot = a.addr().await;
    let mut b = s.members[0].spawn(&[
        "provide",
        "--layers",
        &second,
        "--listen",
        LOCAL,
        "--bootstrap",
        &boot,
    ]);
    b.wait_for("Provider ready", Duration::from_secs(120)).await;

    let n = 32;
    let (ok, out, err) = s
        .consumer
        .run(
            &s.chat_args(&boot, &n.to_string()),
            Duration::from_secs(180),
        )
        .await;
    assert!(
        ok,
        "chat failed:\n{out}\n{err}\nadmin:\n{}\nprovider:\n{}",
        a.log(),
        b.log()
    );
    let got = tokens(&err);
    let (_, want) = local_reference(&s.env, PROMPT, n).await;
    assert_eq!(
        got, want,
        "overlapping providers differ from a local run of the same engine"
    );
    assert!(a.log().contains("session opened") && b.log().contains("session opened"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs CS_ENGINE_BIN and CS_TEST_MODEL"]
async fn real_engine_failover_mid_generation() {
    let s = RealSwarm::new(env(), 2);
    let (a, boot) = s.start_admin().await;
    let mut b = [
        s.start_member(0, &boot).await,
        s.start_member(1, &boot).await,
    ];

    // Long enough that the kill below lands well before the end.
    let n = 200;
    let (want_prompt, want) = local_reference(&s.env, PROMPT, n).await;
    assert!(
        want.len() >= 20,
        "reference stopped early ({} tokens); use another model",
        want.len()
    );
    let n_str = n.to_string();
    let mut chat = s.consumer.spawn(&s.chat_args(&boot, &n_str));

    // Kill whichever second-half provider the consumer opened a session on,
    // as soon as it did.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
    let victim = loop {
        if let Some(i) = b.iter().position(|d| d.log().contains("session opened")) {
            break i;
        }
        if let Ok(Some(st)) = chat.child.try_wait() {
            panic!(
                "chat exited ({st}) before any session opened:\n{}",
                chat.log()
            );
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "no session opened:\n{}",
            chat.log()
        );
        tokio::time::sleep(Duration::from_millis(2)).await;
    };
    b[victim].child.start_kill().unwrap();
    let _ = b[victim].child.wait().await;

    let Ok(st) = tokio::time::timeout(Duration::from_secs(180), chat.child.wait()).await else {
        panic!(
            "chat hung after the kill:\n{}\nreplacement:\n{}\nadmin:\n{}",
            chat.log(),
            b[1 - victim].log(),
            a.log()
        );
    };
    let st = st.unwrap();
    // Let the output readers drain.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let log = chat.log();
    assert!(
        st.success(),
        "chat failed after the kill:\n{log}\nadmin:\n{}",
        a.log()
    );
    assert!(failovers(&log) >= 1, "no failover happened:\n{log}");
    let other = 1 - victim;
    assert!(
        b[other].log().contains("session opened"),
        "replacement was not used:\n{}",
        b[other].log()
    );
    let got = tokens(&log);
    assert_eq!(
        got, want,
        "output after failover differs from the local run"
    );
    if let Some(k) = numpy_check(&s.env, &want_prompt, &got) {
        eprintln!("matched tools/reference.py on {k} of {} tokens", got.len());
    }
}

/// A model file named by `var`, else `default` next to the test model.
fn set_wire_dtype(n: &Node, dtype: &str) {
    let p = n.home.path().join("config/config.toml");
    let cfg = std::fs::read_to_string(&p).unwrap();
    let old = cfg
        .lines()
        .find(|l| l.starts_with("wire_dtype ="))
        .unwrap_or_else(|| panic!("unexpected config layout:\n{cfg}"))
        .to_owned();
    std::fs::write(
        &p,
        cfg.replacen(&old, &format!("wire_dtype = {dtype:?}"), 1),
    )
    .unwrap();
}

/// What `--verbose` reported: the element type and the KiB sent.
fn wire_report(stderr: &str) -> (String, u64) {
    let line = stderr
        .lines()
        .find(|l| l.contains("hidden states as "))
        .unwrap_or_else(|| panic!("no transfer report in:\n{stderr}"));
    let rest = line.split("hidden states as ").nth(1).unwrap();
    let (dtype, rest) = rest.split_once(", ").unwrap();
    let kib = rest.split(' ').next().unwrap().parse().unwrap();
    (dtype.to_owned(), kib)
}

fn side_model(env: &Env, var: &str, default: &str) -> Option<PathBuf> {
    let p = std::env::var_os(var)
        .map(PathBuf::from)
        .unwrap_or_else(|| env.model.with_file_name(default));
    if p.is_file() {
        Some(p)
    } else {
        eprintln!("skipping: no {} (set {var})", p.display());
        None
    }
}

/// Point a node's consumer at a draft model.
fn set_draft(n: &Node, draft: &Path) {
    let p = n.home.path().join("config/config.toml");
    let cfg = std::fs::read_to_string(&p).unwrap();
    let mut out: Vec<String> = cfg
        .lines()
        .filter(|l| !l.starts_with("draft_model ="))
        .map(str::to_owned)
        .collect();
    let i = out
        .iter()
        .position(|l| l.starts_with("draft_tokens ="))
        .unwrap_or_else(|| panic!("unexpected config layout:\n{cfg}"));
    out[i] = format!(
        "draft_model = {:?}\ndraft_tokens = 4",
        draft.to_string_lossy()
    );
    std::fs::write(&p, out.join("\n") + "\n").unwrap();
}

/// `(accepted, proposed)` from the `chat --verbose` speculative line.
fn acceptance(stderr: &str) -> (u32, u32) {
    let l = stderr
        .lines()
        .find_map(|l| l.strip_prefix("[speculative: "))
        .unwrap_or_else(|| panic!("no speculative line in:\n{stderr}"));
    let w: Vec<&str> = l.split_whitespace().collect();
    (w[0].parse().unwrap(), w[2].parse().unwrap())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs CS_ENGINE_BIN and CS_TEST_MODEL"]
async fn real_engine_speculative_matches_local_run() {
    let env = env();
    let Some(small) = side_model(&env, "CS_TEST_DRAFT_MODEL", "tiny-draft-f32.gguf") else {
        return;
    };
    let other = side_model(
        &env,
        "CS_TEST_OTHER_VOCAB_MODEL",
        "tiny-othervocab-f32.gguf",
    );
    let main = env.model.clone();
    let s = RealSwarm::new(env, 1);
    let (a, boot) = s.start_admin().await;
    let b = s.start_member(0, &boot).await;
    let n = 48;
    let (_, want) = local_reference(&s.env, PROMPT, n).await;

    // A smaller draft (many rejections, so many rollbacks), then the main
    // model itself as its own draft (everything accepted, k + 1 rows per
    // step): greedy tokens must equal the plain local run both times.
    for draft in [&small, &main] {
        set_draft(&s.consumer, draft);
        let (ok, out, err) = s
            .consumer
            .run(
                &s.chat_args(&boot, &n.to_string()),
                Duration::from_secs(240),
            )
            .await;
        assert!(
            ok,
            "chat with draft {} failed:\n{out}\n{err}\nadmin:\n{}\nprovider:\n{}",
            draft.display(),
            a.log(),
            b.log()
        );
        assert_eq!(
            tokens(&err),
            want,
            "speculative output with draft {} differs from the local run",
            draft.display()
        );
        let (acc, prop) = acceptance(&err);
        eprintln!("draft {}: {acc} of {prop} accepted", draft.display());
        assert!(prop > 0 && acc <= prop);
        if draft == &main {
            // Single-row and multi-row kernels round differently, so a near
            // tie could flip; anything but near-total agreement is a bug.
            assert!(acc * 10 >= prop * 9, "the model disagrees with itself");
        }
    }

    // A draft with another vocabulary is refused before generating.
    if let Some(other) = other {
        set_draft(&s.consumer, &other);
        let (ok, _, err) = s
            .consumer
            .run(&s.chat_args(&boot, "4"), Duration::from_secs(120))
            .await;
        assert!(!ok, "a draft with another vocabulary was accepted");
        assert!(
            err.contains("refused") && err.contains("vocabulary"),
            "{err}"
        );
    }
}
