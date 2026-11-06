//! Speculative decoding on the consumer.
//!
//! A small local draft model with the main model's vocabulary proposes `k`
//! tokens; the swarm checks all of them in one pipeline pass (the last
//! accepted token plus the `k` drafts as `k + 1` rows), and the consumer
//! keeps the longest prefix the main model agrees with plus one token of
//! its own. Greedy decoding gives exactly the tokens it would give without a
//! draft. With temperature the acceptance rule of Leviathan et al. (2023)
//! keeps the output distribution exactly the main model's: draft token `d`
//! drawn from `q` is kept with probability `min(1, p(d) / q(d))`; on the
//! first rejection the replacement is drawn from `max(0, p - q)`
//! (normalised). Rejected positions are dropped by sending the next step at
//! the right `pos`, which truncates the KV cache on every provider and in
//! the draft engine.
//!
//! `k` adapts between 1 and [`MAX_DRAFT_TOKENS`]: up after a step where
//! every draft was accepted, down after one where fewer than half were.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use cs_proto::Tensor;

use crate::engine::{BlockEngine, EngineFailure, HeadEngine};
use crate::sampling::{Dist, Rng, SamplingParams};

/// Largest number of draft tokens per step.
pub const MAX_DRAFT_TOKENS: u32 = 8;

/// Most rows per draft prefill request.
const DRAFT_CHUNK: usize = 512;

/// Texts both tokenizers must split identically.
const PROBES: &[&str] = &[
    "The quick brown fox jumps over the lazy dog.",
    "Hello, world! 0 12 345 6789, x=y+1; f(a, b) -> c",
    "  leading spaces\nnew\tlines\r\n and tabs",
    "Ünïcödé café naïve — 日本語のテキスト 🙂👍",
    "<s></s><|im_start|>user<|im_end|>[INST]",
];

/// Token ids whose text is compared one by one: the first and last ones
/// and an even spread in between.
fn sample_ids(n_vocab: u32) -> Vec<i32> {
    let n = n_vocab as usize;
    let mut v: Vec<usize> = (0..n.min(64)).collect();
    v.extend(n.saturating_sub(64)..n);
    let step = n.div_ceil(256).max(1);
    v.extend((0..n).step_by(step));
    v.sort_unstable();
    v.dedup();
    v.into_iter()
        .filter_map(|i| i32::try_from(i).ok())
        .collect()
}

/// `k` after a step that proposed `proposed` drafts and kept `accepted`.
fn next_k(k: u32, proposed: usize, accepted: usize) -> u32 {
    if proposed == 0 {
        k
    } else if accepted == proposed && proposed as u32 >= k {
        (k + 1).min(MAX_DRAFT_TOKENS)
    } else if accepted * 2 < proposed {
        k.saturating_sub(1).max(1)
    } else {
        k
    }
}

/// The local draft model: a head engine and a blocks engine over all of
/// its layers.
pub struct DraftModel {
    head: Arc<dyn HeadEngine>,
    blocks: Arc<dyn BlockEngine>,
    k: AtomicU32,
    steps: AtomicU64,
    proposed: AtomicU64,
    accepted: AtomicU64,
}

impl std::fmt::Debug for DraftModel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DraftModel")
            .field("info", &self.head.info())
            .field("k", &self.k.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

/// Draft statistics since start.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize)]
pub struct DraftStats {
    /// Verification steps.
    pub steps: u64,
    /// Draft tokens proposed.
    pub proposed: u64,
    /// Draft tokens the main model accepted.
    pub accepted: u64,
    /// Current number of draft tokens per step.
    pub k: u32,
}

impl DraftStats {
    /// `accepted / proposed`, 0 when nothing was proposed.
    pub fn acceptance_rate(&self) -> f64 {
        if self.proposed == 0 {
            0.0
        } else {
            self.accepted as f64 / self.proposed as f64
        }
    }
}

impl DraftModel {
    /// Check the draft against the main model's head and wrap it. Refuses a
    /// draft whose vocabulary, special tokens or tokenizer differ, or whose
    /// blocks engine does not hold all of its layers.
    pub async fn new(
        head: Arc<dyn HeadEngine>,
        blocks: Arc<dyn BlockEngine>,
        main: &dyn HeadEngine,
        draft_tokens: u32,
    ) -> Result<Self, String> {
        let (d, m) = (head.info(), main.info());
        if d.n_vocab != m.n_vocab {
            return Err(format!(
                "draft vocabulary has {} tokens, the main model {}",
                d.n_vocab, m.n_vocab
            ));
        }
        if (d.bos, d.eos) != (m.bos, m.eos) {
            return Err(format!(
                "draft BOS/EOS are {}/{}, the main model's {}/{}",
                d.bos, d.eos, m.bos, m.eos
            ));
        }
        let shape = blocks.shape();
        if shape.n_layer != d.n_layer || shape.n_embd != d.n_embd {
            return Err("the draft blocks engine does not match the draft head".into());
        }
        let fail = |e: EngineFailure| format!("checking the draft tokenizer: {e}");
        for text in PROBES {
            for (bos, special) in [(true, false), (false, true)] {
                let a = head.tokenize(text, bos, special).await.map_err(fail)?;
                let b = main.tokenize(text, bos, special).await.map_err(fail)?;
                if a != b {
                    return Err(format!(
                        "draft tokenizer differs from the main model's on {text:?}"
                    ));
                }
            }
        }
        for id in sample_ids(m.n_vocab) {
            let a = head.detokenize(&[id]).await.map_err(fail)?;
            let b = main.detokenize(&[id]).await.map_err(fail)?;
            if a != b {
                return Err(format!(
                    "draft token {id} has different text than in the main model"
                ));
            }
        }
        Ok(Self {
            head,
            blocks,
            k: AtomicU32::new(draft_tokens.clamp(1, MAX_DRAFT_TOKENS)),
            steps: AtomicU64::new(0),
            proposed: AtomicU64::new(0),
            accepted: AtomicU64::new(0),
        })
    }

    /// Draft tokens to propose in the next step.
    pub fn k(&self) -> u32 {
        self.k.load(Ordering::Relaxed)
    }

    /// Statistics since start.
    pub fn stats(&self) -> DraftStats {
        DraftStats {
            steps: self.steps.load(Ordering::Relaxed),
            proposed: self.proposed.load(Ordering::Relaxed),
            accepted: self.accepted.load(Ordering::Relaxed),
            k: self.k(),
        }
    }

    /// Note a verification step and adapt `k`.
    pub fn record(&self, proposed: usize, accepted: usize) {
        self.steps.fetch_add(1, Ordering::Relaxed);
        self.proposed.fetch_add(proposed as u64, Ordering::Relaxed);
        self.accepted.fetch_add(accepted as u64, Ordering::Relaxed);
        self.k
            .store(next_k(self.k(), proposed, accepted), Ordering::Relaxed);
    }

    /// Open a draft session for one generation.
    pub async fn open(&self, n_ctx: u32) -> Result<DraftSession, EngineFailure> {
        let id = crate::random_bytes::<16>()
            .map_err(|e| EngineFailure::Crashed(format!("random source: {e}")))?;
        self.blocks.open_session(id, n_ctx).await?;
        Ok(DraftSession {
            id,
            generation: self.blocks.generation(),
            fed: Vec::new(),
        })
    }

    /// Close a draft session.
    pub async fn close(&self, s: DraftSession) {
        if s.generation == self.blocks.generation()
            && let Err(e) = self.blocks.close_session(s.id).await
        {
            tracing::debug!(error = %e, "closing the draft session failed");
        }
    }

    async fn run(
        &self,
        s: &mut DraftSession,
        pos: usize,
        ids: &[i32],
    ) -> Result<Tensor, EngineFailure> {
        let x = self.head.embed(ids).await?;
        let p = u32::try_from(pos).map_err(|_| EngineFailure::BadRequest("position".into()))?;
        let h = self.blocks.forward(s.id, p, &x).await?;
        s.fed.truncate(pos);
        s.fed.extend_from_slice(ids);
        Ok(h)
    }

    /// Propose up to `k` tokens after `tokens` (the accepted sequence, whose
    /// last token the main model has not seen yet), each with the
    /// distribution it was drawn from. Stops early after `eos`. The draft
    /// cache keeps what it has in common with `tokens` and is rewound past
    /// anything else.
    pub async fn propose(
        &self,
        s: &mut DraftSession,
        tokens: &[i32],
        k: usize,
        params: &SamplingParams,
        eos: i32,
        rng: &mut Rng,
    ) -> Result<Vec<(i32, Dist)>, EngineFailure> {
        if tokens.is_empty() || k == 0 {
            return Ok(Vec::new());
        }
        let common = s
            .fed
            .iter()
            .zip(tokens)
            .take_while(|(a, b)| a == b)
            .count()
            .min(tokens.len() - 1);
        let mut pos = common;
        let mut hidden = None;
        while pos < tokens.len() {
            let end = (pos + DRAFT_CHUNK).min(tokens.len());
            hidden = Some(self.run(s, pos, &tokens[pos..end]).await?);
            pos = end;
        }
        let mut hidden =
            hidden.ok_or_else(|| EngineFailure::BadState("nothing to draft from".into()))?;
        let mut history = tokens.to_vec();
        let mut out = Vec::with_capacity(k);
        for i in 0..k {
            let mut logits = self.head.logits_last(&hidden).await?;
            let d = params.dist(&mut logits, &history);
            let tok = d.draw(rng);
            out.push((tok, d));
            history.push(tok);
            if tok == eos || i + 1 == k {
                break;
            }
            hidden = self.run(s, history.len() - 1, &[tok]).await?;
        }
        Ok(out)
    }
}

/// A generation's draft KV session.
#[derive(Debug)]
pub struct DraftSession {
    id: [u8; 16],
    generation: u64,
    /// Tokens in the draft cache, from position 0.
    fed: Vec<i32>,
}

/// Check drafts against the main model. `targets[i]` is the main model's
/// distribution after the accepted tokens plus drafts `0..i` (so there is
/// one more target than drafts). Returns the tokens to append and how many
/// drafts were accepted; the tokens are the accepted drafts plus one more
/// (a replacement for the first rejected draft, or a bonus token drawn from
/// the last target when all were accepted).
pub fn verify(drafts: &[(i32, Dist)], targets: &[Dist], rng: &mut Rng) -> (Vec<i32>, usize) {
    let mut out = Vec::with_capacity(drafts.len() + 1);
    for (i, ((d, q), p)) in drafts.iter().zip(targets).enumerate() {
        let (pd, qd) = (p.prob(*d), q.prob(*d));
        let keep = if pd >= qd {
            true
        } else if pd <= 0.0 {
            false
        } else {
            rng.next_f64() < pd / qd
        };
        if keep {
            out.push(*d);
            continue;
        }
        out.push(residual(p, q).draw(rng));
        return (out, i);
    }
    // The bonus token (absent only if the caller passed no extra target).
    if let Some(p) = targets.get(drafts.len()) {
        out.push(p.draw(rng));
    }
    (out, drafts.len())
}

/// `max(0, p - q)`, or `p` when that is empty (p == q).
fn residual(p: &Dist, q: &Dist) -> Dist {
    let qp: HashMap<i32, f64> = q.ids.iter().map(|&t| (t, q.prob(t))).collect();
    let mut ids = Vec::new();
    let mut weights = Vec::new();
    for &t in &p.ids {
        let w = p.prob(t) - qp.get(&t).copied().unwrap_or(0.0);
        if w > 0.0 {
            ids.push(t);
            weights.push(w);
        }
    }
    let total: f64 = weights.iter().sum();
    if ids.is_empty() || total <= 0.0 {
        return p.clone();
    }
    Dist {
        greedy: p.greedy && ids.len() == 1,
        ids,
        weights,
        total,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dist(w: &[f64]) -> Dist {
        Dist {
            ids: (0..w.len() as i32).collect(),
            weights: w.to_vec(),
            total: w.iter().sum(),
            greedy: false,
        }
    }

    fn certain(t: i32) -> Dist {
        Dist {
            ids: vec![t],
            weights: vec![1.0],
            total: 1.0,
            greedy: true,
        }
    }

    #[test]
    fn greedy_accepts_the_matching_prefix() {
        let mut rng = Rng::new(1);
        let drafts = [(5, certain(5)), (6, certain(6)), (7, certain(7))];
        // Main model agrees on 5 and 6, wants 9 instead of 7.
        let targets = [certain(5), certain(6), certain(9), certain(1)];
        assert_eq!(verify(&drafts, &targets, &mut rng), (vec![5, 6, 9], 2));
        // Everything accepted: plus the bonus token.
        let targets = [certain(5), certain(6), certain(7), certain(1)];
        assert_eq!(verify(&drafts, &targets, &mut rng), (vec![5, 6, 7, 1], 3));
        // First draft wrong.
        let targets = [certain(4), certain(6), certain(7), certain(1)];
        assert_eq!(verify(&drafts, &targets, &mut rng), (vec![4], 0));
    }

    /// The first emitted token must follow the main model's distribution
    /// whatever the draft proposes.
    #[test]
    fn sampling_keeps_the_target_distribution() {
        let p = dist(&[0.5, 0.3, 0.15, 0.05]);
        let next = dist(&[0.25, 0.25, 0.25, 0.25]);
        for q in [
            dist(&[0.1, 0.1, 0.4, 0.4]),
            dist(&[0.7, 0.1, 0.1, 0.1]),
            dist(&[0.5, 0.3, 0.15, 0.05]),
            Dist {
                ids: vec![3, 2],
                weights: vec![0.9, 0.1],
                total: 1.0,
                greedy: false,
            },
        ] {
            let mut rng = Rng::new(42);
            let mut draft_rng = Rng::new(7);
            let n = 40_000;
            let mut first = [0u32; 4];
            let mut second = [0u32; 4];
            let mut accepted = 0;
            for _ in 0..n {
                let d1 = q.draw(&mut draft_rng);
                let d2 = q.draw(&mut draft_rng);
                let (out, a) = verify(
                    &[(d1, q.clone()), (d2, q.clone())],
                    &[p.clone(), p.clone(), next.clone()],
                    &mut rng,
                );
                accepted += a;
                first[out[0] as usize] += 1;
                if out.len() > 1 {
                    second[out[1] as usize] += 1;
                }
            }
            for (t, c) in first.iter().enumerate() {
                let f = f64::from(*c) / f64::from(n);
                assert!(
                    (f - p.prob(t as i32)).abs() < 0.01,
                    "token {t}: {f} vs {} (q = {:?})",
                    p.prob(t as i32),
                    q.weights
                );
            }
            // The second token also follows p (given a first was accepted).
            let total: u32 = second.iter().sum();
            if total > 2000 {
                for (t, c) in second.iter().enumerate() {
                    let f = f64::from(*c) / f64::from(total);
                    assert!((f - p.prob(t as i32)).abs() < 0.02, "second token {t}: {f}");
                }
            }
            assert!(accepted > 0);
        }
    }

    #[test]
    fn adaptive_k_stays_in_range() {
        assert_eq!(next_k(4, 4, 4), 5);
        assert_eq!(next_k(4, 4, 2), 4);
        assert_eq!(next_k(4, 4, 1), 3);
        assert_eq!(next_k(8, 8, 8), MAX_DRAFT_TOKENS);
        assert_eq!(next_k(1, 1, 0), 1);
        // A step shortened by the length limit says nothing about raising k.
        assert_eq!(next_k(4, 2, 2), 4);
        let mut k = 4;
        for _ in 0..20 {
            k = next_k(k, k as usize, 0);
        }
        assert_eq!(k, 1);
    }

    #[test]
    fn sample_ids_cover_the_vocabulary() {
        let v = sample_ids(1000);
        assert!(v.contains(&0) && v.contains(&999) && v.len() < 400);
        assert_eq!(sample_ids(10), (0..10).collect::<Vec<_>>());
    }
}
