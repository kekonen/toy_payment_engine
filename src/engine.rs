use std::collections::HashMap;
#[cfg(feature = "strict-tx-uniqueness")]
use std::collections::HashSet;

use rust_decimal::Decimal;

use crate::account::ClientAccount;
use crate::error::EngineError;
use crate::transaction::{TransactionRecord, TransactionType};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DisputeStatus {
    None,
    Disputed,
    Resolved,
    ChargedBack,
}

#[derive(Debug)]
struct StoredTransaction {
    client_id: u16,
    amount: Decimal,
    dispute_status: DisputeStatus,
}

/// Streaming payments engine that processes transactions and maintains client account state.
///
/// Supports deposits, withdrawals, disputes, resolves, and chargebacks. Transactions are
/// processed one at a time via [`Engine::process`]. All balance mutations use checked
/// arithmetic and are applied atomically — a partial failure leaves no state modified.
pub struct Engine {
    accounts: HashMap<u16, ClientAccount>,
    transactions: HashMap<u32, StoredTransaction>,
    // Tracks ALL tx IDs for global uniqueness when enabled (default).
    // See README § "Global Transaction ID Uniqueness" for rationale and benchmarks.
    #[cfg(feature = "strict-tx-uniqueness")]
    seen_tx_ids: HashSet<u32>,
}

impl Default for Engine {
    fn default() -> Self {
        Self::new()
    }
}

impl Engine {
    pub fn new() -> Self {
        Self {
            accounts: HashMap::new(),
            transactions: HashMap::new(),
            #[cfg(feature = "strict-tx-uniqueness")]
            seen_tx_ids: HashSet::new(),
        }
    }

    /// Processes a single transaction record, updating internal state.
    ///
    /// Returns `Ok(())` on success, or an [`EngineError`] if the transaction is invalid.
    /// Invalid transactions are rejected without side effects.
    pub fn process(&mut self, record: TransactionRecord) -> Result<(), EngineError> {
        match record.r#type {
            TransactionType::Deposit => self.deposit(record),
            TransactionType::Withdrawal => self.withdrawal(record),
            TransactionType::Dispute => self.dispute(record),
            TransactionType::Resolve => self.resolve(record),
            TransactionType::Chargeback => self.chargeback(record),
        }
    }

    /// Returns an iterator over all client accounts.
    pub fn accounts(&self) -> impl Iterator<Item = &ClientAccount> {
        self.accounts.values()
    }

    /// Returns the account for a specific client, if it exists.
    pub fn account(&self, client: u16) -> Option<&ClientAccount> {
        self.accounts.get(&client)
    }

    // --- Helpers ---

    fn get_or_create_account(&mut self, client: u16) -> &mut ClientAccount {
        self.accounts
            .entry(client)
            .or_insert_with(|| ClientAccount::new(client))
    }

    fn checked_add(a: Decimal, b: Decimal, client: u16) -> Result<Decimal, EngineError> {
        a.checked_add(b).ok_or(EngineError::Overflow { client })
    }

    fn checked_sub(a: Decimal, b: Decimal, client: u16) -> Result<Decimal, EngineError> {
        a.checked_sub(b).ok_or(EngineError::Overflow { client })
    }

    fn require_positive_amount(record: &TransactionRecord) -> Result<Decimal, EngineError> {
        let amount = record
            .amount
            .ok_or(EngineError::MissingAmount { tx: record.tx })?;
        if amount <= Decimal::ZERO {
            return Err(EngineError::InvalidAmount { tx: record.tx });
        }
        Ok(amount)
    }

    fn check_duplicate_tx(&mut self, tx: u32) -> Result<(), EngineError> {
        #[cfg(feature = "strict-tx-uniqueness")]
        if !self.seen_tx_ids.insert(tx) {
            return Err(EngineError::DuplicateTransaction { tx });
        }

        #[cfg(not(feature = "strict-tx-uniqueness"))]
        if self.transactions.contains_key(&tx) {
            return Err(EngineError::DuplicateTransaction { tx });
        }

        Ok(())
    }

    /// Validates a dispute/resolve/chargeback reference: the tx must exist, belong to the
    /// requesting client, and be in the expected dispute state. Returns the transaction amount.
    fn validate_dispute_ref(
        &self,
        record: &TransactionRecord,
        expected_status: DisputeStatus,
    ) -> Result<Decimal, EngineError> {
        let stored = self
            .transactions
            .get(&record.tx)
            .ok_or(EngineError::TransactionNotFound { tx: record.tx })?;

        if stored.client_id != record.client {
            return Err(EngineError::ClientMismatch {
                tx: record.tx,
                expected: stored.client_id,
                actual: record.client,
            });
        }

        if stored.dispute_status != expected_status {
            return Err(EngineError::InvalidDisputeState { tx: record.tx });
        }

        Ok(stored.amount)
    }

    fn require_account(&self, client: u16) -> Result<&ClientAccount, EngineError> {
        self.accounts.get(&client).ok_or(EngineError::InternalError(
            "account missing for stored transaction",
        ))
    }

    // --- Transaction processing ---

    fn deposit(&mut self, record: TransactionRecord) -> Result<(), EngineError> {
        let amount = Self::require_positive_amount(&record)?;

        // Validate before consuming tx ID — rejected transactions must not burn IDs.
        if self.accounts.get(&record.client).is_some_and(|a| a.locked) {
            return Err(EngineError::AccountFrozen {
                client: record.client,
            });
        }

        self.check_duplicate_tx(record.tx)?;

        // Compute new values before mutating to ensure atomicity.
        let account = self.get_or_create_account(record.client);
        let new_available = Self::checked_add(account.available, amount, record.client)?;
        let new_total = Self::checked_add(account.total, amount, record.client)?;
        account.available = new_available;
        account.total = new_total;
        debug_assert_eq!(account.total, account.available + account.held);

        self.transactions.insert(
            record.tx,
            StoredTransaction {
                client_id: record.client,
                amount,
                dispute_status: DisputeStatus::None,
            },
        );

        Ok(())
    }

    fn withdrawal(&mut self, record: TransactionRecord) -> Result<(), EngineError> {
        let amount = Self::require_positive_amount(&record)?;

        // Validate before consuming tx ID — rejected transactions must not burn IDs.
        // Peeking also avoids creating ghost accounts for non-existent clients.
        match self.accounts.get(&record.client) {
            Some(account) if account.locked => {
                return Err(EngineError::AccountFrozen {
                    client: record.client,
                });
            }
            Some(account) if account.available >= amount => {}
            _ => {
                return Err(EngineError::InsufficientFunds {
                    client: record.client,
                    amount,
                });
            }
        }

        self.check_duplicate_tx(record.tx)?;

        let account = self
            .accounts
            .get_mut(&record.client)
            .ok_or(EngineError::InternalError(
                "account missing after validation",
            ))?;
        let new_available = Self::checked_sub(account.available, amount, record.client)?;
        let new_total = Self::checked_sub(account.total, amount, record.client)?;
        account.available = new_available;
        account.total = new_total;
        debug_assert_eq!(account.total, account.available + account.held);

        Ok(())
    }

    fn dispute(&mut self, record: TransactionRecord) -> Result<(), EngineError> {
        let amount = self.validate_dispute_ref(&record, DisputeStatus::None)?;

        // Disputes on frozen accounts are intentionally allowed — they reference past
        // transactions and shift funds between available/held without new money movement.
        let account = self.require_account(record.client)?;
        let new_available = Self::checked_sub(account.available, amount, record.client)?;
        let new_held = Self::checked_add(account.held, amount, record.client)?;

        // All checks passed — apply mutations atomically.
        self.transactions
            .get_mut(&record.tx)
            .unwrap()
            .dispute_status = DisputeStatus::Disputed;
        let account = self.accounts.get_mut(&record.client).unwrap();
        account.available = new_available;
        account.held = new_held;
        debug_assert_eq!(account.total, account.available + account.held);

        Ok(())
    }

    fn resolve(&mut self, record: TransactionRecord) -> Result<(), EngineError> {
        let amount = self.validate_dispute_ref(&record, DisputeStatus::Disputed)?;

        let account = self.require_account(record.client)?;
        let new_held = Self::checked_sub(account.held, amount, record.client)?;
        let new_available = Self::checked_add(account.available, amount, record.client)?;

        self.transactions
            .get_mut(&record.tx)
            .unwrap()
            .dispute_status = DisputeStatus::Resolved;
        let account = self.accounts.get_mut(&record.client).unwrap();
        account.held = new_held;
        account.available = new_available;
        debug_assert_eq!(account.total, account.available + account.held);

        Ok(())
    }

    fn chargeback(&mut self, record: TransactionRecord) -> Result<(), EngineError> {
        let amount = self.validate_dispute_ref(&record, DisputeStatus::Disputed)?;

        let account = self.require_account(record.client)?;
        let new_held = Self::checked_sub(account.held, amount, record.client)?;
        let new_total = Self::checked_sub(account.total, amount, record.client)?;

        self.transactions
            .get_mut(&record.tx)
            .unwrap()
            .dispute_status = DisputeStatus::ChargedBack;
        let account = self.accounts.get_mut(&record.client).unwrap();
        account.held = new_held;
        account.total = new_total;
        account.locked = true;
        debug_assert_eq!(account.total, account.available + account.held);

        Ok(())
    }

    #[cfg(test)]
    fn dispute_status(&self, tx: u32) -> Option<DisputeStatus> {
        self.transactions.get(&tx).map(|t| t.dispute_status)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    fn deposit(client: u16, tx: u32, amount: Decimal) -> TransactionRecord {
        TransactionRecord {
            r#type: TransactionType::Deposit,
            client,
            tx,
            amount: Some(amount),
        }
    }

    fn withdrawal(client: u16, tx: u32, amount: Decimal) -> TransactionRecord {
        TransactionRecord {
            r#type: TransactionType::Withdrawal,
            client,
            tx,
            amount: Some(amount),
        }
    }

    fn dispute(client: u16, tx: u32) -> TransactionRecord {
        TransactionRecord {
            r#type: TransactionType::Dispute,
            client,
            tx,
            amount: None,
        }
    }

    fn resolve(client: u16, tx: u32) -> TransactionRecord {
        TransactionRecord {
            r#type: TransactionType::Resolve,
            client,
            tx,
            amount: None,
        }
    }

    fn chargeback(client: u16, tx: u32) -> TransactionRecord {
        TransactionRecord {
            r#type: TransactionType::Chargeback,
            client,
            tx,
            amount: None,
        }
    }

    // --- Deposits ---

    #[test]
    fn deposit_credits_account() {
        let mut engine = Engine::new();
        engine.process(deposit(1, 1, dec!(10.5))).unwrap();

        let acc = engine.account(1).unwrap();
        assert_eq!(acc.available, dec!(10.5));
        assert_eq!(acc.held, dec!(0));
        assert_eq!(acc.total, dec!(10.5));
        assert!(!acc.locked);
    }

    #[test]
    fn multiple_deposits_accumulate() {
        let mut engine = Engine::new();
        engine.process(deposit(1, 1, dec!(5.0))).unwrap();
        engine.process(deposit(1, 2, dec!(3.1234))).unwrap();

        let acc = engine.account(1).unwrap();
        assert_eq!(acc.available, dec!(8.1234));
        assert_eq!(acc.total, dec!(8.1234));
    }

    #[test]
    fn deposit_creates_separate_accounts() {
        let mut engine = Engine::new();
        engine.process(deposit(1, 1, dec!(10))).unwrap();
        engine.process(deposit(2, 2, dec!(20))).unwrap();

        assert_eq!(engine.account(1).unwrap().total, dec!(10));
        assert_eq!(engine.account(2).unwrap().total, dec!(20));
    }

    #[test]
    fn deposit_missing_amount() {
        let mut engine = Engine::new();
        let record = TransactionRecord {
            r#type: TransactionType::Deposit,
            client: 1,
            tx: 1,
            amount: None,
        };
        let err = engine.process(record).unwrap_err();
        assert!(matches!(err, EngineError::MissingAmount { tx: 1 }));
    }

    #[test]
    fn deposit_duplicate_tx_id() {
        let mut engine = Engine::new();
        engine.process(deposit(1, 1, dec!(10))).unwrap();

        let err = engine.process(deposit(2, 1, dec!(5))).unwrap_err();
        assert!(matches!(err, EngineError::DuplicateTransaction { tx: 1 }));
    }

    // --- Withdrawals ---

    #[test]
    fn withdrawal_debits_account() {
        let mut engine = Engine::new();
        engine.process(deposit(1, 1, dec!(10))).unwrap();
        engine.process(withdrawal(1, 2, dec!(4))).unwrap();

        let acc = engine.account(1).unwrap();
        assert_eq!(acc.available, dec!(6));
        assert_eq!(acc.total, dec!(6));
    }

    #[test]
    fn withdrawal_insufficient_funds() {
        let mut engine = Engine::new();
        engine.process(deposit(1, 1, dec!(5))).unwrap();

        let err = engine.process(withdrawal(1, 2, dec!(10))).unwrap_err();
        assert!(matches!(
            err,
            EngineError::InsufficientFunds { client: 1, .. }
        ));

        assert_eq!(engine.account(1).unwrap().available, dec!(5));
    }

    #[test]
    fn withdrawal_exact_balance() {
        let mut engine = Engine::new();
        engine.process(deposit(1, 1, dec!(7.5))).unwrap();
        engine.process(withdrawal(1, 2, dec!(7.5))).unwrap();

        let acc = engine.account(1).unwrap();
        assert_eq!(acc.available, dec!(0));
        assert_eq!(acc.total, dec!(0));
    }

    #[test]
    fn withdrawal_missing_amount() {
        let mut engine = Engine::new();
        let record = TransactionRecord {
            r#type: TransactionType::Withdrawal,
            client: 1,
            tx: 1,
            amount: None,
        };
        let err = engine.process(record).unwrap_err();
        assert!(matches!(err, EngineError::MissingAmount { tx: 1 }));
    }

    #[test]
    fn withdrawal_from_empty_account() {
        let mut engine = Engine::new();
        let err = engine.process(withdrawal(1, 1, dec!(1))).unwrap_err();
        assert!(matches!(
            err,
            EngineError::InsufficientFunds { client: 1, .. }
        ));
    }

    // --- Duplicate tx across types (strict-tx-uniqueness feature) ---

    #[cfg(feature = "strict-tx-uniqueness")]
    #[test]
    fn withdrawal_withdrawal_duplicate_tx() {
        let mut engine = Engine::new();
        engine.process(deposit(1, 1, dec!(100))).unwrap();
        engine.process(withdrawal(1, 2, dec!(10))).unwrap();

        let err = engine.process(withdrawal(1, 2, dec!(5))).unwrap_err();
        assert!(matches!(err, EngineError::DuplicateTransaction { tx: 2 }));
    }

    #[cfg(feature = "strict-tx-uniqueness")]
    #[test]
    fn withdrawal_then_deposit_duplicate_tx() {
        let mut engine = Engine::new();
        engine.process(deposit(1, 1, dec!(100))).unwrap();
        engine.process(withdrawal(1, 2, dec!(10))).unwrap();

        let err = engine.process(deposit(1, 2, dec!(5))).unwrap_err();
        assert!(matches!(err, EngineError::DuplicateTransaction { tx: 2 }));
    }

    // --- Disputes ---

    #[test]
    fn dispute_holds_funds() {
        let mut engine = Engine::new();
        engine.process(deposit(1, 1, dec!(10))).unwrap();
        engine.process(dispute(1, 1)).unwrap();

        let acc = engine.account(1).unwrap();
        assert_eq!(acc.available, dec!(0));
        assert_eq!(acc.held, dec!(10));
        assert_eq!(acc.total, dec!(10));
    }

    #[test]
    fn dispute_withdrawal_returns_not_found() {
        let mut engine = Engine::new();
        engine.process(deposit(1, 1, dec!(100))).unwrap();
        engine.process(withdrawal(1, 2, dec!(50))).unwrap();

        // Withdrawals are not stored — only deposits can be disputed.
        let err = engine.process(dispute(1, 2)).unwrap_err();
        assert!(matches!(err, EngineError::TransactionNotFound { tx: 2 }));

        assert_eq!(engine.account(1).unwrap().available, dec!(50));
    }

    #[test]
    fn dispute_nonexistent_tx() {
        let mut engine = Engine::new();
        let err = engine.process(dispute(1, 99)).unwrap_err();
        assert!(matches!(err, EngineError::TransactionNotFound { tx: 99 }));
    }

    #[test]
    fn dispute_wrong_client() {
        let mut engine = Engine::new();
        engine.process(deposit(1, 1, dec!(10))).unwrap();

        let err = engine.process(dispute(2, 1)).unwrap_err();
        assert!(matches!(
            err,
            EngineError::ClientMismatch {
                tx: 1,
                expected: 1,
                actual: 2,
            }
        ));
    }

    #[test]
    fn dispute_already_disputed() {
        let mut engine = Engine::new();
        engine.process(deposit(1, 1, dec!(10))).unwrap();
        engine.process(dispute(1, 1)).unwrap();

        let err = engine.process(dispute(1, 1)).unwrap_err();
        assert!(matches!(err, EngineError::InvalidDisputeState { tx: 1 }));
    }

    #[test]
    fn dispute_allows_negative_available() {
        let mut engine = Engine::new();
        engine.process(deposit(1, 1, dec!(100))).unwrap();
        engine.process(withdrawal(1, 2, dec!(80))).unwrap();
        engine.process(dispute(1, 1)).unwrap();

        let acc = engine.account(1).unwrap();
        assert_eq!(acc.available, dec!(-80));
        assert_eq!(acc.held, dec!(100));
        assert_eq!(acc.total, dec!(20));
    }

    // --- Resolves ---

    #[test]
    fn resolve_releases_held_funds() {
        let mut engine = Engine::new();
        engine.process(deposit(1, 1, dec!(10))).unwrap();
        engine.process(dispute(1, 1)).unwrap();
        engine.process(resolve(1, 1)).unwrap();

        let acc = engine.account(1).unwrap();
        assert_eq!(acc.available, dec!(10));
        assert_eq!(acc.held, dec!(0));
        assert_eq!(acc.total, dec!(10));
    }

    #[test]
    fn resolve_without_dispute() {
        let mut engine = Engine::new();
        engine.process(deposit(1, 1, dec!(10))).unwrap();

        let err = engine.process(resolve(1, 1)).unwrap_err();
        assert!(matches!(err, EngineError::InvalidDisputeState { tx: 1 }));
    }

    #[test]
    fn resolve_nonexistent_tx() {
        let mut engine = Engine::new();
        let err = engine.process(resolve(1, 99)).unwrap_err();
        assert!(matches!(err, EngineError::TransactionNotFound { tx: 99 }));
    }

    #[test]
    fn resolve_wrong_client() {
        let mut engine = Engine::new();
        engine.process(deposit(1, 1, dec!(10))).unwrap();
        engine.process(dispute(1, 1)).unwrap();

        let err = engine.process(resolve(2, 1)).unwrap_err();
        assert!(matches!(err, EngineError::ClientMismatch { tx: 1, .. }));
    }

    // --- Chargebacks ---

    #[test]
    fn chargeback_reverses_and_locks() {
        let mut engine = Engine::new();
        engine.process(deposit(1, 1, dec!(10))).unwrap();
        engine.process(dispute(1, 1)).unwrap();
        engine.process(chargeback(1, 1)).unwrap();

        let acc = engine.account(1).unwrap();
        assert_eq!(acc.available, dec!(0));
        assert_eq!(acc.held, dec!(0));
        assert_eq!(acc.total, dec!(0));
        assert!(acc.locked);
    }

    #[test]
    fn chargeback_without_dispute() {
        let mut engine = Engine::new();
        engine.process(deposit(1, 1, dec!(10))).unwrap();

        let err = engine.process(chargeback(1, 1)).unwrap_err();
        assert!(matches!(err, EngineError::InvalidDisputeState { tx: 1 }));
    }

    #[test]
    fn chargeback_wrong_client() {
        let mut engine = Engine::new();
        engine.process(deposit(1, 1, dec!(10))).unwrap();
        engine.process(dispute(1, 1)).unwrap();

        let err = engine.process(chargeback(2, 1)).unwrap_err();
        assert!(matches!(err, EngineError::ClientMismatch { tx: 1, .. }));
    }

    #[test]
    fn chargeback_negative_total_after_partial_withdrawal() {
        let mut engine = Engine::new();
        engine.process(deposit(1, 1, dec!(100))).unwrap();
        engine.process(withdrawal(1, 2, dec!(80))).unwrap();
        engine.process(dispute(1, 1)).unwrap();
        engine.process(chargeback(1, 1)).unwrap();

        let acc = engine.account(1).unwrap();
        assert_eq!(acc.available, dec!(-80));
        assert_eq!(acc.held, dec!(0));
        assert_eq!(acc.total, dec!(-80));
        assert!(acc.locked);
    }

    // --- Failed transactions must not burn tx IDs or create ghost accounts ---

    #[test]
    fn failed_deposit_on_frozen_account_does_not_burn_tx_id() {
        let mut engine = Engine::new();
        engine.process(deposit(1, 1, dec!(10))).unwrap();
        engine.process(dispute(1, 1)).unwrap();
        engine.process(chargeback(1, 1)).unwrap();

        assert!(engine.process(deposit(1, 2, dec!(5))).is_err());

        // tx 2 must still be available — another client can use it
        engine.process(deposit(2, 2, dec!(5))).unwrap();
        assert_eq!(engine.account(2).unwrap().available, dec!(5));
    }

    #[test]
    fn failed_withdrawal_does_not_burn_tx_id() {
        let mut engine = Engine::new();
        engine.process(deposit(1, 1, dec!(5))).unwrap();

        assert!(engine.process(withdrawal(1, 2, dec!(100))).is_err());

        engine.process(deposit(1, 2, dec!(50))).unwrap();
        assert_eq!(engine.account(1).unwrap().available, dec!(55));
    }

    #[test]
    fn failed_withdrawal_does_not_create_account_or_burn_tx_id() {
        let mut engine = Engine::new();
        assert!(engine.process(withdrawal(99, 1, dec!(1))).is_err());
        assert!(engine.account(99).is_none());

        engine.process(deposit(1, 1, dec!(10))).unwrap();
        assert_eq!(engine.account(1).unwrap().available, dec!(10));
    }

    // --- Frozen account ---

    #[test]
    fn frozen_account_rejects_deposit() {
        let mut engine = Engine::new();
        engine.process(deposit(1, 1, dec!(10))).unwrap();
        engine.process(dispute(1, 1)).unwrap();
        engine.process(chargeback(1, 1)).unwrap();

        let err = engine.process(deposit(1, 2, dec!(5))).unwrap_err();
        assert!(matches!(err, EngineError::AccountFrozen { client: 1 }));
    }

    #[test]
    fn frozen_account_rejects_withdrawal() {
        let mut engine = Engine::new();
        engine.process(deposit(1, 1, dec!(100))).unwrap();
        engine.process(deposit(1, 2, dec!(10))).unwrap();
        engine.process(dispute(1, 1)).unwrap();
        engine.process(chargeback(1, 1)).unwrap();

        let err = engine.process(withdrawal(1, 3, dec!(1))).unwrap_err();
        assert!(matches!(err, EngineError::AccountFrozen { client: 1 }));
    }

    // --- State machine transitions ---

    #[test]
    fn cannot_redispute_after_resolve() {
        let mut engine = Engine::new();
        engine.process(deposit(1, 1, dec!(10))).unwrap();
        engine.process(dispute(1, 1)).unwrap();
        engine.process(resolve(1, 1)).unwrap();

        let err = engine.process(dispute(1, 1)).unwrap_err();
        assert!(matches!(err, EngineError::InvalidDisputeState { tx: 1 }));
        assert_eq!(engine.dispute_status(1), Some(DisputeStatus::Resolved));
    }

    #[test]
    fn cannot_redispute_after_chargeback() {
        let mut engine = Engine::new();
        engine.process(deposit(1, 1, dec!(10))).unwrap();
        engine.process(dispute(1, 1)).unwrap();
        engine.process(chargeback(1, 1)).unwrap();

        let err = engine.process(dispute(1, 1)).unwrap_err();
        assert!(matches!(err, EngineError::InvalidDisputeState { tx: 1 }));
        assert_eq!(engine.dispute_status(1), Some(DisputeStatus::ChargedBack));
    }

    #[test]
    fn cannot_resolve_after_chargeback() {
        let mut engine = Engine::new();
        engine.process(deposit(1, 1, dec!(10))).unwrap();
        engine.process(dispute(1, 1)).unwrap();
        engine.process(chargeback(1, 1)).unwrap();

        let err = engine.process(resolve(1, 1)).unwrap_err();
        assert!(matches!(err, EngineError::InvalidDisputeState { tx: 1 }));
    }

    #[test]
    fn cannot_chargeback_after_resolve() {
        let mut engine = Engine::new();
        engine.process(deposit(1, 1, dec!(10))).unwrap();
        engine.process(dispute(1, 1)).unwrap();
        engine.process(resolve(1, 1)).unwrap();

        let err = engine.process(chargeback(1, 1)).unwrap_err();
        assert!(matches!(err, EngineError::InvalidDisputeState { tx: 1 }));
    }

    // --- Precision ---

    #[test]
    fn four_decimal_precision() {
        let mut engine = Engine::new();
        engine.process(deposit(1, 1, dec!(1.1111))).unwrap();
        engine.process(deposit(1, 2, dec!(2.2222))).unwrap();
        engine.process(withdrawal(1, 3, dec!(0.3333))).unwrap();

        let acc = engine.account(1).unwrap();
        assert_eq!(acc.available, dec!(3.0000));
        assert_eq!(acc.total, dec!(3.0000));
    }

    // --- Complex multi-client scenario ---

    #[test]
    fn multi_client_independent_accounts() {
        let mut engine = Engine::new();
        engine.process(deposit(1, 1, dec!(50))).unwrap();
        engine.process(deposit(2, 2, dec!(100))).unwrap();
        engine.process(withdrawal(1, 3, dec!(20))).unwrap();
        engine.process(dispute(2, 2)).unwrap();
        engine.process(chargeback(2, 2)).unwrap();

        let a1 = engine.account(1).unwrap();
        assert_eq!(a1.available, dec!(30));
        assert!(!a1.locked);

        let a2 = engine.account(2).unwrap();
        assert_eq!(a2.total, dec!(0));
        assert!(a2.locked);

        engine.process(deposit(1, 4, dec!(5))).unwrap();
        assert_eq!(engine.account(1).unwrap().available, dec!(35));
    }
}
