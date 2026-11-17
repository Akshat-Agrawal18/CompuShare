//! Direct forwarding: steps go through the whole route with the providers
//! handing the hidden state to each other over `/compushare/2/relay`.
//!
//! For one step (one chunk of rows) the consumer sends every hop its `Step`
//! at once. Hop 1's carries the input; every later hop's names the hop
//! before it as the only peer its input may come from. A prompt goes the
//! same way as a stream of chunks, up to [`WINDOW`] of them in flight: hop 1
//! gets every chunk straight away and runs them in order, and each chunk
//! moves down the route as soon as the hop before it is done with it, so
//! the hops work on different chunks at the same time and the prompt is
//! uploaded only once.
//!
//! Each hop answers with its own output, so the consumer books every hop
//! exactly as on the hop-by-hop path, in route order chunk by chunk: the
//! input it ran (the previous hop's output) goes into its history, its step
//! counter advances, and audits run on the same random fraction of steps.
//!
//! Whenever the consumer will not use what the providers computed further
//! on (a hand-off could not start or did not arrive, an audit replaced or
//! rejected an output, a hop failed), it first *settles*: it withdraws the
//! steps still waiting and books the ones that did run, so every hop's
//! history and step counter match what its provider holds. Then it carries
//! on hop by hop from the first hop whose result it does not have, with the
//! usual failover. A step never fails because of relaying; at worst it
//! costs the hop-by-hop path's time plus a wait.
//!
//! Problems that point at relaying itself (a hand-off that did not arrive,
//! a provider that does not speak the protocol) count against the run;
//! after [`MAX_RELAY_STRIKES`] of them the run stops relaying.

use std::collections::VecDeque;

use cs_proto::relay::{Handoff, NextHop, RelayInput};
use tokio::task::JoinHandle;
use tokio::time::Instant as TInstant;

use super::*;

/// Relay problems a run tolerates before it goes hop by hop for good.
pub const MAX_RELAY_STRIKES: u32 = 2;
/// Chunks of a prompt in flight at once (providers accept steps up to
/// [`crate::provider::relay::MAX_STEPS_AHEAD`] ahead).
pub const WINDOW: usize = 4;
/// How long a cancel may take.
const CANCEL_TIMEOUT: Duration = Duration::from_secs(5);
/// After a hop answers, how long the next one gets before the consumer
/// asks whether its input arrived: this, plus three times what the hand-off
/// takes at [`SLOW_LINK_BPS`]. Asking too early costs a cancel that finds
/// the step running, nothing more.
const HANDOFF_GRACE: Duration = Duration::from_secs(2);
/// A slow provider upload, bits per second.
const SLOW_LINK_BPS: f64 = 10e6;

fn handoff_grace(t: &Tensor) -> Duration {
    HANDOFF_GRACE + Duration::from_secs_f64(3.0 * t.data().len() as f64 * 8.0 / SLOW_LINK_BPS)
}

/// A hop's answer: output, hand-off outcome, when it came.
type RelayResult = Result<(Tensor, Handoff, TInstant), CallError>;

/// A step sent and not yet booked.
struct Pending {
    /// Chunk.
    c: usize,
    /// Hop.
    i: usize,
    session: SessionId,
    step: u64,
    sent: TInstant,
    task: JoinHandle<RelayResult>,
}

/// How a relayed run of chunks ended.
pub(super) enum Flow {
    /// Every chunk went through every hop: the last chunk's output.
    Done(Tensor),
    /// Every chunk before `chunk` went through every hop, and `chunk`
    /// through the hops before `hop`; `input` is what hop `hop` runs next.
    Stopped {
        chunk: usize,
        hop: usize,
        input: Tensor,
    },
}

fn same_shape(a: &Tensor, b: &Tensor) -> bool {
    a.dtype() == b.dtype() && a.n_tokens() == b.n_tokens() && a.n_embd() == b.n_embd()
}

async fn relay_call(
    net: Arc<dyn Transport>,
    peer: PeerId,
    req: RelayRequest,
    timeout: Duration,
) -> RelayResult {
    let want = match &req {
        RelayRequest::Step { step, .. } => *step,
        _ => 0,
    };
    let r = tokio::time::timeout(timeout, net.relay(peer, req)).await;
    let at = TInstant::now();
    match r {
        Err(_) => Err(CallError::local("timeout")),
        Ok(Err(e)) => Err(CallError::local(e.to_string())),
        Ok(Ok(RelayResponse::Output {
            step,
            tensor,
            handoff,
        })) if step == want => Ok((tensor, handoff, at)),
        Ok(Ok(RelayResponse::Output { .. })) => Err(CallError::local(
            "bad response: step does not match request",
        )),
        Ok(Ok(RelayResponse::Error(e))) => Err(CallError {
            why: e.to_string(),
            code: Some(e.code),
        }),
        Ok(Ok(other)) => Err(CallError::local(format!("unexpected response {other:?}"))),
    }
}

impl Run<'_> {
    /// Whether this run's steps go provider to provider.
    pub(super) fn relay_on(&self) -> bool {
        self.p.cfg.direct_forwarding
            && self.hops.len() >= 2
            && self.relay_strikes < MAX_RELAY_STRIKES
    }

    fn relay_strike(&mut self, why: &str) {
        self.relay_strikes += 1;
        if self.relay_strikes >= MAX_RELAY_STRIKES {
            tracing::info!(%why, "direct forwarding keeps failing; going hop by hop for the rest of this run");
        } else {
            tracing::debug!(%why, "relayed step fell back to hop by hop");
        }
    }

    /// One step through the whole route by direct forwarding. Same contract
    /// as [`Run::run_chain`].
    pub(super) async fn run_chain_relayed(
        &mut self,
        pos: u32,
        x: Tensor,
    ) -> Result<Tensor, HopError> {
        match self.relay_chunks(&[(pos, x)]).await? {
            Flow::Done(out) => Ok(out),
            Flow::Stopped { hop, input, .. } => self.run_chain_from(hop, pos, input).await,
        }
    }

    /// Prefill by streaming the prompt through the route in chunks of
    /// `chunk` tokens. Returns the last chunk's output (as f32), or how
    /// many leading tokens are through every hop when it stopped early.
    pub(super) async fn prefill_relayed(
        &mut self,
        tokens: &[i32],
        chunk: usize,
    ) -> Result<Prefilled, HopError> {
        let mut chunks = Vec::with_capacity(tokens.len().div_ceil(chunk));
        for (k, ids) in tokens.chunks(chunk).enumerate() {
            chunks.push(((k * chunk) as u32, self.embed_wire(ids).await?));
        }
        let last = chunks.len() - 1;
        let (c, out) = match self.relay_chunks(&chunks).await? {
            Flow::Done(out) => (last, out),
            Flow::Stopped { chunk, hop, input } => {
                let pos = chunks[chunk].0;
                (chunk, self.run_chain_from(hop, pos, input).await?)
            }
        };
        if c == last {
            return out
                .convert(DType::F32)
                .map(Prefilled::Done)
                .ok_or(HopError::Widen);
        }
        Ok(Prefilled::Upto(((c + 1) * chunk).min(tokens.len())))
    }

    /// Send `chunks` (position, input) through the route, providers handing
    /// each chunk on.
    async fn relay_chunks(&mut self, chunks: &[(u32, Tensor)]) -> Result<Flow, HopError> {
        let n = self.hops.len();
        let base: Vec<u64> = self.hops.iter().map(|h| h.step).collect();
        let mut pending: VecDeque<Pending> = VecDeque::with_capacity(n * WINDOW.min(chunks.len()));
        let mut launched = 0usize;
        while launched < chunks.len() && launched < WINDOW {
            self.launch(&mut pending, chunks, launched, &base);
            launched += 1;
        }
        // When each hop last answered (it runs its chunks in order).
        let mut hop_at: Vec<Option<TInstant>> = vec![None; n];
        let mut input = chunks[0].1.clone();
        let mut prev_at: Option<TInstant> = None;
        while let Some(pd) = pending.pop_front() {
            let (c, i) = (pd.c, pd.i);
            let pos = chunks[c].0;
            if i == 0 {
                input = chunks[c].1.clone();
                prev_at = None;
            }
            let mut task = pd.task;
            let joined = if i == 0 {
                (&mut task).await
            } else {
                match tokio::time::timeout(handoff_grace(&input), &mut task).await {
                    Ok(j) => j,
                    Err(_) => {
                        // Is it running, or still waiting for its input?
                        if self.cancel(i, pd.session, pd.step).await {
                            // The hand-off never arrived.
                            task.abort();
                            self.relay_strike("a hand-off did not arrive");
                            self.settle(pending, chunks, None).await;
                            self.relay_fallbacks += 1;
                            return Ok(Flow::Stopped {
                                chunk: c,
                                hop: i,
                                input,
                            });
                        }
                        (&mut task).await
                    }
                }
            };
            let r = match joined {
                Ok(r) => r,
                Err(e) => Err(CallError::local(format!("relay task: {e}"))),
            }
            .and_then(|(out, h, at)| {
                if same_shape(&out, &input) {
                    Ok((out, h, at))
                } else {
                    Err(CallError::local(
                        "bad response: tensor shape or dtype does not match request",
                    ))
                }
            });
            let (out, handoff, at) = match r {
                Ok(v) => v,
                Err(e) => {
                    // Nothing after hop i can have this chunk's input.
                    self.settle(pending, chunks, None).await;
                    if self.wants_widen(&e) {
                        return Err(HopError::Widen);
                    }
                    if e.code.is_none() || e.code == Some(ErrorCode::Relay) {
                        self.relay_strike(&e.why);
                    }
                    let peer = self.hops[i].info.peer_id;
                    tracing::info!(%peer, why = %e.why, "relayed step failed; continuing hop by hop");
                    self.relay_fallbacks += 1;
                    // Sent again directly, which fails the hop over if the
                    // provider really is at fault.
                    return Ok(Flow::Stopped {
                        chunk: c,
                        hop: i,
                        input,
                    });
                }
            };
            // The hop's own share of the time: since it had its input and
            // was done with its previous chunk.
            let began = [Some(pd.sent), prev_at, hop_at[i]]
                .into_iter()
                .flatten()
                .max()
                .unwrap_or(pd.sent);
            let peer = self.hops[i].info.peer_id;
            self.p.stats.success(
                &peer,
                at.saturating_duration_since(began).as_secs_f64() * 1000.0,
            );
            hop_at[i] = Some(at);
            prev_at = Some(at);
            self.bytes_received
                .fetch_add(out.data().len() as u64, Ordering::Relaxed);
            self.record_step(i, pos, input.clone());
            let mut used = None;
            if self.audit_due() {
                match self.audit(i, pos, &out).await {
                    None => {}
                    Some(AuditOutcome::Replace(better)) => used = Some(better),
                    Some(AuditOutcome::Redo) => {
                        self.settle(pending, chunks, Some(out)).await;
                        self.relay_fallbacks += 1;
                        self.charge_failover("unresolved audit mismatch")?;
                        self.failover(i).await?;
                        return Ok(Flow::Stopped {
                            chunk: c,
                            hop: i,
                            input,
                        });
                    }
                }
            }
            if i + 1 == n {
                self.relayed_steps += 1;
                let replaced = used.is_some();
                let out = used.unwrap_or(out);
                if c + 1 == chunks.len() {
                    return Ok(Flow::Done(out));
                }
                if replaced {
                    // The steps sent for later chunks name the provider the
                    // audit just took off this hop.
                    self.settle(pending, chunks, None).await;
                    self.relay_fallbacks += 1;
                    return Ok(Flow::Stopped {
                        chunk: c + 1,
                        hop: 0,
                        input: chunks[c + 1].1.clone(),
                    });
                }
                if launched < chunks.len() {
                    self.launch(&mut pending, chunks, launched, &base);
                    launched += 1;
                }
                continue;
            }
            if let Some(better) = used {
                // The hops after this one ran on the output the audit
                // rejected.
                self.settle(pending, chunks, Some(out)).await;
                self.relay_fallbacks += 1;
                return Ok(Flow::Stopped {
                    chunk: c,
                    hop: i + 1,
                    input: better,
                });
            }
            match handoff {
                Handoff::Started => input = out,
                other => {
                    let why = match other {
                        Handoff::Failed(e) => e.to_string(),
                        _ => "no hand-off".into(),
                    };
                    tracing::info!(%peer, %why, "hand-off to the next hop failed; continuing hop by hop");
                    self.relay_strike(&why);
                    self.settle(pending, chunks, None).await;
                    self.relay_fallbacks += 1;
                    return Ok(Flow::Stopped {
                        chunk: c,
                        hop: i + 1,
                        input: out,
                    });
                }
            }
        }
        Err(HopError::Fatal(PipelineError::NoRoute(
            "empty route".into(),
        )))
    }

    /// Send chunk `c` to every hop. Hop `i` is at step `base[i] + c` by
    /// then, as every earlier chunk is booked first.
    fn launch(
        &self,
        pending: &mut VecDeque<Pending>,
        chunks: &[(u32, Tensor)],
        c: usize,
        base: &[u64],
    ) {
        let (pos, x) = &chunks[c];
        let n = self.hops.len();
        for i in 0..n {
            let h = &self.hops[i];
            let input = if i == 0 {
                RelayInput::Tensor(x.clone())
            } else {
                RelayInput::Upstream {
                    peer: self.hops[i - 1].info.record.peer,
                    n_tokens: x.n_tokens(),
                }
            };
            let next = self.hops.get(i + 1).map(|nh| NextHop {
                peer: nh.info.record.peer,
                session_id: nh.session,
                step: base[i + 1] + c as u64,
            });
            let step = base[i] + c as u64;
            let req = RelayRequest::Step {
                session_id: h.session,
                step,
                pos: *pos,
                input,
                next,
            };
            // Hop i also waits for the hops before it and for its own
            // earlier chunks.
            let t = self
                .p
                .cfg
                .step_timeout
                .saturating_mul((i + 1 + WINDOW) as u32);
            // Spawned, so every step is on its way at once and keeps moving
            // while this task audits.
            let task = tokio::spawn(relay_call(self.p.net.clone(), h.info.peer_id, req, t));
            pending.push_back(Pending {
                c,
                i,
                session: h.session,
                step,
                sent: TInstant::now(),
                task,
            });
        }
        self.bytes_sent
            .fetch_add(x.data().len() as u64, Ordering::Relaxed);
    }

    /// Withdraw hop `i`'s step if it has not started. True when it did.
    async fn cancel(&self, i: usize, session_id: SessionId, step: u64) -> bool {
        let peer = self.hops[i].info.peer_id;
        let req = RelayRequest::Cancel { session_id, step };
        matches!(
            tokio::time::timeout(CANCEL_TIMEOUT, self.p.net.relay(peer, req)).await,
            Ok(Ok(RelayResponse::Cancelled { withdrawn: true }))
        )
    }

    /// Withdraw the steps not yet started and book the ones that ran, in
    /// booking order, so every hop's history and step counter match its
    /// provider. `prev` is what the first of them (a later hop of the
    /// current chunk) was handed, if anything.
    async fn settle(
        &mut self,
        pending: VecDeque<Pending>,
        chunks: &[(u32, Tensor)],
        mut prev: Option<Tensor>,
    ) {
        if pending.is_empty() {
            return;
        }
        let cancels = pending.iter().map(|pd| {
            let net = self.p.net.clone();
            let peer = self.hops[pd.i].info.peer_id;
            let req = RelayRequest::Cancel {
                session_id: pd.session,
                step: pd.step,
            };
            async move {
                let _ = tokio::time::timeout(CANCEL_TIMEOUT, net.relay(peer, req)).await;
            }
        });
        futures::future::join_all(cancels).await;
        // Withdrawn steps answer at once; running ones within a step's time.
        let deadline = TInstant::now() + self.p.cfg.step_timeout;
        let mut booked = vec![true; self.hops.len()];
        for pd in pending {
            if pd.i == 0 {
                prev = Some(chunks[pd.c].1.clone());
            }
            let mut task = pd.task;
            let r = match tokio::time::timeout_at(deadline, &mut task).await {
                Ok(Ok(r)) => r,
                Ok(Err(e)) => Err(CallError::local(format!("relay task: {e}"))),
                Err(_) => {
                    task.abort();
                    Err(CallError::local("timeout"))
                }
            };
            prev = match (r, prev.take()) {
                // A hop's steps are booked in order: never after a gap.
                (Ok((out, _, _)), Some(inp))
                    if booked[pd.i]
                        && same_shape(&out, &inp)
                        && self.hops[pd.i].session == pd.session
                        && self.hops[pd.i].step == pd.step =>
                {
                    self.bytes_received
                        .fetch_add(out.data().len() as u64, Ordering::Relaxed);
                    self.record_step(pd.i, chunks[pd.c].0, inp);
                    Some(out)
                }
                // Withdrawn, failed, or its input is unknown: it is sent
                // again directly. A hop that ran without being booked
                // answers "expected step" then and is replaced like any
                // other failed hop.
                _ => {
                    booked[pd.i] = false;
                    None
                }
            };
        }
    }
}
