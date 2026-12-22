//! `/compushare/2/auth`: private-swarm membership handshake.
//!
//! Right after a connection is established both sides send an
//! [`AuthRequest`] carrying their membership certificate and the newest
//! revocation list they hold. The receiver verifies the certificate against
//! the swarm's trust anchor and revocation list, checks that its subject is
//! the Ed25519 key behind the remote libp2p peer id (which Noise has already
//! authenticated), and answers with its own [`AuthHello`]. Anything else
//! gets `Unauthorized`, after which the connection is closed.
//!
//! Revocation lists are authority-signed, so they are accepted from anyone
//! as long as they verify and are newer than the one held; this is how
//! revocations spread through a swarm.

use cs_identity::{
    CertError, Member, RevocationList, SignedCert, SignedRevocationList, TrustAnchor,
};
use cs_proto::frame::Message;
use cs_proto::wire::{Decode, Encode, Reader, WireError, WireResult, Writer};
use cs_proto::{ErrorMsg, SwarmId};
use libp2p::PeerId;

use crate::keys::key_from_peer_id;

/// Protocol name.
pub const PROTOCOL: &str = "/compushare/2/auth";
/// Frame limit: a certificate plus a revocation list of up to 65 536 serials
/// and 65 536 keys.
pub const MAX_AUTH_FRAME: usize = 3 * 1024 * 1024;
/// Wire version of [`AuthHello`].
const AUTH_VERSION: u8 = 1;

/// What each side presents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthHello {
    /// Swarm the sender believes it is in.
    pub swarm_id: SwarmId,
    /// The sender's membership certificate.
    pub cert: SignedCert,
    /// The newest revocation list the sender holds.
    pub revocations: Option<SignedRevocationList>,
}

impl Encode for AuthHello {
    fn encode(&self, w: &mut Writer) {
        w.u8(AUTH_VERSION);
        self.swarm_id.encode(w);
        self.cert.encode(w);
        match &self.revocations {
            Some(r) => {
                w.bool(true);
                r.encode(w);
            }
            None => {
                w.bool(false);
            }
        }
    }
}

impl Decode for AuthHello {
    fn decode(r: &mut Reader<'_>) -> WireResult<Self> {
        let v = r.u8()?;
        if v != AUTH_VERSION {
            return Err(WireError::UnknownVariant {
                field: "auth.version",
                value: u64::from(v),
            });
        }
        let swarm_id = SwarmId::decode(r)?;
        let cert = SignedCert::decode(r)?;
        let revocations = if r.bool("auth.revocations.present")? {
            Some(SignedRevocationList::decode(r)?)
        } else {
            None
        };
        Ok(Self {
            swarm_id,
            cert,
            revocations,
        })
    }
}

/// Request: the dialer's (or either side's) hello.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthRequest(pub AuthHello);

impl Encode for AuthRequest {
    fn encode(&self, w: &mut Writer) {
        self.0.encode(w);
    }
}

impl Decode for AuthRequest {
    fn decode(r: &mut Reader<'_>) -> WireResult<Self> {
        Ok(Self(AuthHello::decode(r)?))
    }
}

impl Message for AuthRequest {
    const MAX_FRAME: usize = MAX_AUTH_FRAME;
}

/// Response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthResponse {
    /// Tag 1: accepted; the responder's hello.
    Ok(Box<AuthHello>),
    /// Tag 255: refused.
    Error(ErrorMsg),
}

impl Encode for AuthResponse {
    fn encode(&self, w: &mut Writer) {
        match self {
            AuthResponse::Ok(h) => {
                w.u8(1);
                h.encode(w);
            }
            AuthResponse::Error(e) => {
                w.u8(255);
                e.encode(w);
            }
        }
    }
}

impl Decode for AuthResponse {
    fn decode(r: &mut Reader<'_>) -> WireResult<Self> {
        match r.u8()? {
            1 => Ok(AuthResponse::Ok(Box::new(AuthHello::decode(r)?))),
            255 => Ok(AuthResponse::Error(ErrorMsg::decode(r)?)),
            t => Err(WireError::UnknownVariant {
                field: "auth_response.tag",
                value: u64::from(t),
            }),
        }
    }
}

impl Message for AuthResponse {
    const MAX_FRAME: usize = MAX_AUTH_FRAME;
}

/// Why a peer was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AuthFailure {
    /// The peer id is not an Ed25519 identity.
    #[error("peer id does not carry an Ed25519 key")]
    NotEd25519,
    /// The hello names another swarm.
    #[error("peer is in another swarm")]
    WrongSwarm,
    /// The certificate failed verification.
    #[error("certificate rejected: {0}")]
    Cert(#[from] CertError),
}

/// Membership checks for one private swarm.
#[derive(Debug, Clone)]
pub struct Gate {
    anchor: TrustAnchor,
    own: AuthHello,
    revocations: Option<RevocationList>,
    skew_secs: u64,
}

impl Gate {
    /// A gate for the swarm of `anchor`, presenting `own_cert`.
    pub fn new(
        anchor: TrustAnchor,
        own_cert: SignedCert,
        revocations: Option<SignedRevocationList>,
        skew_secs: u64,
    ) -> Result<Self, CertError> {
        let list = match &revocations {
            Some(srl) => Some(anchor.accept_revocations(None, srl.clone())?),
            None => None,
        };
        Ok(Self {
            own: AuthHello {
                swarm_id: anchor.swarm_id(),
                cert: own_cert,
                revocations,
            },
            anchor,
            revocations: list,
            skew_secs,
        })
    }

    /// The swarm id.
    pub fn swarm_id(&self) -> SwarmId {
        self.anchor.swarm_id()
    }

    /// The trust anchor.
    pub fn anchor(&self) -> &TrustAnchor {
        &self.anchor
    }

    /// What this node presents.
    pub fn own_hello(&self) -> &AuthHello {
        &self.own
    }

    /// The current revocation list.
    pub fn revocations(&self) -> Option<&RevocationList> {
        self.revocations.as_ref()
    }

    /// Accept `srl` if it verifies and is newer than the current list.
    /// Returns whether the list changed.
    pub fn offer_revocations(&mut self, srl: &SignedRevocationList) -> bool {
        let l = srl.list_unverified();
        if l.swarm_id != self.anchor.swarm_id()
            || self
                .revocations
                .as_ref()
                .is_some_and(|cur| l.version <= cur.version)
        {
            return false;
        }
        match self
            .anchor
            .accept_revocations(self.revocations.as_ref(), srl.clone())
        {
            Ok(list) => {
                tracing::info!(
                    version = list.version,
                    "accepted newer swarm revocation list"
                );
                self.revocations = Some(list);
                self.own.revocations = Some(srl.clone());
                true
            }
            Err(_) => false,
        }
    }

    /// Verify a hello from `peer` at `now`. Revocations it carries are
    /// considered only once its certificate checks out, so a non-member
    /// cannot make us verify (or store) a list. Returns the member and
    /// whether our revocation list changed.
    pub fn verify(
        &mut self,
        peer: &PeerId,
        hello: &AuthHello,
        now: u64,
    ) -> (Result<Member, AuthFailure>, bool) {
        if let Err(e) = self.check(peer, hello, now) {
            return (Err(e), false);
        }
        let updated = hello
            .revocations
            .as_ref()
            .is_some_and(|srl| self.offer_revocations(srl));
        // A newer list may revoke the sender itself.
        (self.check(peer, hello, now), updated)
    }

    fn check(&self, peer: &PeerId, hello: &AuthHello, now: u64) -> Result<Member, AuthFailure> {
        let key = key_from_peer_id(peer).ok_or(AuthFailure::NotEd25519)?;
        if hello.swarm_id != self.anchor.swarm_id() {
            return Err(AuthFailure::WrongSwarm);
        }
        Ok(self.anchor.verify_peer(
            &key,
            &hello.cert,
            now,
            self.skew_secs,
            self.revocations.as_ref(),
        )?)
    }

    /// Re-check an already accepted member (expiry, new revocations).
    pub fn still_valid(&self, member: &Member, now: u64) -> bool {
        if now >= member.not_after.saturating_add(self.skew_secs) {
            return false;
        }
        match &self.revocations {
            Some(rl) => {
                !rl.is_key_revoked(&member.subject)
                    && rl.revoked_serials().binary_search(&member.serial).is_err()
            }
            None => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cs_identity::{Keypair, Role, SwarmAuthority};

    use crate::keys::libp2p_keypair;

    fn pid(k: &Keypair) -> PeerId {
        libp2p_keypair(k).unwrap().public().to_peer_id()
    }

    struct Fx {
        auth: SwarmAuthority,
        a: Keypair,
        b: Keypair,
        gate: Gate,
    }

    fn fx() -> Fx {
        let auth = SwarmAuthority::new(Keypair::from_seed(&[1; 32]));
        let a = Keypair::from_seed(&[2; 32]);
        let b = Keypair::from_seed(&[3; 32]);
        let ca = auth
            .issue(a.public_key(), Role::Admin, 0, 10_000, 1)
            .unwrap();
        let gate = Gate::new(auth.anchor(), ca, None, 60).unwrap();
        Fx { auth, a, b, gate }
    }

    fn hello(fx: &Fx, k: &Keypair, serial: u64) -> AuthHello {
        AuthHello {
            swarm_id: fx.auth.swarm_id(),
            cert: fx
                .auth
                .issue(k.public_key(), Role::Provider, 0, 10_000, serial)
                .unwrap(),
            revocations: None,
        }
    }

    #[test]
    fn member_accepted_and_wire_round_trip() {
        let mut f = fx();
        let h = hello(&f, &f.b, 2);
        let (m, upd) = f.gate.verify(&pid(&f.b), &h, 100);
        assert_eq!(m.unwrap().role, Role::Provider);
        assert!(!upd);
        let req = AuthRequest(h);
        assert_eq!(AuthRequest::from_bytes(&req.to_bytes()).unwrap(), req);
    }

    #[test]
    fn cert_for_other_key_rejected() {
        let mut f = fx();
        let h = hello(&f, &f.b, 2);
        // Presented by `a`'s peer id: subject mismatch.
        let (m, _) = f.gate.verify(&pid(&f.a), &h, 100);
        assert_eq!(m, Err(AuthFailure::Cert(CertError::WrongSubject)));
    }

    #[test]
    fn foreign_swarm_rejected() {
        let mut f = fx();
        let other = SwarmAuthority::new(Keypair::from_seed(&[9; 32]));
        let h = AuthHello {
            swarm_id: other.swarm_id(),
            cert: other
                .issue(f.b.public_key(), Role::Provider, 0, 10_000, 1)
                .unwrap(),
            revocations: None,
        };
        assert_eq!(
            f.gate.verify(&pid(&f.b), &h, 100).0,
            Err(AuthFailure::WrongSwarm)
        );
        // Right swarm id but a certificate from another authority.
        let h2 = AuthHello {
            swarm_id: f.auth.swarm_id(),
            ..h
        };
        assert!(matches!(
            f.gate.verify(&pid(&f.b), &h2, 100).0,
            Err(AuthFailure::Cert(_))
        ));
    }

    #[test]
    fn expired_cert_rejected() {
        let mut f = fx();
        let h = hello(&f, &f.b, 2);
        assert_eq!(
            f.gate.verify(&pid(&f.b), &h, 20_000).0,
            Err(AuthFailure::Cert(CertError::Expired))
        );
    }

    #[test]
    fn revocation_spreads_and_applies() {
        let mut f = fx();
        let h = hello(&f, &f.b, 2);
        let m = f.gate.verify(&pid(&f.b), &h, 100).0.unwrap();
        let rl = RevocationList::new(f.auth.swarm_id(), 1, 100, vec![2], vec![]).unwrap();
        let srl = f.auth.sign_revocations(rl).unwrap();
        // A third member gossips the list.
        let mut h3 = hello(&f, &Keypair::from_seed(&[4; 32]), 3);
        h3.revocations = Some(srl.clone());
        let (_, upd) = f.gate.verify(&pid(&Keypair::from_seed(&[4; 32])), &h3, 100);
        assert!(upd);
        assert!(!f.gate.still_valid(&m, 100));
        assert_eq!(
            f.gate.verify(&pid(&f.b), &h, 100).0,
            Err(AuthFailure::Cert(CertError::Revoked))
        );
        // Same version again is not "newer".
        assert!(!f.gate.offer_revocations(&srl));
        assert_eq!(f.gate.own_hello().revocations.as_ref(), Some(&srl));
    }

    #[test]
    fn non_member_cannot_push_revocations() {
        let mut f = fx();
        let rl = RevocationList::new(f.auth.swarm_id(), 1, 100, vec![2], vec![]).unwrap();
        let srl = f.auth.sign_revocations(rl).unwrap();
        // A valid list, carried by a hello whose certificate has expired.
        let mut h = hello(&f, &f.b, 2);
        h.revocations = Some(srl);
        let (m, upd) = f.gate.verify(&pid(&f.b), &h, 20_000);
        assert!(m.is_err());
        assert!(!upd);
        assert!(f.gate.revocations().is_none());
    }

    #[test]
    fn forged_revocation_list_ignored() {
        let mut f = fx();
        let other = SwarmAuthority::new(Keypair::from_seed(&[9; 32]));
        let rl = RevocationList::new(other.swarm_id(), 5, 100, vec![1], vec![]).unwrap();
        let srl = other.sign_revocations(rl).unwrap();
        assert!(!f.gate.offer_revocations(&srl));
        assert!(f.gate.revocations().is_none());
    }
}
