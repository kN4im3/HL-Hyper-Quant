//! Read-only `/info` queries.

use std::collections::HashMap;
use std::time::Duration;

use rust_decimal::Decimal;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};

use crate::error::{Error, Result};
use crate::network::Network;
use crate::primitives::{Address, Cloid};
use crate::types::info::{
    Candle, ClearinghouseState, Fill, FundingRecord, L2Book, LedgerUpdate, Meta, MetaAndAssetCtxs, OpenOrder, PerpDex,
    SpotMeta,
};

pub(crate) fn default_http_client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .connect_timeout(Duration::from_secs(5))
        .tcp_nodelay(true)
        .user_agent(concat!("hl-client/", env!("CARGO_PKG_VERSION")))
        .build()?)
}

/// POST a JSON body and decode the JSON answer, mapping non-2xx to [`Error::Api`].
pub(crate) async fn post_json<T: DeserializeOwned>(http: &reqwest::Client, url: &str, body: &Value) -> Result<T> {
    let resp = http.post(url).json(body).send().await?;
    let status = resp.status();
    let bytes = resp.bytes().await?;
    if !status.is_success() {
        return Err(Error::Api { status: status.as_u16(), body: String::from_utf8_lossy(&bytes).into_owned() });
    }
    serde_json::from_slice(&bytes).map_err(|e| {
        tracing::debug!(body = %String::from_utf8_lossy(&bytes), "unexpected /info payload");
        Error::Json(e)
    })
}

#[derive(Debug, Clone)]
pub struct InfoClient {
    http: reqwest::Client,
    url: String,
}

impl InfoClient {
    pub fn new(network: Network) -> Result<Self> {
        Ok(Self::with_base_url(default_http_client()?, network.api_url()))
    }

    /// Use a custom base URL (e.g. a local non-validating node) and HTTP client.
    pub fn with_base_url(http: reqwest::Client, base_url: &str) -> Self {
        Self { http, url: format!("{}/info", base_url.trim_end_matches('/')) }
    }

    /// Raw request, for queries without a typed helper.
    pub async fn request<T: DeserializeOwned>(&self, body: &Value) -> Result<T> {
        post_json(&self.http, &self.url, body).await
    }

    /// Builds `{"type": kind, ...fields}`, adding `"dex"` only when it is non-empty
    /// (older gateways reject a `dex` field they do not understand).
    fn body(kind: &str, dex: &str, fields: Value) -> Value {
        let mut m = Map::new();
        m.insert("type".into(), kind.into());
        if let Value::Object(extra) = fields {
            m.extend(extra);
        }
        if !dex.is_empty() {
            m.insert("dex".into(), dex.into());
        }
        Value::Object(m)
    }

    /// All perp DEXs. Index 0 is `None` (the default DEX); HIP-3 DEXs follow.
    pub async fn perp_dexs(&self) -> Result<Vec<Option<PerpDex>>> {
        self.request(&json!({"type": "perpDexs"})).await
    }

    /// Perp metadata for one DEX (`""` = default DEX, e.g. `"xyz"` for trade.xyz).
    pub async fn meta(&self, dex: &str) -> Result<Meta> {
        self.request(&Self::body("meta", dex, Value::Null)).await
    }

    pub async fn meta_and_asset_ctxs(&self, dex: &str) -> Result<MetaAndAssetCtxs> {
        self.request(&Self::body("metaAndAssetCtxs", dex, Value::Null)).await
    }

    pub async fn spot_meta(&self) -> Result<SpotMeta> {
        self.request(&json!({"type": "spotMeta"})).await
    }

    pub async fn all_mids(&self, dex: &str) -> Result<HashMap<String, Decimal>> {
        self.request(&Self::body("allMids", dex, Value::Null)).await
    }

    pub async fn l2_book(&self, coin: &str) -> Result<L2Book> {
        self.request(&json!({"type": "l2Book", "coin": coin})).await
    }

    /// Margin and positions on one perp DEX. HIP-3 DEXs have separate clearinghouses.
    pub async fn clearinghouse_state(&self, user: Address, dex: &str) -> Result<ClearinghouseState> {
        self.request(&Self::body("clearinghouseState", dex, json!({"user": user}))).await
    }

    pub async fn open_orders(&self, user: Address, dex: &str) -> Result<Vec<OpenOrder>> {
        self.request(&Self::body("frontendOpenOrders", dex, json!({"user": user}))).await
    }

    /// Most recent fills (up to 2000).
    pub async fn user_fills(&self, user: Address) -> Result<Vec<Fill>> {
        self.request(&json!({"type": "userFills", "user": user})).await
    }

    pub async fn user_fills_by_time(&self, user: Address, start_ms: u64, end_ms: Option<u64>) -> Result<Vec<Fill>> {
        let mut body = json!({"type": "userFillsByTime", "user": user, "startTime": start_ms});
        if let Some(end) = end_ms {
            body["endTime"] = end.into();
        }
        self.request(&body).await
    }

    /// Deposits, withdrawals, transfers and other non-trading balance changes in
    /// `[start_ms, end_ms]`, oldest first. A response holds at most 2000 entries: page by asking
    /// again from the last entry's time.
    pub async fn ledger_updates(&self, user: Address, start_ms: u64, end_ms: Option<u64>) -> Result<Vec<LedgerUpdate>> {
        let mut body = json!({"type": "userNonFundingLedgerUpdates", "user": user, "startTime": start_ms});
        if let Some(end) = end_ms {
            body["endTime"] = end.into();
        }
        self.request(&body).await
    }

    pub async fn funding_history(&self, coin: &str, start_ms: u64, end_ms: Option<u64>) -> Result<Vec<FundingRecord>> {
        let mut body = json!({"type": "fundingHistory", "coin": coin, "startTime": start_ms});
        if let Some(end) = end_ms {
            body["endTime"] = end.into();
        }
        self.request(&body).await
    }

    /// Candles; `interval` is one of `1m 3m 5m 15m 30m 1h 2h 4h 8h 12h 1d 3d 1w 1M`.
    pub async fn candles(&self, coin: &str, interval: &str, start_ms: u64, end_ms: u64) -> Result<Vec<Candle>> {
        self.request(&json!({
            "type": "candleSnapshot",
            "req": {"coin": coin, "interval": interval, "startTime": start_ms, "endTime": end_ms}
        }))
        .await
    }

    /// Order status by exchange oid. Returned raw: the shape varies with the order's state.
    pub async fn order_status(&self, user: Address, oid: u64) -> Result<Value> {
        self.request(&json!({"type": "orderStatus", "user": user, "oid": oid})).await
    }

    /// Order status by client order id.
    pub async fn order_status_by_cloid(&self, user: Address, cloid: Cloid) -> Result<Value> {
        self.request(&json!({"type": "orderStatus", "user": user, "oid": cloid})).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dex_field_only_when_set() {
        assert_eq!(InfoClient::body("meta", "", Value::Null), json!({"type": "meta"}));
        assert_eq!(
            InfoClient::body("clearinghouseState", "xyz", json!({"user": "0x1"})),
            json!({"type": "clearinghouseState", "user": "0x1", "dex": "xyz"})
        );
    }
}
