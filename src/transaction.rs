use rust_decimal::Decimal;
use serde::Deserialize;

/// The type of a transaction as read from the CSV `type` column.
#[derive(Debug, Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum TransactionType {
    Deposit,
    Withdrawal,
    Dispute,
    Resolve,
    Chargeback,
}

/// A single row from the input CSV. The `amount` field is `None` for
/// dispute/resolve/chargeback records.
#[derive(Debug, Deserialize, Clone, Copy)]
pub struct TransactionRecord {
    pub r#type: TransactionType,
    pub client: u16,
    pub tx: u32,
    pub amount: Option<Decimal>,
}
