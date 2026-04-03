use std::net::SocketAddr;
use std::str::FromStr;

use rust_decimal::Decimal;
use tokio_stream::StreamExt;
use tonic::transport::Server;
use tonic::{Request, Response, Status, Streaming};

use payments_engine::engine::Engine;
use payments_engine::transaction::{TransactionRecord, TransactionType};

mod proto {
    tonic::include_proto!("payments");
}

use proto::payments_engine_server::{PaymentsEngine, PaymentsEngineServer};
use proto::{AccountState, ProcessResult, Transaction};

struct PaymentsService;

#[tonic::async_trait]
impl PaymentsEngine for PaymentsService {
    async fn process_transactions(
        &self,
        request: Request<Streaming<Transaction>>,
    ) -> Result<Response<ProcessResult>, Status> {
        let mut stream = request.into_inner();
        let mut engine = Engine::new();
        let mut processed = 0u32;
        let mut errors = 0u32;

        while let Some(result) = stream.next().await {
            let tx = result?;
            match convert_and_process(&mut engine, &tx) {
                Ok(()) => processed += 1,
                Err(_) => errors += 1,
            }
        }

        let mut accounts: Vec<AccountState> = engine
            .accounts()
            .map(|a| AccountState {
                client: a.client as u32,
                available: format!("{:.4}", a.available),
                held: format!("{:.4}", a.held),
                total: format!("{:.4}", a.total),
                locked: a.locked,
            })
            .collect();
        accounts.sort_by_key(|a| a.client);

        Ok(Response::new(ProcessResult {
            accounts,
            processed,
            errors,
        }))
    }
}

fn parse_tx_type(s: &str) -> Result<TransactionType, String> {
    match s {
        "deposit" => Ok(TransactionType::Deposit),
        "withdrawal" => Ok(TransactionType::Withdrawal),
        "dispute" => Ok(TransactionType::Dispute),
        "resolve" => Ok(TransactionType::Resolve),
        "chargeback" => Ok(TransactionType::Chargeback),
        other => Err(format!("unknown transaction type: {other}")),
    }
}

fn convert_and_process(
    engine: &mut Engine,
    tx: &Transaction,
) -> Result<(), Box<dyn std::error::Error>> {
    let tx_type = parse_tx_type(&tx.tx_type)?;
    let client =
        u16::try_from(tx.client).map_err(|_| format!("client {} out of u16 range", tx.client))?;
    let amount = match &tx.amount {
        Some(s) if !s.is_empty() => Some(Decimal::from_str(s)?),
        _ => None,
    };

    engine.process(TransactionRecord {
        r#type: tx_type,
        client,
        tx: tx.tx,
        amount,
    })?;

    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let addr: SocketAddr = "[::1]:50051".parse()?;
    eprintln!("PaymentsEngine gRPC server listening on {addr}");

    Server::builder()
        .add_service(PaymentsEngineServer::new(PaymentsService))
        .serve(addr)
        .await?;

    Ok(())
}
