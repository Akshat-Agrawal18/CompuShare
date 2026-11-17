//! Pipeline tests with a fake head engine and a fake network.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use cs_proto::announce::ProviderRecord;
use cs_proto::{Backend, ErrorMsg, PeerKey, SwarmId};

use super::*;
use crate::engine::HeadInfo;

const N_LAYER: u32 = 8;
const N_EMBD: u32 = 4;
const EOS: i32 = 2;

/// Token t embeds to a row of t; logits peak at round(mean(row)).
struct FakeHead;

#[async_trait]
impl HeadEngine for FakeHead {
    fn info(&self) -> HeadInfo {
        HeadInfo {
            n_layer: N_LAYER,
            n_embd: N_EMBD,
            n_vocab: 1000,
            n_ctx_train: 256,
            bos: 1,
            eos: EOS,
        }
    }
    async fn tokenize(&self, text: &str, _: bool, _: bool) -> Result<Vec<i32>, EngineFailure> {
        Ok(text.bytes().map(|b| i32::from(b) + 3).collect())
    }
    async fn detokenize(&self, ids: &[i32]) -> Result<Vec<u8>, EngineFailure> {
        Ok(ids
            .iter()
            .map(|t| format!("<{t}>"))
            .collect::<String>()
            .into_bytes())
    }
    async fn embed(&self, ids: &[i32]) -> Result<Tensor, EngineFailure> {
        let v: Vec<f32> = ids
            .iter()
            .flat_map(|t| vec![*t as f32; N_EMBD as usize])
            .collect();
        Ok(Tensor::from_f32(ids.len() as u32, N_EMBD, &v).unwrap())
    }
    async fn logits_last(&self, h: &Tensor) -> Result<Vec<f32>, EngineFailure> {
        let v = h.to_f32();
        let row = &v[v.len() - N_EMBD as usize..];
        let mean = row.iter().sum::<f32>() / N_EMBD as f32;
        Ok((0..1000).map(|i| -(mean - i as f32).abs()).collect())
    }
    async fn logits_all(&self, h: &Tensor) -> Result<Vec<f32>, EngineFailure> {
        let v = h.to_f32();
        Ok(v.chunks(N_EMBD as usize)
            .flat_map(|row| {
                let mean = row.iter().sum::<f32>() / N_EMBD as f32;
                (0..1000).map(move |i| -(mean - i as f32).abs())
            })
            .collect())
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Behave {
    Honest,
    /// Fails every forward after `n` successes.
    DieAfter(u32),
    /// Adds a wrong offset.
    Cheat,
    /// Honest, plus 1 when the sum of the first elements of all earlier rows
    /// in the session's cache is odd: the output depends on the whole
    /// cache, so stale (not rolled back) rows change the tokens.
    Context,
}

struct Prov {
    layers: LayerRange,
    behave: Behave,
    calls: AtomicU32,
    sessions: Mutex<HashMap<SessionId, (u64, u32, LayerRange)>>, // next step, len, layers
    /// Delay before every answer (a slow link or a slow machine).
    delay: Duration,
    /// Refuses f16 results larger than this, as the real engine does at
    /// the f16 limit.
    f16_limit: f32,
    /// A modelled internet link and machine, for the simulation below.
    link: Option<Arc<Link>>,
    /// First element of every cached row, per session.
    kv: Mutex<HashMap<SessionId, Vec<f32>>>,
}

struct FakeNet {
    provs: HashMap<PeerId, Prov>,
}

impl FakeNet {
    fn new(spec: &[(u32, u32, Behave)]) -> (Arc<Self>, Vec<PeerId>) {
        let mut provs = HashMap::new();
        let mut ids = Vec::new();
        for (a, b, behave) in spec {
            let p = PeerId::random();
            ids.push(p);
            provs.insert(
                p,
                Prov {
                    layers: LayerRange::new(*a, *b).unwrap(),
                    behave: *behave,
                    calls: AtomicU32::new(0),
                    sessions: Mutex::new(HashMap::new()),
                    kv: Mutex::new(HashMap::new()),
                    delay: Duration::ZERO,
                    f16_limit: 65504.0,
                    link: None,
                },
            );
        }
        (Arc::new(Self { provs }), ids)
    }

    /// The same, with every provider answering after `delay`.
    fn slow(spec: &[(u32, u32, Behave)], delay: Duration) -> (Arc<Self>, Vec<PeerId>) {
        let (net, ids) = Self::new(spec);
        let mut net = Arc::try_unwrap(net).unwrap_or_else(|_| panic!("unshared"));
        for p in net.provs.values_mut() {
            p.delay = delay;
        }
        (Arc::new(net), ids)
    }
}

#[async_trait]
impl Transport for FakeNet {
    async fn find_records(&self, manifest: ManifestId) -> Vec<RecordInfo> {
        self.provs
            .iter()
            .map(|(p, v)| RecordInfo {
                record: ProviderRecord {
                    swarm_id: SwarmId([0; 32]),
                    peer: PeerKey([0; 32]),
                    manifest_id: manifest,
                    layers: v.layers,
                    backend: Backend::Cpu,
                    throughput_tps: 10.0,
                    free_sessions: 4,
                    max_sessions: 4,
                    n_ctx_max: 8192,
                    issued_at: 0,
                    expires_at: 1,
                    seq: 0,
                },
                peer_id: *p,
                ip_prefix: Some(p.to_string()),
            })
            .collect()
    }

    async fn session(
        &self,
        peer: PeerId,
        req: SessionRequest,
    ) -> Result<SessionResponse, NetError> {
        let p = &self.provs[&peer];
        Ok(match req {
            SessionRequest::Open { n_ctx, layers, .. } => {
                assert!(p.layers.covers(&layers), "session outside the served range");
                let id = SessionId(crate::random_bytes().unwrap());
                p.sessions.lock().unwrap().insert(id, (0, 0, layers));
                SessionResponse::Opened {
                    session_id: id,
                    n_ctx,
                    idle_timeout_ms: 1000,
                }
            }
            SessionRequest::Close { session_id } => {
                p.sessions.lock().unwrap().remove(&session_id);
                SessionResponse::Closed { session_id }
            }
        })
    }

    async fn forward(
        &self,
        peer: PeerId,
        req: ForwardRequest,
    ) -> Result<ForwardResponse, NetError> {
        let p = &self.provs[&peer];
        let n = p.calls.fetch_add(1, Ordering::SeqCst);
        if let Behave::DieAfter(k) = p.behave
            && n >= k
        {
            return Err(NetError::Timeout(peer));
        }
        if !p.delay.is_zero() {
            tokio::time::sleep(p.delay).await;
        }
        if let Some(l) = &p.link {
            l.carry(&req.tensor).await;
        }
        let mut s = p.sessions.lock().unwrap();
        let Some((step, len, layers)) = s.get_mut(&req.session_id) else {
            return Ok(ForwardResponse::Error(ErrorMsg::new(
                ErrorCode::NotFound,
                "no session",
            )));
        };
        assert_eq!(*step, req.step, "steps must be consecutive");
        assert!(req.pos <= *len, "pos {} beyond len {}", req.pos, len);
        *step += 1;
        *len = req.pos + req.tensor.n_tokens();
        let add = layers.len() as f32 + if p.behave == Behave::Cheat { 3.0 } else { 0.0 };
        let input = req.tensor.to_f32();
        let mut kvs = p.kv.lock().unwrap();
        let kv = kvs.entry(req.session_id).or_default();
        kv.truncate(req.pos as usize);
        let mut v = Vec::with_capacity(input.len());
        for row in input.chunks(N_EMBD as usize) {
            let c = if p.behave == Behave::Context {
                (kv.iter().sum::<f32>() as i64 % 2) as f32
            } else {
                0.0
            };
            v.extend(row.iter().map(|x| x + add + c));
            kv.push(row[0]);
        }
        let out = Tensor::from_f32(req.tensor.n_tokens(), N_EMBD, &v).unwrap();
        if req.tensor.dtype() == DType::F16 && v.iter().any(|x| x.abs() > p.f16_limit) {
            // The engine refuses before it touches the session.
            *step -= 1;
            return Ok(ForwardResponse::Error(ErrorMsg::new(
                ErrorCode::BadRequest,
                "result is not representable in f16",
            )));
        }
        Ok(ForwardResponse::Ok {
            step: req.step,
            tensor: out.convert(req.tensor.dtype()).unwrap(),
        })
    }
}

fn pipeline(net: Arc<FakeNet>, audit: f64) -> (Pipeline, Arc<LocalStats>) {
    let stats = Arc::new(LocalStats::in_memory());
    let mut cfg = PipelineConfig::new(ManifestId([1; 32]));
    cfg.audit_rate = audit;
    cfg.prefill_chunk = 2;
    (
        Pipeline::new(Arc::new(FakeHead), net, stats.clone(), cfg),
        stats,
    )
}

fn params(n: u32) -> GenerateParams {
    GenerateParams {
        max_tokens: n,
        sampling: SamplingParams::greedy(),
        ..Default::default()
    }
}

async fn run_gen(p: &Pipeline, prompt: Vec<i32>, gp: &GenerateParams) -> (String, GenSummary) {
    let (tx, mut rx) = mpsc::channel(64);
    let s = p.generate(prompt, gp, tx).await.unwrap();
    let mut out = String::new();
    while let Ok(GenEvent::Text(t)) = rx.try_recv() {
        out.push_str(&t);
    }
    (out, s)
}

#[tokio::test]
async fn chain_round_trip() {
    let (net, _) = FakeNet::new(&[(0, 3, Behave::Honest), (3, 8, Behave::Honest)]);
    let (p, _) = pipeline(net, 0.0);
    // Each step adds n_layer = 8: 10 -> 18 -> 26 -> 34.
    let (out, s) = run_gen(&p, vec![5, 7, 10], &params(3)).await;
    assert_eq!(out, "<18><26><34>");
    assert_eq!(s.completion_tokens, 3);
    assert_eq!(s.finish, FinishReason::Length);
    assert_eq!(s.route.len(), 2);
}

#[tokio::test]
async fn stops_and_eos() {
    let (net, _) = FakeNet::new(&[(0, 8, Behave::Honest)]);
    let (p, _) = pipeline(net, 0.0);
    let mut gp = params(10);
    gp.stop = vec!["<26>".into()];
    let (out, s) = run_gen(&p, vec![10], &gp).await;
    assert_eq!(out, "<18>");
    assert_eq!(s.finish, FinishReason::Stop);
    // EOS: -6 + 8 = 2.
    let (out, s) = run_gen(&p, vec![-6], &params(10)).await;
    assert_eq!(out, "");
    assert_eq!(s.finish, FinishReason::Stop);
}

#[tokio::test]
async fn failover_same_range_replays() {
    let (net, ids) = FakeNet::new(&[
        (0, 4, Behave::Honest),
        (4, 8, Behave::DieAfter(3)),
        (4, 8, Behave::Honest),
    ]);
    let (p, stats) = pipeline(net.clone(), 0.0);
    let (out, s) = run_gen(&p, vec![3, 4, 5, 10], &params(4)).await;
    assert_eq!(out, "<18><26><34><42>");
    // Whichever 4..8 provider was picked first, the result is correct; if the
    // dying one was used it was replaced.
    if net.provs[&ids[1]].calls.load(Ordering::SeqCst) > 3 {
        assert!(s.failovers >= 1);
        assert!(stats.get(&ids[1]).failures >= 1);
    }
}

#[tokio::test]
async fn failover_to_part_of_a_wider_provider() {
    // The only 4..8 provider dies. The 0..8 provider takes over just
    // layers 4..8, so the first hop keeps its cache.
    let (net, _) = FakeNet::new(&[
        (0, 4, Behave::Honest),
        (4, 8, Behave::DieAfter(2)),
        (0, 8, Behave::Honest),
    ]);
    let (p, stats) = pipeline(net, 0.0);
    // Make the split route preferred initially.
    let recs = p.net.find_records(ManifestId([1; 32])).await;
    let whole = recs
        .iter()
        .find(|r| r.record.layers.len() == 8)
        .unwrap()
        .peer_id;
    let first = recs
        .iter()
        .find(|r| r.record.layers.start() == 0 && r.record.layers.len() == 4)
        .unwrap()
        .peer_id;
    for _ in 0..5 {
        stats.success(&whole, 5000.0);
        // Unknown peers cost at least the median measured latency, so the
        // split route needs one fast measured hop to win.
        stats.success(&first, 10.0);
    }
    let (out, s) = run_gen(&p, vec![10], &params(4)).await;
    assert_eq!(out, "<18><26><34><42>");
    assert!(s.failovers >= 1);
    assert_eq!(
        s.route,
        vec![(first.to_string(), 0, 4), (whole.to_string(), 4, 8)]
    );
}

#[tokio::test]
async fn failover_with_replan() {
    // The only provider covering 4..8 dies and nobody else covers that
    // range, so the route is planned again: 0..6 then 6..8.
    let (net, _) = FakeNet::new(&[
        (0, 4, Behave::Honest),
        (4, 8, Behave::DieAfter(2)),
        (0, 6, Behave::Honest),
        (6, 8, Behave::Honest),
    ]);
    let (p, stats) = pipeline(net, 0.0);
    let recs = p.net.find_records(ManifestId([1; 32])).await;
    let by = |a: u32, b: u32| {
        recs.iter()
            .find(|r| r.record.layers.start() == a && r.record.layers.end() == b)
            .unwrap()
            .peer_id
    };
    for _ in 0..5 {
        stats.success(&by(0, 6), 5000.0);
        stats.success(&by(6, 8), 5000.0);
        stats.success(&by(0, 4), 10.0);
        stats.success(&by(4, 8), 10.0);
    }
    let (out, s) = run_gen(&p, vec![10], &params(4)).await;
    assert_eq!(out, "<18><26><34><42>");
    assert!(s.failovers >= 1);
    assert_eq!(
        s.route.iter().map(|(_, a, b)| (*a, *b)).collect::<Vec<_>>(),
        vec![(0, 6), (6, 8)]
    );
}

#[tokio::test]
async fn overlapping_providers_serve_one_model() {
    // Neither pair abuts; the route hands over inside the overlap.
    let (net, _) = FakeNet::new(&[(0, 5, Behave::Honest), (3, 8, Behave::Honest)]);
    let (p, _) = pipeline(net, 0.0);
    let (out, s) = run_gen(&p, vec![10], &params(4)).await;
    assert_eq!(out, "<18><26><34><42>");
    assert_eq!(s.route.len(), 2);
    assert_eq!(s.route[0].1, 0);
    assert_eq!(s.route[0].2, s.route[1].1);
    assert_eq!(s.route[1].2, 8);
}

/// A long prompt over three hops: the pipelined prefill gives the same
/// tokens as sending one chunk at a time, in far fewer rounds.
#[tokio::test]
async fn pipelined_prefill_matches_sequential_and_overlaps_hops() {
    let spec = [
        (0, 3, Behave::Context),
        (3, 6, Behave::Context),
        (6, 8, Behave::Context),
    ];
    let prompt: Vec<i32> = (0..96).map(|i| 5 + (i * 7) % 11).collect();
    let delay = Duration::from_millis(40);
    let mut texts = Vec::new();
    let mut times = Vec::new();
    for pipelined in [false, true] {
        let (net, _) = FakeNet::slow(&spec, delay);
        let stats = Arc::new(LocalStats::in_memory());
        let mut cfg = PipelineConfig::new(ManifestId([1; 32]));
        cfg.audit_rate = 0.0;
        cfg.prefill_chunk = 16;
        cfg.pipeline_min_chunk = 16;
        cfg.pipelined_prefill = pipelined;
        let p = Pipeline::new(Arc::new(FakeHead), net.clone(), stats, cfg);
        let (out, s) = run_gen(&p, prompt.clone(), &params(3)).await;
        assert_eq!(s.prompt_tokens, 96);
        texts.push(out);
        times.push(s.prefill_ms);
        // Every provider saw every chunk exactly once (plus decode steps).
        for v in net.provs.values() {
            assert_eq!(v.calls.load(Ordering::SeqCst), 6 + 2);
        }
    }
    assert_eq!(texts[0], texts[1]);
    // 6 chunks over 3 hops: 18 calls in a row against 8 overlapped rounds.
    assert!(
        times[1] < times[0] * 0.65,
        "sequential {} ms, pipelined {} ms",
        times[0],
        times[1]
    );
}

#[tokio::test]
async fn pipelined_prefill_survives_failures_and_audits() {
    let prompt: Vec<i32> = (0..40).map(|i| 5 + (i * 3) % 7).collect();
    let mk = |spec: &[(u32, u32, Behave)], audit: f64, pipelined: bool| {
        let (net, ids) = FakeNet::new(spec);
        let stats = Arc::new(LocalStats::in_memory());
        let mut cfg = PipelineConfig::new(ManifestId([1; 32]));
        cfg.audit_rate = audit;
        cfg.prefill_chunk = 4;
        cfg.pipeline_min_chunk = 4;
        cfg.pipelined_prefill = pipelined;
        (
            Pipeline::new(Arc::new(FakeHead), net, stats.clone(), cfg),
            stats,
            ids,
        )
    };
    let honest = [(0, 4, Behave::Context), (4, 8, Behave::Context)];
    let (p, _, _) = mk(&honest, 0.0, false);
    let (want, _) = run_gen(&p, prompt.clone(), &params(5)).await;

    // A provider dies in the middle of the prefill, with and without a
    // spare for its exact range.
    for spec in [
        vec![
            (0, 4, Behave::Context),
            (4, 8, Behave::DieAfter(3)),
            (4, 8, Behave::Context),
        ],
        vec![
            (0, 4, Behave::DieAfter(2)),
            (4, 8, Behave::Context),
            (0, 8, Behave::Context),
        ],
        vec![
            (0, 4, Behave::Context),
            (4, 8, Behave::DieAfter(1)),
            (0, 6, Behave::Context),
            (6, 8, Behave::Context),
        ],
    ] {
        let (p, stats, ids) = mk(&spec, 0.0, true);
        // Prefer the route through the provider that will die.
        for (i, (_, _, b)) in spec.iter().enumerate() {
            let ms = if matches!(b, Behave::DieAfter(_)) || i == 0 || i == 1 {
                10.0
            } else {
                5000.0
            };
            for _ in 0..5 {
                stats.success(&ids[i], ms);
            }
        }
        let (out, s) = run_gen(&p, prompt.clone(), &params(5)).await;
        assert_eq!(out, want);
        assert!(s.failovers >= 1, "{spec:?}", spec = spec.len());
    }

    // Every step audited, with an honest second provider per range.
    let doubled = [
        (0, 4, Behave::Context),
        (4, 8, Behave::Context),
        (0, 4, Behave::Context),
        (4, 8, Behave::Context),
    ];
    let (p, _, _) = mk(&doubled, 1.0, true);
    let (out, s) = run_gen(&p, prompt.clone(), &params(5)).await;
    assert_eq!(out, want);
    assert!(s.audits >= 10);
    assert_eq!(s.audit_mismatches, 0);

    // A cheater on the second hop is caught during the pipelined prefill.
    let cheat = [
        (0, 4, Behave::Context),
        (4, 8, Behave::Cheat),
        (4, 8, Behave::Context),
        (4, 8, Behave::Context),
    ];
    let (p, stats, ids) = mk(&cheat, 1.0, true);
    for _ in 0..5 {
        stats.success(&ids[1], 1.0);
        stats.success(&ids[0], 1.0);
        stats.success(&ids[2], 50.0);
        stats.success(&ids[3], 50.0);
    }
    let (out, s) = run_gen(&p, prompt.clone(), &params(5)).await;
    assert_eq!(out, want);
    assert!(s.audit_mismatches >= 1);
}

#[tokio::test]
async fn hidden_states_travel_as_f16_and_fall_back_to_f32() {
    let (net, _) = FakeNet::new(&[(0, 4, Behave::Honest), (4, 8, Behave::Honest)]);
    let (p, _) = pipeline(net, 0.0);
    let (out, s) = run_gen(&p, vec![10], &params(4)).await;
    assert_eq!(out, "<18><26><34><42>");
    assert_eq!(s.wire_dtype, "f16");
    // 4 steps, 2 hops, one row of 4 elements, 2 bytes each.
    assert_eq!(s.bytes_sent, 4 * 2 * 4 * 2);
    assert_eq!(s.bytes_received, s.bytes_sent);

    // Asked for f32: twice the bytes, same text.
    let (net, _) = FakeNet::new(&[(0, 4, Behave::Honest), (4, 8, Behave::Honest)]);
    let (mut p, _) = pipeline(net, 0.0);
    p.cfg.wire_dtype = DType::F32;
    let (out, s) = run_gen(&p, vec![10], &params(4)).await;
    assert_eq!(out, "<18><26><34><42>");
    assert_eq!(s.wire_dtype, "f32");
    assert_eq!(s.bytes_sent, 4 * 2 * 4 * 4);

    // A provider whose result does not fit in f16 says so; the run moves
    // to f32, replays, and nobody is blamed.
    let (net, ids) = FakeNet::new(&[(0, 4, Behave::Honest), (4, 8, Behave::Honest)]);
    let mut net = Arc::try_unwrap(net).unwrap_or_else(|_| panic!("unshared"));
    for v in net.provs.values_mut() {
        v.f16_limit = 30.0;
    }
    let (p, stats) = pipeline(Arc::new(net), 0.0);
    let (out, s) = run_gen(&p, vec![10], &params(4)).await;
    assert_eq!(out, "<18><26><34><42>");
    assert_eq!(s.wire_dtype, "f32");
    assert_eq!(s.failovers, 0);
    for id in &ids {
        assert_eq!(stats.get(id).failures, 0);
    }
}

#[tokio::test]
async fn no_route_is_an_error() {
    let (net, _) = FakeNet::new(&[(0, 4, Behave::Honest)]);
    let (p, _) = pipeline(net, 0.0);
    let (tx, _rx) = mpsc::channel(4);
    assert!(matches!(
        p.generate(vec![1], &params(2), tx).await,
        Err(PipelineError::NoRoute(_))
    ));
    let (tx, _rx) = mpsc::channel(4);
    assert!(matches!(
        p.generate(vec![1; 300], &params(2), tx).await,
        Err(PipelineError::ContextTooLong { .. })
    ));
}

#[tokio::test]
async fn audit_catches_cheater() {
    let (net, ids) = FakeNet::new(&[
        (0, 8, Behave::Cheat),
        (0, 8, Behave::Honest),
        (0, 8, Behave::Honest),
    ]);
    let (p, stats) = pipeline(net, 1.0);
    // Give the honest peers some history so they win the trust comparison.
    for id in &ids[1..] {
        for _ in 0..20 {
            stats.success(id, 1.0);
        }
    }
    // Make the cheater the preferred primary.
    for id in &ids[1..] {
        for _ in 0..20 {
            stats.success(id, 900.0);
        }
    }
    let (out, s) = run_gen(&p, vec![10], &params(3)).await;
    assert!(s.audits >= 1);
    assert!(s.audit_mismatches >= 1);
    // The third provider broke the tie: the cheater lost once, which counts
    // but is not yet a permanent distrust; the honest peers are untouched.
    assert_eq!(stats.get(&ids[0]).audit_mismatches, 1);
    assert!(!stats.get(&ids[0]).distrusted);
    for id in &ids[1..] {
        assert_eq!(stats.get(id).audit_mismatches, 0);
        assert!(!stats.is_distrusted(id));
    }
    // Once the cheater is dropped the output is honest from then on; the very
    // first token may have been taken from the auditor already.
    assert!(out.ends_with("<34>"), "{out}");
}

#[tokio::test]
async fn unresolved_audit_distrusts_nobody() {
    // Two providers disagree and there is no third: neither can be blamed.
    let (net, ids) = FakeNet::new(&[(0, 8, Behave::Cheat), (0, 8, Behave::Honest)]);
    let (p, stats) = pipeline(net, 1.0);
    let (tx, _rx) = mpsc::channel(64);
    let r = p.generate(vec![10], &params(3), tx).await;
    assert!(r.is_err(), "both providers leave the run");
    for id in &ids {
        assert!(!stats.get(id).distrusted);
        assert_eq!(stats.get(id).audit_mismatches, 0);
        assert_eq!(stats.strikes(id), 1);
    }
    // Strikes are not saved and do not block routing yet.
    assert!(!stats.is_distrusted(&ids[0]));
}

/// The draft: the fake head (or one with a different vocabulary or
/// tokenizer) and blocks that add `N_LAYER`, except one more on rows whose
/// position is a multiple of `wrong_every` (then the draft is wrong).
struct DraftHead {
    n_vocab: u32,
    shift: i32,
}

#[async_trait]
impl HeadEngine for DraftHead {
    fn info(&self) -> HeadInfo {
        HeadInfo {
            n_vocab: self.n_vocab,
            ..FakeHead.info()
        }
    }
    async fn tokenize(&self, text: &str, a: bool, b: bool) -> Result<Vec<i32>, EngineFailure> {
        let mut v = FakeHead.tokenize(text, a, b).await?;
        if let Some(x) = v.last_mut() {
            *x += self.shift;
        }
        Ok(v)
    }
    async fn detokenize(&self, ids: &[i32]) -> Result<Vec<u8>, EngineFailure> {
        FakeHead.detokenize(ids).await
    }
    async fn embed(&self, ids: &[i32]) -> Result<Tensor, EngineFailure> {
        FakeHead.embed(ids).await
    }
    async fn logits_last(&self, h: &Tensor) -> Result<Vec<f32>, EngineFailure> {
        FakeHead.logits_last(h).await
    }
    async fn logits_all(&self, h: &Tensor) -> Result<Vec<f32>, EngineFailure> {
        FakeHead.logits_all(h).await
    }
}

#[derive(Default)]
struct DraftBlocks {
    wrong_every: u32,
    sessions: Mutex<HashMap<[u8; 16], u32>>,
    forwards: AtomicU32,
    fail: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl crate::engine::BlockEngine for DraftBlocks {
    fn shape(&self) -> crate::engine::BlockShape {
        crate::engine::BlockShape {
            n_layer: N_LAYER,
            n_embd: N_EMBD,
        }
    }
    fn generation(&self) -> u64 {
        0
    }
    async fn open_session(&self, id: [u8; 16], _n_ctx: u32) -> Result<(), EngineFailure> {
        self.sessions.lock().unwrap().insert(id, 0);
        Ok(())
    }
    async fn forward(&self, id: [u8; 16], pos: u32, x: &Tensor) -> Result<Tensor, EngineFailure> {
        self.forwards.fetch_add(1, Ordering::SeqCst);
        if self.fail.load(Ordering::SeqCst) {
            return Err(EngineFailure::Crashed("draft died".into()));
        }
        let mut s = self.sessions.lock().unwrap();
        let len = s.get_mut(&id).expect("draft session");
        assert!(pos <= *len, "draft pos {pos} beyond {len}");
        *len = pos + x.n_tokens();
        let v: Vec<f32> = x
            .to_f32()
            .chunks(N_EMBD as usize)
            .enumerate()
            .flat_map(|(r, row)| {
                let p = pos + r as u32;
                let extra = if self.wrong_every > 0 && p.is_multiple_of(self.wrong_every) {
                    1.0
                } else {
                    0.0
                };
                row.iter()
                    .map(move |v| v + N_LAYER as f32 + extra)
                    .collect::<Vec<_>>()
            })
            .collect();
        Ok(Tensor::from_f32(x.n_tokens(), N_EMBD, &v).unwrap())
    }
    async fn close_session(&self, id: [u8; 16]) -> Result<(), EngineFailure> {
        self.sessions.lock().unwrap().remove(&id);
        Ok(())
    }
    async fn shutdown(&self) {}
}

async fn draft(wrong_every: u32, k: u32) -> (Arc<DraftModel>, Arc<DraftBlocks>) {
    let b = Arc::new(DraftBlocks {
        wrong_every,
        ..Default::default()
    });
    let head = Arc::new(DraftHead {
        n_vocab: 1000,
        shift: 0,
    });
    let d = DraftModel::new(head, b.clone(), &FakeHead, k)
        .await
        .unwrap();
    (Arc::new(d), b)
}

fn spec_pipeline(net: Arc<FakeNet>, d: Arc<DraftModel>) -> Pipeline {
    let (p, _) = pipeline(net, 0.0);
    p.with_draft(d)
}

#[tokio::test]
async fn speculative_greedy_matches_plain_decoding() {
    for (spec, wrong_every, k) in [
        (vec![(0, 8, Behave::Context)], 3, 4),
        (vec![(0, 8, Behave::Context)], 0, 2),
        (vec![(0, 3, Behave::Honest), (3, 8, Behave::Context)], 5, 8),
        (vec![(0, 4, Behave::Context), (4, 8, Behave::Honest)], 2, 1),
    ] {
        // An odd sum, so the Context provider's term changes along the way.
        let prompt = vec![5, 7, 11];
        let (net, _) = FakeNet::new(&spec);
        let (plain, _) = pipeline(net, 0.0);
        let (want, ws) = run_gen(&plain, prompt.clone(), &params(40)).await;
        let (net, _) = FakeNet::new(&spec);
        let (d, blocks) = draft(wrong_every, k).await;
        let p = spec_pipeline(net.clone(), d.clone());
        let (got, s) = run_gen(&p, prompt.clone(), &params(40)).await;
        assert_eq!(got, want, "spec {wrong_every}/{k}");
        assert_eq!(s.completion_ids, ws.completion_ids);
        assert_eq!(s.completion_tokens, 40);
        assert!(s.draft_proposed > 0);
        // The draft was wrong some of the time: rejected rows were rolled
        // back in the swarm (the Context provider would have noticed stale
        // rows) and in the draft engine (it asserts pos <= len).
        assert!(s.draft_accepted < s.draft_proposed, "{s:?}");
        if wrong_every == 0 {
            // Context changes the main model's tokens; the draft still
            // got a fair share right.
            assert!(s.draft_accepted > 0);
        }
        // Fewer swarm round trips than tokens.
        let calls: u32 = net
            .provs
            .values()
            .map(|p| p.calls.load(Ordering::SeqCst))
            .sum();
        assert!(calls < 40 * spec.len() as u32, "{calls} calls");
        // Every draft session was closed.
        assert!(blocks.sessions.lock().unwrap().is_empty());
        let st = d.stats();
        assert_eq!(st.proposed, u64::from(s.draft_proposed));
        assert!((1..=crate::speculative::MAX_DRAFT_TOKENS).contains(&st.k));
    }
}

#[tokio::test]
async fn speculative_with_failover_and_stops() {
    // A provider dies mid-generation: the replacement replays the trimmed
    // history and the output is unchanged.
    let spec = [
        (0, 4, Behave::Context),
        (4, 8, Behave::DieAfter(4)),
        (4, 8, Behave::Honest),
    ];
    let (net, _) = FakeNet::new(&spec);
    let (plain, _) = pipeline(net, 0.0);
    let (want, _) = run_gen(&plain, vec![10, 11], &params(30)).await;
    let (net, _) = FakeNet::new(&spec);
    let (d, _) = draft(3, 4).await;
    let p = spec_pipeline(net, d);
    let (got, _) = run_gen(&p, vec![10, 11], &params(30)).await;
    assert_eq!(got, want);
    // Stop sequences and max_tokens still cut exactly.
    let (net, _) = FakeNet::new(&[(0, 8, Behave::Honest)]);
    let (d, _) = draft(0, 8).await;
    let p = spec_pipeline(net, d);
    let mut gp = params(10);
    gp.stop = vec!["<34>".into()];
    let (out, s) = run_gen(&p, vec![10], &gp).await;
    assert_eq!((out.as_str(), s.finish), ("<18><26>", FinishReason::Stop));
    let (out, s) = run_gen(&p, vec![10], &params(3)).await;
    assert_eq!((out.as_str(), s.completion_tokens), ("<18><26><34>", 3));
    // EOS ends the generation.
    let (out, s) = run_gen(&p, vec![-6], &params(10)).await;
    assert_eq!((out.as_str(), s.finish), ("", FinishReason::Stop));
}

#[tokio::test]
async fn draft_failure_falls_back() {
    let (net, _) = FakeNet::new(&[(0, 8, Behave::Context)]);
    let (plain, _) = pipeline(net, 0.0);
    let (want, _) = run_gen(&plain, vec![10], &params(12)).await;
    let (net, _) = FakeNet::new(&[(0, 8, Behave::Context)]);
    let (d, blocks) = draft(3, 4).await;
    blocks.fail.store(true, Ordering::SeqCst);
    let p = spec_pipeline(net, d);
    let (got, s) = run_gen(&p, vec![10], &params(12)).await;
    assert_eq!(got, want);
    assert_eq!(s.draft_proposed, 0);
    // One failed attempt, then no more draft calls.
    assert_eq!(blocks.forwards.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn mismatched_draft_is_refused() {
    let b = Arc::new(DraftBlocks::default());
    let other_vocab = Arc::new(DraftHead {
        n_vocab: 999,
        shift: 0,
    });
    let e = DraftModel::new(other_vocab, b.clone(), &FakeHead, 4)
        .await
        .unwrap_err();
    assert!(e.contains("vocabulary"), "{e}");
    let other_tokenizer = Arc::new(DraftHead {
        n_vocab: 1000,
        shift: 1,
    });
    let e = DraftModel::new(other_tokenizer, b, &FakeHead, 4)
        .await
        .unwrap_err();
    assert!(e.contains("tokenizer"), "{e}");
}

#[tokio::test]
async fn speculative_sampling_runs_seeded() {
    // Temperature > 0: the output follows the main model's distribution
    // (checked statistically in speculative::tests); here the whole loop
    // runs, is reproducible with a seed, and stays within what the main
    // model allows (top-k 1 around its peak makes that exact).
    let gp = GenerateParams {
        max_tokens: 30,
        sampling: SamplingParams {
            temperature: 0.7,
            top_k: 3,
            top_p: 1.0,
            min_p: 0.0,
            repetition_penalty: 1.0,
            repeat_last_n: 0,
            seed: Some(9),
        },
        ..Default::default()
    };
    let mut runs = Vec::new();
    for _ in 0..2 {
        let (net, _) = FakeNet::new(&[(0, 8, Behave::Honest)]);
        let (d, _) = draft(3, 4).await;
        let p = spec_pipeline(net, d);
        let (_, s) = run_gen(&p, vec![100], &gp).await;
        assert!(s.draft_proposed > 0 && s.draft_accepted > 0);
        runs.push(s.completion_ids);
    }
    assert_eq!(runs[0], runs[1], "seeded runs differ");
    // Each token is within top-3 of the main model: |t - (prev + 8)| <= 1.
    let mut prev = 100;
    for &t in &runs[0] {
        assert!((t - (prev + 8)).abs() <= 1, "{t} after {prev}");
        prev = t;
    }
}

#[test]
fn repeated_confirmed_losses_distrust() {
    let stats = LocalStats::in_memory();
    let p = PeerId::random();
    for _ in 1..crate::stats::DISTRUST_AFTER_LOSSES {
        stats.audit_lost(&p);
        assert!(!stats.is_distrusted(&p));
    }
    stats.audit_lost(&p);
    assert!(stats.is_distrusted(&p));
    let q = PeerId::random();
    for _ in 0..crate::stats::STRIKE_LIMIT {
        stats.strike(&q);
    }
    assert!(stats.is_distrusted(&q));
    assert!(
        !stats.get(&q).distrusted,
        "strikes never reach the saved file"
    );
}

/// A consumer's internet link and one provider's machine, as a queueing
/// model on tokio's virtual clock. The consumer's uplink and downlink are
/// shared by every provider (requests queue on them); each provider
/// computes one step at a time.
struct Link {
    /// Shared by all providers of one consumer.
    home: Arc<Home>,
    /// Round-trip time to this provider.
    rtt: Duration,
    /// Layers this provider runs.
    layers: u32,
    busy_until: tokio::sync::Mutex<tokio::time::Instant>,
}

struct Home {
    /// Consumer upload, bits per second.
    up_bps: f64,
    /// Consumer download, bits per second.
    down_bps: f64,
    /// Width of the modelled hidden state (the fake one is 4 wide).
    n_embd: u32,
    /// Compute per layer for one step: fixed part, and per row.
    layer_base: Duration,
    layer_row: Duration,
    up_free: tokio::sync::Mutex<tokio::time::Instant>,
    down_free: tokio::sync::Mutex<tokio::time::Instant>,
}

/// Occupy a one-at-a-time resource for `d`, after whoever holds it.
async fn occupy(free_at: &tokio::sync::Mutex<tokio::time::Instant>, d: Duration) {
    let until = {
        let mut f = free_at.lock().await;
        let start = (*f).max(tokio::time::Instant::now());
        *f = start + d;
        *f
    };
    tokio::time::sleep_until(until).await;
}

impl Link {
    async fn carry(&self, t: &Tensor) {
        let h = &self.home;
        let bytes = f64::from(t.n_tokens()) * f64::from(h.n_embd) * t.dtype().size() as f64;
        occupy(&h.up_free, Duration::from_secs_f64(bytes * 8.0 / h.up_bps)).await;
        tokio::time::sleep(self.rtt / 2).await;
        let work = (h.layer_base + h.layer_row * t.n_tokens()) * self.layers;
        occupy(&self.busy_until, work).await;
        tokio::time::sleep(self.rtt / 2).await;
        occupy(
            &h.down_free,
            Duration::from_secs_f64(bytes * 8.0 / h.down_bps),
        )
        .await;
    }
}

/// A head with room for long prompts.
struct LongHead;

#[async_trait]
impl HeadEngine for LongHead {
    fn info(&self) -> HeadInfo {
        HeadInfo {
            n_ctx_train: 8192,
            ..FakeHead.info()
        }
    }
    async fn tokenize(&self, text: &str, a: bool, b: bool) -> Result<Vec<i32>, EngineFailure> {
        FakeHead.tokenize(text, a, b).await
    }
    async fn detokenize(&self, ids: &[i32]) -> Result<Vec<u8>, EngineFailure> {
        FakeHead.detokenize(ids).await
    }
    async fn embed(&self, ids: &[i32]) -> Result<Tensor, EngineFailure> {
        FakeHead.embed(ids).await
    }
    async fn logits_last(&self, h: &Tensor) -> Result<Vec<f32>, EngineFailure> {
        FakeHead.logits_last(h).await
    }
    async fn logits_all(&self, h: &Tensor) -> Result<Vec<f32>, EngineFailure> {
        FakeHead.logits_all(h).await
    }
}

/// One simulated generation: seconds to the first token, tokens per
/// second after it, and MiB of hidden states uploaded.
async fn simulate(
    hops: u32,
    up_bps: f64,
    prompt: usize,
    new: u32,
    improved: bool,
) -> (f64, f64, f64, String) {
    // A 32-layer, 4096-wide model (about 8B parameters) split evenly; the
    // fake model has 8 layers, so each stands for 4.
    let per = N_LAYER / hops;
    let spec: Vec<(u32, u32, Behave)> = (0..hops)
        .map(|i| (i * per, (i + 1) * per, Behave::Honest))
        .collect();
    let (net, _) = FakeNet::new(&spec);
    let mut net = Arc::try_unwrap(net).unwrap_or_else(|_| panic!("unshared"));
    let now = tokio::time::Instant::now();
    let home = Arc::new(Home {
        up_bps,
        down_bps: up_bps.max(100e6),
        n_embd: 4096,
        layer_base: Duration::from_micros(600),
        layer_row: Duration::from_micros(30),
        up_free: tokio::sync::Mutex::new(now),
        down_free: tokio::sync::Mutex::new(now),
    });
    for p in net.provs.values_mut() {
        p.link = Some(Arc::new(Link {
            home: home.clone(),
            rtt: Duration::from_millis(60),
            layers: p.layers.len() * 4,
            busy_until: tokio::sync::Mutex::new(now),
        }));
    }
    let mut cfg = PipelineConfig::new(ManifestId([1; 32]));
    cfg.audit_rate = 0.0;
    cfg.max_context = 8192;
    if !improved {
        cfg.wire_dtype = DType::F32;
        cfg.pipelined_prefill = false;
    }
    let p = Pipeline::new(
        Arc::new(LongHead),
        Arc::new(net),
        Arc::new(LocalStats::in_memory()),
        cfg,
    );
    let ids: Vec<i32> = (0..prompt).map(|i| 5 + (i as i32 * 7) % 11).collect();
    // The pipeline times itself with the wall clock, which the virtual
    // clock does not move, so time the two phases from outside: a run that
    // stops at the first token, and a full run.
    let t0 = tokio::time::Instant::now();
    run_gen(&p, ids.clone(), &params(1)).await;
    let first = t0.elapsed().as_secs_f64();
    let t1 = tokio::time::Instant::now();
    let (text, s) = run_gen(&p, ids, &params(new)).await;
    let total = t1.elapsed().as_secs_f64();
    let rate = f64::from(new - 1) / (total - first);
    // Scale the fake 4-wide rows to the modelled width.
    let mib = s.bytes_sent as f64 * (4096.0 / f64::from(N_EMBD)) / (1024.0 * 1024.0);
    (first, rate, mib, text)
}

/// Not a measurement of a real network: a model of one, so the effect of
/// the pipeline's scheduling can be read off without one. Prints a table
/// with `cargo test -p cs-node simulated_internet -- --nocapture`.
///
/// Assumptions: an 8B-class model (32 layers, 4096 wide) split evenly over
/// 1 to 4 providers, each 60 ms away (round trip); the consumer uploads at
/// 20 Mbit/s (a home line) or 500 Mbit/s (fibre or one building) and
/// downloads at no less than 100 Mbit/s; a provider needs 0.6 ms per layer
/// per step plus 0.03 ms per layer per row; a 2,000-token prompt and 64 new
/// tokens. "Before" is f32 hidden states and one chunk through one hop at
/// a time; "after" is f16 and the pipelined prefill.
#[tokio::test(start_paused = true)]
async fn simulated_internet_swarm() {
    for up in [20e6, 500e6] {
        println!("consumer upload {} Mbit/s", up / 1e6);
        println!(
            "providers | first token before -> after | tokens/s before -> after | upload before -> after"
        );
        for hops in [1u32, 2, 4] {
            let (f0, r0, m0, t0) = simulate(hops, up, 2000, 64, false).await;
            let (f1, r1, m1, t1) = simulate(hops, up, 2000, 64, true).await;
            println!(
                "{hops:9} | {f0:6.2} s -> {f1:5.2} s ({:.1}x) | {r0:5.2} -> {r1:5.2} ({:.2}x) | {m0:6.1} MiB -> {m1:5.1} MiB",
                f0 / f1,
                r1 / r0
            );
            // Same text either way.
            assert_eq!(t0, t1);
            // Never slower, and half the bytes.
            assert!(f1 <= f0 * 1.001, "{hops} hops: {f1} s after, {f0} s before");
            assert!(r1 >= r0 * 0.999);
            assert!(m1 <= m0 * 0.51);
            if hops >= 2 {
                // With several hops the prompt no longer waits for each
                // hop in turn.
                assert!(f1 < f0 * 0.7, "{hops} hops: {f1} s after, {f0} s before");
            }
        }
    }
}
