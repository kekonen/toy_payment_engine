use rust_decimal::Decimal;
use thiserror::Error;

/// Errors returned by [`crate::engine::Engine::process`].
///
/// All variants are non-fatal: the caller decides whether to log and continue
/// or propagate the error.
#[derive(Debug, Error)]
pub enum EngineError {
    #[error("insufficient funds: client {client}, requested {amount}")]
    InsufficientFunds { client: u16, amount: Decimal },

    #[error("account frozen: client {client}")]
    AccountFrozen { client: u16 },

    #[error("transaction {tx} not found")]
    TransactionNotFound { tx: u32 },

    #[error("transaction {tx} not in expected dispute state")]
    InvalidDisputeState { tx: u32 },

    #[error("client mismatch: tx {tx} belongs to client {expected}, not {actual}")]
    ClientMismatch { tx: u32, expected: u16, actual: u16 },

    #[error("missing amount for tx {tx}")]
    MissingAmount { tx: u32 },

    #[error("duplicate transaction ID: tx {tx}")]
    DuplicateTransaction { tx: u32 },

    #[error("invalid amount for tx {tx}: must be positive")]
    InvalidAmount { tx: u32 },

    #[error("internal error: {0}")]
    InternalError(&'static str),

    #[error("arithmetic overflow for client {client}")]
    Overflow { client: u16 },
}
