//! How many layers this machine can serve.
//!
//! A provider that tries to load more of a model than fits in its memory
//! either fails to start or swaps until it is useless. A model too large
//! for any one machine only works when every machine takes the part it can
//! hold, so `provide` sizes its layer count from the memory that is free:
//!
//! ```text
//! budget = memory_budget_mib, or 80% of the available RAM minus 512 MiB
//! layer  = largest block's weights + KV cache for RESERVED_SESSIONS
//!          sessions of n_ctx_max tokens
//! layers = budget / layer
//! ```
//!
//! Whatever the budget leaves after the weights also caps the engine's KV
//! cache, so sessions cannot push the machine into swap later.

use cs_models::Manifest;
use cs_models::manifest::block_index;

/// Sessions of full context whose KV cache is set aside per layer.
pub const RESERVED_SESSIONS: u64 = 2;
/// Share of the available memory a provider plans with.
const AVAILABLE_SHARE_PCT: u64 = 80;
/// Kept free for the node process, the engine's scratch buffers and the
/// operating system.
const HEADROOM_BYTES: u64 = 512 * 1024 * 1024;

/// What `fit` decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fit {
    /// Layers that fit (0 when not even one does).
    pub blocks: u32,
    /// Weights of one layer, bytes (the largest one).
    pub weights_per_block: u64,
    /// KV cache of one session of `n_ctx_max` tokens for one layer, bytes.
    pub kv_per_block_session: u64,
}

impl Fit {
    /// Memory left for KV caches when serving `blocks` layers out of
    /// `budget` bytes.
    pub fn kv_room(&self, budget: u64, blocks: u32) -> u64 {
        budget.saturating_sub(self.weights_per_block.saturating_mul(u64::from(blocks)))
    }
}

/// Weights of the largest block, bytes.
pub fn max_block_bytes(m: &Manifest) -> u64 {
    let mut per = vec![0u64; m.arch.n_layer as usize];
    for t in &m.tensors {
        if let Some(i) = block_index(&t.name)
            && let Some(slot) = per.get_mut(i as usize)
        {
            *slot = slot.saturating_add(t.size);
        }
    }
    per.into_iter().max().unwrap_or(0)
}

/// KV cache bytes of one layer for one session of `n_ctx` tokens: keys and
/// values, f16, `n_embd / n_head * n_head_kv` wide.
pub fn kv_bytes_per_block(m: &Manifest, n_ctx: u32) -> u64 {
    let a = &m.arch;
    let head_dim = u64::from(a.n_embd) / u64::from(a.n_head.max(1));
    let kv_width = head_dim * u64::from(a.n_head_kv.max(1));
    2 * 2 * kv_width * u64::from(n_ctx)
}

/// How many layers of `m` fit in `budget` bytes.
pub fn fit(m: &Manifest, n_ctx_max: u32, budget: u64) -> Fit {
    let weights_per_block = max_block_bytes(m);
    let kv_per_block_session = kv_bytes_per_block(m, n_ctx_max);
    let per = weights_per_block
        .saturating_add(kv_per_block_session.saturating_mul(RESERVED_SESSIONS))
        .max(1);
    let blocks = (budget / per).min(u64::from(m.arch.n_layer)) as u32;
    Fit {
        blocks,
        weights_per_block,
        kv_per_block_session,
    }
}

/// The memory budget to plan with: the configured one, or a share of what
/// the operating system reports as available. `None` when nothing is
/// configured and the system does not say.
pub fn memory_budget(configured_mib: Option<u64>) -> Option<u64> {
    if let Some(mib) = configured_mib {
        return Some(mib.saturating_mul(1024 * 1024));
    }
    let avail = available_memory()?;
    Some((avail / 100 * AVAILABLE_SHARE_PCT).saturating_sub(HEADROOM_BYTES))
}

/// Memory the operating system could give a new process without swapping,
/// bytes.
pub fn available_memory() -> Option<u64> {
    let mut sys = sysinfo::System::new();
    sys.refresh_memory();
    let avail = sys.available_memory();
    // Inside a container the cgroup limit is the real ceiling.
    let avail = match sys.cgroup_limits() {
        Some(c) if c.free_memory > 0 => avail.min(c.free_memory),
        _ => avail,
    };
    (avail > 0).then_some(avail)
}

/// Bytes as a short human-readable size.
pub fn human(bytes: u64) -> String {
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.1} GiB", b / GIB)
    } else {
        format!("{:.0} MiB", b / MIB)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cs_models::gguf::GgmlType;
    use cs_models::manifest::{ArchParams, ModelSource, TensorEntry};

    fn manifest(n_layer: u32, block_bytes: u64) -> Manifest {
        let mut tensors = vec![TensorEntry {
            name: "token_embd.weight".into(),
            ggml_type: GgmlType::F32,
            shape: vec![1],
            offset: 0,
            size: 999_999_999,
            blake3: [0; 32],
        }];
        for i in 0..n_layer {
            for (name, share) in [("attn_q.weight", 1), ("ffn_up.weight", 3)] {
                tensors.push(TensorEntry {
                    name: format!("blk.{i}.{name}"),
                    ggml_type: GgmlType::F32,
                    shape: vec![1],
                    offset: 0,
                    size: block_bytes / 4 * share,
                    blake3: [0; 32],
                });
            }
        }
        Manifest {
            name: "m".into(),
            arch: ArchParams {
                arch: "llama".into(),
                n_layer,
                n_embd: 4096,
                n_head: 32,
                n_head_kv: 8,
                n_ff: 14336,
                n_vocab: 32000,
                n_ctx_train: 8192,
            },
            source: ModelSource {
                url: String::new(),
                revision: String::new(),
            },
            file_size: 0,
            gguf_version: 3,
            alignment: 32,
            header_size: 0,
            header_blake3: [0; 32],
            tensors,
        }
    }

    const MIB: u64 = 1024 * 1024;

    #[test]
    fn counts_only_block_weights_and_kv() {
        let m = manifest(32, 160 * MIB);
        assert_eq!(max_block_bytes(&m), 160 * MIB);
        // head_dim 128, 8 KV heads: 1024 wide; K and V, 2 bytes each.
        assert_eq!(kv_bytes_per_block(&m, 4096), 2 * 2 * 1024 * 4096);
        assert_eq!(kv_bytes_per_block(&m, 4096), 16 * MIB);
    }

    #[test]
    fn fits_what_the_budget_allows() {
        let m = manifest(32, 160 * MIB);
        // 160 MiB of weights + 2 sessions * 16 MiB of KV = 192 MiB a layer.
        let f = fit(&m, 4096, 1920 * MIB);
        assert_eq!(f.blocks, 10);
        assert_eq!(f.kv_room(1920 * MIB, 10), 320 * MIB);
        // Just short of one more layer.
        assert_eq!(fit(&m, 4096, 2111 * MIB).blocks, 10);
        assert_eq!(fit(&m, 4096, 2112 * MIB).blocks, 11);
        // Never more than the model has, never negative.
        assert_eq!(fit(&m, 4096, u64::MAX).blocks, 32);
        assert_eq!(fit(&m, 4096, 100 * MIB).blocks, 0);
        assert_eq!(fit(&m, 4096, 0).blocks, 0);
    }

    #[test]
    fn configured_budget_wins_and_detection_reports_something() {
        assert_eq!(memory_budget(Some(1000)), Some(1000 * MIB));
        // On every supported system the OS reports available memory.
        let avail = available_memory();
        assert!(avail.is_some_and(|a| a > 0));
        let b = memory_budget(None);
        assert!(b.is_some_and(|b| b < avail.unwrap_or(0)));
    }

    #[test]
    fn sizes_are_readable() {
        assert_eq!(human(512 * MIB), "512 MiB");
        assert_eq!(human(3 * 1024 * MIB + 512 * MIB), "3.5 GiB");
    }
}
