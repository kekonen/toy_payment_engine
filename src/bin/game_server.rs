use std::collections::HashMap;
use std::net::SocketAddr;
use std::pin::Pin;
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rust_decimal::Decimal;
use tokio::sync::{broadcast, mpsc};
use tokio_stream::StreamExt;
use tokio_stream::wrappers::ReceiverStream;
use tonic::transport::Server;
use tonic::{Request, Response, Status, Streaming};

use payments_engine::engine::Engine;
use payments_engine::transaction::{TransactionRecord, TransactionType};

mod proto {
    tonic::include_proto!("fraud_game");
}
use proto::fraud_game_server::{FraudGame, FraudGameServer};
use proto::game_event::Event;
use proto::player_action::Action;
use proto::*;

const ALERT_DELAY_SECS: u64 = 5;
const WITHDRAWAL_WINDOW_SECS: u64 = 15;
const DEFAULT_MAX_FRAUDS: u32 = 20;

// --- Game State ---

#[derive(Clone, Copy, PartialEq)]
enum FraudStatus {
    Deposited,
    Disputed,
    Withdrawn,
}

#[derive(Clone)]
#[allow(dead_code)]
struct FraudRecord {
    client: u16,
    amount: Decimal,
    status: FraudStatus,
}

struct GameState {
    engine: Engine,
    fraud_tracker: HashMap<u32, FraudRecord>,
    tx_to_client: HashMap<u32, u16>,
    score: i32,
    caught: u32,
    missed: u32,
    false_positives: u32,
    total_frauds: u32,
    max_frauds: u32,
    /// Tracks the highest tx ID seen so internal withdrawals continue the sequence.
    high_water_tx: u32,
    game_over: bool,
}

impl GameState {
    fn new(max_frauds: u32) -> Self {
        Self {
            engine: Engine::new(),
            fraud_tracker: HashMap::new(),
            tx_to_client: HashMap::new(),
            score: 0,
            caught: 0,
            missed: 0,
            false_positives: 0,
            total_frauds: 0,
            max_frauds,
            high_water_tx: 0,
            game_over: false,
        }
    }

    fn is_over(&self) -> bool {
        self.game_over || (self.caught + self.missed >= self.max_frauds)
    }

    fn track_tx(&mut self, tx: u32) {
        self.high_water_tx = self.high_water_tx.max(tx);
    }

    fn alloc_tx(&mut self) -> u32 {
        self.high_water_tx += 1;
        self.high_water_tx
    }
}

type State = Arc<Mutex<GameState>>;

fn emit(tx: &broadcast::Sender<GameEvent>, event: Event) {
    let _ = tx.send(GameEvent { event: Some(event) });
}

// --- gRPC Service ---

#[derive(Clone)]
struct GameService {
    state: State,
    event_tx: broadcast::Sender<GameEvent>,
}

#[tonic::async_trait]
impl FraudGame for GameService {
    type RunTrafficStream =
        Pin<Box<dyn tokio_stream::Stream<Item = Result<TrafficAck, Status>> + Send>>;
    type PlayAnalystStream = ReceiverStream<Result<GameEvent, Status>>;

    async fn run_traffic(
        &self,
        request: Request<Streaming<GameTransaction>>,
    ) -> Result<Response<Self::RunTrafficStream>, Status> {
        let state = self.state.clone();
        let event_tx = self.event_tx.clone();
        let mut stream = request.into_inner();
        let (tx, rx) = mpsc::channel(256);

        tokio::spawn(async move {
            while let Some(Ok(gtx)) = stream.next().await {
                let ok = on_traffic_tx(&state, &event_tx, &gtx).await;
                if tx.send(Ok(TrafficAck { success: ok })).await.is_err() {
                    break;
                }
            }
        });

        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }

    async fn play_analyst(
        &self,
        request: Request<Streaming<PlayerAction>>,
    ) -> Result<Response<Self::PlayAnalystStream>, Status> {
        let state = self.state.clone();
        let event_tx = self.event_tx.clone();
        let mut event_rx = self.event_tx.subscribe();
        let mut stream = request.into_inner();
        let (tx, rx) = mpsc::channel(256);
        let tx2 = tx.clone();

        // Forward broadcast events to this player.
        tokio::spawn(async move {
            while let Ok(ev) = event_rx.recv().await {
                if tx.send(Ok(ev)).await.is_err() {
                    break;
                }
            }
        });

        // Handle player actions.
        tokio::spawn(async move {
            while let Some(Ok(action)) = stream.next().await {
                if let Some(resp) = on_player_action(&state, &event_tx, &action)
                    && tx2.send(Ok(resp)).await.is_err()
                {
                    break;
                }
            }
        });

        Ok(Response::new(ReceiverStream::new(rx)))
    }
}

// --- Traffic Processing ---

async fn on_traffic_tx(
    state: &State,
    event_tx: &broadcast::Sender<GameEvent>,
    gtx: &GameTransaction,
) -> bool {
    let tx_type = match gtx.tx_type.as_str() {
        "deposit" => TransactionType::Deposit,
        "withdrawal" => TransactionType::Withdrawal,
        _ => return false,
    };
    let Ok(client) = u16::try_from(gtx.client) else {
        return false;
    };
    let amount = gtx.amount.as_ref().and_then(|s| Decimal::from_str(s).ok());

    let record = TransactionRecord {
        r#type: tx_type,
        client,
        tx: gtx.tx,
        amount,
    };

    // Lock briefly: process + record fraud info.
    let fraud_info = {
        let mut gs = state.lock().unwrap();
        if gs.is_over() {
            return false;
        }
        if gs.engine.process(record).is_err() {
            return false;
        }
        gs.track_tx(gtx.tx);
        gs.tx_to_client.insert(gtx.tx, client);

        if gtx.is_fraudulent && tx_type == TransactionType::Deposit {
            let amt = amount.unwrap_or_default();
            gs.fraud_tracker.insert(
                gtx.tx,
                FraudRecord {
                    client,
                    amount: amt,
                    status: FraudStatus::Deposited,
                },
            );
            gs.total_frauds += 1;
            Some((gtx.tx, client, amt))
        } else {
            None
        }
    };

    // Broadcast transaction to player (lock released).
    emit(
        event_tx,
        Event::Transaction(TransactionEvent {
            tx_type: gtx.tx_type.clone(),
            client: gtx.client,
            tx: gtx.tx,
            amount: gtx.amount.clone().unwrap_or_default(),
        }),
    );

    // Spawn fraud timer if needed.
    if let Some((tx_id, fraud_client, fraud_amount)) = fraud_info {
        let state = state.clone();
        let event_tx = event_tx.clone();
        tokio::spawn(async move {
            fraud_timer(state, event_tx, tx_id, fraud_client, fraud_amount).await;
        });
    }

    true
}

async fn fraud_timer(
    state: State,
    event_tx: broadcast::Sender<GameEvent>,
    tx_id: u32,
    client: u16,
    amount: Decimal,
) {
    // Phase 1: bank detection delay.
    tokio::time::sleep(Duration::from_secs(ALERT_DELAY_SECS)).await;

    // Check if already disputed before alerting.
    {
        let gs = state.lock().unwrap();
        if gs
            .fraud_tracker
            .get(&tx_id)
            .is_some_and(|f| f.status == FraudStatus::Disputed)
        {
            return; // Player was faster than the bank!
        }
    }

    emit(
        &event_tx,
        Event::Alert(FraudAlert {
            amount: format!("{:.4}", amount),
            seconds_remaining: WITHDRAWAL_WINDOW_SECS as u32,
        }),
    );

    // Phase 2: withdrawal window countdown.
    tokio::time::sleep(Duration::from_secs(WITHDRAWAL_WINDOW_SECS)).await;

    // Attempt withdrawal.
    let mut gs = state.lock().unwrap();
    let Some(fraud) = gs.fraud_tracker.get(&tx_id) else {
        return;
    };
    if fraud.status == FraudStatus::Disputed {
        return; // Caught in time.
    }

    let withdraw_tx = gs.alloc_tx();
    let record = TransactionRecord {
        r#type: TransactionType::Withdrawal,
        client,
        tx: withdraw_tx,
        amount: Some(amount),
    };

    if gs.engine.process(record).is_ok() {
        gs.fraud_tracker.get_mut(&tx_id).unwrap().status = FraudStatus::Withdrawn;
        gs.missed += 1;
        gs.score -= 100;
        let score = gs.score;
        let over = gs.is_over();
        drop(gs);

        emit(
            &event_tx,
            Event::Transaction(TransactionEvent {
                tx_type: "withdrawal".into(),
                client: client as u32,
                tx: withdraw_tx,
                amount: format!("{:.4}", amount),
            }),
        );
        emit(
            &event_tx,
            Event::Score(ScoreEvent {
                total_score: score,
                delta: -100,
                reason: format!("Fraudster withdrew ${:.4} from client {client}!", amount),
            }),
        );

        if over {
            let gs = state.lock().unwrap();
            emit(
                &event_tx,
                Event::GameOver(GameOverEvent {
                    final_score: gs.score,
                    caught: gs.caught,
                    missed: gs.missed,
                    false_positives: gs.false_positives,
                }),
            );
        }
    }
}

// --- Player Action Handling ---

fn on_player_action(
    state: &State,
    event_tx: &broadcast::Sender<GameEvent>,
    action: &PlayerAction,
) -> Option<GameEvent> {
    match action.action.as_ref()? {
        Action::DisputeTx(tx_id) => Some(on_dispute(state, event_tx, *tx_id)),
        Action::ChargebackTx(tx_id) => Some(on_chargeback(state, event_tx, *tx_id)),
        Action::QueryClient(client_id) => on_query(state, *client_id),
    }
}

fn on_dispute(state: &State, event_tx: &broadcast::Sender<GameEvent>, tx_id: u32) -> GameEvent {
    let mut gs = state.lock().unwrap();

    let Some(&client) = gs.tx_to_client.get(&tx_id) else {
        return result_event(false, "Transaction not found");
    };

    let record = TransactionRecord {
        r#type: TransactionType::Dispute,
        client,
        tx: tx_id,
        amount: None,
    };

    if let Err(e) = gs.engine.process(record) {
        return result_event(false, &format!("Dispute failed: {e}"));
    }

    // Determine scoring: was this a fraud?
    let is_fraud = gs.fraud_tracker.contains_key(&tx_id);
    if is_fraud {
        gs.fraud_tracker.get_mut(&tx_id).unwrap().status = FraudStatus::Disputed;
        gs.caught += 1;
        gs.score += 100;
        let score = gs.score;
        let over = gs.is_over();
        drop(gs);

        emit(
            event_tx,
            Event::Score(ScoreEvent {
                total_score: score,
                delta: 100,
                reason: "Fraud caught! Funds held.".into(),
            }),
        );

        if over {
            let gs = state.lock().unwrap();
            emit(
                event_tx,
                Event::GameOver(GameOverEvent {
                    final_score: gs.score,
                    caught: gs.caught,
                    missed: gs.missed,
                    false_positives: gs.false_positives,
                }),
            );
        }

        result_event(true, "Fraud caught! Funds held. +100")
    } else {
        gs.false_positives += 1;
        gs.score -= 50;
        let score = gs.score;
        drop(gs);

        emit(
            event_tx,
            Event::Score(ScoreEvent {
                total_score: score,
                delta: -50,
                reason: "False positive — legitimate transaction disputed.".into(),
            }),
        );

        result_event(true, "Legitimate transaction disputed. -50")
    }
}

fn on_chargeback(state: &State, event_tx: &broadcast::Sender<GameEvent>, tx_id: u32) -> GameEvent {
    let mut gs = state.lock().unwrap();

    let Some(&client) = gs.tx_to_client.get(&tx_id) else {
        return result_event(false, "Transaction not found");
    };

    let record = TransactionRecord {
        r#type: TransactionType::Chargeback,
        client,
        tx: tx_id,
        amount: None,
    };

    if let Err(e) = gs.engine.process(record) {
        return result_event(false, &format!("Chargeback failed: {e}"));
    }

    let is_fraud = gs.fraud_tracker.contains_key(&tx_id);
    if is_fraud {
        gs.score += 50;
        let score = gs.score;
        drop(gs);
        emit(
            event_tx,
            Event::Score(ScoreEvent {
                total_score: score,
                delta: 50,
                reason: "Chargeback on fraud — account frozen. +50".into(),
            }),
        );
        result_event(true, "Account frozen. +50 bonus")
    } else {
        drop(gs);
        result_event(true, "Chargeback applied (legitimate tx)")
    }
}

fn on_query(state: &State, client_id: u32) -> Option<GameEvent> {
    let gs = state.lock().unwrap();
    gs.engine.account(client_id as u16).map(|acc| GameEvent {
        event: Some(Event::Account(AccountInfo {
            client: client_id,
            available: format!("{:.4}", acc.available),
            held: format!("{:.4}", acc.held),
            total: format!("{:.4}", acc.total),
            locked: acc.locked,
        })),
    })
}

fn result_event(success: bool, message: &str) -> GameEvent {
    GameEvent {
        event: Some(Event::Result(ActionResult {
            success,
            message: message.into(),
        })),
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let addr: SocketAddr = "[::1]:50051".parse()?;
    let (event_tx, _) = broadcast::channel::<GameEvent>(1024);

    let service = GameService {
        state: Arc::new(Mutex::new(GameState::new(DEFAULT_MAX_FRAUDS))),
        event_tx,
    };

    eprintln!("Fraud Analyst game server on {addr}");
    eprintln!("Start traffic:  cargo run --features game --bin game_traffic");
    eprintln!("Start player:   cargo run --features game --bin game_player");

    Server::builder()
        .add_service(FraudGameServer::new(service))
        .serve(addr)
        .await?;

    Ok(())
}
