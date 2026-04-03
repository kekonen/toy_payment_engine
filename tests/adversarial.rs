//! Adversarial test suite: verifies the engine resists exploit attempts.

use rust_decimal::Decimal;
use rust_decimal_macros::dec;

use payments_engine::engine::Engine;
use payments_engine::error::EngineError;
use payments_engine::transaction::{TransactionRecord, TransactionType};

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

// --- Negative/zero amount injection ---

#[test]
fn negative_deposit_rejected() {
    let mut engine = Engine::new();
    let err = engine.process(deposit(1, 1, dec!(-10.0))).unwrap_err();
    assert!(matches!(err, EngineError::InvalidAmount { tx: 1 }));
    assert!(engine.account(1).is_none());
}

#[test]
fn zero_deposit_rejected() {
    let mut engine = Engine::new();
    let err = engine.process(deposit(1, 1, dec!(0))).unwrap_err();
    assert!(matches!(err, EngineError::InvalidAmount { tx: 1 }));
}

#[test]
fn negative_withdrawal_rejected() {
    let mut engine = Engine::new();
    engine.process(deposit(1, 1, dec!(100))).unwrap();

    let err = engine.process(withdrawal(1, 2, dec!(-50))).unwrap_err();
    assert!(matches!(err, EngineError::InvalidAmount { tx: 2 }));

    // Balance unchanged
    assert_eq!(engine.account(1).unwrap().available, dec!(100));
}

#[test]
fn zero_withdrawal_rejected() {
    let mut engine = Engine::new();
    engine.process(deposit(1, 1, dec!(100))).unwrap();

    let err = engine.process(withdrawal(1, 2, dec!(0))).unwrap_err();
    assert!(matches!(err, EngineError::InvalidAmount { tx: 2 }));
}

// --- Cross-client dispute attacks ---

#[test]
fn client_cannot_dispute_another_clients_deposit() {
    let mut engine = Engine::new();
    engine.process(deposit(1, 1, dec!(1000))).unwrap();

    let err = engine.process(dispute(2, 1)).unwrap_err();
    assert!(matches!(err, EngineError::ClientMismatch { .. }));

    // Victim's funds untouched
    let acc = engine.account(1).unwrap();
    assert_eq!(acc.available, dec!(1000));
    assert_eq!(acc.held, dec!(0));
}

#[test]
fn client_cannot_resolve_another_clients_dispute() {
    let mut engine = Engine::new();
    engine.process(deposit(1, 1, dec!(1000))).unwrap();
    engine.process(dispute(1, 1)).unwrap();

    let err = engine.process(resolve(2, 1)).unwrap_err();
    assert!(matches!(err, EngineError::ClientMismatch { .. }));

    // Funds still held
    assert_eq!(engine.account(1).unwrap().held, dec!(1000));
}

#[test]
fn client_cannot_chargeback_another_clients_dispute() {
    let mut engine = Engine::new();
    engine.process(deposit(1, 1, dec!(1000))).unwrap();
    engine.process(dispute(1, 1)).unwrap();

    let err = engine.process(chargeback(2, 1)).unwrap_err();
    assert!(matches!(err, EngineError::ClientMismatch { .. }));

    // Account not frozen, funds still held
    let acc = engine.account(1).unwrap();
    assert!(!acc.locked);
    assert_eq!(acc.held, dec!(1000));
}

// --- Double-dispute fund draining ---

#[test]
fn double_dispute_does_not_double_hold() {
    let mut engine = Engine::new();
    engine.process(deposit(1, 1, dec!(100))).unwrap();
    engine.process(dispute(1, 1)).unwrap();

    // Second dispute on same tx must fail
    assert!(engine.process(dispute(1, 1)).is_err());

    let acc = engine.account(1).unwrap();
    assert_eq!(acc.held, dec!(100)); // not 200
    assert_eq!(acc.available, dec!(0)); // not -100
}

#[test]
fn dispute_resolve_redispute_blocked() {
    let mut engine = Engine::new();
    engine.process(deposit(1, 1, dec!(100))).unwrap();
    engine.process(dispute(1, 1)).unwrap();
    engine.process(resolve(1, 1)).unwrap();

    // Re-dispute after resolve must fail (terminal state)
    assert!(engine.process(dispute(1, 1)).is_err());

    let acc = engine.account(1).unwrap();
    assert_eq!(acc.available, dec!(100));
    assert_eq!(acc.held, dec!(0));
}

// --- Boundary values ---

#[test]
fn max_client_id() {
    let mut engine = Engine::new();
    engine.process(deposit(u16::MAX, 1, dec!(1.0))).unwrap();
    assert_eq!(engine.account(u16::MAX).unwrap().total, dec!(1.0));
}

#[test]
fn max_tx_id() {
    let mut engine = Engine::new();
    engine.process(deposit(1, u32::MAX, dec!(1.0))).unwrap();
    engine.process(dispute(1, u32::MAX)).unwrap();
    engine.process(resolve(1, u32::MAX)).unwrap();

    assert_eq!(engine.account(1).unwrap().available, dec!(1.0));
}

#[test]
fn very_small_amount() {
    let mut engine = Engine::new();
    engine.process(deposit(1, 1, dec!(0.0001))).unwrap();

    assert_eq!(engine.account(1).unwrap().total, dec!(0.0001));
}

#[test]
fn very_large_amount() {
    let mut engine = Engine::new();
    let large = Decimal::new(999_999_999_999, 4); // 99_999_999.9999
    engine.process(deposit(1, 1, large)).unwrap();
    engine.process(deposit(1, 2, large)).unwrap();

    let acc = engine.account(1).unwrap();
    assert_eq!(acc.total, large + large);
}

// --- Deposit-withdraw-dispute-chargeback attack sequence ---

#[test]
fn deposit_withdraw_dispute_chargeback_leaves_debt() {
    // Attacker deposits, immediately withdraws, then disputes the deposit.
    // After chargeback, the account owes money (negative total).
    let mut engine = Engine::new();
    engine.process(deposit(1, 1, dec!(1000))).unwrap();
    engine.process(withdrawal(1, 2, dec!(1000))).unwrap();
    engine.process(dispute(1, 1)).unwrap();
    engine.process(chargeback(1, 1)).unwrap();

    let acc = engine.account(1).unwrap();
    assert_eq!(acc.total, dec!(-1000));
    assert!(acc.locked);
    // The negative balance represents a receivable — the client owes money.
    // The account is frozen to prevent further activity.
}

// --- Operations on frozen account ---

#[test]
fn frozen_account_blocks_all_deposits_and_withdrawals() {
    let mut engine = Engine::new();
    engine.process(deposit(1, 1, dec!(100))).unwrap();
    engine.process(deposit(1, 2, dec!(50))).unwrap();
    engine.process(dispute(1, 1)).unwrap();
    engine.process(chargeback(1, 1)).unwrap();

    // Multiple attempts on frozen account all fail
    assert!(matches!(
        engine.process(deposit(1, 3, dec!(1))).unwrap_err(),
        EngineError::AccountFrozen { .. }
    ));
    assert!(matches!(
        engine.process(withdrawal(1, 4, dec!(1))).unwrap_err(),
        EngineError::AccountFrozen { .. }
    ));

    // Remaining balance from second deposit is untouched
    let acc = engine.account(1).unwrap();
    assert_eq!(acc.available, dec!(50));
    assert_eq!(acc.total, dec!(50));
}
