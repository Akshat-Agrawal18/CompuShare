//! Private swarms: authority keys, membership certificates and revocation
//! lists.
//!
//! A swarm is defined by its authority key. Its [`SwarmId`] is derived from
//! the authority public key, so a certificate cannot claim membership of a
//! swarm under a different authority. The authority signs
//! [`MembershipCert`]s (context `compushare/membership/v1`) and
//! [`RevocationList`]s (context `compushare/revocation/v1`). Peers verify
//! certificates against a [`TrustAnchor`] they obtained out of band (an
//! invite token).

use cs_proto::sig::{MEMBERSHIP_CONTEXT, REVOCATION_CONTEXT, SIGNATURE_LEN};
use cs_proto::wire::{Decode, Encode, Reader, WireError, WireResult, Writer};
use cs_proto::{PeerKey, SwarmId};

use crate::keys::{Keypair, PublicKey};

/// Longest validity a certificate may have (5 years).
pub const MAX_CERT_VALIDITY_SECS: u64 = 5 * 365 * 24 * 3600;
/// Most entries in each list of a revocation list.
pub const MAX_REVOCATIONS: usize = 65_536;
/// Encoded size of a [`SignedCert`].
pub const SIGNED_CERT_LEN: usize = 32 + 32 + 1 + 8 + 8 + 8 + SIGNATURE_LEN;

/// Derive the swarm id for an authority public key:
/// `BLAKE3-derive_key("compushare swarm-id v1", authority_pk)`.
pub fn swarm_id_for(authority: &PublicKey) -> SwarmId {
    SwarmId(blake3::derive_key(
        "compushare swarm-id v1",
        authority.as_bytes(),
    ))
}

/// What a member may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Role {
    /// Operates the swarm. May provide and consume.
    Admin = 1,
    /// Serves layers. May also consume.
    Provider = 2,
    /// Uses the swarm only.
    Consumer = 3,
}

impl Role {
    /// Parse the wire value.
    pub fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            1 => Role::Admin,
            2 => Role::Provider,
            3 => Role::Consumer,
            _ => return None,
        })
    }

    /// Whether the role may serve layers and chunks to others.
    pub fn may_provide(self) -> bool {
        matches!(self, Role::Admin | Role::Provider)
    }

    /// Whether the role may open sessions on providers.
    pub fn may_consume(self) -> bool {
        true
    }
}

/// Why a certificate or revocation list was rejected.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CertError {
    /// A field is out of range.
    #[error("invalid: {0}")]
    Invalid(&'static str),
    /// The authority signature does not verify.
    #[error("bad authority signature")]
    BadSignature,
    /// Issued for another swarm.
    #[error("certificate is for another swarm")]
    WrongSwarm,
    /// Before `not_before` (minus skew).
    #[error("certificate not yet valid")]
    NotYetValid,
    /// After `not_after` (plus skew).
    #[error("certificate expired")]
    Expired,
    /// Serial or subject key is revoked.
    #[error("certificate revoked")]
    Revoked,
    /// Certificate subject is not the expected key.
    #[error("certificate subject does not match the peer")]
    WrongSubject,
    /// A revocation list is not newer than the current one.
    #[error("revocation list version {new} is not newer than {current}")]
    StaleRevocations {
        /// Version held.
        current: u64,
        /// Version offered.
        new: u64,
    },
}

/// The body of a membership certificate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MembershipCert {
    /// Swarm the subject belongs to.
    pub swarm_id: SwarmId,
    /// The member's node public key.
    pub subject: PublicKey,
    /// What the member may do.
    pub role: Role,
    /// Unix seconds; valid from.
    pub not_before: u64,
    /// Unix seconds; valid until (exclusive).
    pub not_after: u64,
    /// Authority-assigned serial, used for revocation.
    pub serial: u64,
}

impl MembershipCert {
    fn validate(&self) -> Result<(), CertError> {
        if self.not_after <= self.not_before {
            return Err(CertError::Invalid("not_after <= not_before"));
        }
        if self.not_after - self.not_before > MAX_CERT_VALIDITY_SECS {
            return Err(CertError::Invalid("validity too long"));
        }
        Ok(())
    }
}

impl Encode for MembershipCert {
    fn encode(&self, w: &mut Writer) {
        self.swarm_id.encode(w);
        w.raw(self.subject.as_bytes())
            .u8(self.role as u8)
            .u64(self.not_before)
            .u64(self.not_after)
            .u64(self.serial);
    }
}

impl Decode for MembershipCert {
    fn decode(r: &mut Reader<'_>) -> WireResult<Self> {
        let swarm_id = SwarmId::decode(r)?;
        let subject = PublicKey::from_bytes(&r.array()?).map_err(|_| WireError::Invalid {
            field: "cert.subject",
            reason: "invalid Ed25519 public key",
        })?;
        let rv = r.u8()?;
        let role = Role::from_u8(rv).ok_or(WireError::UnknownVariant {
            field: "cert.role",
            value: u64::from(rv),
        })?;
        let c = MembershipCert {
            swarm_id,
            subject,
            role,
            not_before: r.u64()?,
            not_after: r.u64()?,
            serial: r.u64()?,
        };
        c.validate().map_err(|_| WireError::Invalid {
            field: "cert.validity",
            reason: "bad validity window",
        })?;
        Ok(c)
    }
}

/// A certificate with the authority's signature. Encoding: cert, then 64
/// signature bytes ([`SIGNED_CERT_LEN`] in total).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedCert {
    cert: MembershipCert,
    signature: [u8; SIGNATURE_LEN],
}

impl SignedCert {
    /// The certificate, *unverified*.
    pub fn cert_unverified(&self) -> &MembershipCert {
        &self.cert
    }
}

impl Encode for SignedCert {
    fn encode(&self, w: &mut Writer) {
        self.cert.encode(w);
        w.raw(&self.signature);
    }
}

impl Decode for SignedCert {
    fn decode(r: &mut Reader<'_>) -> WireResult<Self> {
        Ok(Self {
            cert: MembershipCert::decode(r)?,
            signature: r.array()?,
        })
    }
}

/// A revocation list body. Both lists are strictly ascending (canonical).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RevocationList {
    /// Swarm the list applies to.
    pub swarm_id: SwarmId,
    /// Monotonic version; a peer only accepts newer versions.
    pub version: u64,
    /// Unix seconds when issued.
    pub issued_at: u64,
    revoked_serials: Vec<u64>,
    revoked_keys: Vec<[u8; 32]>,
}

impl RevocationList {
    /// Build a list; inputs are sorted and deduplicated.
    pub fn new(
        swarm_id: SwarmId,
        version: u64,
        issued_at: u64,
        mut serials: Vec<u64>,
        keys: Vec<PublicKey>,
    ) -> Result<Self, CertError> {
        serials.sort_unstable();
        serials.dedup();
        let mut keys: Vec<[u8; 32]> = keys.iter().map(|k| k.to_bytes()).collect();
        keys.sort_unstable();
        keys.dedup();
        if serials.len() > MAX_REVOCATIONS || keys.len() > MAX_REVOCATIONS {
            return Err(CertError::Invalid("too many revocations"));
        }
        Ok(Self {
            swarm_id,
            version,
            issued_at,
            revoked_serials: serials,
            revoked_keys: keys,
        })
    }

    /// Whether a certificate is revoked by serial or subject key.
    pub fn is_revoked(&self, cert: &MembershipCert) -> bool {
        self.revoked_serials.binary_search(&cert.serial).is_ok()
            || self.is_key_revoked(&cert.subject)
    }

    /// Whether a key is revoked regardless of certificate.
    pub fn is_key_revoked(&self, key: &PublicKey) -> bool {
        self.revoked_keys.binary_search(key.as_bytes()).is_ok()
    }

    /// Revoked serials, ascending.
    pub fn revoked_serials(&self) -> &[u64] {
        &self.revoked_serials
    }
}

impl Encode for RevocationList {
    fn encode(&self, w: &mut Writer) {
        self.swarm_id.encode(w);
        w.u64(self.version).u64(self.issued_at);
        w.count(self.revoked_serials.len());
        for s in &self.revoked_serials {
            w.u64(*s);
        }
        w.count(self.revoked_keys.len());
        for k in &self.revoked_keys {
            w.raw(k);
        }
    }
}

impl Decode for RevocationList {
    fn decode(r: &mut Reader<'_>) -> WireResult<Self> {
        let swarm_id = SwarmId::decode(r)?;
        let version = r.u64()?;
        let issued_at = r.u64()?;
        let n = r.count("revoked_serials", MAX_REVOCATIONS, 8)?;
        let mut serials = Vec::with_capacity(n);
        for _ in 0..n {
            let s = r.u64()?;
            if serials.last().is_some_and(|p| *p >= s) {
                return Err(WireError::Invalid {
                    field: "revoked_serials",
                    reason: "must be strictly ascending",
                });
            }
            serials.push(s);
        }
        let n = r.count("revoked_keys", MAX_REVOCATIONS, 32)?;
        let mut keys: Vec<[u8; 32]> = Vec::with_capacity(n);
        for _ in 0..n {
            let k: [u8; 32] = r.array()?;
            if keys.last().is_some_and(|p| *p >= k) {
                return Err(WireError::Invalid {
                    field: "revoked_keys",
                    reason: "must be strictly ascending",
                });
            }
            keys.push(k);
        }
        Ok(Self {
            swarm_id,
            version,
            issued_at,
            revoked_serials: serials,
            revoked_keys: keys,
        })
    }
}

/// A revocation list with the authority's signature.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedRevocationList {
    list: RevocationList,
    signature: [u8; SIGNATURE_LEN],
}

impl SignedRevocationList {
    /// The list, before its signature is checked. Use it only for cheap
    /// pre-checks (swarm, version); trust it only after
    /// [`TrustAnchor::accept_revocations`] returns it.
    pub fn list_unverified(&self) -> &RevocationList {
        &self.list
    }
}

impl Encode for SignedRevocationList {
    fn encode(&self, w: &mut Writer) {
        self.list.encode(w);
        w.raw(&self.signature);
    }
}

impl Decode for SignedRevocationList {
    fn decode(r: &mut Reader<'_>) -> WireResult<Self> {
        Ok(Self {
            list: RevocationList::decode(r)?,
            signature: r.array()?,
        })
    }
}

/// The swarm's certificate authority (holds the secret key).
#[derive(Debug)]
pub struct SwarmAuthority {
    key: Keypair,
}

impl SwarmAuthority {
    /// Wrap an authority key pair.
    pub fn new(key: Keypair) -> Self {
        Self { key }
    }

    /// The trust anchor members verify against.
    pub fn anchor(&self) -> TrustAnchor {
        TrustAnchor::new(self.key.public_key())
    }

    /// The swarm id.
    pub fn swarm_id(&self) -> SwarmId {
        swarm_id_for(&self.key.public_key())
    }

    /// Issue a certificate.
    pub fn issue(
        &self,
        subject: PublicKey,
        role: Role,
        not_before: u64,
        not_after: u64,
        serial: u64,
    ) -> Result<SignedCert, CertError> {
        let cert = MembershipCert {
            swarm_id: self.swarm_id(),
            subject,
            role,
            not_before,
            not_after,
            serial,
        };
        cert.validate()?;
        let signature = self.key.sign(MEMBERSHIP_CONTEXT, &cert.to_bytes());
        Ok(SignedCert { cert, signature })
    }

    /// Sign a revocation list. Its `swarm_id` must be this swarm's.
    pub fn sign_revocations(
        &self,
        list: RevocationList,
    ) -> Result<SignedRevocationList, CertError> {
        if list.swarm_id != self.swarm_id() {
            return Err(CertError::WrongSwarm);
        }
        let signature = self.key.sign(REVOCATION_CONTEXT, &list.to_bytes());
        Ok(SignedRevocationList { list, signature })
    }
}

/// A verified member.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Member {
    /// The member's node key.
    pub subject: PublicKey,
    /// Role granted.
    pub role: Role,
    /// Certificate serial.
    pub serial: u64,
    /// Unix seconds when the certificate stops being valid.
    pub not_after: u64,
}

/// The public authority key of a swarm, used to verify certificates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TrustAnchor {
    authority: PublicKey,
    swarm_id: SwarmId,
}

impl TrustAnchor {
    /// Anchor for an authority key.
    pub fn new(authority: PublicKey) -> Self {
        Self {
            authority,
            swarm_id: swarm_id_for(&authority),
        }
    }

    /// The authority key.
    pub fn authority(&self) -> &PublicKey {
        &self.authority
    }

    /// The swarm id.
    pub fn swarm_id(&self) -> SwarmId {
        self.swarm_id
    }

    /// Verify a certificate at `now` (Unix seconds) with `skew_secs` of clock
    /// tolerance, optionally against a revocation list.
    pub fn verify_cert(
        &self,
        cert: &SignedCert,
        now: u64,
        skew_secs: u64,
        revocations: Option<&RevocationList>,
    ) -> Result<Member, CertError> {
        let c = &cert.cert;
        c.validate()?;
        if !self
            .authority
            .verify(MEMBERSHIP_CONTEXT, &c.to_bytes(), &cert.signature)
        {
            return Err(CertError::BadSignature);
        }
        if c.swarm_id != self.swarm_id {
            return Err(CertError::WrongSwarm);
        }
        if now.saturating_add(skew_secs) < c.not_before {
            return Err(CertError::NotYetValid);
        }
        if now >= c.not_after.saturating_add(skew_secs) {
            return Err(CertError::Expired);
        }
        if revocations.is_some_and(|rl| rl.swarm_id == self.swarm_id && rl.is_revoked(c)) {
            return Err(CertError::Revoked);
        }
        Ok(Member {
            subject: c.subject,
            role: c.role,
            serial: c.serial,
            not_after: c.not_after,
        })
    }

    /// Verify a certificate presented by a specific peer: as
    /// [`Self::verify_cert`], and the subject must equal `peer`.
    pub fn verify_peer(
        &self,
        peer: &PeerKey,
        cert: &SignedCert,
        now: u64,
        skew_secs: u64,
        revocations: Option<&RevocationList>,
    ) -> Result<Member, CertError> {
        let m = self.verify_cert(cert, now, skew_secs, revocations)?;
        if m.subject.as_bytes() != &peer.0 {
            return Err(CertError::WrongSubject);
        }
        Ok(m)
    }

    /// Verify a signed revocation list and accept it only if it is newer
    /// than `current`.
    pub fn accept_revocations(
        &self,
        current: Option<&RevocationList>,
        new: SignedRevocationList,
    ) -> Result<RevocationList, CertError> {
        // Cheap checks first, so a stale or foreign list costs no
        // signature check.
        if new.list.swarm_id != self.swarm_id {
            return Err(CertError::WrongSwarm);
        }
        if let Some(cur) = current
            && new.list.version <= cur.version
        {
            return Err(CertError::StaleRevocations {
                current: cur.version,
                new: new.list.version,
            });
        }
        if !self
            .authority
            .verify(REVOCATION_CONTEXT, &new.list.to_bytes(), &new.signature)
        {
            return Err(CertError::BadSignature);
        }
        Ok(new.list)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> (SwarmAuthority, Keypair) {
        (
            SwarmAuthority::new(Keypair::from_seed(&[1; 32])),
            Keypair::from_seed(&[2; 32]),
        )
    }

    #[test]
    fn issue_and_verify() {
        let (a, m) = setup();
        let c = a
            .issue(m.public_key(), Role::Provider, 100, 1000, 1)
            .unwrap();
        let c = SignedCert::from_bytes(&c.to_bytes()).unwrap();
        assert_eq!(c.to_bytes().len(), SIGNED_CERT_LEN);
        let mem = a.anchor().verify_cert(&c, 500, 60, None).unwrap();
        assert_eq!(mem.role, Role::Provider);
        assert!(
            a.anchor()
                .verify_peer(&m.public_key().to_peer_key(), &c, 500, 60, None)
                .is_ok()
        );
        let other = Keypair::from_seed(&[3; 32]).public_key().to_peer_key();
        assert_eq!(
            a.anchor().verify_peer(&other, &c, 500, 60, None),
            Err(CertError::WrongSubject)
        );
    }

    #[test]
    fn time_window_with_skew() {
        let (a, m) = setup();
        let c = a
            .issue(m.public_key(), Role::Consumer, 100, 1000, 1)
            .unwrap();
        let t = a.anchor();
        assert!(t.verify_cert(&c, 50, 60, None).is_ok());
        assert_eq!(t.verify_cert(&c, 30, 60, None), Err(CertError::NotYetValid));
        assert!(t.verify_cert(&c, 1050, 60, None).is_ok());
        assert_eq!(t.verify_cert(&c, 1060, 60, None), Err(CertError::Expired));
    }

    #[test]
    fn other_authority_rejected() {
        let (a, m) = setup();
        let c = a.issue(m.public_key(), Role::Admin, 0, 10, 1).unwrap();
        let evil = SwarmAuthority::new(Keypair::from_seed(&[9; 32]));
        assert_eq!(
            evil.anchor().verify_cert(&c, 5, 0, None),
            Err(CertError::BadSignature)
        );
    }

    #[test]
    fn revocation_by_serial_and_key() {
        let (a, m) = setup();
        let c = a.issue(m.public_key(), Role::Provider, 0, 10, 7).unwrap();
        let t = a.anchor();
        let rl = RevocationList::new(a.swarm_id(), 1, 0, vec![7], vec![]).unwrap();
        let rl = t
            .accept_revocations(None, a.sign_revocations(rl).unwrap())
            .unwrap();
        assert_eq!(t.verify_cert(&c, 5, 0, Some(&rl)), Err(CertError::Revoked));
        let rl2 = RevocationList::new(a.swarm_id(), 2, 0, vec![], vec![m.public_key()]).unwrap();
        let signed = a.sign_revocations(rl2).unwrap();
        let signed = SignedRevocationList::from_bytes(&signed.to_bytes()).unwrap();
        let rl2 = t.accept_revocations(Some(&rl), signed.clone()).unwrap();
        assert_eq!(t.verify_cert(&c, 5, 0, Some(&rl2)), Err(CertError::Revoked));
        assert!(matches!(
            t.accept_revocations(Some(&rl2), signed),
            Err(CertError::StaleRevocations { .. })
        ));
    }

    #[test]
    fn unsorted_revocations_rejected_on_decode() {
        let (a, _) = setup();
        let rl = RevocationList::new(a.swarm_id(), 1, 0, vec![1, 2], vec![]).unwrap();
        let mut b = rl.to_bytes();
        // Swap the two serials: offset 32 + 8 + 8 + 4.
        let o = 52;
        b[o] = 2;
        b[o + 8] = 1;
        assert!(RevocationList::from_bytes(&b).is_err());
    }

    #[test]
    fn swarm_id_depends_on_authority() {
        let a = Keypair::from_seed(&[1; 32]).public_key();
        let b = Keypair::from_seed(&[2; 32]).public_key();
        assert_ne!(swarm_id_for(&a), swarm_id_for(&b));
    }
}
