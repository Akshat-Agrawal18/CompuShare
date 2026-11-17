//! Choosing which layers a new provider serves.
//!
//! A session may cover any contiguous part of the range a provider serves
//! (see [`crate::route`]), so a window does not have to line up with the
//! ranges already served: any set of windows that together cover the model
//! forms a route. Placement picks the least-covered window. Among equally
//! covered windows it prefers one that starts where an existing range ends
//! (or at layer 0), which keeps routes short, then the lowest start.

use cs_proto::LayerRange;
use cs_proto::announce::ProviderRecord;

/// Pick a range of `blocks` layers (clamped to `1..=n_layer`) for a model
/// with `n_layer` layers, given what others already serve.
pub fn choose_range(n_layer: u32, blocks: u32, records: &[ProviderRecord]) -> Option<LayerRange> {
    if n_layer == 0 {
        return None;
    }
    let blocks = blocks.clamp(1, n_layer);
    let mut cover = vec![0u64; n_layer as usize];
    for r in records {
        for l in r.layers.start()..r.layers.end().min(n_layer) {
            cover[l as usize] += 1;
        }
    }
    let last_start = n_layer - blocks;
    let aligned = |s: u32| s == 0 || records.iter().any(|r| r.layers.end() == s);
    // Score: (max coverage in window, total coverage, not aligned, start):
    // lower wins, so uncovered layers are filled first.
    (0..=last_start)
        .map(|s| {
            let w = &cover[s as usize..(s + blocks) as usize];
            let max = w.iter().copied().max().unwrap_or(0);
            let sum: u64 = w.iter().sum();
            ((max, sum, !aligned(s), s), s)
        })
        .min_by_key(|(score, _)| *score)
        .and_then(|(_, s)| LayerRange::new(s, s + blocks))
}

#[cfg(test)]
mod tests {
    use super::*;
    use cs_proto::{Backend, ManifestId, PeerKey, SwarmId};

    fn rec(a: u32, b: u32) -> ProviderRecord {
        ProviderRecord {
            swarm_id: SwarmId([0; 32]),
            peer: PeerKey([0; 32]),
            manifest_id: ManifestId([0; 32]),
            layers: LayerRange::new(a, b).unwrap(),
            backend: Backend::Cpu,
            throughput_tps: 1.0,
            free_sessions: 1,
            max_sessions: 1,
            n_ctx_max: 1,
            issued_at: 0,
            expires_at: 1,
            seq: 0,
        }
    }

    fn r(a: u32, b: u32) -> Option<LayerRange> {
        LayerRange::new(a, b)
    }

    #[test]
    fn empty_network_starts_at_zero() {
        assert_eq!(choose_range(32, 8, &[]), r(0, 8));
        assert_eq!(choose_range(4, 10, &[]), r(0, 4));
        assert_eq!(choose_range(0, 1, &[]), None);
    }

    #[test]
    fn fills_gaps_aligned_to_existing_boundaries() {
        assert_eq!(choose_range(32, 8, &[rec(0, 8)]), r(8, 16));
        assert_eq!(
            choose_range(32, 8, &[rec(0, 8), rec(8, 16), rec(16, 24)]),
            r(24, 32)
        );
        // A gap in the middle.
        assert_eq!(choose_range(32, 8, &[rec(0, 8), rec(16, 32)]), r(8, 16));
        // Everything covered once: add redundancy where coverage is lowest.
        let full = [rec(0, 16), rec(16, 32), rec(0, 16)];
        assert_eq!(choose_range(32, 16, &full), r(16, 32));
    }

    #[test]
    fn machines_of_different_sizes_cover_the_model() {
        // Three machines that fit 14, 12 and 10 layers of a 32-layer model
        // join one after the other. Their windows need not line up: the
        // last one covers what is left and overlaps its neighbour.
        let a = choose_range(32, 14, &[]).unwrap();
        assert_eq!(Some(a), r(0, 14));
        let b = choose_range(32, 12, &[rec(0, 14)]).unwrap();
        assert_eq!(Some(b), r(14, 26));
        let c = choose_range(32, 10, &[rec(0, 14), rec(14, 26)]).unwrap();
        assert_eq!(Some(c), r(22, 32));
        // A fourth adds a second copy where there is only one.
        let d = choose_range(32, 8, &[rec(0, 14), rec(14, 26), rec(22, 32)]).unwrap();
        assert_eq!(Some(d), r(0, 8));
    }

    #[test]
    fn a_gap_narrower_than_the_window_is_covered() {
        // 10..14 is uncovered and the newcomer serves 8 layers: any window
        // over the gap has the same worst coverage, so the least total
        // overlap wins, never a window that leaves the gap open.
        let got = choose_range(32, 8, &[rec(0, 10), rec(14, 32)]).unwrap();
        assert!(got.start() <= 10 && got.end() >= 14, "{got:?}");
    }
}
