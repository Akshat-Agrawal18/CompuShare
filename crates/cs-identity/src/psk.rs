//! libp2p private-network (pnet) pre-shared keys.
//!
//! The file format is the one `libp2p-pnet` and go-libp2p use:
//!
//! ```text
//! /key/swarm/psk/1.0.0/
//! /base16/
//! <64 hex digits>
//! ```

use std::path::Path;

use subtle::ConstantTimeEq;
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use crate::{IdentityError, fsutil};

const HEADER: &str = "/key/swarm/psk/1.0.0/";
const ENCODING: &str = "/base16/";

/// A 32-byte pnet key. Zeroized on drop; compared in constant time; never
/// printed.
#[derive(Clone, Zeroize, ZeroizeOnDrop)]
pub struct PreSharedKey([u8; 32]);

impl std::fmt::Debug for PreSharedKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PreSharedKey(<redacted>)")
    }
}

impl PartialEq for PreSharedKey {
    fn eq(&self, other: &Self) -> bool {
        self.0.ct_eq(&other.0).into()
    }
}

impl Eq for PreSharedKey {}

impl PreSharedKey {
    /// Generate a random key.
    pub fn generate() -> Result<Self, IdentityError> {
        let mut k = [0u8; 32];
        getrandom::fill(&mut k).map_err(|_| IdentityError::Random)?;
        Ok(Self(k))
    }

    /// Wrap raw bytes.
    pub fn from_bytes(b: [u8; 32]) -> Self {
        Self(b)
    }

    /// Raw key bytes (for `libp2p_pnet::PreSharedKey::new`).
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// Short public fingerprint for display: first 8 bytes of
    /// `BLAKE3-derive_key("compushare psk-fingerprint v1", key)` as hex.
    /// Safe to show; it does not reveal the key.
    pub fn fingerprint(&self) -> String {
        let d = blake3::derive_key("compushare psk-fingerprint v1", &self.0);
        d[..8].iter().map(|b| format!("{b:02x}")).collect()
    }

    /// Encode in the pnet file format.
    pub fn to_pnet_string(&self) -> Zeroizing<String> {
        let mut s = Zeroizing::new(String::with_capacity(HEADER.len() + ENCODING.len() + 67));
        s.push_str(HEADER);
        s.push('\n');
        s.push_str(ENCODING);
        s.push('\n');
        for b in self.0 {
            s.push(char::from(b"0123456789abcdef"[usize::from(b >> 4)]));
            s.push(char::from(b"0123456789abcdef"[usize::from(b & 0xf)]));
        }
        s.push('\n');
        s
    }

    /// Parse the pnet file format (trailing newline and `\r\n` accepted).
    pub fn from_pnet_str(s: &str) -> Result<Self, IdentityError> {
        let mut lines = s.lines();
        if lines.next() != Some(HEADER) {
            return Err(IdentityError::Format("missing pnet psk header"));
        }
        if lines.next().map(str::trim_end) != Some(ENCODING) {
            return Err(IdentityError::Format("pnet psk must use /base16/"));
        }
        let hex = lines
            .next()
            .ok_or(IdentityError::Format("missing pnet psk key line"))?
            .trim_end();
        if lines.any(|l| !l.trim().is_empty()) {
            return Err(IdentityError::Format("trailing data in pnet psk"));
        }
        let hb = hex.as_bytes();
        if hb.len() != 64 {
            return Err(IdentityError::Format("pnet psk must be 64 hex digits"));
        }
        let mut out = [0u8; 32];
        for (i, pair) in hb.chunks_exact(2).enumerate() {
            let hi = char::from(pair[0]).to_digit(16);
            let lo = char::from(pair[1]).to_digit(16);
            match (hi, lo) {
                (Some(h), Some(l)) => out[i] = (h * 16 + l) as u8,
                _ => {
                    out.zeroize();
                    return Err(IdentityError::Format("pnet psk is not hex"));
                }
            }
        }
        Ok(Self(out))
    }

    /// Save to a new `0600` file (never overwrites).
    pub fn save_new(&self, path: &Path) -> Result<(), IdentityError> {
        fsutil::write_new_private(path, self.to_pnet_string().as_bytes())
    }

    /// Load from a file, refusing group/other-accessible files on Unix.
    pub fn load(path: &Path) -> Result<Self, IdentityError> {
        let b = fsutil::read_private(path, 256)?;
        let s =
            std::str::from_utf8(&b).map_err(|_| IdentityError::Format("psk file is not UTF-8"))?;
        Self::from_pnet_str(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pnet_format_round_trip() {
        let k = PreSharedKey::from_bytes([0x5a; 32]);
        let s = k.to_pnet_string();
        assert_eq!(
            s.as_str(),
            format!("/key/swarm/psk/1.0.0/\n/base16/\n{}\n", "5a".repeat(32))
        );
        assert_eq!(PreSharedKey::from_pnet_str(&s).unwrap(), k);
        // Uppercase and CRLF accepted, as libp2p does.
        let crlf = format!(
            "/key/swarm/psk/1.0.0/\r\n/base16/\r\n{}\r\n",
            "5A".repeat(32)
        );
        assert_eq!(PreSharedKey::from_pnet_str(&crlf).unwrap(), k);
    }

    #[test]
    fn bad_formats_rejected() {
        for s in [
            "",
            "/key/swarm/psk/1.0.0/\n/base64/\nAAAA\n",
            "/key/swarm/psk/1.0.0/\n/base16/\nzz\n",
            &format!(
                "/key/swarm/psk/1.0.0/\n/base16/\n{}\nextra\n",
                "00".repeat(32)
            ),
        ] {
            assert!(PreSharedKey::from_pnet_str(s).is_err(), "{s:?}");
        }
    }

    #[test]
    fn debug_redacted() {
        assert_eq!(
            format!("{:?}", PreSharedKey::from_bytes([1; 32])),
            "PreSharedKey(<redacted>)"
        );
    }
}
