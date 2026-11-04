//! Pipeline tests with a fake head engine and a fake network.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};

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
}

#[derive(Clone, Copy, PartialEq)]
enum Behave {
    Honest,
    /// Fails every forward after `n` successes.
    DieAfter(u32),
    /// Adds a wrong offset.
    Cheat,
}

struct Prov {
    layers: LayerRange,
    behave: Behave,
    calls: AtomicU32,
    sessions: Mutex<HashMap<SessionId, (u64, u32)>>, // next step, len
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
                },
            );
        }
        (Arc::new(Self { provs }), ids)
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
                    n_ctx_max: 1024,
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
                assert_eq!(layers, p.layers);
                let id = SessionId(crate::random_bytes().unwrap());
                p.sessions.lock().unwrap().insert(id, (0, 0));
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
        let mut s = p.sessions.lock().unwrap();
        let Some((step, len)) = s.get_mut(&req.session_id) else {
            return Ok(ForwardResponse::Error(ErrorMsg::new(
                ErrorCode::NotFound,
                "no session",
            )));
        };
        assert_eq!(*step, req.step, "steps must be consecutive");
        assert!(req.pos <= *len, "pos {} beyond len {}", req.pos, len);
        *step += 1;
        *len = req.pos + req.tensor.n_tokens();
        let add = p.layers.len() as f32 + if p.behave == Behave::Cheat { 3.0 } else { 0.0 };
        let v: Vec<f32> = req.tensor.to_f32().iter().map(|x| x + add).collect();
        Ok(ForwardResponse::Ok {
            step: req.step,
            tensor: Tensor::from_f32(req.tensor.n_tokens(), N_EMBD, &v).unwrap(),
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
async fn failover_with_replan() {
    // The only 4..8 provider dies; 0..8 exists as an alternative route.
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
    assert_eq!(s.route.len(), 1);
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
