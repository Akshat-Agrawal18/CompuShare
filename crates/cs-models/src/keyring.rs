//! Trusted manifest publishers.
//!
//! Text format, one publisher per line, `#` starts a comment:
//!
//! ```text
//! # name   base64url Ed25519 public key
//! compushare AbC...xyz
//! ```

use std::collections::BTreeMap;

use cs_identity::PublicKey;

use crate::ModelError;

/// Publisher keys whose manifests are accepted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PublisherKeyring {
    keys: BTreeMap<PublicKey, String>,
}

impl PublisherKeyring {
    /// Empty keyring (trusts nobody).
    pub fn new() -> Self {
        Self::default()
    }

    /// Trust `key` under a display name. Whitespace and `#` in the name
    /// become `_`: the text format could not be read back with them.
    pub fn add(&mut self, name: &str, key: PublicKey) {
        let mut name = name.replace(|c: char| c.is_whitespace() || c == '#', "_");
        if name.is_empty() {
            name.push('_');
        }
        self.keys.insert(key, name);
    }

    /// Stop trusting `key`.
    pub fn remove(&mut self, key: &PublicKey) -> bool {
        self.keys.remove(key).is_some()
    }

    /// Whether `key` is trusted.
    pub fn is_trusted(&self, key: &PublicKey) -> bool {
        self.keys.contains_key(key)
    }

    /// Display name of a trusted key.
    pub fn name_of(&self, key: &PublicKey) -> Option<&str> {
        self.keys.get(key).map(String::as_str)
    }

    /// Number of keys.
    pub fn len(&self) -> usize {
        self.keys.len()
    }

    /// Whether empty.
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// Parse the text format.
    pub fn parse(text: &str) -> Result<Self, ModelError> {
        let mut k = Self::new();
        for (i, line) in text.lines().enumerate() {
            let line = line.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            let mut parts = line.split_whitespace();
            let (Some(name), Some(key), None) = (parts.next(), parts.next(), parts.next()) else {
                return Err(ModelError::Keyring(format!(
                    "line {}: expected `name key`",
                    i + 1
                )));
            };
            let pk = PublicKey::from_base64(key)
                .map_err(|e| ModelError::Keyring(format!("line {}: {e}", i + 1)))?;
            k.add(name, pk);
        }
        Ok(k)
    }

    /// Render the text format.
    pub fn to_text(&self) -> String {
        let mut s = String::new();
        for (k, n) in &self.keys {
            s.push_str(n);
            s.push(' ');
            s.push_str(&k.to_base64());
            s.push('\n');
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cs_identity::Keypair;

    #[test]
    fn parse_round_trip() {
        let mut k = PublisherKeyring::new();
        k.add("a", Keypair::from_seed(&[1; 32]).public_key());
        k.add("b", Keypair::from_seed(&[2; 32]).public_key());
        let t = format!("# comment\n\n{}", k.to_text());
        assert_eq!(PublisherKeyring::parse(&t).unwrap(), k);
        assert!(PublisherKeyring::parse("a").is_err());
        assert!(PublisherKeyring::parse("a notakey").is_err());
        assert!(PublisherKeyring::parse("a b c").is_err());
    }

    #[test]
    fn awkward_names_stay_readable() {
        let mut k = PublisherKeyring::new();
        k.add("Jane #1\nx", Keypair::from_seed(&[1; 32]).public_key());
        k.add("", Keypair::from_seed(&[2; 32]).public_key());
        assert_eq!(PublisherKeyring::parse(&k.to_text()).unwrap(), k);
    }
}
