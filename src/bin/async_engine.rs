use std::io;
use std::path::PathBuf;
use std::process;

use clap::Parser;
use csv_async::Trim;
use tokio::fs::File;
use tokio::io::BufReader;
use tokio_stream::StreamExt;

use payments_engine::engine::Engine;
use payments_engine::transaction::TransactionRecord;

#[derive(Parser)]
#[command(about = "Toy payments engine (async)")]
struct Cli {
    /// Path to the transactions CSV file
    transactions_file: PathBuf,
}

#[cfg(feature = "logging")]
macro_rules! log_warn {
    ($($arg:tt)*) => { ::tracing::warn!($($arg)*) };
}

#[cfg(not(feature = "logging"))]
macro_rules! log_warn {
    ($($arg:tt)*) => { eprintln!($($arg)*) };
}

#[tokio::main]
async fn main() {
    #[cfg(feature = "logging")]
    tracing_subscriber::fmt().with_writer(io::stderr).init();

    let cli = Cli::parse();

    let file = File::open(&cli.transactions_file)
        .await
        .unwrap_or_else(|e| {
            eprintln!("failed to open {}: {e}", cli.transactions_file.display());
            process::exit(1);
        });

    let reader = BufReader::new(file);
    let mut deserializer = csv_async::AsyncReaderBuilder::new()
        .trim(Trim::All)
        .flexible(true)
        .create_deserializer(reader);

    let mut engine = Engine::new();
    let mut records = deserializer.deserialize::<TransactionRecord>();

    while let Some(result) = records.next().await {
        match result {
            Ok(record) => {
                if let Err(e) = engine.process(record) {
                    log_warn!("{e}");
                }
            }
            Err(e) => log_warn!("skipping malformed row: {e}"),
        }
    }

    let mut accounts: Vec<_> = engine.accounts().collect();
    accounts.sort_by_key(|a| a.client);

    let mut writer = csv::Writer::from_writer(io::stdout());
    for account in accounts {
        if let Err(e) = writer.serialize(account) {
            log_warn!("failed to write account: {e}");
        }
    }
    writer.flush().unwrap_or_else(|e| {
        eprintln!("failed to flush output: {e}");
        process::exit(1);
    });
}
