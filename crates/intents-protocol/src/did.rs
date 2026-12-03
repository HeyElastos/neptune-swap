use std::fmt;

use ed25519_dalek::VerifyingKey;
use serde::{Deserialize, Serialize};

use crate::Error;

/// Multicodec prefix for an Ed25519 public key (varint 0xed).
const ED25519_PUB: [u8; 2] = [0xed, 0x01];
const PREFIX: &str = "did:key:z";

/// An Ed25519 `did:key`, the only signer type the protocol accepts. Stored as its text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct DidKey(VerifyingKey);

impl DidKey {
    pub fn new(key: VerifyingKey) -> Self {
        Self(key)
    }

    pub fn parse(did: &str) -> Result<Self, Error> {
        let encoded = did.strip_prefix(PREFIX).ok_or(Error::Did("not a base58btc did:key"))?;
        // An Ed25519 did:key is 48 base58 characters: anything much longer is refused before
        // the (quadratic) decode runs.
        if encoded.len() > 64 {
            return Err(Error::Did("too long for a did:key"));
        }
        let bytes = bs58::decode(encoded).into_vec().map_err(|_| Error::Did("bad base58"))?;
        let key = bytes.strip_prefix(&ED25519_PUB).ok_or(Error::Did("not an Ed25519 key"))?;
        let key: [u8; 32] = key.try_into().map_err(|_| Error::Did("wrong key length"))?;
        let key = VerifyingKey::from_bytes(&key).map_err(|_| Error::Did("not a curve point"))?;
        // A small-order key would make every message sealed to it readable by anyone.
        if key.is_weak() {
            return Err(Error::Did("a small-order key"));
        }
        Ok(Self(key))
    }

    pub fn verifying_key(&self) -> &VerifyingKey {
        &self.0
    }
}

impl TryFrom<String> for DidKey {
    type Error = Error;
    fn try_from(did: String) -> Result<Self, Error> {
        Self::parse(&did)
    }
}

impl From<DidKey> for String {
    fn from(did: DidKey) -> Self {
        did.to_string()
    }
}

impl fmt::Display for DidKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut bytes = ED25519_PUB.to_vec();
        bytes.extend_from_slice(self.0.as_bytes());
        write!(f, "{PREFIX}{}", bs58::encode(bytes).into_string())
    }
}

#[cfg(test)]
mod small_order_tests {
    use super::*;

    #[test]
    fn a_small_order_key_is_refused() {
        // The identity point: valid encoding, order 1. Anything sealed to it is readable by all.
        let mut identity = [0u8; 32];
        identity[0] = 1;
        let did = format!("{PREFIX}{}", bs58::encode([ED25519_PUB.as_slice(), &identity].concat()).into_string());
        assert!(matches!(DidKey::parse(&did), Err(Error::Did("a small-order key"))));
    }
}
