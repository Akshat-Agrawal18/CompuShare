//! Token sampling.
//!
//! Order: repetition penalty, then greedy (temperature 0) or temperature,
//! top-k, top-p (nucleus) and min-p filtering, then a draw from a seeded
//! generator so a given seed reproduces the same output.

use serde::{Deserialize, Serialize};

/// Sampling settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SamplingParams {
    /// 0 means greedy.
    pub temperature: f32,
    /// Keep the k most likely tokens; 0 disables.
    pub top_k: u32,
    /// Keep the smallest set with cumulative probability >= p; 1 disables.
    pub top_p: f32,
    /// Drop tokens below `min_p` times the top probability; 0 disables.
    pub min_p: f32,
    /// Penalty for tokens among the last `repeat_last_n`; 1 disables.
    pub repetition_penalty: f32,
    /// How many recent tokens the penalty looks at.
    pub repeat_last_n: usize,
    /// Seed; random when absent.
    pub seed: Option<u64>,
}

impl Default for SamplingParams {
    fn default() -> Self {
        Self {
            temperature: 0.8,
            top_k: 40,
            top_p: 0.95,
            min_p: 0.05,
            repetition_penalty: 1.1,
            repeat_last_n: 64,
            seed: None,
        }
    }
}

impl SamplingParams {
    /// Greedy decoding.
    pub fn greedy() -> Self {
        Self {
            temperature: 0.0,
            top_k: 0,
            top_p: 1.0,
            min_p: 0.0,
            repetition_penalty: 1.0,
            repeat_last_n: 0,
            seed: Some(0),
        }
    }

    /// Reject out-of-range values.
    pub fn validate(&self) -> Result<(), String> {
        if !(0.0..=10.0).contains(&self.temperature) {
            return Err("temperature must be in 0..=10".into());
        }
        if !(self.top_p > 0.0 && self.top_p <= 1.0) {
            return Err("top_p must be in (0, 1]".into());
        }
        if !(0.0..1.0).contains(&self.min_p) {
            return Err("min_p must be in [0, 1)".into());
        }
        if !(0.1..=10.0).contains(&self.repetition_penalty) {
            return Err("repetition_penalty must be in 0.1..=10".into());
        }
        if self.repeat_last_n > 1 << 20 {
            return Err("repeat_last_n too large".into());
        }
        Ok(())
    }
}

/// SplitMix64: small, fast, reproducible.
#[derive(Debug, Clone)]
pub struct Rng(u64);

impl Rng {
    /// Seeded generator.
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    /// From the OS random source (falls back to the clock).
    pub fn from_entropy() -> Self {
        let seed = crate::random_bytes::<8>()
            .map(u64::from_le_bytes)
            .unwrap_or_else(|_| {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_nanos() as u64)
            });
        Self(seed)
    }

    /// Next 64 random bits.
    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Uniform in [0, 1).
    pub fn next_f64(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// A sampler with its own generator.
#[derive(Debug, Clone)]
pub struct Sampler {
    p: SamplingParams,
    rng: Rng,
}

fn argmax(logits: &[f32]) -> usize {
    let mut best = 0;
    let mut bv = f32::NEG_INFINITY;
    for (i, &v) in logits.iter().enumerate() {
        if v > bv {
            bv = v;
            best = i;
        }
    }
    best
}

impl Sampler {
    /// A sampler for `p`.
    pub fn new(p: SamplingParams) -> Self {
        let rng = p.seed.map_or_else(Rng::from_entropy, Rng::new);
        Self { p, rng }
    }

    /// Choose the next token from `logits` (modified in place) given the
    /// tokens so far.
    pub fn sample(&mut self, logits: &mut [f32], history: &[i32]) -> i32 {
        if logits.is_empty() {
            return 0;
        }
        for v in logits.iter_mut() {
            if !v.is_finite() {
                *v = f32::NEG_INFINITY;
            }
        }
        let p = &self.p;
        if p.repetition_penalty != 1.0 && p.repeat_last_n > 0 {
            let start = history.len().saturating_sub(p.repeat_last_n);
            let mut seen = std::collections::HashSet::new();
            for &t in &history[start..] {
                let Ok(i) = usize::try_from(t) else { continue };
                if i < logits.len() && seen.insert(i) {
                    let v = &mut logits[i];
                    *v = if *v > 0.0 {
                        *v / p.repetition_penalty
                    } else {
                        *v * p.repetition_penalty
                    };
                }
            }
        }
        if p.temperature <= 0.0 {
            return argmax(logits) as i32;
        }
        // Candidates sorted by logit, descending.
        let mut idx: Vec<usize> = (0..logits.len())
            .filter(|&i| logits[i] > f32::NEG_INFINITY)
            .collect();
        if idx.is_empty() {
            return argmax(logits) as i32;
        }
        idx.sort_unstable_by(|&a, &b| logits[b].total_cmp(&logits[a]));
        if p.top_k > 0 {
            idx.truncate(p.top_k as usize);
        }
        let t = f64::from(p.temperature);
        let maxl = f64::from(logits[idx[0]]);
        let mut probs: Vec<f64> = idx
            .iter()
            .map(|&i| ((f64::from(logits[i]) - maxl) / t).exp())
            .collect();
        let sum: f64 = probs.iter().sum();
        for q in &mut probs {
            *q /= sum;
        }
        if p.top_p < 1.0 {
            let mut cum = 0.0;
            let mut keep = probs.len();
            for (k, q) in probs.iter().enumerate() {
                cum += q;
                if cum >= f64::from(p.top_p) {
                    keep = k + 1;
                    break;
                }
            }
            probs.truncate(keep);
            idx.truncate(keep);
        }
        if p.min_p > 0.0 {
            let floor = probs[0] * f64::from(p.min_p);
            let keep = probs.iter().take_while(|q| **q >= floor).count().max(1);
            probs.truncate(keep);
            idx.truncate(keep);
        }
        let total: f64 = probs.iter().sum();
        let mut r = self.rng.next_f64() * total;
        for (k, q) in probs.iter().enumerate() {
            if r < *q {
                return idx[k] as i32;
            }
            r -= q;
        }
        idx[idx.len() - 1] as i32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn greedy_and_penalty() {
        let mut s = Sampler::new(SamplingParams::greedy());
        assert_eq!(s.sample(&mut [0.1, 3.0, 2.9], &[]), 1);
        let mut p = SamplingParams::greedy();
        p.repetition_penalty = 2.0;
        p.repeat_last_n = 8;
        let mut s = Sampler::new(p);
        // Token 1 was just generated: 3.0 / 2 = 1.5 < 2.9.
        assert_eq!(s.sample(&mut [0.1, 3.0, 2.9], &[1]), 2);
        // NaN never wins.
        assert_eq!(
            Sampler::new(SamplingParams::greedy()).sample(&mut [f32::NAN, 1.0], &[]),
            1
        );
    }

    #[test]
    fn seeded_is_reproducible_and_filters_apply() {
        let p = SamplingParams {
            temperature: 1.0,
            top_k: 2,
            top_p: 1.0,
            min_p: 0.0,
            repetition_penalty: 1.0,
            repeat_last_n: 0,
            seed: Some(42),
        };
        let logits = [5.0, 4.9, 4.8, -1.0];
        let a: Vec<i32> = {
            let mut s = Sampler::new(p.clone());
            (0..50)
                .map(|_| s.sample(&mut logits.clone(), &[]))
                .collect()
        };
        let b: Vec<i32> = {
            let mut s = Sampler::new(p.clone());
            (0..50)
                .map(|_| s.sample(&mut logits.clone(), &[]))
                .collect()
        };
        assert_eq!(a, b);
        assert!(a.iter().all(|t| *t == 0 || *t == 1), "top-k = 2");
        assert!(a.contains(&0) && a.contains(&1));
        // min-p removes the long tail.
        let mut s = Sampler::new(SamplingParams {
            min_p: 0.5,
            top_k: 0,
            ..p.clone()
        });
        for _ in 0..50 {
            assert_ne!(s.sample(&mut [10.0, 0.0, 0.0], &[]), 1);
        }
        // top-p with a dominant token is nearly greedy.
        let mut s = Sampler::new(SamplingParams {
            top_p: 0.5,
            top_k: 0,
            ..p
        });
        for _ in 0..50 {
            assert_eq!(s.sample(&mut [10.0, 0.0, 0.0], &[]), 0);
        }
    }

    #[test]
    fn validation() {
        assert!(SamplingParams::default().validate().is_ok());
        let bad = SamplingParams {
            top_p: 0.0,
            ..Default::default()
        };
        assert!(bad.validate().is_err());
        let bad = SamplingParams {
            temperature: -1.0,
            ..Default::default()
        };
        assert!(bad.validate().is_err());
    }
}
