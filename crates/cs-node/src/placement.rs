//! Choosing which layers a new provider serves.
//!
//! Sessions must name exactly the range a provider serves (the engine runs
//! every loaded block), so a chain can only use providers whose ranges abut.
//! Placement therefore only considers windows that start at layer 0 or at an
//! existing range's end, or end at an existing range's start (plus every
//! window when nothing is served yet), and picks the least-covered one.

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
    let mut candidates: Vec<u32> = vec![0, last_start];
    for r in records {
        candidates.push(r.layers.end());
        candidates.push(r.layers.start().saturating_sub(blocks));
        if r.layers.start() >= blocks {
            candidates.push(r.layers.start() - blocks);
        }
    }
    candidates.retain(|s| *s <= last_start);
    candidates.sort_unstable();
    candidates.dedup();
    // Score: (max coverage in window, total coverage, start) — lower wins, so
    // uncovered layers are filled first and ties go to the lowest start.
    candidates
        .into_iter()
        .map(|s| {
            let w = &cover[s as usize..(s + blocks) as usize];
            let max = w.iter().copied().max().unwrap_or(0);
            let sum: u64 = w.iter().sum();
            ((max, sum, s), s)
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
}
