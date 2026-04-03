use std::time::Duration;

use clap::Parser;
use rand::Rng;
use tokio_stream::StreamExt;
use tonic::Request;

mod proto {
    tonic::include_proto!("fraud_game");
}
use proto::GameTransaction;
use proto::fraud_game_client::FraudGameClient;

#[derive(Parser)]
#[command(about = "Fraud game traffic generator")]
struct Args {
    #[arg(short, long, default_value = "http://[::1]:50051")]
    server: String,

    /// Normal transactions per second
    #[arg(long, default_value = "2")]
    rate: u64,

    /// Fraud deposits per minute
    #[arg(long, default_value = "3")]
    fraud_rate: u64,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();

    eprintln!("Connecting to {}...", args.server);
    let mut client = FraudGameClient::connect(args.server).await?;

    let rate = args.rate;
    let fraud_interval = if args.fraud_rate > 0 {
        Duration::from_secs(60) / args.fraud_rate as u32
    } else {
        Duration::from_secs(9999)
    };

    let (tx, rx) = tokio::sync::mpsc::channel::<GameTransaction>(256);
    let stream = tokio_stream::wrappers::ReceiverStream::new(rx);

    // Spawn the streaming RPC.
    let _handle = tokio::spawn(async move {
        let mut response = client
            .run_traffic(Request::new(stream))
            .await
            .unwrap()
            .into_inner();
        while let Some(Ok(_ack)) = response.next().await {
            // Acks received — pacing handled by send rate.
        }
    });

    let mut rng = rand::rng();
    let mut tx_counter = 0u32;
    let mut next_fraud = tokio::time::Instant::now() + fraud_interval;
    let normal_interval = Duration::from_millis(1000 / rate.max(1));

    eprintln!(
        "Generating traffic: {} tx/s, ~{} frauds/min",
        rate, args.fraud_rate
    );

    loop {
        tokio::time::sleep(normal_interval).await;

        // Normal transaction.
        tx_counter += 1;
        let client_id = rng.random_range(1..=50u32);
        let amount = rng.random_range(1..=10000u32) as f64 / 100.0;

        let is_deposit = rng.random_range(0..3u32) != 0; // 67% deposits, 33% withdrawals
        let tx_type = if is_deposit { "deposit" } else { "withdrawal" };

        let _ = tx
            .send(GameTransaction {
                tx_type: tx_type.into(),
                client: client_id,
                tx: tx_counter,
                amount: Some(format!("{:.4}", amount)),
                is_fraudulent: false,
            })
            .await;

        // Fraud injection.
        if tokio::time::Instant::now() >= next_fraud {
            tx_counter += 1;
            let fraud_client = rng.random_range(100..=150u32); // Fraud uses higher client IDs
            let fraud_amount =
                rng.random_range(10..=99u32) as f64 + rng.random_range(0..=99u32) as f64 / 100.0;

            let _ = tx
                .send(GameTransaction {
                    tx_type: "deposit".into(),
                    client: fraud_client,
                    tx: tx_counter,
                    amount: Some(format!("{:.4}", fraud_amount)),
                    is_fraudulent: true,
                })
                .await;

            eprintln!(
                "  [FRAUD] Injected deposit ${:.4} to client {fraud_client} (tx {tx_counter})",
                fraud_amount
            );
            next_fraud = tokio::time::Instant::now() + fraud_interval;
        }
    }

    #[allow(unreachable_code)]
    {
        _handle.await?;
        Ok(())
    }
}
