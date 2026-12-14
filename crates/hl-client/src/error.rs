use thiserror::Error;

pub type Result<T, E = Error> = std::result::Result<T, E>;

#[derive(Debug, Error)]
pub enum Error {
    #[error("http error: {0}")]
    Http(#[from] reqwest::Error),

    #[error("api returned http {status}: {body}")]
    Api { status: u16, body: String },

    /// `/exchange` answered `{"status":"err", ...}`.
    #[error("exchange rejected action: {0}")]
    Rejected(String),

    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("msgpack encode error: {0}")]
    Msgpack(#[from] rmp_serde::encode::Error),

    #[error("signing error: {0}")]
    Signing(String),

    #[error("invalid input: {0}")]
    InvalidInput(String),

    #[error("unknown asset: {0}")]
    UnknownAsset(String),

    #[error("websocket error: {0}")]
    Ws(String),
}
