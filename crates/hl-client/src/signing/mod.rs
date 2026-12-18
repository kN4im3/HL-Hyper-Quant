//! Signing for Hyperliquid actions.
//!
//! Two schemes exist:
//! - **L1 actions** (orders, cancels, leverage…): `keccak(msgpack(action) ‖ nonce ‖ vault ‖ expiresAfter)`
//!   becomes the `connectionId` of a "phantom agent", which is signed as EIP-712 under the
//!   `Exchange` domain (chainId 1337). Agent (API) wallets can sign these.
//! - **User-signed actions** (approve agent, transfers…): the action fields are signed
//!   directly as EIP-712 under the `HyperliquidSignTransaction` domain. These need the main
//!   wallet. The trading engine only ever holds an agent key, so it cannot move funds.

mod eip712;
mod l1;
mod signer;
mod user;

pub use eip712::{Eip712Value, domain_separator, hash_struct, signing_hash};
pub use l1::{action_hash, sign_l1_action};
pub use signer::{PrivateKeySigner, Signature, keccak256};
pub use user::{SIGNATURE_CHAIN_ID, SIGNATURE_CHAIN_ID_HEX, sign_user_signed_action};
