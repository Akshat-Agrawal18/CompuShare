//! The client against the mock engine: happy paths, engine errors,
//! timeouts, crashes and protocol violations.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::time::Duration;

use cs_engine_host::{Engine, EngineConfig, EngineError, EngineErrorCode, LoadMode, LoadParams};
use cs_proto::{DType, Tensor};

fn cfg(fault: Option<&str>) -> EngineConfig {
    let mut c = EngineConfig::new(env!("CARGO_BIN_EXE_cs-engine-mock"));
    c.request_timeout = Duration::from_secs(5);
    c.max_frame = 1 << 20;
    if let Some(f) = fault {
        c.extra_args = vec!["--mock-fault".into(), f.into()];
    }
    c
}

struct ModelFile(tempfile::NamedTempFile);

impl ModelFile {
    fn s(&self) -> String {
        self.0.path().to_string_lossy().into_owned()
    }
}

fn model_file() -> ModelFile {
    let mut f = tempfile::NamedTempFile::new().unwrap();
    std::io::Write::write_all(&mut f, b"fake").unwrap();
    ModelFile(f)
}

fn load_params(mode: LoadMode, path: &str) -> LoadParams {
    LoadParams {
        mode,
        n_ctx_max: 64,
        n_threads: 0,
        max_sessions: 2,
        kv_budget_bytes: 1 << 20,
        model_path: path.into(),
    }
}

async fn blocks_engine(fault: Option<&str>, m: &ModelFile) -> Engine {
    let mut e = Engine::spawn(cfg(fault)).await.unwrap();
    e.load(load_params(
        LoadMode::Blocks {
            layer_start: 2,
            layer_end: 5,
        },
        &m.s(),
    ))
    .await
    .unwrap();
    e.open_session([1; 16], 32).await.unwrap();
    e
}

fn hidden(n: u32) -> Tensor {
    Tensor::from_f32(n, 16, &vec![0.5; (n * 16) as usize]).unwrap()
}

#[tokio::test]
async fn head_mode_round_trip() {
    let m = model_file();
    let mut e = Engine::spawn(cfg(None)).await.unwrap();
    assert_eq!(e.hello_info().unwrap().protocol_version, 1);
    let info = e.load(load_params(LoadMode::Head, &m.s())).await.unwrap();
    assert_eq!(info.n_embd, 16);
    let toks = e.tokenize("hi", true, false).await.unwrap();
    assert_eq!(toks, vec![1, i32::from(b'h') + 3, i32::from(b'i') + 3]);
    assert_eq!(e.detokenize(&toks).await.unwrap(), b"hi");
    let emb = e.embed(&toks).await.unwrap();
    assert_eq!(
        (emb.n_tokens(), emb.n_embd(), emb.dtype()),
        (3, 16, DType::F32)
    );
    let l = e.logits(&emb, true).await.unwrap();
    assert_eq!((l.n_rows, l.n_vocab), (1, 260));
    let row = l.row(0).unwrap();
    let argmax = row
        .iter()
        .enumerate()
        .max_by(|a, b| a.1.total_cmp(b.1))
        .unwrap()
        .0;
    assert_eq!(argmax, (i32::from(b'i') + 3) as usize); // mean of row ~ token id
    let all = e.logits(&emb, false).await.unwrap();
    assert_eq!(all.n_rows, 3);
    let s = e.stats().await.unwrap();
    assert!(s.requests_served >= 7);
    let status = e.shutdown().await.unwrap();
    assert!(status.success());
}

#[tokio::test]
async fn blocks_forward_and_sessions() {
    let m = model_file();
    let mut e = blocks_engine(None, &m).await;
    let out = e.forward([1; 16], 0, &hidden(4)).await.unwrap();
    assert!(out.to_f32().iter().all(|v| (*v - 3.5).abs() < 1e-6));
    // f16 in, f16 out.
    let h16 = Tensor::new(DType::F16, 1, 16, [0x00u8, 0x3c].repeat(16)).unwrap();
    let o16 = e.forward([1; 16], 4, &h16).await.unwrap();
    assert_eq!(o16.dtype(), DType::F16);
    assert!(o16.to_f32().iter().all(|v| (*v - 4.0).abs() < 1e-3));
    // Rewind (regeneration) is allowed; skipping ahead is not.
    e.forward([1; 16], 2, &hidden(1)).await.unwrap();
    let err = e.forward([1; 16], 10, &hidden(1)).await.unwrap_err();
    assert!(matches!(
        err,
        EngineError::Engine {
            code: EngineErrorCode::BadArg,
            ..
        }
    ));
    assert!(!err.is_fatal());
    // Context exhaustion.
    let err = e.forward([1; 16], 3, &hidden(30)).await.unwrap_err();
    assert!(matches!(
        err,
        EngineError::Engine {
            code: EngineErrorCode::Budget,
            ..
        }
    ));
    // Duplicate and too many sessions.
    assert!(e.open_session([1; 16], 8).await.is_err());
    e.open_session([2; 16], 8).await.unwrap();
    let err = e.open_session([3; 16], 8).await.unwrap_err();
    assert!(matches!(
        err,
        EngineError::Engine {
            code: EngineErrorCode::Budget,
            ..
        }
    ));
    e.close_session([2; 16]).await.unwrap();
    assert!(e.close_session([2; 16]).await.is_err());
    assert_eq!(e.stats().await.unwrap().sessions, 1);
    // Engine still healthy after recoverable errors.
    e.hello().await.unwrap();
}

#[tokio::test]
async fn sessions_over_part_of_the_loaded_layers() {
    let m = model_file();
    // Layers 2..5 are loaded; session 1 covers all three.
    let mut e = blocks_engine(None, &m).await;
    // Outside the loaded range, or empty: refused before the engine is asked.
    for (a, b) in [(1, 3), (4, 6), (3, 3), (4, 2)] {
        assert!(matches!(
            e.open_session_range([2; 16], 8, a, b).await,
            Err(EngineError::InvalidRequest(_))
        ));
    }
    e.open_session_range([2; 16], 8, 3, 4).await.unwrap();
    // The mock adds one per layer run.
    let whole = e.forward([1; 16], 0, &hidden(1)).await.unwrap();
    let part = e.forward([2; 16], 0, &hidden(1)).await.unwrap();
    assert_eq!(whole.to_f32()[0], 3.5);
    assert_eq!(part.to_f32()[0], 1.5);
    // The engine is still healthy.
    e.hello().await.unwrap();
}

#[tokio::test]
async fn forward_batch_per_entry_results() {
    use cs_engine_host::BatchEntry;
    let m = model_file();
    let mut e = blocks_engine(None, &m).await;
    e.open_session([2; 16], 8).await.unwrap();
    let entry = |id: u8, pos: u32, n: u32| BatchEntry {
        id: [id; 16],
        pos,
        tensor: hidden(n),
    };
    let r = e
        .forward_batch(&[entry(1, 0, 2), entry(9, 0, 1), entry(2, 0, 30)])
        .await
        .unwrap();
    assert!(
        r[0].as_ref()
            .unwrap()
            .to_f32()
            .iter()
            .all(|v| (*v - 3.5).abs() < 1e-6)
    );
    let code = |x: &Result<Tensor, EngineError>| match x {
        Err(EngineError::Engine { code, .. }) => Some(*code),
        _ => None,
    };
    assert_eq!(code(&r[1]), Some(EngineErrorCode::BadState));
    assert_eq!(code(&r[2]), Some(EngineErrorCode::Budget));
    // The failed entry left session 2 empty: pos 1 is past its end.
    let r = e
        .forward_batch(&[entry(2, 1, 1), entry(1, 2, 1)])
        .await
        .unwrap();
    assert_eq!(code(&r[0]), Some(EngineErrorCode::BadArg));
    assert_eq!(r[1].as_ref().unwrap().n_tokens(), 1);
    // Host-side checks: duplicates and empty batches never reach the engine.
    assert!(matches!(
        e.forward_batch(&[entry(1, 2, 1), entry(1, 3, 1)]).await,
        Err(EngineError::InvalidRequest(_))
    ));
    assert!(matches!(
        e.forward_batch(&[]).await,
        Err(EngineError::InvalidRequest(_))
    ));
    e.hello().await.unwrap();
}

#[tokio::test]
async fn forward_batch_internal_error_kills_engine() {
    let m = model_file();
    let mut e = blocks_engine(Some("internal-forward"), &m).await;
    let entry = cs_engine_host::BatchEntry {
        id: [1; 16],
        pos: 0,
        tensor: hidden(1),
    };
    let err = e.forward_batch(&[entry]).await.unwrap_err();
    assert!(err.is_fatal());
    assert!(e.is_dead());
}

#[tokio::test]
async fn host_side_validation_does_not_kill_engine() {
    let m = model_file();
    let mut e = blocks_engine(None, &m).await;
    let wrong = Tensor::from_f32(1, 8, &[0.0; 8]).unwrap();
    assert!(matches!(
        e.forward([1; 16], 0, &wrong).await,
        Err(EngineError::InvalidRequest(_))
    ));
    assert!(matches!(
        e.open_session([9; 16], 1000).await,
        Err(EngineError::InvalidRequest(_))
    ));
    assert!(!e.is_dead());
    e.forward([1; 16], 0, &hidden(1)).await.unwrap();
}

#[tokio::test]
async fn missing_model_is_io_error() {
    let mut e = Engine::spawn(cfg(None)).await.unwrap();
    let err = e
        .load(load_params(LoadMode::Head, "/nonexistent/x.gguf"))
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        EngineError::Engine {
            code: EngineErrorCode::Io,
            ..
        }
    ));
}

async fn expect_fatal(fault: &str) -> (Engine, EngineError) {
    let m = model_file();
    let mut e = blocks_engine(Some(fault), &m).await;
    let err = e.forward([1; 16], 0, &hidden(2)).await.unwrap_err();
    assert!(err.is_fatal(), "{err}");
    assert!(e.is_dead());
    assert!(e.pid().is_none());
    assert!(matches!(e.stats().await, Err(EngineError::Dead(_))));
    (e, err)
}

#[tokio::test]
async fn protocol_violations_kill_engine() {
    for f in [
        "bad-magic",
        "wrong-id",
        "wrong-shape",
        "nan",
        "oversize",
        "wrong-type",
    ] {
        let (_, err) = expect_fatal(f).await;
        assert!(matches!(err, EngineError::Protocol(_)), "{f}: {err}");
    }
}

#[tokio::test]
async fn crash_is_reported_with_exit_status() {
    let (_, err) = expect_fatal("crash-forward").await;
    match err {
        EngineError::Io(m) => assert!(m.contains("exit"), "{m}"),
        other => panic!("{other}"),
    }
}

#[tokio::test]
async fn internal_error_kills_engine() {
    let (_, err) = expect_fatal("internal-forward").await;
    assert!(matches!(
        err,
        EngineError::Engine {
            code: EngineErrorCode::Internal,
            ..
        }
    ));
}

#[tokio::test]
async fn timeout_kills_and_restart_recovers() {
    let m = model_file();
    let mut c = cfg(Some("hang-forward"));
    c.request_timeout = Duration::from_millis(300);
    let mut e = Engine::spawn(c).await.unwrap();
    e.load(load_params(
        LoadMode::Blocks {
            layer_start: 0,
            layer_end: 1,
        },
        &m.s(),
    ))
    .await
    .unwrap();
    e.open_session([1; 16], 8).await.unwrap();
    let err = e.forward([1; 16], 0, &hidden(1)).await.unwrap_err();
    assert!(matches!(err, EngineError::Timeout(_)), "{err}");
    assert!(e.is_dead());
    let info = e.restart().await.unwrap().unwrap();
    assert_eq!(info.n_embd, 16);
    assert!(!e.is_dead());
    // Sessions are gone after a restart.
    let err = e.forward([1; 16], 0, &hidden(1)).await;
    assert!(matches!(err, Err(EngineError::Timeout(_))));
}

#[tokio::test]
async fn slow_hello_times_out_on_spawn() {
    let mut c = cfg(Some("slow-hello"));
    c.request_timeout = Duration::from_millis(200);
    assert!(matches!(
        Engine::spawn(c).await,
        Err(EngineError::Timeout(_))
    ));
}

#[tokio::test]
async fn missing_binary_is_spawn_error() {
    let c = EngineConfig::new("/nonexistent/cs-engine");
    assert!(matches!(
        Engine::spawn(c).await,
        Err(EngineError::Spawn { .. })
    ));
}
