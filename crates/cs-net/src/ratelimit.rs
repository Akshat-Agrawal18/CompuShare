//! Per-peer token buckets.

use std::collections::HashMap;
use std::hash::Hash;
use std::time::Instant;

/// Rate and burst for one bucket.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rate {
    /// Tokens added per second.
    pub per_sec: f64,
    /// Bucket capacity.
    pub burst: f64,
}

impl Rate {
    /// A rate of `per_sec` with a burst of `burst`.
    pub const fn new(per_sec: f64, burst: f64) -> Self {
        Self { per_sec, burst }
    }
}

#[derive(Debug, Clone, Copy)]
struct Bucket {
    tokens: f64,
    last: Instant,
}

/// Token buckets keyed by `K` (e.g. `(PeerId, protocol)`).
#[derive(Debug)]
pub struct RateLimiter<K> {
    buckets: HashMap<K, Bucket>,
    max_keys: usize,
}

impl<K: Hash + Eq + Clone> RateLimiter<K> {
    /// A limiter tracking at most `max_keys` buckets (older ones are dropped
    /// when full, which only ever makes the limiter more permissive for
    /// those keys, never less).
    pub fn new(max_keys: usize) -> Self {
        Self {
            buckets: HashMap::new(),
            max_keys: max_keys.max(1),
        }
    }

    /// Take one token for `key` at `now`. Returns false when the bucket is
    /// empty.
    pub fn check(&mut self, key: &K, rate: Rate, now: Instant) -> bool {
        if !self.buckets.contains_key(key) && self.buckets.len() >= self.max_keys {
            self.evict_oldest();
        }
        let b = self.buckets.entry(key.clone()).or_insert(Bucket {
            tokens: rate.burst,
            last: now,
        });
        let dt = now.saturating_duration_since(b.last).as_secs_f64();
        b.tokens = (b.tokens + dt * rate.per_sec).min(rate.burst);
        b.last = now;
        if b.tokens >= 1.0 {
            b.tokens -= 1.0;
            true
        } else {
            false
        }
    }

    /// Drop every bucket whose key matches.
    pub fn forget(&mut self, pred: impl Fn(&K) -> bool) {
        self.buckets.retain(|k, _| !pred(k));
    }

    fn evict_oldest(&mut self) {
        if let Some(k) = self
            .buckets
            .iter()
            .min_by_key(|(_, b)| b.last)
            .map(|(k, _)| k.clone())
        {
            self.buckets.remove(&k);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn burst_then_refill() {
        let mut rl = RateLimiter::new(10);
        let r = Rate::new(2.0, 3.0);
        let t0 = Instant::now();
        assert!(rl.check(&1, r, t0));
        assert!(rl.check(&1, r, t0));
        assert!(rl.check(&1, r, t0));
        assert!(!rl.check(&1, r, t0));
        // Other keys are independent.
        assert!(rl.check(&2, r, t0));
        // 0.5 s at 2/s refills one token.
        assert!(rl.check(&1, r, t0 + Duration::from_millis(500)));
        assert!(!rl.check(&1, r, t0 + Duration::from_millis(500)));
    }

    #[test]
    fn bounded_key_count() {
        let mut rl = RateLimiter::new(2);
        let r = Rate::new(1.0, 1.0);
        let t = Instant::now();
        for k in 0..100 {
            rl.check(&k, r, t);
        }
        assert!(rl.buckets.len() <= 2);
        rl.forget(|_| true);
        assert!(rl.buckets.is_empty());
    }
}
