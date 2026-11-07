//! `compushare models ...` and model resolution and download.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use cs_identity::{KeyKind, Keypair, PublicKey};
use cs_models::{
    ChunkSource, DownloadConfig, Downloader, HttpSource, Manifest, ModelSource, ModelStore,
    PublisherKeyring, SignedManifest, TensorSelection, build_manifest,
};
use cs_node::chunks::{LocalFileSource, PeerChunkSource};
use cs_proto::{Encode, LayerRange, ManifestId};

use crate::config::{Config, Paths};

/// Open the model store.
pub fn store(paths: &Paths) -> Result<Arc<ModelStore>> {
    Ok(Arc::new(ModelStore::open(paths.models())?))
}

/// Load the trusted publishers.
pub fn keyring(paths: &Paths) -> Result<PublisherKeyring> {
    match std::fs::read_to_string(paths.keyring()) {
        Ok(s) => Ok(PublisherKeyring::parse(&s)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(PublisherKeyring::new()),
        Err(e) => Err(e.into()),
    }
}

fn save_keyring(paths: &Paths, k: &PublisherKeyring) -> Result<()> {
    cs_node::stats::write_atomic(&paths.keyring(), k.to_text().as_bytes(), false)?;
    Ok(())
}

/// The local publisher key, created and trusted on first use.
fn publisher(paths: &Paths) -> Result<Keypair> {
    let (k, created) = Keypair::load_or_generate(&paths.publisher_key(), KeyKind::Publisher)?;
    let mut ring = keyring(paths)?;
    if created || !ring.is_trusted(&k.public_key()) {
        ring.add("self", k.public_key());
        save_keyring(paths, &ring)?;
    }
    Ok(k)
}

/// Every manifest in the store that verifies against the keyring.
pub fn list_verified(paths: &Paths) -> Result<Vec<(ManifestId, Manifest)>> {
    let st = store(paths)?;
    let ring = keyring(paths)?;
    let mut out = Vec::new();
    let dir = st.root().join("manifests");
    for e in std::fs::read_dir(&dir).with_context(|| format!("reading {}", dir.display()))? {
        let p = e?.path();
        let Some(stem) = p.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if p.extension().and_then(|e| e.to_str()) != Some("csm") {
            continue;
        }
        let Some(id) = ManifestId::from_hex(stem) else {
            continue;
        };
        match st
            .load_manifest(&id)
            .map_err(anyhow::Error::from)
            .and_then(|m| {
                let (_, man) = m.verify(&ring)?;
                Ok(man.clone())
            }) {
            Ok(m) => out.push((id, m)),
            Err(e) => tracing::warn!(manifest = %id, error = %e, "skipping manifest"),
        }
    }
    out.sort_by(|a, b| a.1.name.cmp(&b.1.name));
    Ok(out)
}

/// Resolve `--model`: a manifest id (or unique prefix), a name, or a
/// `.csm` file (imported if it verifies). Falls back to the config default
/// or the only model.
pub fn resolve(paths: &Paths, cfg: &Config, model: Option<&str>) -> Result<(ManifestId, Manifest)> {
    let r = model
        .map(str::to_owned)
        .or_else(|| cfg.default_model.clone());
    if let Some(r) = &r
        && r.ends_with(".csm")
        && Path::new(r).exists()
    {
        let (id, m) = import_manifest(paths, Path::new(r))?;
        return Ok((id, m));
    }
    let all = list_verified(paths)?;
    let Some(r) = r else {
        return match all.len() {
            1 => Ok(all.into_iter().next().context("no model")?),
            0 => bail!("no models; add one with `compushare models add <file.gguf|file.csm>`"),
            _ => bail!("several models are installed; pass --model <name or id>"),
        };
    };
    let hits: Vec<_> = all
        .into_iter()
        .filter(|(id, m)| id.to_hex().starts_with(&r.to_ascii_lowercase()) || m.name == r)
        .collect();
    match hits.len() {
        1 => Ok(hits.into_iter().next().context("no model")?),
        0 => bail!("no installed model matches {r:?} (see `compushare models list`)"),
        _ => bail!("{r:?} matches several models; use the manifest id"),
    }
}

fn import_manifest(paths: &Paths, p: &Path) -> Result<(ManifestId, Manifest)> {
    let b = std::fs::read(p).with_context(|| format!("reading {}", p.display()))?;
    let sm = SignedManifest::decode_bytes(&b)?;
    let ring = keyring(paths)?;
    let (id, m) = sm.verify(&ring).with_context(|| {
        format!(
            "{}: trust its publisher with `compushare models trust <name> <key>`",
            p.display()
        )
    })?;
    let m = m.clone();
    store(paths)?.save_manifest(&sm)?;
    Ok((id, m))
}

fn parse_source(url: Option<String>, revision: Option<String>) -> ModelSource {
    ModelSource {
        url: url.unwrap_or_default(),
        revision: revision.unwrap_or_default(),
    }
}

fn whole(m: &Manifest) -> Result<Vec<TensorSelection>> {
    let r = LayerRange::new(0, m.arch.n_layer).context("model has no layers")?;
    Ok(vec![TensorSelection::Head, TensorSelection::Blocks(r)])
}

/// `models add <file>`: a GGUF (manifest built and signed with the local
/// publisher key, blobs imported) or a signed `.csm`.
pub async fn add(
    paths: &Paths,
    file: &Path,
    name: Option<String>,
    url: Option<String>,
    revision: Option<String>,
) -> Result<ManifestId> {
    if file.extension().and_then(|e| e.to_str()) == Some("csm") {
        let (id, m) = import_manifest(paths, file)?;
        println!(
            "Added manifest {} ({id}). Model data is fetched when needed.",
            m.name
        );
        return Ok(id);
    }
    let name = name.unwrap_or_else(|| {
        file.file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("model")
            .to_owned()
    });
    let manifest = {
        let f = file.to_path_buf();
        let src = parse_source(url, revision);
        tokio::task::spawn_blocking(move || build_manifest(&f, &name, src)).await??
    };
    let key = publisher(paths)?;
    let sm = manifest.clone().sign(&key)?;
    let st = store(paths)?;
    st.save_manifest(&sm)?;
    let src: Arc<dyn ChunkSource> = Arc::new(LocalFileSource::new(file));
    let d = Downloader::new(st, vec![src], DownloadConfig::default())?;
    for sel in whole(&manifest)? {
        d.fetch(&manifest, &sel).await?;
    }
    let id = manifest.id();
    println!(
        "Added {} ({id}): {} layers, n_embd {}, signed by this node's publisher key.",
        manifest.name, manifest.arch.n_layer, manifest.arch.n_embd
    );
    Ok(id)
}

/// `models sign`: write a signed manifest without importing data.
pub fn sign(
    paths: &Paths,
    file: &Path,
    name: &str,
    url: Option<String>,
    revision: Option<String>,
    out: &Path,
) -> Result<()> {
    let m = build_manifest(file, name, parse_source(url, revision))?;
    let key = publisher(paths)?;
    let id = m.id();
    let sm = m.sign(&key)?;
    cs_node::stats::write_atomic(out, &sm.to_bytes(), false)?;
    println!(
        "Wrote {} ({id}), publisher key {}.",
        out.display(),
        key.public_key()
    );
    Ok(())
}

/// `models verify`.
pub fn verify(paths: &Paths, what: &str) -> Result<()> {
    let ring = keyring(paths)?;
    let sm = if Path::new(what).exists() {
        SignedManifest::decode_bytes(&std::fs::read(what)?)?
    } else {
        let id = ManifestId::from_hex(what).context("not a file or a manifest id")?;
        store(paths)?.load_manifest(&id)?
    };
    let pubkey = *sm.publisher();
    let (id, m) = sm.verify(&ring)?;
    println!(
        "OK: {} ({id}) signed by {} ({}), {} tensors, {} bytes.",
        m.name,
        ring.name_of(&pubkey).unwrap_or("?"),
        pubkey,
        m.tensors.len(),
        m.file_size
    );
    Ok(())
}

/// `models trust`.
pub fn trust(paths: &Paths, name: &str, key: &str) -> Result<()> {
    let k = PublicKey::from_base64(key)?;
    let mut ring = keyring(paths)?;
    ring.add(name, k);
    save_keyring(paths, &ring)?;
    println!("Trusting manifests signed by {name} ({k}).");
    Ok(())
}

/// `models list`.
pub fn list(paths: &Paths) -> Result<()> {
    let st = store(paths)?;
    let all = list_verified(paths)?;
    if all.is_empty() {
        println!("No models. Add one with `compushare models add <file.gguf|file.csm>`.");
    }
    for (id, m) in all {
        let full = LayerRange::new(0, m.arch.n_layer)
            .map(|r| {
                st.has_selection(&m, &TensorSelection::Blocks(r))
                    .unwrap_or(false)
            })
            .unwrap_or(false);
        let head = st
            .has_selection(&m, &TensorSelection::Head)
            .unwrap_or(false);
        println!(
            "{id}  {}  {} layers  n_embd {}  data: {}",
            m.name,
            m.arch.n_layer,
            m.arch.n_embd,
            match (head, full) {
                (true, true) => "complete",
                (true, false) => "head",
                (false, true) => "blocks",
                _ => "none",
            }
        );
    }
    Ok(())
}

/// Make sure the store has `sel`, downloading from the manifest's HTTPS
/// source and from peers. Every blob is verified against the manifest.
pub async fn ensure(
    store: Arc<ModelStore>,
    m: &Manifest,
    sel: &TensorSelection,
    net: Option<&cs_net::NetHandle>,
) -> Result<()> {
    if store.has_selection(m, sel)? {
        return Ok(());
    }
    let mut sources: Vec<Arc<dyn ChunkSource>> = Vec::new();
    if let Some(n) = net {
        // Data is missing: give the network a moment to connect first.
        crate::node::wait_for_peers(n, Duration::from_secs(30)).await;
        let mut peers: Vec<cs_net::PeerId> = n
            .find_records(m.id())
            .await
            .into_iter()
            .map(|r| r.peer_id)
            .collect();
        for (p, _) in n.ready_peers().await.unwrap_or_default() {
            if !peers.contains(&p) {
                peers.push(p);
            }
        }
        for p in peers {
            sources.push(Arc::new(PeerChunkSource::new(n.clone(), p)));
        }
    }
    if m.source.url.starts_with("https://") {
        sources.push(Arc::new(HttpSource::new(
            &m.source.url,
            Duration::from_secs(60),
            false,
        )?));
    }
    if sources.is_empty() {
        bail!(
            "model data for {} is not in the store and there is nowhere to download it from (no HTTPS source and no peers)",
            sel.label()
        );
    }
    tracing::info!(selection = %sel.label(), sources = sources.len(), "downloading model data");
    let d = Downloader::new(store, sources, DownloadConfig::default())?;
    let rep = d.fetch(m, sel).await?;
    tracing::info!(
        downloaded = rep.downloaded,
        bytes = rep.bytes_received,
        "model data ready"
    );
    Ok(())
}
