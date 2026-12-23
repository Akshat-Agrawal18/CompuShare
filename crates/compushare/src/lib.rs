//! The `compushare` command line.

pub mod api;
pub mod capacity;
pub mod config;
pub mod models;
pub mod node;
pub mod swarm;

use std::io::{BufRead, IsTerminal, Write};
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use cs_identity::{KeyKind, Keypair};
use cs_node::chat::{ChatMessage, PromptPart};
use cs_node::pipeline::{GenEvent, GenerateParams, describe_route};
use cs_node::sampling::SamplingParams;
use tokio::sync::{Semaphore, mpsc};

use crate::config::{Config, Paths, private_dir, read_private};
use crate::node::{NetOpts, ProvideOpts};

/// CompuShare: run large language models across machines you trust.
#[derive(Debug, Parser)]
#[command(name = "compushare", version, about)]
pub struct Cli {
    /// Keep all config and data under this directory.
    #[arg(long, global = true, env = "COMPUSHARE_HOME")]
    pub home: Option<PathBuf>,
    /// Command.
    #[command(subcommand)]
    pub cmd: Cmd,
}

/// Network flags.
#[derive(Debug, Clone, Args)]
pub struct NetArgs {
    /// Use the PUBLIC network (providers there can read prompts and responses).
    #[arg(long)]
    pub public: bool,
    /// Accept the public-network warning without prompting.
    #[arg(long)]
    pub yes: bool,
    /// Listen address (multiaddr); repeatable.
    #[arg(long)]
    pub listen: Vec<String>,
    /// Extra bootstrap peer (multiaddr with /p2p/); repeatable.
    #[arg(long)]
    pub bootstrap: Vec<String>,
    /// Public address of this machine (a server, or a port forwarded on the
    /// router), as a multiaddr; repeatable.
    #[arg(long)]
    pub external_address: Vec<String>,
}

impl From<&NetArgs> for NetOpts {
    fn from(a: &NetArgs) -> Self {
        Self {
            public: a.public,
            yes: a.yes,
            listen: a.listen.clone(),
            bootstrap: a.bootstrap.clone(),
            external: a.external_address.clone(),
            relay: false,
        }
    }
}

/// Sampling flags.
#[derive(Debug, Clone, Args)]
pub struct SampleArgs {
    /// Most new tokens per reply.
    #[arg(long, default_value_t = 512)]
    pub max_tokens: u32,
    /// Temperature (0 = greedy).
    #[arg(long)]
    pub temperature: Option<f32>,
    /// Top-k (0 = off).
    #[arg(long)]
    pub top_k: Option<u32>,
    /// Top-p.
    #[arg(long)]
    pub top_p: Option<f32>,
    /// Min-p.
    #[arg(long)]
    pub min_p: Option<f32>,
    /// Repetition penalty (1 = off).
    #[arg(long)]
    pub repetition_penalty: Option<f32>,
    /// Seed for reproducible sampling.
    #[arg(long)]
    pub seed: Option<u64>,
    /// Stop sequence; repeatable.
    #[arg(long)]
    pub stop: Vec<String>,
}

impl SampleArgs {
    fn sampling(&self) -> Result<SamplingParams> {
        let mut s = if self.temperature == Some(0.0) {
            SamplingParams::greedy()
        } else {
            SamplingParams::default()
        };
        if let Some(t) = self.temperature {
            s.temperature = t;
        }
        if let Some(v) = self.top_k {
            s.top_k = v;
        }
        if let Some(v) = self.top_p {
            s.top_p = v;
        }
        if let Some(v) = self.min_p {
            s.min_p = v;
        }
        if let Some(v) = self.repetition_penalty {
            s.repetition_penalty = v;
        }
        s.seed = self.seed;
        s.validate().map_err(|e| anyhow::anyhow!(e))?;
        Ok(s)
    }
}

/// Commands.
#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// Create the node key, API token and config.
    Init,
    /// Show this node's identity, swarm and models.
    Status,
    /// Serve a range of model layers to the swarm.
    Provide {
        /// Model: name, manifest id (prefix) or a .csm file.
        #[arg(long)]
        model: Option<String>,
        /// Layers to serve, e.g. 0..16 (default: placed automatically).
        #[arg(long, value_parser = node::parse_layers)]
        layers: Option<cs_proto::LayerRange>,
        /// Number of layers when placing automatically (default: as many
        /// as fit in this machine's free memory).
        #[arg(long)]
        blocks: Option<u32>,
        /// Join a private swarm with this invite first.
        #[arg(long)]
        swarm: Option<String>,
        /// Network flags.
        #[command(flatten)]
        net: NetArgs,
    },
    /// Help others find and reach each other: a bootstrap and relay point
    /// on a machine with a public address. Serves no model.
    Relay {
        /// Network flags.
        #[command(flatten)]
        net: NetArgs,
    },
    /// Chat with a model through the swarm.
    Chat {
        /// Model: name, manifest id (prefix) or a .csm file.
        #[arg(long)]
        model: Option<String>,
        /// One prompt, print the reply and exit.
        #[arg(long)]
        prompt: Option<String>,
        /// Send the prompt as-is, without a chat template.
        #[arg(long)]
        raw: bool,
        /// System prompt.
        #[arg(long)]
        system: Option<String>,
        /// Print route and token counts after each reply.
        #[arg(long)]
        verbose: bool,
        /// Sampling.
        #[command(flatten)]
        sample: SampleArgs,
        /// Network flags.
        #[command(flatten)]
        net: NetArgs,
    },
    /// Local OpenAI-compatible API on 127.0.0.1.
    Serve {
        /// Model: name, manifest id (prefix) or a .csm file.
        #[arg(long)]
        model: Option<String>,
        /// Port (default from config, 8337).
        #[arg(long)]
        port: Option<u16>,
        /// Network flags.
        #[command(flatten)]
        net: NetArgs,
    },
    /// Private swarm management.
    #[command(subcommand)]
    Swarm(SwarmCmd),
    /// Model manifests and data.
    #[command(subcommand)]
    Models(ModelsCmd),
}

/// `swarm` subcommands.
#[derive(Debug, Subcommand)]
pub enum SwarmCmd {
    /// Create a private swarm with this node as admin.
    Create {
        /// Swarm name.
        #[arg(long)]
        name: String,
        /// Also require a pre-shared network key (TCP only, hides the swarm from outsiders).
        #[arg(long)]
        psk: bool,
        /// Admin certificate validity in days.
        #[arg(long, default_value_t = 365)]
        days: u64,
        /// Bootstrap address to put in invites; repeatable.
        #[arg(long)]
        bootstrap: Vec<String>,
    },
    /// Issue an invite for a node key.
    Invite {
        /// The member's node key (base64) or peer id.
        // Base64url keys may start with '-'.
        #[arg(long, allow_hyphen_values = true)]
        key: String,
        /// admin, provider or consumer.
        #[arg(long, default_value = "consumer")]
        role: String,
        /// Validity in days.
        #[arg(long, default_value_t = 90)]
        days: u64,
        /// Bootstrap address; repeatable (default: the admin's).
        #[arg(long)]
        bootstrap: Vec<String>,
    },
    /// Join a swarm with an invite.
    Join {
        /// The invite text.
        #[arg(allow_hyphen_values = true)]
        invite: String,
    },
    /// Revoke certificates by serial or member key.
    Revoke {
        /// Certificate serial; repeatable.
        #[arg(long)]
        serial: Vec<u64>,
        /// Member key; repeatable.
        #[arg(long, allow_hyphen_values = true)]
        key: Vec<String>,
    },
    /// Show membership.
    Status,
}

/// `models` subcommands.
#[derive(Debug, Subcommand)]
pub enum ModelsCmd {
    /// List installed models.
    List,
    /// Add a GGUF (signed with this node's publisher key) or a signed .csm.
    Add {
        /// File.
        file: PathBuf,
        /// Model name (GGUF only).
        #[arg(long)]
        name: Option<String>,
        /// HTTPS URL of the original GGUF, for downloads by other nodes.
        #[arg(long)]
        url: Option<String>,
        /// Upstream revision.
        #[arg(long)]
        revision: Option<String>,
    },
    /// Write a signed manifest for a GGUF without importing it.
    Sign {
        /// GGUF file.
        file: PathBuf,
        /// Model name.
        #[arg(long)]
        name: String,
        /// HTTPS URL of the GGUF.
        #[arg(long)]
        url: Option<String>,
        /// Upstream revision.
        #[arg(long)]
        revision: Option<String>,
        /// Output .csm.
        #[arg(long, short)]
        out: PathBuf,
    },
    /// Verify a .csm file or an installed manifest id.
    Verify {
        /// File or id.
        what: String,
    },
    /// Trust a publisher key.
    Trust {
        /// Local name.
        name: String,
        /// Public key (base64).
        #[arg(allow_hyphen_values = true)]
        key: String,
    },
}

/// Logging to stderr, filtered by `RUST_LOG` (default `warn`, `info` for
/// long-running commands).
pub fn init_logging(cmd: &Cmd) {
    let default = match cmd {
        Cmd::Provide { .. } | Cmd::Serve { .. } | Cmd::Relay { .. } => "info",
        _ => "warn",
    };
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(default));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
}

/// Run a parsed command line.
pub async fn run(cli: Cli) -> Result<()> {
    let paths = Paths::resolve(cli.home.as_deref())?;
    match cli.cmd {
        Cmd::Init => init(&paths),
        Cmd::Status => status(&paths),
        Cmd::Provide {
            model,
            layers,
            blocks,
            swarm: invite,
            net,
        } => {
            if let Some(inv) = invite
                && swarm::membership(&paths)?.is_none()
            {
                swarm::join(&paths, &inv)?;
            }
            let cfg = Config::load(&paths)?;
            node::provide(
                &paths,
                cfg,
                ProvideOpts {
                    model,
                    layers,
                    blocks,
                    net: (&net).into(),
                },
            )
            .await
        }
        Cmd::Relay { net } => {
            let cfg = Config::load(&paths)?;
            node::relay(&paths, cfg, (&net).into()).await
        }
        Cmd::Chat {
            model,
            prompt,
            raw,
            system,
            verbose,
            sample,
            net,
        } => chat(&paths, model, prompt, raw, system, verbose, &sample, &net).await,
        Cmd::Serve { model, port, net } => serve(&paths, model, port, &net).await,
        Cmd::Swarm(c) => match c {
            SwarmCmd::Create {
                name,
                psk,
                days,
                bootstrap,
            } => swarm::create(&paths, &name, psk, days, bootstrap),
            SwarmCmd::Invite {
                key,
                role,
                days,
                bootstrap,
            } => {
                let t = swarm::invite(&paths, &key, &role, days, bootstrap)?;
                println!("{t}");
                Ok(())
            }
            SwarmCmd::Join { invite } => swarm::join(&paths, &invite),
            SwarmCmd::Revoke { serial, key } => swarm::revoke(&paths, serial, key),
            SwarmCmd::Status => swarm::status(&paths),
        },
        Cmd::Models(c) => match c {
            ModelsCmd::List => models::list(&paths),
            ModelsCmd::Add {
                file,
                name,
                url,
                revision,
            } => models::add(&paths, &file, name, url, revision)
                .await
                .map(|_| ()),
            ModelsCmd::Sign {
                file,
                name,
                url,
                revision,
                out,
            } => models::sign(&paths, &file, &name, url, revision, &out),
            ModelsCmd::Verify { what } => models::verify(&paths, &what),
            ModelsCmd::Trust { name, key } => models::trust(&paths, &name, &key),
        },
    }
}

/// `init`. Idempotent: existing keys, token and config are kept.
pub fn init(paths: &Paths) -> Result<()> {
    private_dir(&paths.config_dir)?;
    private_dir(&paths.data_dir)?;
    let (key, created) = Keypair::load_or_generate(&paths.node_key(), KeyKind::Node)?;
    if !paths.api_token().exists() {
        let mut b = zeroize::Zeroizing::new([0u8; 32]);
        getrandom::fill(&mut b[..]).map_err(|e| anyhow::anyhow!("no OS randomness: {e}"))?;
        let tok = zeroize::Zeroizing::new(format!("cs-{}\n", hex::encode(&b[..])));
        cs_node::stats::write_atomic(&paths.api_token(), tok.as_bytes(), true)?;
    }
    if !paths.config_file().exists() {
        Config::default().save(paths)?;
    }
    let pid = cs_net::peer_id_from_key(&key.public_key().to_peer_key())?;
    println!(
        "{} node identity.",
        if created { "Created" } else { "Existing" }
    );
    println!("Node key: {}", key.public_key());
    println!("Peer id:  {pid}");
    println!("Config:   {}", paths.config_file().display());
    println!("Next: create a private swarm (compushare swarm create --name <name>)");
    println!(
        "      or send your node key to a swarm admin and run compushare swarm join <invite>."
    );
    Ok(())
}

/// The API token.
pub fn api_token(paths: &Paths) -> Result<zeroize::Zeroizing<String>> {
    let t = read_private(&paths.api_token()).context("no API token; run `compushare init`")?;
    Ok(zeroize::Zeroizing::new(t.trim().to_owned()))
}

fn status(paths: &Paths) -> Result<()> {
    let key = swarm::node_key(paths)?;
    let pid = cs_net::peer_id_from_key(&key.public_key().to_peer_key())?;
    let cfg = Config::load(paths)?;
    println!("Node key:     {}", key.public_key());
    println!("Peer id:      {pid}");
    println!("Config:       {}", paths.config_file().display());
    println!("Data:         {}", paths.data_dir.display());
    println!(
        "Public net:   {}",
        if cfg.net.public {
            "default on"
        } else {
            "off (use --public)"
        }
    );
    println!();
    swarm::status(paths)?;
    println!();
    models::list(paths)
}

fn read_line() -> Result<Option<String>> {
    let mut s = String::new();
    let n = std::io::stdin().lock().read_line(&mut s)?;
    Ok(if n == 0 {
        None
    } else {
        Some(s.trim_end_matches(['\r', '\n']).to_owned())
    })
}

#[allow(clippy::too_many_arguments)]
async fn chat(
    paths: &Paths,
    model: Option<String>,
    prompt: Option<String>,
    raw: bool,
    system: Option<String>,
    verbose: bool,
    sample: &SampleArgs,
    net: &NetArgs,
) -> Result<()> {
    let cfg = Config::load(paths)?;
    let sampling = sample.sampling()?;
    let c = node::consumer(paths, cfg, model.as_deref(), &net.into()).await?;
    let mut history: Vec<ChatMessage> = Vec::new();
    if let Some(s) = system {
        history.push(ChatMessage {
            role: "system".into(),
            content: s,
        });
    }
    let one_shot = prompt.is_some();
    if !one_shot {
        eprintln!(
            "Chatting with {} ({}). Empty line or Ctrl-D quits.",
            c.manifest.name, c.id
        );
    }
    let mut next = prompt;
    loop {
        let user = match next.take() {
            Some(p) => p,
            None => {
                eprint!("> ");
                let _ = std::io::stderr().flush();
                match tokio::task::spawn_blocking(read_line).await?? {
                    Some(l) if !l.trim().is_empty() => l,
                    _ => break,
                }
            }
        };
        let (text, mut stop, special) = if raw {
            (vec![PromptPart::plain(user.clone())], Vec::new(), false)
        } else {
            history.push(ChatMessage {
                role: "user".into(),
                content: user.clone(),
            });
            (
                c.template.render_parts(&history),
                c.template.stops(),
                c.template.uses_special_tokens(),
            )
        };
        stop.extend(sample.stop.iter().cloned());
        let params = GenerateParams {
            max_tokens: sample.max_tokens,
            sampling: sampling.clone(),
            stop,
            add_bos: true,
            parse_special: special,
        };
        let (tx, mut rx) = mpsc::channel(64);
        let printer = tokio::spawn(async move {
            let mut out = String::new();
            let mut so = std::io::stdout();
            // Providers influence the text: keep escape codes off a terminal.
            let tty = so.is_terminal();
            while let Some(GenEvent::Text(t)) = rx.recv().await {
                let shown = if tty { printable(&t) } else { t.clone() };
                let _ = so.write_all(shown.as_bytes());
                let _ = so.flush();
                out.push_str(&t);
            }
            out
        });
        let res = c.pipeline.generate_parts(&text, &params, tx).await;
        let reply = printer.await.unwrap_or_default();
        println!();
        let _ = c.stats.save();
        match res {
            Ok(sum) => {
                if verbose {
                    let ids: Vec<String> = sum.completion_ids.iter().map(i32::to_string).collect();
                    eprintln!("[tokens: {}]", ids.join(" "));
                    eprintln!(
                        "[{} prompt + {} new tokens, {:?}, route {}, failovers {}, audits {} ({} mismatched)]",
                        sum.prompt_tokens,
                        sum.completion_tokens,
                        sum.finish,
                        describe_route(&sum.route),
                        sum.failovers,
                        sum.audits,
                        sum.audit_mismatches
                    );
                    let secs = sum.decode_ms / 1000.0;
                    eprintln!(
                        "[first token after {:.2} s, then {:.1} tokens/s; hidden states as {}, {} KiB sent, {} KiB received]",
                        sum.prefill_ms / 1000.0,
                        if secs > 0.0 {
                            f64::from(sum.completion_tokens.saturating_sub(1)) / secs
                        } else {
                            0.0
                        },
                        sum.wire_dtype,
                        sum.bytes_sent / 1024,
                        sum.bytes_received / 1024
                    );
                    if sum.relayed_steps > 0 || sum.relay_fallbacks > 0 {
                        eprintln!(
                            "[direct forwarding: {} steps provider to provider, {} fell back to hop by hop]",
                            sum.relayed_steps, sum.relay_fallbacks
                        );
                    }
                    if sum.draft_proposed > 0 {
                        eprintln!(
                            "[speculative: {} of {} draft tokens accepted ({:.0}%)]",
                            sum.draft_accepted,
                            sum.draft_proposed,
                            100.0 * f64::from(sum.draft_accepted) / f64::from(sum.draft_proposed)
                        );
                    }
                }
                if !raw {
                    history.push(ChatMessage {
                        role: "assistant".into(),
                        content: reply,
                    });
                }
            }
            Err(e) => {
                if one_shot {
                    c.net.shutdown().await;
                    bail!("{}", printable(&e.to_string()));
                }
                eprintln!("error: {}", printable(&e.to_string()));
                if !raw {
                    history.pop();
                }
            }
        }
        if one_shot {
            break;
        }
    }
    c.net.shutdown().await;
    Ok(())
}

/// `s` without control characters other than newline and tab (error messages
/// and generated text come from other peers).
fn printable(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect()
}

async fn serve(
    paths: &Paths,
    model: Option<String>,
    port: Option<u16>,
    net: &NetArgs,
) -> Result<()> {
    let cfg = Config::load(paths)?;
    let token = api_token(paths)?;
    let port = port.unwrap_or(cfg.api.port);
    let slots = cfg.api.max_concurrent.max(1);
    let c = node::consumer(paths, cfg, model.as_deref(), &net.into()).await?;
    let state = Arc::new(api::ApiState {
        pipeline: c.pipeline.clone(),
        model_name: c.manifest.name.clone(),
        model_id: c.id.to_hex(),
        template: c.template,
        token,
        slots: Arc::new(Semaphore::new(slots)),
        stats: c.stats.clone(),
    });
    api::serve(state, port, node::shutdown_signal()).await?;
    let _ = c.stats.save();
    c.net.shutdown().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn peer_text_cannot_drive_the_terminal() {
        assert_eq!(printable("a\u{1b}]52;c;x\u{7}\r\n\té"), "a]52;c;x\n\té");
    }

    #[test]
    fn cli_parses() {
        use clap::CommandFactory;
        Cli::command().debug_assert();
        let c = Cli::try_parse_from([
            "compushare",
            "provide",
            "--layers",
            "0..4",
            "--public",
            "--yes",
        ])
        .unwrap();
        assert!(matches!(
            c.cmd,
            Cmd::Provide {
                layers: Some(_),
                ..
            }
        ));
    }

    #[test]
    fn init_is_idempotent_and_private() {
        let d = tempfile::tempdir().unwrap();
        let p = Paths::resolve(Some(d.path())).unwrap();
        init(&p).unwrap();
        let t1 = api_token(&p).unwrap();
        init(&p).unwrap();
        assert_eq!(*api_token(&p).unwrap(), *t1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for f in [p.node_key(), p.api_token(), p.config_file()] {
                assert_eq!(
                    std::fs::metadata(&f).unwrap().permissions().mode() & 0o077,
                    0,
                    "{}",
                    f.display()
                );
            }
        }
    }
}
