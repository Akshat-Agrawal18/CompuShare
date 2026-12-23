//! Node runtime: network start-up, engines, `provide`, and the consumer
//! pipeline shared by `chat` and `serve`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use cs_engine_host::{Engine, EngineConfig, LoadMode, LoadParams, ModelInfo};
use cs_models::{Manifest, ModelStore, TensorSelection};
use cs_net::{
    InboundHandler, Multiaddr, NetConfig, NetEvent, NetHandle, Network, NoHandler, RecordInfo,
    SwarmMode,
};
use cs_node::chat::ChatTemplate;
use cs_node::chunks::ChunkServer;
use cs_node::engine::{HeadEngine, ProcessBlocks, ProcessHead};
use cs_node::pipeline::{Pipeline, PipelineConfig, Transport};
use cs_node::placement::choose_range;
use cs_node::provider::{HandlerSlot, ProviderConfig, ProviderService, run_announcer, run_evictor};
use cs_node::speculative::DraftModel;
use cs_node::stats::LocalStats;
use cs_proto::{LayerRange, ManifestId};

use crate::config::{Config, NetSection, Paths};
use crate::{capacity, models, swarm};

/// How often a provider re-signs and republishes its record.
const ANNOUNCE_EVERY: Duration = Duration::from_secs(120);

/// Network flags shared by the long-running commands.
#[derive(Debug, Clone, Default)]
pub struct NetOpts {
    /// Use the public network.
    pub public: bool,
    /// Accept the public-network warning without a prompt.
    pub yes: bool,
    /// Listen addresses (override the config).
    pub listen: Vec<String>,
    /// Extra bootstrap addresses.
    pub bootstrap: Vec<String>,
    /// Public addresses of this node (override the config).
    pub external: Vec<String>,
    /// Relay for others whatever the config says.
    pub relay: bool,
}

/// A running network plus what it was started with.
pub struct NetRuntime {
    /// Handle.
    pub net: NetHandle,
    /// Public network.
    pub public: bool,
}

impl std::fmt::Debug for NetRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NetRuntime")
            .field("public", &self.public)
            .finish_non_exhaustive()
    }
}

fn parse_addrs(v: &[String], what: &str) -> Result<Vec<Multiaddr>> {
    v.iter()
        .map(|s| {
            s.trim()
                .parse::<Multiaddr>()
                .with_context(|| format!("bad {what} address {s:?}"))
        })
        .collect()
}

/// Start the network for this node and the background task that keeps the
/// address file and the revocation list on disk up to date.
pub async fn start_network(
    paths: &Paths,
    cfg: &mut Config,
    opts: &NetOpts,
    handler: Arc<dyn InboundHandler>,
) -> Result<NetRuntime> {
    let key = swarm::node_key(paths)?;
    let netw = swarm::resolve_network(paths, cfg, opts.public)?;
    if netw.public {
        swarm::confirm_public(paths, cfg, opts.yes)?;
    }
    let private = matches!(netw.mode, SwarmMode::Private(_));
    let mut nc = NetConfig::new(netw.mode);
    let listen = if !opts.listen.is_empty() {
        &opts.listen
    } else {
        &cfg.net.listen
    };
    if !listen.is_empty() {
        nc.listen = parse_addrs(listen, "listen")?;
        nc.enable_quic = nc.listen.iter().any(|a| a.to_string().contains("/quic"));
    }
    let mut boot = netw.bootstrap.clone();
    boot.extend(cfg.net.bootstrap.iter().cloned());
    boot.extend(opts.bootstrap.iter().cloned());
    boot.sort();
    boot.dedup();
    nc.bootstrap = parse_addrs(&boot, "bootstrap")?;
    nc.relays = parse_addrs(&cfg.net.relays, "relay")?;
    nc.auto_relay = cfg.net.auto_relay;
    nc.relay_server = opts.relay || cfg.net.relay_server.unwrap_or(private);
    let external = if !opts.external.is_empty() {
        &opts.external
    } else {
        &cfg.net.external_addresses
    };
    nc.external_addresses = parse_addrs(external, "external")?;
    // Private swarms are small and every member is authenticated, so all
    // members act as DHT servers.
    nc.kad_server = if private {
        Some(true)
    } else {
        cfg.net.kad_server
    };
    nc.cert_skew_secs = swarm::CERT_SKEW_SECS;
    let net = Network::start(&key, nc, handler)
        .await
        .context("starting the network")?;
    let addrs = net
        .wait_listen_addrs(Duration::from_secs(10))
        .await
        .unwrap_or_default();
    write_addrs(paths, &net, &addrs);
    tokio::spawn(watch_events(paths.clone(), net.clone()));
    tracing::info!(peer_id = %net.local_peer_id(), public = netw.public, "network started");
    Ok(NetRuntime {
        net,
        public: netw.public,
    })
}

fn write_addrs(paths: &Paths, net: &NetHandle, addrs: &[Multiaddr]) {
    let me = net.local_peer_id();
    let body: String = addrs.iter().map(|a| format!("{a}/p2p/{me}\n")).collect();
    if let Err(e) = cs_node::stats::write_atomic(&paths.addrs_file(), body.as_bytes(), false) {
        tracing::warn!(error = %e, "cannot write the address file");
    }
}

async fn watch_events(paths: Paths, net: NetHandle) {
    let mut rx = net.subscribe();
    loop {
        match rx.recv().await {
            Ok(NetEvent::RevocationsUpdated(srl)) => {
                if let Err(e) = swarm::save_revocations(&paths, &srl) {
                    tracing::warn!(error = %e, "cannot save the revocation list");
                }
            }
            Ok(NetEvent::NewListenAddr(_)) => {
                if let Ok(a) = net.listen_addrs().await {
                    write_addrs(&paths, &net, &a);
                }
            }
            Ok(NetEvent::PeerRejected { peer, reason }) => {
                tracing::warn!(%peer, %reason, "peer rejected")
            }
            Ok(NetEvent::PeerReady { peer, role }) => tracing::info!(%peer, ?role, "peer ready"),
            Ok(_) => {}
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
        }
    }
}

/// The engine binary: config, `CS_ENGINE_BIN`, next to this executable,
/// then `PATH`.
pub fn engine_binary(cfg: &Config) -> Result<PathBuf> {
    if let Some(b) = &cfg.engine.binary {
        return Ok(b.clone());
    }
    if let Some(b) = std::env::var_os("CS_ENGINE_BIN") {
        return Ok(PathBuf::from(b));
    }
    let name = if cfg!(windows) {
        "cs-engine.exe"
    } else {
        "cs-engine"
    };
    if let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(PathBuf::from))
    {
        let p = dir.join(name);
        if p.is_file() {
            return Ok(p);
        }
    }
    if let Some(path) = std::env::var_os("PATH") {
        for d in std::env::split_paths(&path) {
            let p = d.join(name);
            if p.is_file() {
                return Ok(p);
            }
        }
    }
    bail!("cannot find the cs-engine binary; set engine.binary in the config or CS_ENGINE_BIN")
}

/// Spawn the engine and load a slice.
pub async fn spawn_engine(
    cfg: &Config,
    mode: LoadMode,
    model: PathBuf,
    n_ctx_max: u32,
    max_sessions: u32,
    kv_budget_bytes: u64,
) -> Result<Engine> {
    let bin = engine_binary(cfg)?;
    let mut ec = EngineConfig::new(&bin);
    ec.sandbox = cfg.engine.sandbox;
    let mut e = Engine::spawn(ec)
        .await
        .with_context(|| format!("starting {}", bin.display()))?;
    e.load(LoadParams {
        mode,
        n_ctx_max,
        n_threads: cfg.engine.threads,
        max_sessions,
        kv_budget_bytes,
        model_path: model.to_string_lossy().into_owned(),
    })
    .await
    .context("engine LOAD failed")?;
    Ok(e)
}

fn check_shape(info: Option<&ModelInfo>, m: &Manifest) -> Result<()> {
    let info = info.context("engine reported no model")?;
    if info.n_layer != m.arch.n_layer || info.n_embd != m.arch.n_embd {
        bail!(
            "engine loaded n_layer {} n_embd {}, but the manifest says {} / {}",
            info.n_layer,
            info.n_embd,
            m.arch.n_layer,
            m.arch.n_embd
        );
    }
    Ok(())
}

async fn build_slice(
    store: &Arc<ModelStore>,
    m: &Manifest,
    sel: &TensorSelection,
) -> Result<PathBuf> {
    let (st, m, sel) = (store.clone(), m.clone(), *sel);
    Ok(tokio::task::spawn_blocking(move || st.build_slice(&m, &sel)).await??)
}

/// Wait until at least one peer is ready, or the timeout passes.
pub async fn wait_for_peers(net: &NetHandle, timeout: Duration) -> usize {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let n = net.ready_peers().await.map(|v| v.len()).unwrap_or(0);
        if n > 0 || tokio::time::Instant::now() >= deadline {
            return n;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// Whether `records` chain from layer 0 to `n_layer`.
pub fn covers(records: &[RecordInfo], n_layer: u32) -> bool {
    let mut reach = 0u32;
    loop {
        let next = records
            .iter()
            .filter(|r| r.record.layers.start() <= reach && r.record.layers.end() > reach)
            .map(|r| r.record.layers.end())
            .max();
        match next {
            Some(e) => reach = e,
            None => return false,
        }
        if reach >= n_layer {
            return true;
        }
    }
}

/// Wait until the providers found cover the whole model.
pub async fn wait_for_route(net: &NetHandle, m: &Manifest, timeout: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let recs = net.find_records(m.id()).await;
        if covers(&recs, m.arch.n_layer) {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// Options for `provide`.
#[derive(Debug, Clone)]
pub struct ProvideOpts {
    /// Model reference.
    pub model: Option<String>,
    /// Explicit layer range.
    pub layers: Option<LayerRange>,
    /// Blocks to serve when placing automatically (default: all).
    pub blocks: Option<u32>,
    /// Network flags.
    pub net: NetOpts,
}

/// Parse `a..b`.
pub fn parse_layers(s: &str) -> Result<LayerRange> {
    let (a, b) = s.split_once("..").context("expected a..b, e.g. 0..16")?;
    let a: u32 = a.trim().parse().context("bad layer start")?;
    let b: u32 = b.trim().parse().context("bad layer end")?;
    LayerRange::new(a, b).context("empty layer range")
}

/// `provide`: serve a block range until interrupted.
pub async fn provide(paths: &Paths, mut cfg: Config, opts: ProvideOpts) -> Result<()> {
    let (id, m) = models::resolve(paths, &cfg, opts.model.as_deref())?;
    let store = models::store(paths)?;
    let slot = HandlerSlot::new();
    let chunks = ChunkServer::new(store.clone());
    chunks.add_manifest(m.clone());
    slot.set_chunks(chunks.clone());
    let rt = start_network(paths, &mut cfg, &opts.net, slot.clone()).await?;
    let net = rt.net;
    let mut kv_budget_mib = cfg.provider.kv_budget_mib;
    let range = match opts.layers {
        Some(r) => {
            if r.end() > m.arch.n_layer {
                bail!(
                    "{} has {} layers; {}..{} is out of range",
                    m.name,
                    m.arch.n_layer,
                    r.start(),
                    r.end()
                );
            }
            r
        }
        None => {
            if wait_for_peers(&net, Duration::from_secs(5)).await > 0 {
                // Give the DHT a moment to answer.
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            let recs: Vec<_> = net
                .find_records(id)
                .await
                .into_iter()
                .map(|r| r.record)
                .collect();
            let blocks = match opts.blocks {
                Some(b) => b.clamp(1, m.arch.n_layer),
                None => match capacity::memory_budget(cfg.provider.memory_budget_mib) {
                    Some(budget) => {
                        let fit = capacity::fit(&m, cfg.provider.n_ctx_max, budget);
                        if fit.blocks == 0 {
                            bail!(
                                "not enough memory to serve even one layer of {}: one layer \
                                 needs about {} and {} can be used. Free some memory, lower \
                                 [provider] n_ctx_max, or set [provider] memory_budget_mib.",
                                m.name,
                                capacity::human(
                                    fit.weights_per_block
                                        + capacity::RESERVED_SESSIONS * fit.kv_per_block_session
                                ),
                                capacity::human(budget)
                            );
                        }
                        // Sessions cannot outgrow what the weights leave.
                        let room = fit.kv_room(budget, fit.blocks) / (1024 * 1024);
                        kv_budget_mib = kv_budget_mib.min(room.max(1));
                        println!(
                            "Memory budget {}: {} of {} layers fit ({} a layer).",
                            capacity::human(budget),
                            fit.blocks,
                            m.arch.n_layer,
                            capacity::human(fit.weights_per_block)
                        );
                        fit.blocks
                    }
                    None => {
                        println!(
                            "Cannot tell how much memory is free; serving all {} layers. \
                             Use --blocks to serve fewer.",
                            m.arch.n_layer
                        );
                        m.arch.n_layer
                    }
                },
            };
            choose_range(m.arch.n_layer, blocks, &recs).context("cannot choose a layer range")?
        }
    };
    let sel = TensorSelection::Blocks(range);
    println!(
        "Serving layers {}..{} of {} ({id}).",
        range.start(),
        range.end(),
        m.name
    );
    models::ensure(store.clone(), &m, &sel, Some(&net)).await?;
    let slice = build_slice(&store, &m, &sel).await?;
    let pc = &cfg.provider;
    let engine = spawn_engine(
        &cfg,
        LoadMode::Blocks {
            layer_start: range.start(),
            layer_end: range.end(),
        },
        slice,
        pc.n_ctx_max,
        pc.max_sessions,
        kv_budget_mib.saturating_mul(1024 * 1024),
    )
    .await?;
    check_shape(engine.model_info(), &m)?;
    let blocks = ProcessBlocks::new(engine).map_err(|e| anyhow::anyhow!("{e}"))?;
    let mut pcfg = ProviderConfig::new(id, range, pc.n_ctx_max);
    pcfg.max_sessions = pc.max_sessions.max(1);
    pcfg.max_sessions_per_peer = pc.max_sessions_per_peer.max(1);
    pcfg.total_ctx_budget = u64::from(pc.n_ctx_max) * u64::from(pcfg.max_sessions);
    pcfg.idle_timeout = Duration::from_secs(pc.idle_timeout_secs.max(5));
    pcfg.batch_window = Duration::from_millis(pc.batch_window_ms.min(1000));
    pcfg.batch_max_rows = pc.batch_max_rows.clamp(1, pcfg.max_rows_per_forward);
    let svc = Arc::new(
        ProviderService::new(pcfg, Arc::new(blocks), Some(chunks))
            .map_err(|e| anyhow::anyhow!(e))?,
    );
    // Hand-offs to the next provider of a route go over this node's own
    // network connection.
    svc.set_relay_link(Arc::new(net.clone()));
    slot.set(svc.clone());
    let key = swarm::node_key(paths)?;
    tokio::spawn(run_evictor(svc.clone()));
    let announcer = tokio::spawn(run_announcer(
        svc.clone(),
        net.clone(),
        key.signing_key().clone(),
        ANNOUNCE_EVERY,
    ));
    println!("Provider ready. Peer id {}.", net.local_peer_id());
    for a in net.listen_addrs().await.unwrap_or_default() {
        println!("  listening on {a}/p2p/{}", net.local_peer_id());
    }
    println!("Press Ctrl-C to stop.");
    let report = tokio::spawn(report_reachability(net.clone()));
    shutdown_signal().await;
    report.abort();
    println!("Stopping: finishing open requests...");
    svc.shutdown(Duration::from_secs(10)).await;
    let _ = tokio::time::timeout(Duration::from_secs(5), announcer).await;
    let s = svc.metrics().snapshot();
    println!(
        "Served {} forward steps, {} tokens, {} sessions.",
        s.forwards_ok, s.tokens_processed, s.sessions_opened
    );
    net.shutdown().await;
    Ok(())
}

/// How long to wait before telling the user that other networks cannot
/// reach this machine.
const REACHABILITY_WAIT: Duration = Duration::from_secs(20);

/// Say once how other machines can reach this one.
async fn report_reachability(net: NetHandle) {
    let deadline = tokio::time::Instant::now() + REACHABILITY_WAIT;
    loop {
        let Ok(r) = net.reachability().await else {
            return;
        };
        if let Some(relay) = r.relays.first() {
            println!(
                "Reachable from other networks through relay {relay} (directly when both \
                 routers allow it)."
            );
            return;
        }
        if r.public {
            println!("Reachable from other networks directly.");
            return;
        }
        if tokio::time::Instant::now() >= deadline {
            println!(
                "Only machines on your local network can reach this one so far. To be reached \
                 from other networks it needs a bootstrap peer with a public address that runs \
                 `compushare relay`."
            );
            return;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// The port `relay` listens on unless told otherwise, so that its address
/// can go into invites.
pub const RELAY_PORT: u16 = 4001;

/// `relay`: help the others find and reach each other, without serving a
/// model.
pub async fn relay(paths: &Paths, mut cfg: Config, mut opts: NetOpts) -> Result<()> {
    opts.relay = true;
    if opts.listen.is_empty() && cfg.net.listen == NetSection::default().listen {
        opts.listen = [
            format!("/ip4/0.0.0.0/udp/{RELAY_PORT}/quic-v1"),
            format!("/ip4/0.0.0.0/tcp/{RELAY_PORT}"),
            format!("/ip6/::/udp/{RELAY_PORT}/quic-v1"),
            format!("/ip6/::/tcp/{RELAY_PORT}"),
        ]
        .into();
    }
    let rt = start_network(paths, &mut cfg, &opts, Arc::new(NoHandler)).await?;
    let net = rt.net;
    let me = net.local_peer_id();
    println!("Relay ready. Peer id {me}.");
    let external = if opts.external.is_empty() {
        &cfg.net.external_addresses
    } else {
        &opts.external
    };
    if external.is_empty() {
        for a in net.listen_addrs().await.unwrap_or_default() {
            println!("  listening on {a}/p2p/{me}");
        }
        println!(
            "Give others this machine's PUBLIC address as --bootstrap, e.g. \
             /ip4/<public ip>/tcp/{RELAY_PORT}/p2p/{me}"
        );
        println!(
            "Pass --external-address /ip4/<public ip>/tcp/{RELAY_PORT} to start relaying at once \
             instead of after the network has confirmed the address."
        );
    } else {
        for a in external {
            println!("  bootstrap address: {a}/p2p/{me}");
        }
    }
    println!("Press Ctrl-C to stop.");
    shutdown_signal().await;
    net.shutdown().await;
    Ok(())
}

/// Wait for Ctrl-C or SIGTERM.
pub async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// A ready consumer.
pub struct Consumer {
    /// The pipeline.
    pub pipeline: Arc<Pipeline>,
    /// Network.
    pub net: NetHandle,
    /// Model.
    pub manifest: Manifest,
    /// Manifest id.
    pub id: ManifestId,
    /// Chat template.
    pub template: ChatTemplate,
    /// Stats (saved after each request).
    pub stats: Arc<LocalStats>,
}

impl std::fmt::Debug for Consumer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Consumer")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

/// Set up the consumer side: network, local head engine, pipeline.
pub async fn consumer(
    paths: &Paths,
    mut cfg: Config,
    model: Option<&str>,
    net_opts: &NetOpts,
) -> Result<Consumer> {
    let (id, m) = models::resolve(paths, &cfg, model)?;
    let store = models::store(paths)?;
    let slot = HandlerSlot::new();
    let chunks = ChunkServer::new(store.clone());
    chunks.add_manifest(m.clone());
    slot.set_chunks(chunks);
    let rt = start_network(paths, &mut cfg, net_opts, slot).await?;
    let net = rt.net;
    if wait_for_peers(&net, Duration::from_secs(15)).await == 0 {
        tracing::warn!("no peers yet; check the bootstrap addresses");
    }
    models::ensure(store.clone(), &m, &TensorSelection::Head, Some(&net)).await?;
    let slice = build_slice(&store, &m, &TensorSelection::Head).await?;
    let max_ctx = cfg.consumer.max_context.max(16);
    let engine = spawn_engine(&cfg, LoadMode::Head, slice, max_ctx, 1, 64 * 1024 * 1024).await?;
    check_shape(engine.model_info(), &m)?;
    let head = ProcessHead::new(engine).map_err(|e| anyhow::anyhow!("{e}"))?;
    let stats = Arc::new(LocalStats::load(paths.peer_stats()).unwrap_or_else(|e| {
        tracing::warn!(error = %e, "peer stats unreadable; starting fresh");
        LocalStats::in_memory()
    }));
    let mut pc = PipelineConfig::new(id);
    pc.audit_rate = cfg
        .consumer
        .audit_rate
        .unwrap_or(if rt.public { 0.05 } else { 0.0 })
        .clamp(0.0, 1.0);
    pc.audit_tolerance = cfg.consumer.audit_tolerance;
    pc.max_context = max_ctx;
    pc.wire_dtype = match cfg.consumer.wire_dtype.as_str() {
        "f16" => cs_proto::DType::F16,
        "f32" => cs_proto::DType::F32,
        other => bail!("[consumer] wire_dtype must be \"f16\" or \"f32\", not {other:?}"),
    };
    pc.pipelined_prefill = cfg.consumer.pipelined_prefill;
    pc.direct_forwarding = cfg.consumer.direct_forwarding;
    let transport: Arc<dyn Transport> = Arc::new(net.clone());
    let head: Arc<dyn HeadEngine> = Arc::new(head);
    let mut pipeline = Pipeline::new(head.clone(), transport, stats.clone(), pc);
    if let Some(path) = &cfg.consumer.draft_model {
        let draft = load_draft(&cfg, path, max_ctx, head.as_ref()).await?;
        pipeline = pipeline.with_draft(Arc::new(draft));
    }
    let pipeline = Arc::new(pipeline);
    let template = cfg
        .consumer
        .chat_template
        .as_deref()
        .and_then(ChatTemplate::parse)
        .unwrap_or_else(|| ChatTemplate::detect(&m.name));
    if !wait_for_route(&net, &m, Duration::from_secs(20)).await {
        tracing::warn!(
            "the providers found so far do not cover every layer; requests may fail until more join"
        );
    }
    Ok(Consumer {
        pipeline,
        net,
        manifest: m,
        id,
        template,
        stats,
    })
}

/// KV budget of the local draft engine.
const DRAFT_KV_BUDGET: u64 = 1 << 30;

/// Start the draft model (head plus all its blocks, in two sandboxed
/// engines) and check it against the main model's head.
async fn load_draft(
    cfg: &Config,
    path: &Path,
    max_ctx: u32,
    main: &dyn HeadEngine,
) -> Result<DraftModel> {
    if !path.is_file() {
        bail!("draft_model {} is not a file", path.display());
    }
    let head = spawn_engine(
        cfg,
        LoadMode::Head,
        path.to_path_buf(),
        max_ctx,
        1,
        64 << 20,
    )
    .await
    .context("starting the draft head engine")?;
    let n_layer = head
        .model_info()
        .context("draft engine reported no model")?
        .n_layer;
    let sessions = u32::try_from(cfg.api.max_concurrent.max(1) + 1).unwrap_or(u32::MAX);
    let blocks = spawn_engine(
        cfg,
        LoadMode::Blocks {
            layer_start: 0,
            layer_end: n_layer,
        },
        path.to_path_buf(),
        max_ctx,
        sessions,
        DRAFT_KV_BUDGET,
    )
    .await
    .context("starting the draft blocks engine")?;
    let head = ProcessHead::new(head).map_err(|e| anyhow::anyhow!("{e}"))?;
    let blocks = ProcessBlocks::new(blocks).map_err(|e| anyhow::anyhow!("{e}"))?;
    let d = DraftModel::new(
        Arc::new(head),
        Arc::new(blocks),
        main,
        cfg.consumer.draft_tokens,
    )
    .await
    .map_err(|e| anyhow::anyhow!("draft model {} refused: {e}", path.display()))?;
    tracing::info!(path = %path.display(), n_layer, k = d.k(), "draft model loaded for speculative decoding");
    Ok(d)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn layers_parse() {
        let r = parse_layers("4..8").unwrap();
        assert_eq!((r.start(), r.end()), (4, 8));
        assert!(parse_layers("8..4").is_err());
        assert!(parse_layers("x").is_err());
    }
}
