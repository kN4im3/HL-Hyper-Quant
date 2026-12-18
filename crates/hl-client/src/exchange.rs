//! Signed `/exchange` actions.

use serde::Serialize;
use serde_json::{Value, json};

use crate::error::{Error, Result};
use crate::info::{default_http_client, post_json};
use crate::network::Network;
use crate::nonce::NonceManager;
use crate::primitives::{Address, Cloid};
use crate::signing::{Eip712Value, PrivateKeySigner, SIGNATURE_CHAIN_ID_HEX, sign_l1_action, sign_user_signed_action};
use crate::types::exchange::{
    Action, ActionStatus, BatchModify, BulkCancel, BulkCancelByCloid, BulkOrder, CancelByCloidWire, CancelWire,
    ExchangeOk, ExchangeRequest, Grouping, ModifyWire, OidOrCloid, OrderRequest, ScheduleCancel, UpdateLeverage,
    parse_exchange_response,
};

/// Client for signed actions.
///
/// Normally constructed with an **agent (API) wallet** key: it can trade for the master
/// account but cannot withdraw. Set `vault_address` to trade a sub-account or vault.
/// Share it behind an `Arc`; nonces stay unique across tasks.
#[derive(Debug)]
pub struct ExchangeClient {
    http: reqwest::Client,
    url: String,
    network: Network,
    signer: PrivateKeySigner,
    vault_address: Option<Address>,
    nonces: NonceManager,
}

impl ExchangeClient {
    pub fn new(network: Network, signer: PrivateKeySigner, vault_address: Option<Address>) -> Result<Self> {
        Ok(Self::with_base_url(default_http_client()?, network, network.api_url(), signer, vault_address))
    }

    pub fn with_base_url(
        http: reqwest::Client,
        network: Network,
        base_url: &str,
        signer: PrivateKeySigner,
        vault_address: Option<Address>,
    ) -> Self {
        Self {
            http,
            url: format!("{}/exchange", base_url.trim_end_matches('/')),
            network,
            signer,
            vault_address,
            nonces: NonceManager::new(),
        }
    }

    pub fn network(&self) -> Network {
        self.network
    }

    pub fn signer_address(&self) -> Address {
        self.signer.address()
    }

    pub fn vault_address(&self) -> Option<Address> {
        self.vault_address
    }

    /// Sign an L1 action without sending it (for WebSocket `post`, dry runs and tests).
    pub fn sign_action<'a>(
        &self,
        action: &'a Action,
        nonce: u64,
        expires_after: Option<u64>,
    ) -> Result<ExchangeRequest<&'a Action>> {
        let signature =
            sign_l1_action(&self.signer, action, self.vault_address, nonce, expires_after, self.network.is_mainnet())?;
        Ok(ExchangeRequest { action, nonce, signature, vault_address: self.vault_address, expires_after })
    }

    /// Sign and send an L1 action. `expires_after` (ms) makes the exchange drop the action
    /// if it arrives late, which protects against acting on stale decisions.
    pub async fn send_action(&self, action: &Action, expires_after: Option<u64>) -> Result<ExchangeOk> {
        let req = self.sign_action(action, self.nonces.next(), expires_after)?;
        self.post(&req).await
    }

    async fn post<A: Serialize>(&self, req: &ExchangeRequest<A>) -> Result<ExchangeOk> {
        let body = serde_json::to_value(req)?;
        let resp: Value = post_json(&self.http, &self.url, &body).await?;
        parse_exchange_response(&resp)
    }

    /// Place a batch of orders. Returns one status per order; a batch can partly fail.
    pub async fn place_orders(&self, orders: &[OrderRequest], grouping: Grouping) -> Result<Vec<ActionStatus>> {
        if orders.is_empty() {
            return Ok(Vec::new());
        }
        let wires = orders.iter().map(OrderRequest::to_wire).collect::<Result<Vec<_>>>()?;
        let action = Action::Order(BulkOrder { orders: wires, grouping, builder: None });
        Ok(self.send_action(&action, None).await?.statuses())
    }

    pub async fn place_order(&self, order: &OrderRequest) -> Result<ActionStatus> {
        first_status(self.place_orders(std::slice::from_ref(order), Grouping::Na).await?)
    }

    /// Cancel by exchange order id: `(asset, oid)` pairs.
    pub async fn cancel(&self, cancels: &[(u32, u64)]) -> Result<Vec<ActionStatus>> {
        let action =
            Action::Cancel(BulkCancel { cancels: cancels.iter().map(|&(a, o)| CancelWire { a, o }).collect() });
        Ok(self.send_action(&action, None).await?.statuses())
    }

    /// Cancel by client order id: `(asset, cloid)` pairs.
    pub async fn cancel_by_cloid(&self, cancels: &[(u32, Cloid)]) -> Result<Vec<ActionStatus>> {
        let action = Action::CancelByCloid(BulkCancelByCloid {
            cancels: cancels.iter().map(|&(asset, cloid)| CancelByCloidWire { asset, cloid }).collect(),
        });
        Ok(self.send_action(&action, None).await?.statuses())
    }

    /// Amend orders in place (keeps queue position only if price and side are unchanged).
    pub async fn modify(&self, modifies: &[(OidOrCloid, OrderRequest)]) -> Result<Vec<ActionStatus>> {
        let modifies = modifies
            .iter()
            .map(|(oid, order)| Ok(ModifyWire { oid: *oid, order: order.to_wire()? }))
            .collect::<Result<Vec<_>>>()?;
        let action = Action::BatchModify(BatchModify { modifies });
        Ok(self.send_action(&action, None).await?.statuses())
    }

    /// Dead-man switch: cancel every open order at `time_ms` unless pushed back first.
    /// `None` clears it. The exchange allows at most 10 triggers per day.
    pub async fn schedule_cancel(&self, time_ms: Option<u64>) -> Result<()> {
        self.send_action(&Action::ScheduleCancel(ScheduleCancel { time: time_ms }), None).await?;
        Ok(())
    }

    pub async fn update_leverage(&self, asset: u32, is_cross: bool, leverage: u32) -> Result<()> {
        let action = Action::UpdateLeverage(UpdateLeverage { asset, is_cross, leverage });
        self.send_action(&action, None).await?;
        Ok(())
    }

    /// Authorize `agent` to trade for this account. **Must be signed by the main wallet**,
    /// not an agent. A named agent replaces the previous agent of the same name.
    pub async fn approve_agent(&self, agent: Address, name: Option<&str>) -> Result<()> {
        let nonce = self.nonces.next();
        let chain = self.network.chain_name();
        let signature = sign_user_signed_action(
            &self.signer,
            "HyperliquidTransaction:ApproveAgent",
            &[
                ("hyperliquidChain", "string", Eip712Value::String(chain.into())),
                ("agentAddress", "address", Eip712Value::Address(agent)),
                ("agentName", "string", Eip712Value::String(name.unwrap_or_default().into())),
                ("nonce", "uint64", Eip712Value::Uint(nonce)),
            ],
        )?;
        let mut action = json!({
            "type": "approveAgent",
            "hyperliquidChain": chain,
            "signatureChainId": SIGNATURE_CHAIN_ID_HEX,
            "agentAddress": agent,
            "nonce": nonce,
        });
        if let Some(name) = name {
            action["agentName"] = name.into();
        }
        let req = ExchangeRequest { action, nonce, signature, vault_address: None, expires_after: None };
        self.post(&req).await?;
        Ok(())
    }
}

fn first_status(mut statuses: Vec<ActionStatus>) -> Result<ActionStatus> {
    if statuses.is_empty() {
        return Err(Error::Rejected("exchange returned no status for the order".into()));
    }
    Ok(statuses.swap_remove(0))
}
