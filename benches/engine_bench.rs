use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use rust_decimal::Decimal;

use payments_engine::engine::Engine;
use payments_engine::transaction::{TransactionRecord, TransactionType};

fn generate_deposit_only(n: usize) -> Vec<TransactionRecord> {
    (0..n)
        .map(|i| TransactionRecord {
            r#type: TransactionType::Deposit,
            client: (i % 1000) as u16,
            tx: i as u32,
            amount: Some(Decimal::new(10000, 4)), // 1.0000
        })
        .collect()
}

fn generate_mixed(n: usize) -> Vec<TransactionRecord> {
    let mut records = Vec::with_capacity(n);
    let mut tx = 0u32;
    // Track undisputed deposits so disputes reference valid, correctly-owned transactions.
    let mut undisputed: Vec<(u32, u16)> = Vec::new();
    let mut disputed: Vec<(u32, u16)> = Vec::new();

    for i in 0..n {
        let client = (i % 1000) as u16;

        match i % 5 {
            0 | 1 => {
                records.push(TransactionRecord {
                    r#type: TransactionType::Deposit,
                    client,
                    tx,
                    amount: Some(Decimal::new(100_0000, 4)), // 100.0000
                });
                undisputed.push((tx, client));
                tx += 1;
            }
            2 => {
                records.push(TransactionRecord {
                    r#type: TransactionType::Withdrawal,
                    client,
                    tx,
                    amount: Some(Decimal::new(1_0000, 4)), // 1.0000
                });
                tx += 1;
            }
            3 => {
                if let Some(entry) = undisputed.pop() {
                    records.push(TransactionRecord {
                        r#type: TransactionType::Dispute,
                        client: entry.1,
                        tx: entry.0,
                        amount: None,
                    });
                    disputed.push(entry);
                }
            }
            4 => {
                if let Some(entry) = disputed.pop() {
                    records.push(TransactionRecord {
                        r#type: TransactionType::Resolve,
                        client: entry.1,
                        tx: entry.0,
                        amount: None,
                    });
                }
            }
            _ => unreachable!(),
        }
    }
    records
}

fn bench_deposits(c: &mut Criterion) {
    let mut group = c.benchmark_group("deposit_only");
    for size in [1_000, 10_000, 100_000, 1_000_000] {
        let records = generate_deposit_only(size);
        group.bench_with_input(BenchmarkId::from_parameter(size), &records, |b, records| {
            b.iter(|| {
                let mut engine = Engine::new();
                for record in records {
                    let _ = engine.process(*record);
                }
            });
        });
    }
    group.finish();
}

fn bench_mixed(c: &mut Criterion) {
    let mut group = c.benchmark_group("mixed_transactions");
    for size in [1_000, 10_000, 100_000, 1_000_000] {
        let records = generate_mixed(size);
        group.bench_with_input(BenchmarkId::from_parameter(size), &records, |b, records| {
            b.iter(|| {
                let mut engine = Engine::new();
                for record in records {
                    let _ = engine.process(*record);
                }
            });
        });
    }
    group.finish();
}

criterion_group!(benches, bench_deposits, bench_mixed);
criterion_main!(benches);
