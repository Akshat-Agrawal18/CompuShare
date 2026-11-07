//! First-hand observations about peers, kept by each consumer.
//!
//! Nothing here is ever sent to or accepted from other peers. The file is
//! JSON, written atomically (temporary file, fsync, rename) with mode 0600.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use cs_net::PeerId;
use serde::{Deserialize, Serialize};

/// Smoothing factor for latency.
const EWMA_ALPHA: f64 = 0.2;
/// Largest stats file read.
const MAX_STATS_FILE: u64 = 16 * 1024 * 1024;
/// Most peers remembered.
const MAX_PEERS: usize = 10_000;

/// What this node has seen of one peer.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct PeerStats {
    /// Smoothed latency of a forward step, ms.
    pub latency_ewma_ms: Option<f64>,
    /// Successful forward steps.
    pub successes: u64,
    /// Errors and timeouts.
    pub failures: u64,
    /// Audits this peer passed.
    pub audits_passed: u64,
    /// Audits where this peer's output disagreed with another provider's.
    pub audit_mismatches: u64,
    /// Never route to this peer again (lost `DISTRUST_AFTER_LOSSES`
    /// tiebreak-confirmed audits).
    pub distrusted: bool,
    /// Unix seconds of the last observation.
    pub last_seen: u64,
}

impl PeerStats {
    /// Higher is more trustworthy. Used to decide which side of a failed
    /// audit to drop.
    pub fn trust(&self) -> f64 {
        let ok = (self.successes + 10 * self.audits_passed) as f64;
        let bad = (self.failures + 50 * self.audit_mismatches) as f64;
        (ok + 1.0).ln() - 2.0 * (bad + 1.0).ln()
    }

    /// Expected step latency in ms, falling back to `default_ms`.
    pub fn expected_ms(&self, default_ms: f64) -> f64 {
        let base = self.latency_ewma_ms.unwrap_or(default_ms);
        // Penalise unreliable peers by their failure ratio.
        let total = (self.successes + self.failures) as f64;
        let fail_ratio = if total > 0.0 {
            self.failures as f64 / total
        } else {
            0.0
        };
        base * (1.0 + 4.0 * fail_ratio)
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct StatsFile {
    version: u32,
    peers: HashMap<String, PeerStats>,
}

/// Per-peer stats with optional persistence.
#[derive(Debug)]
pub struct LocalStats {
    path: Option<PathBuf>,
    peers: Mutex<HashMap<PeerId, PeerStats>>,
    /// Unresolved audit disagreements per peer, this process only (never
    /// saved): one disagreement without a tiebreak proves nothing about
    /// which side was wrong.
    strikes: Mutex<HashMap<PeerId, u32>>,
}

/// Unresolved audit strikes after which a peer is not routed to again for
/// the life of this process.
pub const STRIKE_LIMIT: u32 = 3;
/// Tiebreak-confirmed audit losses after which a peer is distrusted for
/// good.
pub const DISTRUST_AFTER_LOSSES: u64 = 3;

impl LocalStats {
    /// In-memory only.
    pub fn in_memory() -> Self {
        Self {
            path: None,
            peers: Mutex::new(HashMap::new()),
            strikes: Mutex::new(HashMap::new()),
        }
    }

    /// Load from `path` (missing file = empty). A corrupt file is moved
    /// aside rather than trusted or deleted.
    pub fn load(path: impl Into<PathBuf>) -> std::io::Result<Self> {
        let path = path.into();
        let mut peers = HashMap::new();
        match std::fs::File::open(&path) {
            Ok(f) => {
                use std::io::Read;
                let mut s = String::new();
                f.take(MAX_STATS_FILE).read_to_string(&mut s)?;
                match serde_json::from_str::<StatsFile>(&s) {
                    Ok(sf) => {
                        for (k, v) in sf.peers {
                            if let Ok(p) = k.parse::<PeerId>() {
                                peers.insert(p, v);
                            }
                        }
                    }
                    Err(e) => {
                        tracing::warn!(path = %path.display(), error = %e, "peer stats unreadable; starting fresh");
                        let _ = std::fs::rename(&path, path.with_extension("corrupt"));
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        Ok(Self {
            path: Some(path),
            peers: Mutex::new(peers),
            strikes: Mutex::new(HashMap::new()),
        })
    }

    fn with<R>(&self, f: impl FnOnce(&mut HashMap<PeerId, PeerStats>) -> R) -> R {
        match self.peers.lock() {
            Ok(mut g) => f(&mut g),
            Err(p) => f(&mut p.into_inner()),
        }
    }

    fn update(&self, peer: &PeerId, f: impl FnOnce(&mut PeerStats)) {
        self.with(|m| {
            if !m.contains_key(peer) && m.len() >= MAX_PEERS {
                // Forget the least recently seen peer that is not distrusted.
                if let Some(k) = m
                    .iter()
                    .filter(|(_, s)| !s.distrusted)
                    .min_by_key(|(_, s)| s.last_seen)
                    .map(|(k, _)| *k)
                {
                    m.remove(&k);
                }
            }
            let s = m.entry(*peer).or_default();
            f(s);
            s.last_seen = cs_net::unix_now();
        });
    }

    /// A copy of one peer's stats.
    pub fn get(&self, peer: &PeerId) -> PeerStats {
        self.with(|m| m.get(peer).cloned().unwrap_or_default())
    }

    /// A copy of everything.
    pub fn snapshot(&self) -> HashMap<PeerId, PeerStats> {
        self.with(|m| m.clone())
    }

    /// A successful step that took `ms`.
    pub fn success(&self, peer: &PeerId, ms: f64) {
        self.update(peer, |s| {
            s.successes += 1;
            s.latency_ewma_ms = Some(match s.latency_ewma_ms {
                Some(old) => old * (1.0 - EWMA_ALPHA) + ms * EWMA_ALPHA,
                None => ms,
            });
        });
    }

    /// An error or timeout.
    pub fn failure(&self, peer: &PeerId) {
        self.update(peer, |s| s.failures += 1);
    }

    /// An audit this peer passed.
    pub fn audit_passed(&self, peer: &PeerId) {
        self.update(peer, |s| s.audits_passed += 1);
    }

    /// An audit mismatch involving this peer.
    pub fn audit_mismatch(&self, peer: &PeerId) {
        self.update(peer, |s| s.audit_mismatches += 1);
    }

    /// Stop routing to this peer.
    pub fn distrust(&self, peer: &PeerId) {
        self.update(peer, |s| s.distrusted = true);
    }

    /// Whether the peer is distrusted, for good or (after
    /// [`STRIKE_LIMIT`] unresolved strikes) for this process.
    pub fn is_distrusted(&self, peer: &PeerId) -> bool {
        self.with(|m| m.get(peer).is_some_and(|s| s.distrusted))
            || self.strikes(peer) >= STRIKE_LIMIT
    }

    /// An audit disagreement that no tiebreak resolved. Kept in memory
    /// only.
    pub fn strike(&self, peer: &PeerId) {
        let mut g = match self.strikes.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if !g.contains_key(peer) && g.len() >= MAX_PEERS {
            g.clear();
        }
        *g.entry(*peer).or_insert(0) += 1;
    }

    /// Unresolved strikes recorded for the peer in this process.
    pub fn strikes(&self, peer: &PeerId) -> u32 {
        match self.strikes.lock() {
            Ok(g) => g.get(peer).copied().unwrap_or(0),
            Err(p) => p.into_inner().get(peer).copied().unwrap_or(0),
        }
    }

    /// A tiebreak-confirmed audit loss: counted (and saved); the peer is
    /// distrusted for good only after [`DISTRUST_AFTER_LOSSES`] of them.
    pub fn audit_lost(&self, peer: &PeerId) {
        self.update(peer, |s| {
            s.audit_mismatches += 1;
            if s.audit_mismatches >= DISTRUST_AFTER_LOSSES {
                s.distrusted = true;
            }
        });
    }

    /// Write the file atomically (no-op for in-memory stats).
    pub fn save(&self) -> std::io::Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let sf = StatsFile {
            version: 1,
            peers: self.with(|m| m.iter().map(|(k, v)| (k.to_string(), v.clone())).collect()),
        };
        let json = serde_json::to_vec_pretty(&sf).map_err(std::io::Error::other)?;
        write_atomic(path, &json, true)
    }
}

/// Write `data` to `path` atomically: a temporary file in the same
/// directory, fsync, rename over the target, fsync the directory. With
/// `private`, the file is created owner-only (mode 0600 on Unix, a
/// protected user + `SYSTEM` DACL on Windows).
pub fn write_atomic(path: &Path, data: &[u8], private: bool) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(dir)?;
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let tag = crate::random_bytes::<6>().map_err(|e| std::io::Error::other(e.to_string()))?;
    let tmp = dir.join(format!(
        ".{name}.tmp.{}",
        tag.iter().map(|b| format!("{b:02x}")).collect::<String>()
    ));
    let res = (|| {
        // Private files get mode 0600 on Unix and a protected owner-only
        // DACL on Windows; the rename keeps either.
        let mut f = if private {
            cs_identity::create_new_private(&tmp)?
        } else {
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)?
        };
        f.write_all(data)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, path)?;
        #[cfg(unix)]
        if let Ok(d) = std::fs::File::open(dir) {
            let _ = d.sync_all();
        }
        Ok(())
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ewma_failures_and_persistence() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("stats.json");
        let s = LocalStats::load(&p).unwrap();
        let a = PeerId::random();
        s.success(&a, 100.0);
        s.success(&a, 200.0);
        assert!((s.get(&a).latency_ewma_ms.unwrap() - 120.0).abs() < 1e-9);
        s.failure(&a);
        assert!(s.get(&a).expected_ms(50.0) > 120.0);
        s.audit_mismatch(&a);
        s.distrust(&a);
        s.save().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let s2 = LocalStats::load(&p).unwrap();
        assert!(s2.is_distrusted(&a));
        assert_eq!(s2.get(&a).successes, 2);
    }

    #[test]
    fn corrupt_file_moved_aside() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("stats.json");
        std::fs::write(&p, b"{not json").unwrap();
        let s = LocalStats::load(&p).unwrap();
        assert!(s.snapshot().is_empty());
        assert!(dir.path().join("stats.corrupt").exists());
    }

    #[test]
    fn trust_orders_peers() {
        let good = PeerStats {
            successes: 100,
            audits_passed: 3,
            ..Default::default()
        };
        let bad = PeerStats {
            successes: 100,
            audit_mismatches: 1,
            ..Default::default()
        };
        assert!(good.trust() > bad.trust());
    }
}
