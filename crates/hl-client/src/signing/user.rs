use super::eip712::{Eip712Value, domain_separator, hash_struct, signing_hash};
use super::signer::{PrivateKeySigner, Signature};
use crate::error::Result;
use crate::primitives::Address;

/// Chain id the wallet signs user actions with (Arbitrum Sepolia, as the official SDK uses).
/// It does not select the network: `hyperliquidChain` does.
pub const SIGNATURE_CHAIN_ID: u64 = 0x66eee;
pub const SIGNATURE_CHAIN_ID_HEX: &str = "0x66eee";

/// Sign a user-signed action such as `HyperliquidTransaction:ApproveAgent`.
///
/// `fields` must list every signed field in the order of the type definition, starting with
/// `hyperliquidChain`.
pub fn sign_user_signed_action(
    signer: &PrivateKeySigner,
    primary_type: &str,
    fields: &[(&str, &str, Eip712Value)],
) -> Result<Signature> {
    let domain = domain_separator("HyperliquidSignTransaction", "1", SIGNATURE_CHAIN_ID, Address::ZERO);
    let message = hash_struct(primary_type, fields);
    signer.sign_hash(&signing_hash(&domain, &message))
}
