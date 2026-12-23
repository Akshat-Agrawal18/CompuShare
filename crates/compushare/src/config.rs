//! Paths and the TOML configuration file.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

/// Where everything lives.
#[derive(Debug, Clone)]
pub struct Paths {
    /// Configuration directory (config, keys, swarm credentials).
    pub config_dir: PathBuf,
    /// Data directory (models, stats, runtime files).
    pub data_dir: PathBuf,
}

impl Paths {
    /// `home` (from `--home` / `COMPUSHARE_HOME`) puts everything under one
    /// directory; otherwise the OS conventions via `directories`.
    pub fn resolve(home: Option<&Path>) -> Result<Self> {
        if let Some(h) = home {
            return Ok(Self {
                config_dir: h.join("config"),
                data_dir: h.join("data"),
            });
        }
        let d = directories::ProjectDirs::from("org", "CompuShare", "compushare")
            .context("cannot determine the home directory; pass --home")?;
        Ok(Self {
            config_dir: d.config_dir().to_path_buf(),
            data_dir: d.data_dir().to_path_buf(),
        })
    }

    /// `config.toml`.
    pub fn config_file(&self) -> PathBuf {
        self.config_dir.join("config.toml")
    }
    /// Node key.
    pub fn node_key(&self) -> PathBuf {
        self.config_dir.join("node.key")
    }
    /// Local API bearer token.
    pub fn api_token(&self) -> PathBuf {
        self.config_dir.join("api.token")
    }
    /// Manifest publisher key.
    pub fn publisher_key(&self) -> PathBuf {
        self.config_dir.join("publisher.key")
    }
    /// Trusted manifest publishers.
    pub fn keyring(&self) -> PathBuf {
        self.config_dir.join("publishers.txt")
    }
    /// Swarm credentials directory.
    pub fn swarm_dir(&self) -> PathBuf {
        self.config_dir.join("swarm")
    }
    /// This node's invite (anchor, certificate, PSK, bootstrap).
    pub fn membership(&self) -> PathBuf {
        self.swarm_dir().join("membership.invite")
    }
    /// Swarm authority key (admins only).
    pub fn authority_key(&self) -> PathBuf {
        self.swarm_dir().join("authority.key")
    }
    /// Admin bookkeeping.
    pub fn admin_state(&self) -> PathBuf {
        self.swarm_dir().join("admin.json")
    }
    /// Newest signed revocation list.
    pub fn revocations(&self) -> PathBuf {
        self.swarm_dir().join("revocations.bin")
    }
    /// Model store.
    pub fn models(&self) -> PathBuf {
        self.data_dir.join("models")
    }
    /// Peer stats.
    pub fn peer_stats(&self) -> PathBuf {
        self.data_dir.join("peer_stats.json")
    }
    /// Addresses the running node listens on (one per line).
    pub fn addrs_file(&self) -> PathBuf {
        self.data_dir.join("run").join("addrs")
    }
}

/// Network settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NetSection {
    /// Listen multiaddrs.
    pub listen: Vec<String>,
    /// Extra bootstrap peers (`/.../p2p/<id>`).
    pub bootstrap: Vec<String>,
    /// Relays to reserve circuits on (kept even when this node is
    /// reachable directly).
    pub relays: Vec<String>,
    /// When this node has no public address, reserve a circuit on a
    /// bootstrap or other reachable peer so that others can reach it.
    pub auto_relay: bool,
    /// Relay for others once this node has a public address. Unset: yes in
    /// a private swarm, no on the public network.
    pub relay_server: Option<bool>,
    /// Public addresses of this node (a server, or a port forwarded on the
    /// router), as multiaddrs.
    pub external_addresses: Vec<String>,
    /// Use the public network by default instead of the private swarm.
    pub public: bool,
    /// Bootstrap peers for the public network.
    pub public_bootstrap: Vec<String>,
    /// Force Kademlia server mode (`None` = automatic).
    pub kad_server: Option<bool>,
}

impl Default for NetSection {
    fn default() -> Self {
        Self {
            listen: vec![
                "/ip4/0.0.0.0/udp/0/quic-v1".into(),
                "/ip4/0.0.0.0/tcp/0".into(),
                "/ip6/::/udp/0/quic-v1".into(),
                "/ip6/::/tcp/0".into(),
            ],
            bootstrap: Vec::new(),
            relays: Vec::new(),
            auto_relay: true,
            relay_server: None,
            external_addresses: Vec::new(),
            public: false,
            public_bootstrap: Vec::new(),
            kad_server: None,
        }
    }
}

/// Engine settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EngineSection {
    /// Path of `cs-engine` (else `CS_ENGINE_BIN`, else next to this binary,
    /// else `PATH`).
    pub binary: Option<PathBuf>,
    /// Run the engine sandboxed.
    pub sandbox: bool,
    /// CPU threads (0 = auto).
    pub threads: u32,
}

impl Default for EngineSection {
    fn default() -> Self {
        Self {
            binary: None,
            sandbox: true,
            threads: 0,
        }
    }
}

/// Provider settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProviderSection {
    /// Session slots.
    pub max_sessions: u32,
    /// Session slots per consumer.
    pub max_sessions_per_peer: u32,
    /// Largest context per session.
    pub n_ctx_max: u32,
    /// KV cache budget, MiB (passed to the engine). When the layer count
    /// is sized from memory, the engine gets the smaller of this and what
    /// the memory budget leaves after the weights.
    pub kv_budget_mib: u64,
    /// Memory this provider may use for weights and KV caches, MiB.
    /// Default: 80% of the available RAM minus 512 MiB. Set it when the
    /// layers live on a GPU (to its free VRAM) or to share the machine.
    pub memory_budget_mib: Option<u64>,
    /// Idle session timeout, seconds.
    pub idle_timeout_secs: u64,
    /// How long a step waits for steps of other sessions to batch with,
    /// milliseconds (0: batch only what queues while the engine is busy).
    pub batch_window_ms: u64,
    /// Most token rows in one engine batch.
    pub batch_max_rows: u32,
}

impl Default for ProviderSection {
    fn default() -> Self {
        Self {
            max_sessions: 8,
            max_sessions_per_peer: 2,
            n_ctx_max: 4096,
            kv_budget_mib: 4096,
            memory_budget_mib: None,
            idle_timeout_secs: 300,
            batch_window_ms: 2,
            batch_max_rows: 512,
        }
    }
}

/// Consumer settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ConsumerSection {
    /// Fraction of steps audited; default 0.05 on the public network and 0
    /// in private swarms.
    pub audit_rate: Option<f64>,
    /// Relative tolerance for audits.
    pub audit_tolerance: f32,
    /// Context cap.
    pub max_context: u32,
    /// Chat template override (`chatml`, `llama3`, `llama2`, `zephyr`,
    /// `plain`).
    pub chat_template: Option<String>,
    /// A small local GGUF with the same vocabulary and tokenizer as the
    /// served model, for speculative decoding. Off when absent.
    pub draft_model: Option<PathBuf>,
    /// Draft tokens per step to start with; adapts within 1..=8.
    pub draft_tokens: u32,
    /// Element type of hidden states on the network: `f16` (default, half
    /// the bytes; a generation falls back to f32 by itself if a value does
    /// not fit) or `f32`.
    pub wire_dtype: String,
    /// Overlap prompt chunks across providers when a route has several.
    pub pipelined_prefill: bool,
    /// Let providers hand each step straight to the next provider of the
    /// route (each still sends its result back, for audits and failover).
    /// Faster on any route of two or more providers; providers then learn
    /// which peer comes after them.
    pub direct_forwarding: bool,
}

impl Default for ConsumerSection {
    fn default() -> Self {
        Self {
            audit_rate: None,
            audit_tolerance: 0.02,
            max_context: 8192,
            chat_template: None,
            draft_model: None,
            draft_tokens: 4,
            wire_dtype: "f16".into(),
            pipelined_prefill: true,
            direct_forwarding: true,
        }
    }
}

/// Local API settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ApiSection {
    /// Port on 127.0.0.1.
    pub port: u16,
    /// Concurrent generations.
    pub max_concurrent: usize,
}

impl Default for ApiSection {
    fn default() -> Self {
        Self {
            port: 8337,
            max_concurrent: 4,
        }
    }
}

/// `config.toml`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// The user confirmed once that public providers can read prompts.
    pub public_acknowledged: bool,
    /// Model used when `--model` is omitted (manifest id).
    pub default_model: Option<String>,
    /// Network.
    pub net: NetSection,
    /// Engine.
    pub engine: EngineSection,
    /// Provider.
    pub provider: ProviderSection,
    /// Consumer.
    pub consumer: ConsumerSection,
    /// Local API.
    pub api: ApiSection,
}

impl Config {
    /// Load, or defaults if the file does not exist.
    pub fn load(paths: &Paths) -> Result<Self> {
        let p = paths.config_file();
        match std::fs::read_to_string(&p) {
            Ok(s) => toml::from_str(&s).with_context(|| format!("{} is invalid", p.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", p.display())),
        }
    }

    /// Save atomically with mode 0600.
    pub fn save(&self, paths: &Paths) -> Result<()> {
        let s = toml::to_string_pretty(self)?;
        let body = format!("# CompuShare node configuration.\n\n{s}");
        cs_node::stats::write_atomic(&paths.config_file(), body.as_bytes(), true)
            .with_context(|| format!("writing {}", paths.config_file().display()))
    }
}

/// Create a directory with mode 0700 on Unix.
pub fn private_dir(p: &Path) -> Result<()> {
    std::fs::create_dir_all(p).with_context(|| format!("creating {}", p.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Read a small private file, refusing group/other-readable files on Unix.
pub fn read_private(p: &Path) -> Result<zeroize::Zeroizing<String>> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(p)
            .with_context(|| format!("{} not found", p.display()))?
            .permissions()
            .mode();
        if mode & 0o077 != 0 {
            bail!(
                "{} has mode {:o}; run chmod 600 on it",
                p.display(),
                mode & 0o777
            );
        }
    }
    let s = std::fs::read_to_string(p).with_context(|| format!("reading {}", p.display()))?;
    if s.len() > 64 * 1024 {
        bail!("{} is too large", p.display());
    }
    Ok(zeroize::Zeroizing::new(s))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn round_trip_and_unknown_keys() {
        let d = tempfile::tempdir().unwrap();
        let p = Paths::resolve(Some(d.path())).unwrap();
        let mut c = Config::load(&p).unwrap();
        c.public_acknowledged = true;
        c.save(&p).unwrap();
        assert!(Config::load(&p).unwrap().public_acknowledged);
        std::fs::write(p.config_file(), "bogus = 1\n").unwrap();
        assert!(Config::load(&p).is_err());
    }
}
