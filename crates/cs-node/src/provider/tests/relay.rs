//! Relayed steps between two providers, wired directly to each other.

use super::*;
use cs_proto::relay::{Handoff, NextHop, RelayInput, RelayRequest, RelayResponse};

/// Delivers hand-offs from one provider straight to another's handler.
struct Link {
    from: PeerInfo,
    to: HashMap<PeerKey, Arc<ProviderService>>,
}

#[async_trait]
impl RelayLink for Link {
    async fn send(&self, peer: PeerKey, req: RelayRequest) -> Result<RelayResponse, String> {
        let p = self.to.get(&peer).ok_or("unreachable")?;
        Ok(InboundHandler::relay(&**p, self.from.clone(), req).await)
    }
}

fn provider(wait_ms: u64) -> Arc<ProviderService> {
    let mut cfg = ProviderConfig::new(ManifestId([1; 32]), LayerRange::new(0, 4).unwrap(), 64);
    cfg.relay_wait = Duration::from_millis(wait_ms);
    cfg.relay_pass_wait = Duration::from_millis(wait_ms);
    Arc::new(ProviderService::new(cfg, Arc::new(FakeBlocks::default()), None).unwrap())
}

/// Consumer `c` = peer(1); providers a = peer(2), b = peer(3), with `a`
/// able to hand off to `b`.
fn pair(
    wait_ms: u64,
) -> (
    PeerInfo,
    PeerInfo,
    Arc<ProviderService>,
    PeerInfo,
    Arc<ProviderService>,
) {
    let (a, b) = (provider(wait_ms), provider(wait_ms));
    let (ai, bi) = (peer(2), peer(3));
    a.set_relay_link(Arc::new(Link {
        from: ai.clone(),
        to: HashMap::from([(bi.key, b.clone())]),
    }));
    (peer(1), ai, a, bi, b)
}

fn ones(rows: u32) -> Tensor {
    Tensor::from_f32(rows, 4, &vec![1.0; (rows * 4) as usize]).unwrap()
}

fn step(id: SessionId, s: u64, input: RelayInput, next: Option<NextHop>) -> RelayRequest {
    RelayRequest::Step {
        session_id: id,
        step: s,
        pos: 0,
        input,
        next,
    }
}

fn from(p: &PeerInfo, rows: u32) -> RelayInput {
    RelayInput::Upstream {
        peer: p.key,
        n_tokens: rows,
    }
}

async fn send(s: &ProviderService, p: &PeerInfo, r: RelayRequest) -> RelayResponse {
    InboundHandler::relay(s, p.clone(), r).await
}

fn output(r: RelayResponse) -> (Tensor, Handoff) {
    match r {
        RelayResponse::Output {
            tensor, handoff, ..
        } => (tensor, handoff),
        other => panic!("expected output, got {other:?}"),
    }
}

fn code(r: RelayResponse) -> ErrorCode {
    match r {
        RelayResponse::Error(e) => e.code,
        other => panic!("expected an error, got {other:?}"),
    }
}

#[tokio::test]
async fn two_providers_chain_a_step() {
    let (c, _ai, a, bi, b) = pair(2_000);
    let sa = open(&a, &c, 16).await.unwrap();
    let sb = open(&b, &c, 16).await.unwrap();
    let next = NextHop {
        peer: bi.key,
        session_id: sb,
        step: 0,
    };
    // Both steps leave at once; b's waits for a's output.
    let (ra, rb) = tokio::join!(
        send(&a, &c, step(sa, 0, RelayInput::Tensor(ones(2)), Some(next))),
        send(&b, &c, step(sb, 0, from(&peer(2), 2), None)),
    );
    let (oa, ha) = output(ra);
    let (ob, hb) = output(rb);
    // Each provider adds 4 (four layers).
    assert!(oa.to_f32().iter().all(|v| *v == 5.0));
    assert!(ob.to_f32().iter().all(|v| *v == 9.0));
    assert_eq!(ha, Handoff::Started);
    assert_eq!(hb, Handoff::None);
    // The hand-off's own bookkeeping finishes after a's answer.
    while a.metrics().snapshot().relay_handoffs == 0 {
        tokio::task::yield_now().await;
    }
    assert_eq!(b.metrics().snapshot().relay_steps, 1);
    // Both sessions advanced like plain forward steps.
    assert!(run(&b, &c, fwd(sb, 1, 2, 1, 4)).await.is_ok());
    assert_eq!(b.relay_waiting(), (0, 0));
}

#[tokio::test]
async fn a_hand_off_may_arrive_before_its_step() {
    let (c, ai, _a, _bi, b) = pair(2_000);
    let sb = open(&b, &c, 16).await.unwrap();
    let pass = RelayRequest::Pass {
        session_id: sb,
        step: 0,
        pos: 0,
        tensor: ones(1),
    };
    let b2 = b.clone();
    let ai2 = ai.clone();
    let early = tokio::spawn(async move { send(&b2, &ai2, pass).await });
    // Let the hand-off arrive first.
    while b.relay_waiting().1 == 0 {
        tokio::task::yield_now().await;
    }
    let (ob, _) = output(send(&b, &c, step(sb, 0, from(&ai, 1), None)).await);
    assert!(ob.to_f32().iter().all(|v| *v == 5.0));
    assert_eq!(early.await.unwrap(), RelayResponse::Accepted);
}

#[tokio::test]
async fn only_the_named_upstream_completes_a_step() {
    let (c, ai, _a, _bi, b) = pair(2_000);
    let sb = open(&b, &c, 16).await.unwrap();
    let b2 = b.clone();
    let c2 = c.clone();
    let ai2 = ai.clone();
    let waiting =
        tokio::spawn(async move { send(&b2, &c2, step(sb, 0, from(&ai2, 1), None)).await });
    while b.relay_waiting().0 == 0 {
        tokio::task::yield_now().await;
    }
    let pass = |t: Tensor| RelayRequest::Pass {
        session_id: sb,
        step: 0,
        pos: 0,
        tensor: t,
    };
    // Another peer, and the right peer with the wrong shape, are refused
    // and leave the step waiting.
    let rogue = peer(9);
    assert_eq!(
        code(send(&b, &rogue, pass(ones(1))).await),
        ErrorCode::NotFound
    );
    assert_eq!(
        code(send(&b, &ai, pass(ones(2))).await),
        ErrorCode::NotFound
    );
    assert_eq!(b.relay_waiting(), (1, 0));
    assert_eq!(send(&b, &ai, pass(ones(1))).await, RelayResponse::Accepted);
    let (ob, _) = output(waiting.await.unwrap());
    assert!(ob.to_f32().iter().all(|v| *v == 5.0));
    // A hand-off for a session that does not exist goes nowhere.
    let bogus = RelayRequest::Pass {
        session_id: SessionId([7; 16]),
        step: 0,
        pos: 0,
        tensor: ones(1),
    };
    assert_eq!(code(send(&b, &ai, bogus).await), ErrorCode::NotFound);
}

#[tokio::test]
async fn only_the_owner_may_relay_or_cancel() {
    let (c, ai, _a, _bi, b) = pair(5_000);
    let sb = open(&b, &c, 16).await.unwrap();
    // Someone else cannot make the session wait, or run it.
    let other = peer(8);
    assert_eq!(
        code(send(&b, &other, step(sb, 0, from(&ai, 1), None)).await),
        ErrorCode::NotFound
    );
    assert_eq!(
        code(send(&b, &other, step(sb, 0, RelayInput::Tensor(ones(1)), None)).await),
        ErrorCode::NotFound
    );
    let b2 = b.clone();
    let c2 = c.clone();
    let ai2 = ai.clone();
    let waiting =
        tokio::spawn(async move { send(&b2, &c2, step(sb, 0, from(&ai2, 1), None)).await });
    while b.relay_waiting().0 == 0 {
        tokio::task::yield_now().await;
    }
    let cancel = RelayRequest::Cancel {
        session_id: sb,
        step: 0,
    };
    assert_eq!(
        send(&b, &other, cancel.clone()).await,
        RelayResponse::Cancelled { withdrawn: false }
    );
    assert_eq!(
        send(&b, &c, cancel.clone()).await,
        RelayResponse::Cancelled { withdrawn: true }
    );
    assert_eq!(code(waiting.await.unwrap()), ErrorCode::Relay);
    // Nothing ran: the session still expects step 0, now over forward.
    assert!(run(&b, &c, fwd(sb, 0, 0, 1, 4)).await.is_ok());
    assert_eq!(
        send(&b, &c, cancel).await,
        RelayResponse::Cancelled { withdrawn: false }
    );
}

#[tokio::test]
async fn a_cancel_may_overtake_its_step() {
    let (c, _ai, _a, _bi, b) = pair(5_000);
    let sb = open(&b, &c, 16).await.unwrap();
    let cancel = |step| RelayRequest::Cancel {
        session_id: sb,
        step,
    };
    // Withdrawn before it arrived: refused when it comes, and nothing ran.
    assert_eq!(
        send(&b, &c, cancel(0)).await,
        RelayResponse::Cancelled { withdrawn: true }
    );
    assert_eq!(
        code(send(&b, &c, step(sb, 0, RelayInput::Tensor(ones(1)), None)).await),
        ErrorCode::Relay
    );
    // Only once: sent again, it runs.
    assert!(matches!(
        send(&b, &c, step(sb, 0, RelayInput::Tensor(ones(1)), None)).await,
        RelayResponse::Output { step: 0, .. }
    ));
    // A step that ran cannot be withdrawn, relayed or not.
    assert_eq!(
        send(&b, &c, cancel(0)).await,
        RelayResponse::Cancelled { withdrawn: false }
    );
    assert!(run(&b, &c, fwd(sb, 1, 1, 1, 4)).await.is_ok());
    assert_eq!(
        send(&b, &c, cancel(1)).await,
        RelayResponse::Cancelled { withdrawn: false }
    );
    // Nobody else can withdraw a step of this session.
    assert_eq!(
        send(&b, &peer(8), cancel(2)).await,
        RelayResponse::Cancelled { withdrawn: false }
    );
    assert!(matches!(
        send(&b, &c, step(sb, 2, RelayInput::Tensor(ones(1)), None)).await,
        RelayResponse::Output { step: 2, .. }
    ));
}

#[tokio::test]
async fn waits_are_bounded() {
    let (c, ai, _a, _bi, b) = pair(50);
    let sb = open(&b, &c, 16).await.unwrap();
    // A step whose input never comes.
    assert_eq!(
        code(send(&b, &c, step(sb, 0, from(&ai, 1), None)).await),
        ErrorCode::Relay
    );
    // A hand-off whose step never comes.
    let pass = RelayRequest::Pass {
        session_id: sb,
        step: 0,
        pos: 0,
        tensor: ones(1),
    };
    assert_eq!(code(send(&b, &ai, pass).await), ErrorCode::Relay);
    assert_eq!(b.relay_waiting(), (0, 0));
    // A step too far ahead fails at once.
    let far = crate::provider::relay::MAX_STEPS_AHEAD + 1;
    assert_eq!(
        code(send(&b, &c, step(sb, far, from(&ai, 1), None)).await),
        ErrorCode::BadState
    );
    assert!(run(&b, &c, fwd(sb, 0, 0, 1, 4)).await.is_ok());
}

#[tokio::test]
async fn a_failed_hand_off_still_returns_the_output() {
    // `b` has no link: its hand-off fails, its own result is still good.
    let (c, _ai, _a, _bi, b) = pair(2_000);
    let sb = open(&b, &c, 16).await.unwrap();
    let next = NextHop {
        peer: PeerKey([5; 32]),
        session_id: SessionId([6; 16]),
        step: 0,
    };
    let (ob, h) = output(send(&b, &c, step(sb, 0, RelayInput::Tensor(ones(1)), Some(next))).await);
    assert!(ob.to_f32().iter().all(|v| *v == 5.0));
    assert!(matches!(h, Handoff::Failed(e) if e.code == ErrorCode::Unsupported));
    assert_eq!(b.metrics().snapshot().relay_handoff_failures, 1);
}

#[tokio::test]
async fn waiting_hand_offs_are_capped() {
    let (c, ai, _a, _bi, b) = pair(2_000);
    let sb = open(&b, &c, 64).await.unwrap();
    let mut early = Vec::new();
    for s in 0..crate::provider::relay::MAX_PENDING_PASSES as u64 {
        let (b2, ai2) = (b.clone(), ai.clone());
        early.push(tokio::spawn(async move {
            let pass = RelayRequest::Pass {
                session_id: sb,
                step: s,
                pos: 0,
                tensor: ones(1),
            };
            send(&b2, &ai2, pass).await
        }));
    }
    while b.relay_waiting().1 < crate::provider::relay::MAX_PENDING_PASSES {
        tokio::task::yield_now().await;
    }
    let one_more = RelayRequest::Pass {
        session_id: sb,
        step: 999,
        pos: 0,
        tensor: ones(1),
    };
    assert_eq!(code(send(&b, &ai, one_more).await), ErrorCode::Busy);
    for h in early {
        h.abort();
    }
}

#[tokio::test]
async fn steps_sent_ahead_wait_their_turn() {
    let (c, _ai, a, _bi, _b) = pair(2_000);
    let sa = open(&a, &c, 16).await.unwrap();
    let at = move |s: u64, pos: u32| RelayRequest::Step {
        session_id: sa,
        step: s,
        pos,
        input: RelayInput::Tensor(ones(2)),
        next: None,
    };
    // Steps 2 and 1 arrive before step 0; they run in order.
    let (a2, a1, c2, c1) = (a.clone(), a.clone(), c.clone(), c.clone());
    let s2 = tokio::spawn(async move { send(&a2, &c2, at(2, 4)).await });
    let s1 = tokio::spawn(async move { send(&a1, &c1, at(1, 2)).await });
    while a.relay_waiting().0 < 2 {
        tokio::task::yield_now().await;
    }
    output(send(&a, &c, at(0, 0)).await);
    output(s1.await.unwrap());
    output(s2.await.unwrap());
    assert!(run(&a, &c, fwd(sa, 3, 6, 1, 4)).await.is_ok());

    // A queued step can be withdrawn; the steps after it then give up.
    let (a5, c5) = (a.clone(), c.clone());
    let s5 = tokio::spawn(async move { send(&a5, &c5, at(5, 8)).await });
    while a.relay_waiting().0 < 1 {
        tokio::task::yield_now().await;
    }
    let cancel = RelayRequest::Cancel {
        session_id: sa,
        step: 5,
    };
    assert_eq!(
        send(&a, &c, cancel).await,
        RelayResponse::Cancelled { withdrawn: true }
    );
    assert_eq!(code(s5.await.unwrap()), ErrorCode::Relay);
    assert_eq!(a.relay_waiting(), (0, 0));
}

#[tokio::test]
async fn an_oversized_step_is_refused_before_it_waits() {
    let (c, ai, _a, _bi, b) = pair(60_000);
    let sb = open(&b, &c, 16).await.unwrap();
    let rows = DEFAULT_MAX_ROWS_PER_FORWARD + 1;
    // Step 1 would otherwise hold its tensor until step 0 arrives.
    for input in [RelayInput::Tensor(ones(rows)), from(&ai, rows)] {
        assert_eq!(
            code(send(&b, &c, step(sb, 1, input, None)).await),
            ErrorCode::Budget
        );
    }
    assert_eq!(b.relay_waiting(), (0, 0));
}
