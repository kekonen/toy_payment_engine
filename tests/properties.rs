use proptest::prelude::*;
use rust_decimal::Decimal;

use payments_engine::engine::Engine;
use payments_engine::transaction::{TransactionRecord, TransactionType};

fn arb_transaction_type() -> impl Strategy<Value = TransactionType> {
    prop_oneof![
        3 => Just(TransactionType::Deposit),
        2 => Just(TransactionType::Withdrawal),
        2 => Just(TransactionType::Dispute),
        1 => Just(TransactionType::Resolve),
        1 => Just(TransactionType::Chargeback),
    ]
}

fn arb_amount() -> impl Strategy<Value = Decimal> {
    (1u64..1_000_000u64).prop_map(|v| Decimal::new(v as i64, 4))
}

fn arb_record() -> impl Strategy<Value = TransactionRecord> {
    (arb_transaction_type(), 1..=10u16, 1..=50u32, arb_amount()).prop_map(
        |(tx_type, client, tx, amount)| {
            let amount = match tx_type {
                TransactionType::Deposit | TransactionType::Withdrawal => Some(amount),
                _ => None,
            };
            TransactionRecord {
                r#type: tx_type,
                client,
                tx,
                amount,
            }
        },
    )
}

fn arb_record_sequence() -> impl Strategy<Value = Vec<TransactionRecord>> {
    prop::collection::vec(arb_record(), 1..200)
}

/// Generate a realistic sequence that guarantees dispute state machine coverage.
/// Produces deposits first, then interleaves disputes/resolves/chargebacks that
/// reference actual deposit tx IDs with the correct client.
fn arb_realistic_sequence() -> impl Strategy<Value = Vec<TransactionRecord>> {
    (
        prop::collection::vec((1..=20u16, arb_amount()), 5..30),
        prop::collection::vec(prop::sample::select(vec![0u8, 1, 2]), 5..30),
    )
        .prop_map(|(deposits, actions)| {
            let mut records = Vec::new();
            let mut deposit_info: Vec<(u32, u16)> = Vec::new();
            let mut tx_counter = 1u32;

            // Phase 1: create deposits
            for (client, amount) in &deposits {
                records.push(TransactionRecord {
                    r#type: TransactionType::Deposit,
                    client: *client,
                    tx: tx_counter,
                    amount: Some(*amount),
                });
                deposit_info.push((tx_counter, *client));
                tx_counter += 1;
            }

            // Phase 2: dispute/resolve/chargeback referencing real deposits
            let mut disputed: Vec<(u32, u16)> = Vec::new();
            for action in actions {
                match action {
                    0 => {
                        // Dispute an undisputed deposit
                        if let Some(entry) = deposit_info.pop() {
                            records.push(TransactionRecord {
                                r#type: TransactionType::Dispute,
                                client: entry.1,
                                tx: entry.0,
                                amount: None,
                            });
                            disputed.push(entry);
                        }
                    }
                    1 => {
                        // Resolve a disputed deposit
                        if let Some(entry) = disputed.pop() {
                            records.push(TransactionRecord {
                                r#type: TransactionType::Resolve,
                                client: entry.1,
                                tx: entry.0,
                                amount: None,
                            });
                        }
                    }
                    2 => {
                        // Chargeback a disputed deposit
                        if let Some(entry) = disputed.pop() {
                            records.push(TransactionRecord {
                                r#type: TransactionType::Chargeback,
                                client: entry.1,
                                tx: entry.0,
                                amount: None,
                            });
                        }
                    }
                    _ => {}
                }
            }

            records
        })
}

proptest! {
    /// No sequence of transactions should ever panic.
    #[test]
    fn engine_never_panics(records in arb_record_sequence()) {
        let mut engine = Engine::new();
        for record in records {
            let _ = engine.process(record);
        }
    }

    /// The invariant total == available + held must always hold.
    #[test]
    fn total_equals_available_plus_held(records in arb_record_sequence()) {
        let mut engine = Engine::new();
        for record in records {
            let _ = engine.process(record);
        }

        for account in engine.accounts() {
            prop_assert_eq!(
                account.total,
                account.available + account.held,
                "invariant violated for client {}: available={} held={} total={}",
                account.client, account.available, account.held, account.total,
            );
        }
    }

    /// Once an account is locked (chargeback), it must stay locked regardless of
    /// subsequent transactions.
    #[test]
    fn locked_accounts_stay_locked(records in arb_record_sequence()) {
        let mut engine = Engine::new();
        let mut locked_clients = std::collections::HashSet::new();

        for record in &records {
            let _ = engine.process(*record);
            for account in engine.accounts() {
                if account.locked {
                    locked_clients.insert(account.client);
                }
            }
        }

        for account in engine.accounts() {
            if locked_clients.contains(&account.client) {
                prop_assert!(
                    account.locked,
                    "client {} was locked but became unlocked",
                    account.client,
                );
            }
        }
    }

    /// A structured test: deposit then dispute then resolve must leave balances unchanged.
    #[test]
    fn deposit_dispute_resolve_is_identity(
        client in 1..=100u16,
        tx in 1..=1000u32,
        amount in arb_amount(),
    ) {
        let mut engine = Engine::new();
        engine.process(TransactionRecord {
            r#type: TransactionType::Deposit,
            client,
            tx,
            amount: Some(amount),
        }).unwrap();

        engine.process(TransactionRecord {
            r#type: TransactionType::Dispute,
            client,
            tx,
            amount: None,
        }).unwrap();

        engine.process(TransactionRecord {
            r#type: TransactionType::Resolve,
            client,
            tx,
            amount: None,
        }).unwrap();

        let acc = engine.accounts().next().unwrap();
        prop_assert_eq!(acc.available, amount);
        prop_assert_eq!(acc.held, Decimal::ZERO);
        prop_assert_eq!(acc.total, amount);
        prop_assert!(!acc.locked);
    }

    /// Deposit -> dispute -> chargeback must zero out and lock the account.
    #[test]
    fn deposit_dispute_chargeback_zeros_and_locks(
        client in 1..=100u16,
        tx in 1..=1000u32,
        amount in arb_amount(),
    ) {
        let mut engine = Engine::new();
        engine.process(TransactionRecord {
            r#type: TransactionType::Deposit,
            client,
            tx,
            amount: Some(amount),
        }).unwrap();

        engine.process(TransactionRecord {
            r#type: TransactionType::Dispute,
            client,
            tx,
            amount: None,
        }).unwrap();

        engine.process(TransactionRecord {
            r#type: TransactionType::Chargeback,
            client,
            tx,
            amount: None,
        }).unwrap();

        let acc = engine.accounts().next().unwrap();
        prop_assert_eq!(acc.available, Decimal::ZERO);
        prop_assert_eq!(acc.held, Decimal::ZERO);
        prop_assert_eq!(acc.total, Decimal::ZERO);
        prop_assert!(acc.locked);
    }

    /// Realistic sequences with valid dispute references must preserve invariants.
    /// Unlike the chaos tests, this guarantees disputes/resolves/chargebacks target
    /// actual deposits with correct client ownership.
    #[test]
    fn realistic_sequences_preserve_invariants(records in arb_realistic_sequence()) {
        let mut engine = Engine::new();
        for record in &records {
            let _ = engine.process(*record);
        }

        for account in engine.accounts() {
            prop_assert_eq!(
                account.total,
                account.available + account.held,
                "invariant violated for client {}", account.client,
            );
        }
    }
}
