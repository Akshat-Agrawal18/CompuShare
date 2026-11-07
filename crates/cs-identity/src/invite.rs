//! Swarm invite tokens.
//!
//! An invite gives a new member everything needed to join: the swarm's
//! authority key (the trust anchor), the member's own certificate, the
//! optional pnet pre-shared key and some bootstrap addresses.
//!
//! Text form: `csinv1.` followed by base64url (no padding) of
//!
//! ```text
//! u8      version = 1
//! [32]    swarm_id
//! [32]    authority public key
//! str     swarm_name                  (<= 64 bytes)
//! [153]   signed membership certificate
//! option  [32] pnet pre-shared key
//! u32 n   bootstrap multiaddrs, n <= 16, each str <= 512 bytes
//! ```
//!
//! The token contains the PSK when present, so treat it as a secret.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use zeroize::Zeroizing;

use cs_proto::SwarmId;
use cs_proto::wire::{Decode, Encode, Reader, WireError, WireResult, Writer};

use crate::IdentityError;
use crate::keys::PublicKey;
use crate::psk::PreSharedKey;
use crate::swarm::{CertError, Member, SignedCert, TrustAnchor, swarm_id_for};

/// Text prefix of an invite token.
pub const INVITE_PREFIX: &str = "csinv1.";
/// Most bootstrap addresses in an invite.
pub const MAX_BOOTSTRAP: usize = 16;
/// Longest bootstrap address.
pub const MAX_ADDR_LEN: usize = 512;
/// Longest swarm display name.
pub const MAX_SWARM_NAME: usize = 64;
const MAX_TOKEN_TEXT: usize = 16 * 1024;

/// A decoded invite. Decoding checks structure only; call
/// [`InviteToken::verify_for`] before trusting it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InviteToken {
    /// Swarm display name (not authenticated beyond the token itself).
    pub swarm_name: String,
    authority: PublicKey,
    cert: SignedCert,
    /// Optional libp2p pnet key.
    pub psk: Option<PreSharedKey>,
    /// Bootstrap multiaddrs (parsed by `cs-net`).
    pub bootstrap: Vec<String>,
}

impl InviteToken {
    /// Build an invite. The certificate must verify under `authority` at
    /// `now`.
    pub fn new(
        swarm_name: String,
        authority: PublicKey,
        cert: SignedCert,
        psk: Option<PreSharedKey>,
        bootstrap: Vec<String>,
        now: u64,
    ) -> Result<Self, IdentityError> {
        if swarm_name.len() > MAX_SWARM_NAME {
            return Err(IdentityError::Format("swarm name too long"));
        }
        if bootstrap.len() > MAX_BOOTSTRAP || bootstrap.iter().any(|a| a.len() > MAX_ADDR_LEN) {
            return Err(IdentityError::Format(
                "too many or too long bootstrap addresses",
            ));
        }
        TrustAnchor::new(authority).verify_cert(&cert, now, 0, None)?;
        Ok(Self {
            swarm_name,
            authority,
            cert,
            psk,
            bootstrap,
        })
    }

    /// The swarm's trust anchor as claimed by the token.
    pub fn anchor(&self) -> TrustAnchor {
        TrustAnchor::new(self.authority)
    }

    /// The member certificate.
    pub fn cert(&self) -> &SignedCert {
        &self.cert
    }

    /// Verify that the certificate is valid at `now` and issued to `me`.
    pub fn verify_for(
        &self,
        me: &PublicKey,
        now: u64,
        skew_secs: u64,
    ) -> Result<Member, CertError> {
        self.anchor()
            .verify_peer(&me.to_peer_key(), &self.cert, now, skew_secs, None)
    }

    /// Text form (secret if it carries a PSK).
    pub fn to_text(&self) -> Zeroizing<String> {
        let body = Zeroizing::new(self.to_bytes());
        let mut s = Zeroizing::new(String::with_capacity(
            INVITE_PREFIX.len() + body.len() * 4 / 3 + 4,
        ));
        s.push_str(INVITE_PREFIX);
        URL_SAFE_NO_PAD.encode_string(&body[..], &mut s);
        s
    }

    /// Parse the text form (surrounding whitespace ignored).
    pub fn from_text(s: &str) -> Result<Self, IdentityError> {
        let s = s.trim();
        if s.len() > MAX_TOKEN_TEXT {
            return Err(IdentityError::Format("invite too long"));
        }
        let b64 = s
            .strip_prefix(INVITE_PREFIX)
            .ok_or(IdentityError::Format("not a csinv1 invite"))?;
        let body = Zeroizing::new(
            URL_SAFE_NO_PAD
                .decode(b64)
                .map_err(|_| IdentityError::Format("invite is not base64url"))?,
        );
        Ok(Self::from_bytes(&body)?)
    }
}

impl Encode for InviteToken {
    fn encode(&self, w: &mut Writer) {
        w.u8(1);
        swarm_id_for(&self.authority).encode(w);
        w.raw(self.authority.as_bytes()).str(&self.swarm_name);
        self.cert.encode(w);
        match &self.psk {
            Some(p) => {
                w.bool(true).raw(p.as_bytes());
            }
            None => {
                w.bool(false);
            }
        }
        w.count(self.bootstrap.len());
        for a in &self.bootstrap {
            w.str(a);
        }
    }
}

impl Decode for InviteToken {
    fn decode(r: &mut Reader<'_>) -> WireResult<Self> {
        let v = r.u8()?;
        if v != 1 {
            return Err(WireError::UnknownVariant {
                field: "invite.version",
                value: u64::from(v),
            });
        }
        let swarm_id = SwarmId::decode(r)?;
        let authority = PublicKey::from_bytes(&r.array()?).map_err(|_| WireError::Invalid {
            field: "invite.authority",
            reason: "invalid Ed25519 public key",
        })?;
        if swarm_id_for(&authority) != swarm_id {
            return Err(WireError::Invalid {
                field: "invite.swarm_id",
                reason: "does not match authority key",
            });
        }
        let swarm_name = r.str("invite.swarm_name", MAX_SWARM_NAME)?.to_owned();
        let cert = SignedCert::decode(r)?;
        if cert.cert_unverified().swarm_id != swarm_id {
            return Err(WireError::Invalid {
                field: "invite.cert",
                reason: "certificate is for another swarm",
            });
        }
        let psk = if r.bool("invite.psk.present")? {
            Some(PreSharedKey::from_bytes(r.array()?))
        } else {
            None
        };
        let n = r.count("invite.bootstrap", MAX_BOOTSTRAP, 4)?;
        let mut bootstrap = Vec::with_capacity(n);
        for _ in 0..n {
            bootstrap.push(r.str("invite.bootstrap", MAX_ADDR_LEN)?.to_owned());
        }
        Ok(Self {
            swarm_name,
            authority,
            cert,
            psk,
            bootstrap,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys::Keypair;
    use crate::swarm::{Role, SwarmAuthority};

    #[test]
    fn invite_round_trip_and_verify() {
        let auth = SwarmAuthority::new(Keypair::from_seed(&[1; 32]));
        let me = Keypair::from_seed(&[2; 32]);
        let cert = auth
            .issue(me.public_key(), Role::Provider, 0, 1000, 1)
            .unwrap();
        let inv = InviteToken::new(
            "lab".into(),
            auth.anchor().authority().to_owned(),
            cert,
            Some(PreSharedKey::from_bytes([7; 32])),
            vec!["/ip4/10.0.0.1/udp/4001/quic-v1".into()],
            10,
        )
        .unwrap();
        let text = inv.to_text();
        assert!(text.starts_with(INVITE_PREFIX));
        let back = InviteToken::from_text(&format!(" {} \n", text.as_str())).unwrap();
        assert_eq!(back, inv);
        assert_eq!(
            back.verify_for(&me.public_key(), 10, 0).unwrap().role,
            Role::Provider
        );
        let stranger = Keypair::from_seed(&[3; 32]).public_key();
        assert_eq!(
            back.verify_for(&stranger, 10, 0),
            Err(CertError::WrongSubject)
        );
        assert_eq!(back.anchor().swarm_id(), auth.swarm_id());
    }

    #[test]
    fn invite_with_cert_from_other_authority_rejected() {
        let auth = SwarmAuthority::new(Keypair::from_seed(&[1; 32]));
        let other = SwarmAuthority::new(Keypair::from_seed(&[4; 32]));
        let me = Keypair::from_seed(&[2; 32]);
        let cert = other
            .issue(me.public_key(), Role::Provider, 0, 1000, 1)
            .unwrap();
        assert!(
            InviteToken::new(
                "x".into(),
                *auth.anchor().authority(),
                cert,
                None,
                vec![],
                10
            )
            .is_err()
        );
    }

    #[test]
    fn garbage_rejected() {
        for s in ["", "csinv1.", "csinv1.!!!", "csinv2.AAAA", "csinv1.AQ"] {
            assert!(InviteToken::from_text(s).is_err(), "{s}");
        }
    }
}
