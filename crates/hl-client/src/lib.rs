//! Hyperliquid client: REST (`/info`, `/exchange`), WebSocket, and EIP-712 signing.
//!
//! Covers the default perp DEX, builder-deployed HIP-3 perp DEXs (e.g. `xyz:NVDA`) and spot.
//!
//! Layout:
//! - [`info`]: read-only queries (metadata, books, account state).
//! - [`exchange`]: signed actions (orders, cancels, leverage, dead-man switch).
//! - [`ws`]: WebSocket subscriptions with automatic reconnect and resubscribe.
//! - [`universe`]: coin name → asset id resolution, including HIP-3 offsets.
//! - [`signing`]: L1 action hashing (msgpack + keccak) and EIP-712 signatures.
//! - [`wire`]: price / size formatting and rounding rules.

pub mod error;
pub mod exchange;
pub mod info;
pub mod network;
pub mod nonce;
pub mod primitives;
pub mod proxy;
pub mod signing;
pub mod types;
pub mod universe;
pub mod wire;
pub mod ws;

pub use error::{Error, Result};
pub use exchange::ExchangeClient;
pub use info::InfoClient;
pub use network::Network;
pub use primitives::{Address, Cloid};
pub use signing::PrivateKeySigner;
pub use universe::{AssetInfo, AssetKind, Universe};
pub use ws::{WsClient, WsEvent};

/// Re-exported so callers use the same decimal type as the client.
pub use rust_decimal::Decimal;
