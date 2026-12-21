//! Route planning: a chain of providers whose ranges cover `0..n_layer`.
//!
//! A hop may use any contiguous part of the range a provider serves, so
//! providers whose ranges overlap still form a chain: the planner decides
//! where one hands over to the next. Hand-overs happen only where some
//! provider's range starts or ends.
//!
//! The planner runs a beam search over those boundaries. A hop's cost is its
//! expected step latency from this node's own measurements (or, for unknown
//! peers, a default derived from the advertised throughput but never below
//! the median measured latency, so a throughput claim alone cannot win a
//! route) plus a fixed
//! per-hop overhead; reusing a network prefix already in the chain costs
//! extra, so chains spread across networks when they can. Distrusted and
//! excluded peers are never used.

use std::collections::HashSet;

use cs_net::{PeerId, RecordInfo};
use cs_proto::{LayerRange, ManifestId};

use crate::stats::LocalStats;

/// Planner weights.
#[derive(Debug, Clone)]
pub struct RouteConfig {
    /// Assumed latency for a peer never measured, ms (when it advertises no
    /// throughput).
    pub default_latency_ms: f64,
    /// Fixed cost per hop (a network round trip), ms.
    pub hop_overhead_ms: f64,
    /// Extra cost for a hop whose network prefix is already in the chain, ms.
    pub same_prefix_penalty_ms: f64,
    /// Extra cost for a provider advertising no free sessions, ms.
    pub full_penalty_ms: f64,
    /// Partial chains kept per boundary.
    pub beam: usize,
}

impl Default for RouteConfig {
    fn default() -> Self {
        Self {
            default_latency_ms: 200.0,
            hop_overhead_ms: 30.0,
            same_prefix_penalty_ms: 150.0,
            full_penalty_ms: 500.0,
            beam: 8,
        }
    }
}

/// What a route must satisfy.
#[derive(Debug, Clone)]
pub struct RouteRequest<'a> {
    /// Model.
    pub manifest_id: ManifestId,
    /// Layers in the model.
    pub n_layer: u32,
    /// Context each session needs.
    pub n_ctx: u32,
    /// Peers not to use.
    pub exclude: &'a HashSet<PeerId>,
}

/// Least latency assumed for a peer this node has not measured: the median
/// of the measured peers among `records`, or `default_latency_ms` when none
/// was measured yet. Advertised throughput is a claim, so it can make an
/// unknown peer look slower than this, never faster; otherwise a fresh
/// identity claiming the maximum would win every route.
pub fn unknown_floor_ms(records: &[RecordInfo], stats: &LocalStats, cfg: &RouteConfig) -> f64 {
    let mut seen = HashSet::new();
    let mut v: Vec<f64> = records
        .iter()
        .filter(|r| seen.insert(r.peer_id))
        .filter_map(|r| stats.get(&r.peer_id).latency_ewma_ms)
        .filter(|x| x.is_finite() && *x >= 0.0)
        .collect();
    if v.is_empty() {
        return cfg.default_latency_ms;
    }
    v.sort_by(f64::total_cmp);
    let m = v.len() / 2;
    if v.len() % 2 == 1 {
        v[m]
    } else {
        (v[m - 1] + v[m]) / 2.0
    }
}

/// Cost of one hop. `unknown_floor` comes from [`unknown_floor_ms`].
pub fn hop_cost(r: &RecordInfo, stats: &LocalStats, cfg: &RouteConfig, unknown_floor: f64) -> f64 {
    let claimed = if r.record.throughput_tps > 0.0 {
        (1000.0 / f64::from(r.record.throughput_tps)).min(10_000.0)
    } else {
        cfg.default_latency_ms
    };
    let default = claimed.max(unknown_floor);
    let mut c = stats.get(&r.peer_id).expected_ms(default) + cfg.hop_overhead_ms;
    if r.record.free_sessions == 0 {
        c += cfg.full_penalty_ms;
    }
    c
}

/// Whether a record can be used at all.
pub fn usable(r: &RecordInfo, req: &RouteRequest<'_>, stats: &LocalStats) -> bool {
    r.record.manifest_id == req.manifest_id
        && r.record.layers.end() <= req.n_layer
        && r.record.n_ctx_max >= req.n_ctx
        && !req.exclude.contains(&r.peer_id)
        && !stats.is_distrusted(&r.peer_id)
}

/// One hop of a planned route: a provider and the layers it runs for this
/// route, which lie inside the range it serves.
#[derive(Debug, Clone)]
pub struct PlannedHop {
    /// The provider.
    pub info: RecordInfo,
    /// Layers this hop runs.
    pub layers: LayerRange,
}

#[derive(Clone)]
struct Partial {
    cost: f64,
    hops: Vec<(usize, u32)>,
    prefixes: HashSet<String>,
    peers: HashSet<PeerId>,
}

/// The cheapest chain, or `None` if no chain covers every layer.
pub fn plan(
    records: &[RecordInfo],
    req: &RouteRequest<'_>,
    stats: &LocalStats,
    cfg: &RouteConfig,
) -> Option<Vec<PlannedHop>> {
    let n = req.n_layer as usize;
    if n == 0 {
        return None;
    }
    let floor = unknown_floor_ms(records, stats, cfg);
    let cand: Vec<(usize, f64)> = records
        .iter()
        .enumerate()
        .filter(|(_, r)| usable(r, req, stats))
        .map(|(i, r)| (i, hop_cost(r, stats, cfg, floor)))
        .collect();
    // Layers where a hop may start or end.
    let mut bound = vec![false; n + 1];
    bound[0] = true;
    bound[n] = true;
    for (i, _) in &cand {
        let l = &records[*i].record.layers;
        bound[l.start() as usize] = true;
        bound[l.end() as usize] = true;
    }
    let mut beams: Vec<Vec<Partial>> = vec![Vec::new(); n + 1];
    beams[0].push(Partial {
        cost: 0.0,
        hops: Vec::new(),
        prefixes: HashSet::new(),
        peers: HashSet::new(),
    });
    for b in 0..n {
        let here = std::mem::take(&mut beams[b]);
        if here.is_empty() {
            continue;
        }
        for p in &here {
            for (i, c) in &cand {
                let r = &records[*i];
                let (start, end) = (
                    r.record.layers.start() as usize,
                    r.record.layers.end() as usize,
                );
                if start > b || end <= b {
                    continue;
                }
                let mut cost = p.cost + c;
                if let Some(pre) = &r.ip_prefix
                    && p.prefixes.contains(pre)
                {
                    cost += cfg.same_prefix_penalty_ms;
                }
                if p.peers.contains(&r.peer_id) {
                    // Same peer twice: allowed (it may run two engines) but
                    // gives no diversity.
                    cost += cfg.same_prefix_penalty_ms;
                }
                for e in (b + 1..=end).filter(|e| bound[*e]) {
                    let mut np = p.clone();
                    np.cost = cost;
                    np.hops.push((*i, e as u32));
                    if let Some(pre) = &r.ip_prefix {
                        np.prefixes.insert(pre.clone());
                    }
                    np.peers.insert(r.peer_id);
                    let slot = &mut beams[e];
                    slot.push(np);
                    slot.sort_by(|a, b| a.cost.total_cmp(&b.cost));
                    slot.truncate(cfg.beam.max(1));
                }
            }
        }
    }
    let best = beams[n].first()?;
    let mut start = 0u32;
    let mut out = Vec::with_capacity(best.hops.len());
    for (i, end) in &best.hops {
        out.push(PlannedHop {
            info: records[*i].clone(),
            layers: LayerRange::new(start, *end)?,
        });
        start = *end;
    }
    Some(out)
}

/// The best replacement for one hop: another peer whose range contains
/// `layers`, not excluded.
pub fn replacement(
    records: &[RecordInfo],
    layers: LayerRange,
    current: &PeerId,
    req: &RouteRequest<'_>,
    stats: &LocalStats,
    cfg: &RouteConfig,
) -> Option<RecordInfo> {
    let floor = unknown_floor_ms(records, stats, cfg);
    records
        .iter()
        .filter(|r| {
            r.record.layers.covers(&layers) && r.peer_id != *current && usable(r, req, stats)
        })
        .min_by(|a, b| hop_cost(a, stats, cfg, floor).total_cmp(&hop_cost(b, stats, cfg, floor)))
        .cloned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use cs_proto::announce::ProviderRecord;
    use cs_proto::{Backend, LayerRange, PeerKey, SwarmId};

    fn info(a: u32, b: u32, prefix: &str) -> RecordInfo {
        RecordInfo {
            record: ProviderRecord {
                swarm_id: SwarmId([0; 32]),
                peer: PeerKey([0; 32]),
                manifest_id: ManifestId([1; 32]),
                layers: LayerRange::new(a, b).unwrap(),
                backend: Backend::Cpu,
                throughput_tps: 0.0,
                free_sessions: 1,
                max_sessions: 1,
                n_ctx_max: 1024,
                issued_at: 0,
                expires_at: 1,
                seq: 0,
            },
            peer_id: PeerId::random(),
            ip_prefix: Some(prefix.into()),
        }
    }

    fn req(ex: &HashSet<PeerId>) -> RouteRequest<'_> {
        RouteRequest {
            manifest_id: ManifestId([1; 32]),
            n_layer: 8,
            n_ctx: 512,
            exclude: ex,
        }
    }

    fn ranges(v: &[PlannedHop]) -> Vec<(u32, u32)> {
        v.iter()
            .map(|h| (h.layers.start(), h.layers.end()))
            .collect()
    }

    #[test]
    fn prefers_fewer_hops_and_fast_peers() {
        let ex = HashSet::new();
        let s = LocalStats::in_memory();
        let recs = vec![info(0, 4, "a"), info(4, 8, "b"), info(0, 8, "c")];
        assert_eq!(
            ranges(&plan(&recs, &req(&ex), &s, &RouteConfig::default()).unwrap()),
            vec![(0, 8)]
        );
        // The whole-model provider turns out slow; the others were fast.
        for _ in 0..5 {
            s.success(&recs[2].peer_id, 2000.0);
            s.success(&recs[0].peer_id, 50.0);
            s.success(&recs[1].peer_id, 50.0);
        }
        assert_eq!(
            ranges(&plan(&recs, &req(&ex), &s, &RouteConfig::default()).unwrap()),
            vec![(0, 4), (4, 8)]
        );
    }

    #[test]
    fn no_gap_no_route_and_exclusions() {
        let s = LocalStats::in_memory();
        let recs = vec![info(0, 4, "a"), info(5, 8, "b")];
        let ex = HashSet::new();
        assert!(plan(&recs, &req(&ex), &s, &RouteConfig::default()).is_none());
        let recs = vec![info(0, 4, "a"), info(4, 8, "b"), info(4, 8, "c")];
        let mut ex = HashSet::new();
        ex.insert(recs[1].peer_id);
        let p = plan(&recs, &req(&ex), &s, &RouteConfig::default()).unwrap();
        assert_eq!(p[1].info.peer_id, recs[2].peer_id);
        s.distrust(&recs[2].peer_id);
        assert!(plan(&recs, &req(&ex), &s, &RouteConfig::default()).is_none());
        // Context too large for the providers.
        let ex = HashSet::new();
        let mut r = req(&ex);
        r.n_ctx = 4096;
        assert!(plan(&recs, &r, &LocalStats::in_memory(), &RouteConfig::default()).is_none());
    }

    #[test]
    fn spreads_over_prefixes() {
        let ex = HashSet::new();
        let s = LocalStats::in_memory();
        let recs = vec![info(0, 4, "a"), info(4, 8, "a"), info(4, 8, "b")];
        let p = plan(&recs, &req(&ex), &s, &RouteConfig::default()).unwrap();
        assert_eq!(p[1].info.ip_prefix.as_deref(), Some("b"));
    }

    #[test]
    fn claimed_throughput_cannot_beat_measured_peers() {
        let ex = HashSet::new();
        let s = LocalStats::in_memory();
        let cfg = RouteConfig::default();
        let mut recs = vec![info(0, 8, "a"), info(0, 8, "b"), info(0, 8, "c")];
        // A fresh identity claims the maximum throughput.
        recs[2].record.throughput_tps = 1e7;
        // Nothing measured yet: the claim is clamped to the fixed floor.
        let floor = unknown_floor_ms(&recs, &s, &cfg);
        assert_eq!(floor, cfg.default_latency_ms);
        assert!(hop_cost(&recs[2], &s, &cfg, floor) >= cfg.default_latency_ms);
        // Two peers measured at 80 ms and 120 ms: the unknown one costs at
        // least their median and loses to the faster measured peer.
        for _ in 0..5 {
            s.success(&recs[0].peer_id, 80.0);
            s.success(&recs[1].peer_id, 120.0);
        }
        let floor = unknown_floor_ms(&recs, &s, &cfg);
        assert!((floor - 100.0).abs() < 1e-6);
        let p = plan(&recs, &req(&ex), &s, &cfg).unwrap();
        assert_eq!(p[0].info.peer_id, recs[0].peer_id);
        let r = replacement(
            &recs,
            recs[1].record.layers,
            &recs[1].peer_id,
            &req(&ex),
            &s,
            &cfg,
        )
        .unwrap();
        assert_eq!(r.peer_id, recs[0].peer_id);
    }

    #[test]
    fn replacement_same_range() {
        let ex = HashSet::new();
        let s = LocalStats::in_memory();
        let recs = vec![info(0, 4, "a"), info(0, 4, "b"), info(4, 8, "c")];
        let r = replacement(
            &recs,
            recs[0].record.layers,
            &recs[0].peer_id,
            &req(&ex),
            &s,
            &RouteConfig::default(),
        )
        .unwrap();
        assert_eq!(r.peer_id, recs[1].peer_id);
    }

    #[test]
    fn replacement_may_serve_a_wider_range() {
        let ex = HashSet::new();
        let s = LocalStats::in_memory();
        let recs = vec![info(2, 4, "a"), info(0, 8, "b"), info(3, 8, "c")];
        let r = replacement(
            &recs,
            recs[0].record.layers,
            &recs[0].peer_id,
            &req(&ex),
            &s,
            &RouteConfig::default(),
        )
        .unwrap();
        assert_eq!(r.peer_id, recs[1].peer_id);
    }

    #[test]
    fn overlapping_ranges_form_a_chain() {
        let ex = HashSet::new();
        let s = LocalStats::in_memory();
        let cfg = RouteConfig::default();
        // No two of these abut, but together they cover 0..8.
        let recs = vec![info(0, 5, "a"), info(3, 8, "b")];
        let p = plan(&recs, &req(&ex), &s, &cfg).unwrap();
        assert_eq!(p.len(), 2);
        assert_eq!(p[0].layers.start(), 0);
        assert_eq!(p[0].layers.end(), p[1].layers.start());
        assert_eq!(p[1].layers.end(), 8);
        for h in &p {
            assert!(h.info.record.layers.covers(&h.layers));
        }
        // Three staggered providers; the middle one is needed.
        let recs = vec![info(0, 3, "a"), info(2, 6, "b"), info(5, 8, "c")];
        let p = plan(&recs, &req(&ex), &s, &cfg).unwrap();
        assert_eq!(p.len(), 3);
        assert_eq!(p[0].layers.start(), 0);
        assert_eq!(p[2].layers.end(), 8);
        for w in p.windows(2) {
            assert_eq!(w[0].layers.end(), w[1].layers.start());
        }
        // A real gap is still no route.
        let recs = vec![info(0, 3, "a"), info(4, 8, "b")];
        assert!(plan(&recs, &req(&ex), &s, &cfg).is_none());
        // A slow peer in the middle is routed around when the others overlap.
        let recs = vec![info(0, 5, "a"), info(2, 6, "b"), info(4, 8, "c")];
        let p = plan(&recs, &req(&ex), &s, &cfg).unwrap();
        assert_eq!(p.len(), 2);
        assert_eq!(p[0].info.peer_id, recs[0].peer_id);
        assert_eq!(p[1].info.peer_id, recs[2].peer_id);
    }
}
