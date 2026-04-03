use std::collections::HashMap;
use std::str::FromStr;
use std::time::Instant;

use clap::Parser;
use rust_decimal::Decimal;
use tokio_stream::iter;

use payments_engine::engine::Engine;
use payments_engine::transaction::{TransactionRecord, TransactionType};

mod proto {
    tonic::include_proto!("payments");
}

use proto::payments_engine_client::PaymentsEngineClient;
use proto::{AccountState, Transaction};

#[derive(Parser)]
#[command(about = "gRPC payments engine client — generates, streams, and verifies")]
struct Args {
    /// Server address
    #[arg(short, long, default_value = "http://[::1]:50051")]
    server: String,

    /// Number of transactions to generate
    #[arg(short, long, default_value = "100000")]
    count: usize,
}

/// Generates a realistic mix of transactions as proto messages.
fn generate_transactions(n: usize) -> Vec<Transaction> {
    let mut txs = Vec::with_capacity(n);
    let mut tx_counter = 0u32;
    let mut undisputed: Vec<(u32, u32)> = Vec::new(); // (tx_id, client)
    let mut disputed: Vec<(u32, u32)> = Vec::new();

    for i in 0..n {
        let client = (i % 1000) as u32;

        match i % 5 {
            0 | 1 => {
                tx_counter += 1;
                txs.push(Transaction {
                    tx_type: "deposit".into(),
                    client,
                    tx: tx_counter,
                    amount: Some(format!("{:.4}", (i % 100 + 1) as f64)),
                });
                undisputed.push((tx_counter, client));
            }
            2 => {
                tx_counter += 1;
                txs.push(Transaction {
                    tx_type: "withdrawal".into(),
                    client,
                    tx: tx_counter,
                    amount: Some("1.0000".into()),
                });
            }
            3 => {
                if let Some(entry) = undisputed.pop() {
                    txs.push(Transaction {
                        tx_type: "dispute".into(),
                        client: entry.1,
                        tx: entry.0,
                        amount: None,
                    });
                    disputed.push(entry);
                }
            }
            4 => {
                if let Some(entry) = disputed.pop() {
                    txs.push(Transaction {
                        tx_type: "resolve".into(),
                        client: entry.1,
                        tx: entry.0,
                        amount: None,
                    });
                }
            }
            _ => unreachable!(),
        }
    }
    txs
}

/// Processes the same transactions through a local engine for verification.
fn process_locally(txs: &[Transaction]) -> HashMap<u16, (Decimal, Decimal, Decimal, bool)> {
    let mut engine = Engine::new();

    for tx in txs {
        let tx_type = match tx.tx_type.as_str() {
            "deposit" => TransactionType::Deposit,
            "withdrawal" => TransactionType::Withdrawal,
            "dispute" => TransactionType::Dispute,
            "resolve" => TransactionType::Resolve,
            "chargeback" => TransactionType::Chargeback,
            _ => continue,
        };
        let Ok(client) = u16::try_from(tx.client) else {
            continue;
        };
        let amount = tx.amount.as_ref().and_then(|s| Decimal::from_str(s).ok());

        let _ = engine.process(TransactionRecord {
            r#type: tx_type,
            client,
            tx: tx.tx,
            amount,
        });
    }

    engine
        .accounts()
        .map(|a| (a.client, (a.available, a.held, a.total, a.locked)))
        .collect()
}

fn verify(
    server_accounts: &[AccountState],
    local: &HashMap<u16, (Decimal, Decimal, Decimal, bool)>,
) {
    let mut mismatches = 0;

    for sa in server_accounts {
        let client = sa.client as u16;
        let Some(&(avail, held, total, locked)) = local.get(&client) else {
            eprintln!("  EXTRA on server: client {client}");
            mismatches += 1;
            continue;
        };

        let server_avail = Decimal::from_str(&sa.available).unwrap_or_default();
        let server_held = Decimal::from_str(&sa.held).unwrap_or_default();
        let server_total = Decimal::from_str(&sa.total).unwrap_or_default();

        if server_avail != avail
            || server_held != held
            || server_total != total
            || sa.locked != locked
        {
            eprintln!(
                "  MISMATCH client {client}: server=({},{},{},{}) local=({},{},{},{})",
                sa.available, sa.held, sa.total, sa.locked, avail, held, total, locked,
            );
            mismatches += 1;
        }
    }

    if server_accounts.len() != local.len() {
        eprintln!(
            "  Account count differs: server={} local={}",
            server_accounts.len(),
            local.len()
        );
        mismatches += 1;
    }

    if mismatches == 0 {
        eprintln!("  Verification PASSED ({} accounts match)", local.len());
    } else {
        eprintln!("  Verification FAILED ({mismatches} mismatches)");
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();

    eprintln!("Generating {} transactions...", args.count);
    let transactions = generate_transactions(args.count);

    eprintln!("Processing locally for verification...");
    let local_start = Instant::now();
    let local_result = process_locally(&transactions);
    let local_elapsed = local_start.elapsed();
    eprintln!(
        "  Local: {:?} ({:.0} tx/s)",
        local_elapsed,
        args.count as f64 / local_elapsed.as_secs_f64()
    );

    eprintln!("Connecting to {}...", args.server);
    let mut client = PaymentsEngineClient::connect(args.server).await?;

    eprintln!("Streaming {} transactions to server...", transactions.len());
    let stream_start = Instant::now();
    let response = client
        .process_transactions(iter(transactions))
        .await?
        .into_inner();
    let stream_elapsed = stream_start.elapsed();

    eprintln!(
        "  Server: {:?} ({:.0} tx/s) — processed: {}, errors: {}",
        stream_elapsed,
        args.count as f64 / stream_elapsed.as_secs_f64(),
        response.processed,
        response.errors,
    );

    eprintln!("Verifying...");
    verify(&response.accounts, &local_result);

    Ok(())
}
