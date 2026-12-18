use serde::Serialize;

use super::eip712::{Eip712Value, domain_separator, hash_struct, signing_hash};
use super::signer::{PrivateKeySigner, Signature, keccak256};
use crate::error::Result;
use crate::primitives::Address;

/// `keccak(msgpack(action) ‖ nonce_be8 ‖ vault_flag[‖ vault] [‖ 0x00 ‖ expires_be8])`.
///
/// `action` must serialize with fields in exactly the order the exchange expects
/// (msgpack maps are ordered); the types in [`crate::types::exchange`] guarantee that.
pub fn action_hash<T: Serialize + ?Sized>(
    action: &T,
    vault_address: Option<Address>,
    nonce: u64,
    expires_after: Option<u64>,
) -> Result<[u8; 32]> {
    let mut data = rmp_serde::to_vec_named(action)?;
    data.extend_from_slice(&nonce.to_be_bytes());
    match vault_address {
        None => data.push(0),
        Some(v) => {
            data.push(1);
            data.extend_from_slice(v.as_bytes());
        }
    }
    if let Some(t) = expires_after {
        data.push(0);
        data.extend_from_slice(&t.to_be_bytes());
    }
    Ok(keccak256(&data))
}

/// Sign an L1 action (order, cancel, modify, leverage, scheduleCancel…).
pub fn sign_l1_action<T: Serialize + ?Sized>(
    signer: &PrivateKeySigner,
    action: &T,
    vault_address: Option<Address>,
    nonce: u64,
    expires_after: Option<u64>,
    is_mainnet: bool,
) -> Result<Signature> {
    let connection_id = action_hash(action, vault_address, nonce, expires_after)?;
    let domain = domain_separator("Exchange", "1", 1337, Address::ZERO);
    let agent = hash_struct(
        "Agent",
        &[
            ("source", "string", Eip712Value::String(if is_mainnet { "a" } else { "b" }.into())),
            ("connectionId", "bytes32", Eip712Value::Bytes32(connection_id)),
        ],
    );
    signer.sign_hash(&signing_hash(&domain, &agent))
}
