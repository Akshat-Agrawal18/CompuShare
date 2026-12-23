//! `compushare swarm ...` and resolving which network a command joins.

use std::io::IsTerminal;

use anyhow::{Context, Result, bail};
use cs_identity::{
    InviteToken, KeyKind, Keypair, PreSharedKey, PublicKey, RevocationList, Role,
    SignedRevocationList, SwarmAuthority,
};
use cs_net::{PrivateSwarm, SwarmMode};
use cs_proto::{Decode, Encode};
use serde::{Deserialize, Serialize};

use crate::config::{Config, Paths, private_dir, read_private};

/// Clock skew accepted on certificates.
pub const CERT_SKEW_SECS: u64 = 300;

#[derive(Debug, Default, Serialize, Deserialize)]
struct AdminState {
    name: String,
    next_serial: u64,
    revocation_version: u64,
    revoked_serials: Vec<u64>,
    revoked_keys: Vec<String>,
    issued: Vec<Issued>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Issued {
    serial: u64,
    key: String,
    role: String,
    not_after: u64,
}

fn now() -> u64 {
    cs_net::unix_now()
}

/// Parse a role name.
pub fn parse_role(s: &str) -> Result<Role> {
    Ok(match s {
        "admin" => Role::Admin,
        "provider" => Role::Provider,
        "consumer" => Role::Consumer,
        _ => bail!("role must be admin, provider or consumer"),
    })
}

fn role_name(r: Role) -> &'static str {
    match r {
        Role::Admin => "admin",
        Role::Provider => "provider",
        Role::Consumer => "consumer",
    }
}

/// Parse a node public key given as base64url or as a peer id.
pub fn parse_member_key(s: &str) -> Result<PublicKey> {
    if let Ok(k) = PublicKey::from_base64(s.trim()) {
        return Ok(k);
    }
    let pid: cs_net::PeerId = s
        .trim()
        .parse()
        .context("expected a node public key (base64) or a peer id")?;
    let pk = cs_net::key_from_peer_id(&pid).context("peer id does not carry an Ed25519 key")?;
    PublicKey::try_from(pk).map_err(|e| anyhow::anyhow!("{e}"))
}

/// The node key (must exist: run `compushare init`).
pub fn node_key(paths: &Paths) -> Result<Keypair> {
    Keypair::load(&paths.node_key(), KeyKind::Node).with_context(|| {
        format!(
            "no node key at {}; run `compushare init` first",
            paths.node_key().display()
        )
    })
}

/// This node's invite, if it joined a swarm.
pub fn membership(paths: &Paths) -> Result<Option<InviteToken>> {
    let p = paths.membership();
    if !p.exists() {
        return Ok(None);
    }
    let s = read_private(&p)?;
    Ok(Some(
        InviteToken::from_text(&s).map_err(|e| anyhow::anyhow!("{}: {e}", p.display()))?,
    ))
}

/// The newest stored revocation list.
pub fn revocations(paths: &Paths) -> Result<Option<SignedRevocationList>> {
    match std::fs::read(paths.revocations()) {
        Ok(b) => Ok(Some(
            SignedRevocationList::from_bytes(&b).context("revocations file is corrupt")?,
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Persist a revocation list (called when the network accepts a newer one).
pub fn save_revocations(paths: &Paths, srl: &SignedRevocationList) -> Result<()> {
    cs_node::stats::write_atomic(&paths.revocations(), &srl.to_bytes(), true)?;
    Ok(())
}

fn save_invite(paths: &Paths, inv: &InviteToken) -> Result<()> {
    private_dir(&paths.swarm_dir())?;
    let text = inv.to_text();
    cs_node::stats::write_atomic(&paths.membership(), text.as_bytes(), true)?;
    Ok(())
}

fn load_admin(paths: &Paths) -> Result<(SwarmAuthority, AdminState)> {
    let key = Keypair::load(&paths.authority_key(), KeyKind::Authority)
        .context("this node is not a swarm admin (no authority key)")?;
    let s = read_private(&paths.admin_state())?;
    Ok((SwarmAuthority::new(key), serde_json::from_str(&s)?))
}

fn save_admin(paths: &Paths, st: &AdminState) -> Result<()> {
    cs_node::stats::write_atomic(&paths.admin_state(), &serde_json::to_vec_pretty(st)?, true)?;
    Ok(())
}

/// `swarm create`.
pub fn create(
    paths: &Paths,
    name: &str,
    psk: bool,
    days: u64,
    bootstrap: Vec<String>,
) -> Result<()> {
    if paths.authority_key().exists() || paths.membership().exists() {
        bail!(
            "this node already belongs to a swarm ({}); remove it first",
            paths.swarm_dir().display()
        );
    }
    let me = node_key(paths)?;
    private_dir(&paths.swarm_dir())?;
    let auth_key = Keypair::generate()?;
    auth_key.save_new(&paths.authority_key(), KeyKind::Authority)?;
    let auth = SwarmAuthority::new(auth_key);
    let t = now();
    let cert = auth.issue(
        me.public_key(),
        Role::Admin,
        t.saturating_sub(CERT_SKEW_SECS),
        t + days * 86_400,
        1,
    )?;
    let psk = if psk {
        Some(PreSharedKey::generate()?)
    } else {
        None
    };
    let inv = InviteToken::new(
        name.to_owned(),
        *auth.anchor().authority(),
        cert,
        psk,
        bootstrap,
        t,
    )?;
    save_invite(paths, &inv)?;
    save_admin(
        paths,
        &AdminState {
            name: name.to_owned(),
            next_serial: 2,
            issued: vec![Issued {
                serial: 1,
                key: me.public_key().to_base64(),
                role: "admin".into(),
                not_after: t + days * 86_400,
            }],
            ..Default::default()
        },
    )?;
    println!("Created swarm {name:?} (id {}).", auth.swarm_id());
    println!("This node is its admin. Invite members with:");
    println!(
        "  compushare swarm invite --key <their node key> [--role provider|consumer] [--bootstrap <this node's address>]"
    );
    println!(
        "Keep {} secret and backed up.",
        paths.authority_key().display()
    );
    Ok(())
}

/// `swarm invite`. Prints the token.
pub fn invite(
    paths: &Paths,
    key: &str,
    role: &str,
    days: u64,
    bootstrap: Vec<String>,
) -> Result<String> {
    let (auth, mut st) = load_admin(paths)?;
    let mine = membership(paths)?.context("admin membership missing")?;
    let subject = parse_member_key(key)?;
    let role = parse_role(role)?;
    let t = now();
    let serial = st.next_serial;
    let not_after = t + days * 86_400;
    let cert = auth.issue(
        subject,
        role,
        t.saturating_sub(CERT_SKEW_SECS),
        not_after,
        serial,
    )?;
    let mut boot = bootstrap;
    if boot.is_empty() {
        boot = mine.bootstrap.clone();
    }
    if boot.is_empty() {
        eprintln!(
            "Note: this invite names no bootstrap peer, so the member will not find the swarm \
             unless they pass --bootstrap. Add --bootstrap <address of a node that is online>."
        );
    }
    let inv = InviteToken::new(
        st.name.clone(),
        *auth.anchor().authority(),
        cert,
        mine.psk.clone(),
        boot,
        t,
    )?;
    st.next_serial += 1;
    st.issued.push(Issued {
        serial,
        key: subject.to_base64(),
        role: role_name(role).into(),
        not_after,
    });
    save_admin(paths, &st)?;
    Ok(inv.to_text().to_string())
}

/// `swarm join`.
pub fn join(paths: &Paths, token: &str) -> Result<()> {
    let me = node_key(paths)?;
    let inv = InviteToken::from_text(token).map_err(|e| anyhow::anyhow!("invalid invite: {e}"))?;
    let m = inv
        .verify_for(&me.public_key(), now(), CERT_SKEW_SECS)
        .map_err(|e| anyhow::anyhow!("invite does not grant this node membership: {e}"))?;
    if let Some(cur) = membership(paths)?
        && cur.anchor().swarm_id() != inv.anchor().swarm_id()
    {
        bail!(
            "this node already belongs to swarm {:?}; remove {} first",
            cur.swarm_name,
            paths.membership().display()
        );
    }
    save_invite(paths, &inv)?;
    println!(
        "Joined swarm {:?} as {} (certificate serial {}, valid until unix {}).",
        inv.swarm_name,
        role_name(m.role),
        m.serial,
        m.not_after
    );
    Ok(())
}

/// `swarm revoke`.
pub fn revoke(paths: &Paths, serials: Vec<u64>, keys: Vec<String>) -> Result<()> {
    if serials.is_empty() && keys.is_empty() {
        bail!("give --serial or --key");
    }
    let (auth, mut st) = load_admin(paths)?;
    for k in &keys {
        st.revoked_keys.push(parse_member_key(k)?.to_base64());
    }
    st.revoked_serials.extend(serials);
    st.revocation_version += 1;
    let keys: Vec<PublicKey> = st
        .revoked_keys
        .iter()
        .map(|k| PublicKey::from_base64(k))
        .collect::<Result<_, _>>()?;
    let rl = RevocationList::new(
        auth.swarm_id(),
        st.revocation_version,
        now(),
        st.revoked_serials.clone(),
        keys,
    )?;
    let srl = auth.sign_revocations(rl)?;
    save_revocations(paths, &srl)?;
    save_admin(paths, &st)?;
    println!(
        "Revocation list version {} saved. It spreads to members as they connect to this node.",
        st.revocation_version
    );
    Ok(())
}

/// `swarm status`.
pub fn status(paths: &Paths) -> Result<()> {
    let Some(inv) = membership(paths)? else {
        println!("Not a member of any private swarm.");
        print_how_to_join();
        return Ok(());
    };
    let me = node_key(paths)?;
    let anchor = inv.anchor();
    let rl = revocations(paths)?.and_then(|srl| anchor.accept_revocations(None, srl).ok());
    println!("Swarm:        {:?}", inv.swarm_name);
    println!("Swarm id:     {}", anchor.swarm_id());
    println!("Authority:    {}", anchor.authority());
    match anchor.verify_peer(
        &me.public_key().to_peer_key(),
        inv.cert(),
        now(),
        CERT_SKEW_SECS,
        rl.as_ref(),
    ) {
        Ok(m) => println!(
            "Membership:   {} (serial {}, valid until unix {})",
            role_name(m.role),
            m.serial,
            m.not_after
        ),
        Err(e) => println!("Membership:   INVALID ({e})"),
    }
    match &inv.psk {
        Some(k) => println!("Private net:  pnet key {}", k.fingerprint()),
        None => println!("Private net:  none (membership checked after connecting)"),
    }
    println!(
        "Revocations:  {}",
        rl.map_or("none".to_owned(), |r| format!("version {}", r.version))
    );
    println!(
        "Bootstrap:    {}",
        if inv.bootstrap.is_empty() {
            "none".into()
        } else {
            inv.bootstrap.join(", ")
        }
    );
    println!(
        "Admin:        {}",
        if paths.authority_key().exists() {
            "yes"
        } else {
            "no"
        }
    );
    Ok(())
}

/// Help for nodes without a swarm.
pub fn print_how_to_join() {
    eprintln!("To create a private swarm:  compushare swarm create --name <name>");
    eprintln!("To join one:                 send your node key (compushare status) to the admin,");
    eprintln!("                             then run: compushare swarm join <invite>");
    eprintln!("To use the public network:   add --public (providers there can read your prompts)");
}

/// Which network to join and the bootstrap peers that come with it.
pub struct Network {
    /// Mode for `cs-net`.
    pub mode: SwarmMode,
    /// Bootstrap addresses from the invite or config.
    pub bootstrap: Vec<String>,
    /// Public network.
    pub public: bool,
}

impl std::fmt::Debug for Network {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Network")
            .field("public", &self.public)
            .field("bootstrap", &self.bootstrap)
            .finish_non_exhaustive()
    }
}

/// Resolve the network: `--public` or `net.public` selects the public
/// network; otherwise the joined private swarm.
pub fn resolve_network(paths: &Paths, cfg: &Config, public: bool) -> Result<Network> {
    if public || cfg.net.public {
        return Ok(Network {
            mode: SwarmMode::Public,
            bootstrap: cfg.net.public_bootstrap.clone(),
            public: true,
        });
    }
    let Some(inv) = membership(paths)? else {
        print_how_to_join();
        bail!("this node has not joined a private swarm");
    };
    let me = node_key(paths)?;
    inv.verify_for(&me.public_key(), now(), CERT_SKEW_SECS)
        .map_err(|e| {
            anyhow::anyhow!(
                "membership certificate is not valid: {e}; ask the admin for a new invite"
            )
        })?;
    let revs = revocations(paths)?;
    Ok(Network {
        bootstrap: inv.bootstrap.clone(),
        mode: SwarmMode::Private(Box::new(PrivateSwarm {
            anchor: inv.anchor(),
            cert: inv.cert().clone(),
            psk: inv.psk.clone(),
            revocations: revs,
        })),
        public: false,
    })
}

/// The one-time public network warning. Returns an error unless the user
/// confirms (or confirmed before, or passed `--yes`).
pub fn confirm_public(paths: &Paths, cfg: &mut Config, assume_yes: bool) -> Result<()> {
    if cfg.public_acknowledged {
        return Ok(());
    }
    eprintln!("WARNING: you are about to use the PUBLIC CompuShare network.");
    eprintln!("Providers on the public network run parts of the model for you and CAN READ");
    eprintln!("your prompts and the responses. Do not send anything you would not post publicly.");
    eprintln!("Providers also hand your work straight to each other, so each one learns which");
    eprintln!(
        "peer comes after it on your route (turn off with [consumer] direct_forwarding = false)."
    );
    eprintln!("Use a private swarm with people you trust for anything else. See docs/privacy.md.");
    let ok = if assume_yes {
        true
    } else if std::io::stdin().is_terminal() {
        eprint!("Type 'yes' to continue: ");
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        line.trim().eq_ignore_ascii_case("yes")
    } else {
        bail!("not confirmed; run interactively or pass --yes to accept");
    };
    if !ok {
        bail!("not confirmed");
    }
    cfg.public_acknowledged = true;
    cfg.save(paths)?;
    Ok(())
}
