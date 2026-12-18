use std::fmt;

use k256::ecdsa::SigningKey;
use serde::{Deserialize, Serialize};
use sha3::{Digest, Keccak256};

use crate::error::{Error, Result};
use crate::primitives::{Address, decode_hex_fixed};

pub fn keccak256(data: &[u8]) -> [u8; 32] {
    Keccak256::digest(data).into()
}

/// Secp256k1 signature in the JSON shape `/exchange` expects:
/// `r` and `s` as `0x` hex without leading zeros, `v` as 27 or 28.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Signature {
    pub r: String,
    pub s: String,
    pub v: u8,
}

impl fmt::Debug for Signature {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Signature {{ r: {}, s: {}, v: {} }}", self.r, self.s, self.v)
    }
}

/// Local private-key signer. `Debug` never prints the key.
#[derive(Clone)]
pub struct PrivateKeySigner {
    key: SigningKey,
    address: Address,
}

impl PrivateKeySigner {
    pub fn from_hex(secret: &str) -> Result<Self> {
        let bytes = decode_hex_fixed::<32>(secret.trim())
            .ok_or_else(|| Error::InvalidInput("private key must be 32 bytes of hex".into()))?;
        let key =
            SigningKey::from_slice(&bytes).map_err(|e| Error::InvalidInput(format!("invalid private key: {e}")))?;
        Ok(Self::from_signing_key(key))
    }

    pub fn random() -> Self {
        Self::from_signing_key(SigningKey::random(&mut rand::rngs::OsRng))
    }

    fn from_signing_key(key: SigningKey) -> Self {
        let point = key.verifying_key().to_encoded_point(false);
        // Uncompressed point is 0x04 ‖ X ‖ Y; the address is the last 20 bytes of keccak(X ‖ Y).
        let hash = keccak256(&point.as_bytes()[1..]);
        let mut addr = [0u8; 20];
        addr.copy_from_slice(&hash[12..]);
        Self { key, address: Address(addr) }
    }

    pub fn address(&self) -> Address {
        self.address
    }

    /// Secret key as `0x` hex. Only for writing a freshly generated agent key to a protected file.
    pub fn secret_hex(&self) -> String {
        format!("0x{}", hex::encode(self.key.to_bytes()))
    }

    /// Sign a 32-byte digest (already EIP-712 hashed). Deterministic (RFC 6979) and low-s.
    pub fn sign_hash(&self, digest: &[u8; 32]) -> Result<Signature> {
        let (sig, recid) = self.key.sign_prehash_recoverable(digest).map_err(|e| Error::Signing(e.to_string()))?;
        let bytes = sig.to_bytes();
        Ok(Signature { r: minimal_hex(&bytes[..32]), s: minimal_hex(&bytes[32..]), v: 27 + recid.to_byte() })
    }
}

impl fmt::Debug for PrivateKeySigner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PrivateKeySigner").field("address", &self.address).finish_non_exhaustive()
    }
}

/// `0x`-prefixed hex of a big-endian integer without leading zeros (matches `eth_utils.to_hex(int)`).
fn minimal_hex(bytes: &[u8]) -> String {
    let h = hex::encode(bytes);
    let trimmed = h.trim_start_matches('0');
    if trimmed.is_empty() { "0x0".to_owned() } else { format!("0x{trimmed}") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn address_from_known_key() {
        // Well-known test key: private key 1 → address 0x7e5f…bdf.
        let s =
            PrivateKeySigner::from_hex("0x0000000000000000000000000000000000000000000000000000000000000001").unwrap();
        assert_eq!(s.address().to_string(), "0x7e5f4552091a69125d5dfcb7b8c2659029395bdf");
        assert!(!format!("{s:?}").contains("0000000001"));
    }

    #[test]
    fn minimal_hex_strips_zeros() {
        assert_eq!(minimal_hex(&[0, 0, 1, 0xab]), "0x1ab");
        assert_eq!(minimal_hex(&[0, 0]), "0x0");
    }
}
