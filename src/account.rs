use rust_decimal::Decimal;
use serde::{Serialize, Serializer};

fn serialize_4dp<S: Serializer>(value: &Decimal, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&format!("{:.4}", value))
}

/// A client's account state: balances and lock status. Serializes to CSV output.
#[derive(Debug, Serialize)]
pub struct ClientAccount {
    pub client: u16,
    #[serde(serialize_with = "serialize_4dp")]
    pub available: Decimal,
    #[serde(serialize_with = "serialize_4dp")]
    pub held: Decimal,
    #[serde(serialize_with = "serialize_4dp")]
    pub total: Decimal,
    pub locked: bool,
}

impl ClientAccount {
    pub fn new(client: u16) -> Self {
        Self {
            client,
            available: Decimal::ZERO,
            held: Decimal::ZERO,
            total: Decimal::ZERO,
            locked: false,
        }
    }
}
