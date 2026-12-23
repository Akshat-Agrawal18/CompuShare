//! Relayed steps (`/compushare/2/relay`) on the provider side.
//!
//! A relayed step is an ordinary forward step whose input may come from the
//! previous provider of the route instead of from the consumer, and whose
//! output is also handed to the next provider. Everything a forward step is
//! checked for still applies: the step runs through
//! [`ProviderService::forward_step`] on behalf of the session's owner, with
//! the owner's row budget.
//!
//! A step answers as soon as its output is computed; the hand-off to the
//! next provider runs on (bounded by [`ProviderConfig::relay_pass_timeout`])
//! and whether it arrived shows in the next provider's answer.
//!
//! The input and the hand-off meet in a small rendezvous table keyed by
//! `(session, step)`:
//!
//! - a `Step` whose input comes from upstream waits there (at most
//!   [`ProviderConfig::relay_wait`]) for a `Pass` from exactly the peer it
//!   names, at the same position and with the same row count;
//! - a `Pass` that arrives before its step waits there (at most
//!   [`ProviderConfig::relay_pass_wait`]), within a cap on count and bytes;
//! - a `Cancel` from the session's owner withdraws a waiting step, or one
//!   that has not arrived yet (the cancel can overtake it), which is then
//!   refused when it comes.
//!
//! A `Pass` never starts work by itself and never completes a step it was
//! not named for, so a provider cannot be used to inject data into someone
//! else's session, and it only ever hands its output to the peer the
//! session's owner named.

use super::*;
use cs_proto::relay::{Handoff, NextHop, RelayInput, RelayRequest, RelayResponse};

/// Hand-offs waiting for their step, at most.
pub(super) const MAX_PENDING_PASSES: usize = 64;
/// Bytes of hand-offs waiting for their step, at most.
pub(super) const MAX_PENDING_PASS_BYTES: usize = 256 * 1024 * 1024;
/// How far ahead of a session's next step a relayed step may be sent. Such
/// steps wait their turn, so a consumer can stream a prompt's chunks
/// through the route without waiting for each one.
pub const MAX_STEPS_AHEAD: u64 = 8;
/// Withdrawals remembered for steps that had not arrived yet, and relayed
/// steps remembered as started, at most each.
const MAX_REMEMBERED: usize = 1024;

/// Sends relay messages to other providers.
#[async_trait]
pub trait RelayLink: Send + Sync + 'static {
    /// Send one relay request to `peer` and wait for its answer.
    async fn send(&self, peer: PeerKey, req: RelayRequest) -> Result<RelayResponse, String>;
}

#[async_trait]
impl RelayLink for cs_net::NetHandle {
    async fn send(&self, peer: PeerKey, req: RelayRequest) -> Result<RelayResponse, String> {
        let id = cs_net::peer_id_from_key(&peer).map_err(|e| e.to_string())?;
        self.relay(id, req).await.map_err(|e| e.to_string())
    }
}

/// One side of a rendezvous.
pub(super) enum Slot {
    /// A step waiting for its input.
    Step {
        owner: PeerId,
        upstream: PeerKey,
        pos: u32,
        n_tokens: u32,
        tx: oneshot::Sender<Tensor>,
    },
    /// A hand-off waiting for its step.
    Pass {
        from: PeerKey,
        pos: u32,
        tensor: Tensor,
        ack: oneshot::Sender<bool>,
    },
}

/// Steps and hand-offs waiting for each other, and steps waiting their
/// turn behind earlier steps of the same session.
#[derive(Default)]
pub(super) struct Rendezvous {
    slots: HashMap<(SessionId, u64), Slot>,
    passes: usize,
    pass_bytes: usize,
    /// Steps with their input, waiting for the session to reach them:
    /// owner, and how to withdraw them.
    turns: HashMap<(SessionId, u64), (PeerId, oneshot::Sender<()>)>,
    /// Relayed steps that arrived (running, or done), most recent last.
    started: std::collections::VecDeque<(SessionId, u64)>,
    /// Steps withdrawn before they arrived: owner, most recent last. A
    /// cancel can overtake its step on the network.
    withdrawn: std::collections::VecDeque<(SessionId, u64, PeerId)>,
}

impl Rendezvous {
    fn take(&mut self, key: &(SessionId, u64)) -> Option<Slot> {
        let s = self.slots.remove(key)?;
        if let Slot::Pass { tensor, .. } = &s {
            self.passes -= 1;
            self.pass_bytes -= tensor.data().len();
        }
        Some(s)
    }

    fn put(&mut self, key: (SessionId, u64), s: Slot) {
        if let Slot::Pass { tensor, .. } = &s {
            self.passes += 1;
            self.pass_bytes += tensor.data().len();
        }
        if let Some(old) = self.slots.insert(key, s)
            && let Slot::Pass { tensor, .. } = &old
        {
            self.passes -= 1;
            self.pass_bytes -= tensor.data().len();
        }
    }

    fn remember<T>(q: &mut std::collections::VecDeque<T>, v: T) {
        if q.len() >= MAX_REMEMBERED {
            q.pop_front();
        }
        q.push_back(v);
    }

    /// Mark a relayed step as arrived, unless its owner withdrew it first.
    fn arrive(&mut self, key: (SessionId, u64), owner: PeerId) -> bool {
        if let Some(i) = self
            .withdrawn
            .iter()
            .position(|w| (w.0, w.1) == key && w.2 == owner)
        {
            self.withdrawn.remove(i);
            return false;
        }
        Self::remember(&mut self.started, key);
        true
    }

    fn is_step(&self, key: &(SessionId, u64)) -> bool {
        matches!(self.slots.get(key), Some(Slot::Step { .. }))
    }

    fn is_pass_from(&self, key: &(SessionId, u64), from: &PeerKey) -> bool {
        matches!(self.slots.get(key), Some(Slot::Pass { from: f, .. }) if f == from)
    }
}

fn relay_err(code: ErrorCode, m: impl Into<String>) -> RelayResponse {
    RelayResponse::Error(err(code, m))
}

impl ProviderService {
    /// Let this provider hand outputs to other providers.
    pub fn set_relay_link(&self, link: Arc<dyn RelayLink>) {
        if let Ok(mut g) = self.relay_link.write() {
            *g = Some(link);
        }
    }

    fn relay_link(&self) -> Option<Arc<dyn RelayLink>> {
        self.relay_link.read().ok().and_then(|g| g.clone())
    }

    fn rendezvous(&self) -> std::sync::MutexGuard<'_, Rendezvous> {
        // A poisoned lock only means a panic elsewhere; the table itself is
        // always consistent between statements.
        self.rendezvous
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Dispatch one relay request.
    pub(super) async fn relay(&self, peer: &PeerInfo, req: RelayRequest) -> RelayResponse {
        match req {
            RelayRequest::Step {
                session_id,
                step,
                pos,
                input,
                next,
            } => {
                self.relay_step(peer, session_id, step, pos, input, next)
                    .await
            }
            RelayRequest::Pass {
                session_id,
                step,
                pos,
                tensor,
            } => self.relay_pass(peer, session_id, step, pos, tensor).await,
            RelayRequest::Cancel { session_id, step } => {
                self.relay_cancel(peer, session_id, step).await
            }
        }
    }

    async fn relay_step(
        &self,
        peer: &PeerInfo,
        session_id: SessionId,
        step: u64,
        pos: u32,
        input: RelayInput,
        next: Option<NextHop>,
    ) -> RelayResponse {
        // What can be checked now fails now, not after a wait. Only the
        // owner may make its session wait for anything.
        // An upstream input's width is checked when the step runs.
        let (rows, n_embd) = match &input {
            RelayInput::Tensor(t) => (t.n_tokens(), t.n_embd()),
            RelayInput::Upstream { n_tokens, .. } => (*n_tokens, self.engine.shape().n_embd),
        };
        let checked = match self.check_size(rows, n_embd) {
            Ok(()) => self.check_relayed(peer, session_id, step).await,
            e => e,
        };
        if let Err(e) = checked {
            inc(&self.metrics.forwards_rejected);
            return RelayResponse::Error(e);
        }
        if !self.rendezvous().arrive((session_id, step), peer.peer_id) {
            return relay_err(ErrorCode::Relay, "the step was withdrawn");
        }
        let tensor = match input {
            RelayInput::Tensor(t) => t,
            RelayInput::Upstream {
                peer: upstream,
                n_tokens,
            } => match self
                .await_input(peer, session_id, step, pos, upstream, n_tokens)
                .await
            {
                Ok(t) => t,
                Err(e) => return RelayResponse::Error(e),
            },
        };
        if let Err(e) = self.await_turn(peer, session_id, step).await {
            return RelayResponse::Error(e);
        }
        inc(&self.metrics.relay_steps);
        let req = ForwardRequest {
            session_id,
            step,
            pos,
            tensor,
        };
        let out = match self.forward_step(peer, req).await {
            ForwardResponse::Ok { tensor, .. } => tensor,
            ForwardResponse::Error(e) => return RelayResponse::Error(e),
        };
        let handoff = match next {
            None => Handoff::None,
            Some(n) => self.hand_off(n, pos, &out),
        };
        RelayResponse::Output {
            step,
            tensor: out,
            handoff,
        }
    }

    /// A relayed step must name a session of the sender's, at its next step
    /// or at most [`MAX_STEPS_AHEAD`] beyond it.
    async fn check_relayed(
        &self,
        peer: &PeerInfo,
        session_id: SessionId,
        step: u64,
    ) -> Result<(), ErrorMsg> {
        let s = self.sessions.lock().await;
        match s.map.get(&session_id) {
            Some(x) if x.owner == peer.peer_id => {
                if step < x.next_step || step > x.next_step + MAX_STEPS_AHEAD {
                    return Err(err(
                        ErrorCode::BadState,
                        format!("expected step {}", x.next_step),
                    ));
                }
                Ok(())
            }
            _ => Err(err(ErrorCode::NotFound, "no such session")),
        }
    }

    /// Wait until the session has run every step before `step` (and none
    /// is running), at most [`ProviderConfig::relay_wait`].
    async fn await_turn(
        &self,
        peer: &PeerInfo,
        session_id: SessionId,
        step: u64,
    ) -> Result<(), ErrorMsg> {
        let key = (session_id, step);
        let deadline = tokio::time::Instant::now() + self.cfg.relay_wait;
        let mut withdrawn: Option<oneshot::Receiver<()>> = None;
        let res = loop {
            let changed = self.step_done.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            {
                let s = self.sessions.lock().await;
                match s.map.get(&session_id) {
                    Some(x) if x.owner == peer.peer_id => {
                        if x.next_step == step && !x.in_flight {
                            break Ok(());
                        }
                        if x.next_step > step {
                            break Err(err(
                                ErrorCode::BadState,
                                format!("expected step {}", x.next_step),
                            ));
                        }
                    }
                    _ => break Err(err(ErrorCode::NotFound, "no such session")),
                }
            }
            if withdrawn.is_none() {
                let (tx, rx) = oneshot::channel();
                let mut r = self.rendezvous();
                if r.turns.contains_key(&key) {
                    break Err(err(
                        ErrorCode::BadState,
                        "this step is already waiting its turn",
                    ));
                }
                r.turns.insert(key, (peer.peer_id, tx));
                withdrawn = Some(rx);
            }
            let Some(w) = withdrawn.as_mut() else {
                break Err(err(ErrorCode::Internal, "lost the withdrawal channel"));
            };
            tokio::select! {
                _ = &mut changed => {}
                _ = w => break Err(err(ErrorCode::Relay, "the step was withdrawn")),
                _ = tokio::time::sleep_until(deadline) => {
                    break Err(err(ErrorCode::Relay, "earlier steps of this session did not arrive"));
                }
            }
        };
        if withdrawn.is_some() {
            self.rendezvous().turns.remove(&key);
        }
        res
    }

    /// Wait for the previous hop's output for this step.
    async fn await_input(
        &self,
        peer: &PeerInfo,
        session_id: SessionId,
        step: u64,
        pos: u32,
        upstream: PeerKey,
        n_tokens: u32,
    ) -> Result<Tensor, ErrorMsg> {
        let key = (session_id, step);
        let rx = {
            let mut r = self.rendezvous();
            match r.take(&key) {
                Some(Slot::Pass {
                    from,
                    pos: p,
                    tensor,
                    ack,
                }) => {
                    if from == upstream && p == pos && tensor.n_tokens() == n_tokens {
                        let _ = ack.send(true);
                        return Ok(tensor);
                    }
                    // Not from the peer this step names: refuse it and wait
                    // for the right one.
                    let _ = ack.send(false);
                }
                Some(s @ Slot::Step { .. }) => {
                    r.put(key, s);
                    return Err(err(
                        ErrorCode::BadState,
                        "a relayed step is already waiting for this session",
                    ));
                }
                None => {}
            }
            let (tx, rx) = oneshot::channel();
            r.put(
                key,
                Slot::Step {
                    owner: peer.peer_id,
                    upstream,
                    pos,
                    n_tokens,
                    tx,
                },
            );
            rx
        };
        match tokio::time::timeout(self.cfg.relay_wait, rx).await {
            Ok(Ok(t)) => Ok(t),
            Ok(Err(_)) => Err(err(ErrorCode::Relay, "the step was withdrawn")),
            Err(_) => {
                let mut r = self.rendezvous();
                if r.is_step(&key) {
                    r.take(&key);
                }
                Err(err(
                    ErrorCode::Relay,
                    "the previous hop's output did not arrive",
                ))
            }
        }
    }

    /// Start handing `out` to the next hop; the step's answer does not
    /// wait for it.
    fn hand_off(&self, n: NextHop, pos: u32, out: &Tensor) -> Handoff {
        let Some(link) = self.relay_link() else {
            inc(&self.metrics.relay_handoff_failures);
            return Handoff::Failed(err(ErrorCode::Unsupported, "this provider cannot relay"));
        };
        let req = RelayRequest::Pass {
            session_id: n.session_id,
            step: n.step,
            pos,
            tensor: out.clone(),
        };
        let metrics = self.metrics.clone();
        let t = self.cfg.relay_pass_timeout;
        tokio::spawn(async move {
            match tokio::time::timeout(t, link.send(n.peer, req)).await {
                Ok(Ok(RelayResponse::Accepted)) => inc(&metrics.relay_handoffs),
                other => {
                    inc(&metrics.relay_handoff_failures);
                    tracing::debug!(?other, "hand-off to the next hop failed");
                }
            }
        });
        Handoff::Started
    }

    async fn relay_pass(
        &self,
        peer: &PeerInfo,
        session_id: SessionId,
        step: u64,
        pos: u32,
        tensor: Tensor,
    ) -> RelayResponse {
        // Whose session it is does not matter here: the step it completes
        // was sent by the owner and names the passing peer.
        if !self.sessions.lock().await.map.contains_key(&session_id) {
            return relay_err(ErrorCode::NotFound, "no such session");
        }
        let key = (session_id, step);
        let ack = {
            let mut r = self.rendezvous();
            match r.take(&key) {
                Some(Slot::Step {
                    owner,
                    upstream,
                    pos: p,
                    n_tokens,
                    tx,
                }) => {
                    if upstream == peer.key && p == pos && n_tokens == tensor.n_tokens() {
                        return if tx.send(tensor).is_ok() {
                            RelayResponse::Accepted
                        } else {
                            relay_err(ErrorCode::Relay, "the step was withdrawn")
                        };
                    }
                    // Leave the step waiting for the hand-off it names.
                    r.put(
                        key,
                        Slot::Step {
                            owner,
                            upstream,
                            pos: p,
                            n_tokens,
                            tx,
                        },
                    );
                    return relay_err(ErrorCode::NotFound, "no step waits for this hand-off");
                }
                Some(s @ Slot::Pass { .. }) => {
                    r.put(key, s);
                    return relay_err(
                        ErrorCode::BadState,
                        "a hand-off for this step is already waiting",
                    );
                }
                None => {}
            }
            let len = tensor.data().len();
            if r.passes >= MAX_PENDING_PASSES || r.pass_bytes + len > MAX_PENDING_PASS_BYTES {
                return relay_err(ErrorCode::Busy, "too many hand-offs waiting");
            }
            let (ack, rx) = oneshot::channel();
            r.put(
                key,
                Slot::Pass {
                    from: peer.key,
                    pos,
                    tensor,
                    ack,
                },
            );
            rx
        };
        match tokio::time::timeout(self.cfg.relay_pass_wait, ack).await {
            Ok(Ok(true)) => RelayResponse::Accepted,
            Ok(Ok(false)) => relay_err(ErrorCode::NotFound, "no step waits for this hand-off"),
            Ok(Err(_)) | Err(_) => {
                let mut r = self.rendezvous();
                if r.is_pass_from(&key, &peer.key) {
                    r.take(&key);
                }
                relay_err(ErrorCode::Relay, "no step arrived for this hand-off")
            }
        }
    }

    async fn relay_cancel(
        &self,
        peer: &PeerInfo,
        session_id: SessionId,
        step: u64,
    ) -> RelayResponse {
        let next = match self.sessions.lock().await.map.get(&session_id) {
            Some(x) if x.owner == peer.peer_id => x.next_step,
            _ => return RelayResponse::Cancelled { withdrawn: false },
        };
        let key = (session_id, step);
        let mut r = self.rendezvous();
        if r.is_step(&key) {
            // Dropping the sender wakes the waiting step with "withdrawn".
            r.take(&key);
            return RelayResponse::Cancelled { withdrawn: true };
        }
        if let Some((_, tx)) = r.turns.remove(&key) {
            let _ = tx.send(());
            return RelayResponse::Cancelled { withdrawn: true };
        }
        if step < next || r.started.contains(&key) {
            // Done, or running.
            return RelayResponse::Cancelled { withdrawn: false };
        }
        // Not here yet: it is refused when it comes.
        Rendezvous::remember(&mut r.withdrawn, (session_id, step, peer.peer_id));
        RelayResponse::Cancelled { withdrawn: true }
    }

    /// Steps and hand-offs waiting (for tests and metrics).
    pub fn relay_waiting(&self) -> (usize, usize) {
        let r = self.rendezvous();
        (r.slots.len() - r.passes + r.turns.len(), r.passes)
    }
}
