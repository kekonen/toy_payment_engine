use std::io;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use clap::Parser;
use crossterm::ExecutableCommand;
use crossterm::event::{self, Event as TermEvent, KeyCode, KeyEventKind};
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, List, ListItem, Paragraph};
use tokio::sync::mpsc;
use tokio_stream::StreamExt;
use tonic::Request;

mod proto {
    tonic::include_proto!("fraud_game");
}
use proto::fraud_game_client::FraudGameClient;
use proto::game_event::Event;
use proto::player_action::Action;
use proto::*;

#[derive(Parser)]
#[command(about = "Fraud Analyst — catch the fraudsters!")]
struct Args {
    #[arg(short, long, default_value = "http://[::1]:50051")]
    server: String,
}

// --- Input Mode ---

#[derive(Clone, PartialEq)]
enum InputMode {
    Normal,
    Dispute,
    Chargeback,
    Account,
}

impl InputMode {
    fn label(&self) -> &'static str {
        match self {
            Self::Normal => "",
            Self::Dispute => "dispute",
            Self::Chargeback => "chargeback",
            Self::Account => "account",
        }
    }

    fn prompt_hint(&self) -> &'static str {
        match self {
            Self::Normal => " d=dispute  c=chargeback  a=account  q=quit  ↑↓=scroll ",
            Self::Dispute => " DISPUTE — enter tx ID, Esc=cancel ",
            Self::Chargeback => " CHARGEBACK — enter tx ID, Esc=cancel ",
            Self::Account => " ACCOUNT — enter client ID, Esc=cancel ",
        }
    }

    fn to_action(&self, id: u32) -> Option<Action> {
        match self {
            Self::Dispute => Some(Action::DisputeTx(id)),
            Self::Chargeback => Some(Action::ChargebackTx(id)),
            Self::Account => Some(Action::QueryClient(id)),
            Self::Normal => None,
        }
    }
}

// --- Player State ---

struct Alert {
    amount: String,
    received_at: Instant,
    seconds_total: u32,
}

struct PlayerState {
    transactions: Vec<String>,
    alerts: Vec<Alert>,
    messages: Vec<(String, Color)>,
    score: i32,
    caught: u32,
    missed: u32,
    false_positives: u32,
    input: String,
    mode: InputMode,
    /// Scroll offset from the bottom. 0 = following latest, >0 = pinned (sticky).
    scroll: usize,
    game_over: Option<GameOverEvent>,
}

impl PlayerState {
    fn new() -> Self {
        Self {
            transactions: Vec::new(),
            alerts: Vec::new(),
            messages: Vec::new(),
            score: 0,
            caught: 0,
            missed: 0,
            false_positives: 0,
            input: String::new(),
            mode: InputMode::Normal,
            scroll: 0,
            game_over: None,
        }
    }

    fn is_following(&self) -> bool {
        self.scroll == 0
    }
}

type SharedPlayer = Arc<Mutex<PlayerState>>;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();

    let mut client = FraudGameClient::connect(args.server).await?;

    let (action_tx, action_rx) = mpsc::channel::<PlayerAction>(64);
    let stream = tokio_stream::wrappers::ReceiverStream::new(action_rx);

    let response = client
        .play_analyst(Request::new(stream))
        .await?
        .into_inner();

    let player = Arc::new(Mutex::new(PlayerState::new()));

    // Task: read server events → update state.
    let player_clone = player.clone();
    let event_handle = tokio::spawn(async move {
        let mut response = response;
        while let Some(Ok(event)) = response.next().await {
            let mut ps = player_clone.lock().unwrap();
            if let Some(ev) = event.event {
                match ev {
                    Event::Transaction(tx) => {
                        let line = format!(
                            "{:<6} {:<10} client:{:<4} ${}",
                            tx.tx, tx.tx_type, tx.client, tx.amount
                        );
                        // If the user is scrolled up, keep their view pinned by incrementing
                        // scroll so the same rows stay visible.
                        if !ps.is_following() {
                            ps.scroll += 1;
                        }
                        ps.transactions.push(line);
                    }
                    Event::Alert(alert) => {
                        ps.alerts.push(Alert {
                            amount: alert.amount,
                            received_at: Instant::now(),
                            seconds_total: alert.seconds_remaining,
                        });
                    }
                    Event::Score(score) => {
                        ps.score = score.total_score;
                        let color = if score.delta > 0 {
                            Color::Green
                        } else {
                            Color::Red
                        };
                        ps.messages.push((score.reason, color));
                        if score.delta == 100 {
                            ps.caught += 1;
                        } else if score.delta == -100 {
                            ps.missed += 1;
                        } else if score.delta == -50 {
                            ps.false_positives += 1;
                        }
                    }
                    Event::Result(result) => {
                        let color = if result.success {
                            Color::Green
                        } else {
                            Color::Yellow
                        };
                        ps.messages.push((result.message, color));
                    }
                    Event::Account(acc) => {
                        let msg = format!(
                            "Client {}: available={} held={} total={} locked={}",
                            acc.client, acc.available, acc.held, acc.total, acc.locked
                        );
                        ps.messages.push((msg, Color::Cyan));
                    }
                    Event::GameOver(go) => {
                        ps.game_over = Some(go);
                    }
                }
            }
        }
    });

    run_tui(player.clone(), action_tx).await?;

    event_handle.abort();
    Ok(())
}

async fn run_tui(
    player: SharedPlayer,
    action_tx: mpsc::Sender<PlayerAction>,
) -> Result<(), Box<dyn std::error::Error>> {
    enable_raw_mode()?;
    io::stdout().execute(EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend)?;

    loop {
        terminal.draw(|f| {
            let ps = player.lock().unwrap();
            draw_ui(f, &ps);
        })?;

        let is_over = player.lock().unwrap().game_over.is_some();
        if is_over {
            tokio::time::sleep(Duration::from_secs(5)).await;
            break;
        }

        if event::poll(Duration::from_millis(100))?
            && let TermEvent::Key(key) = event::read()?
            && key.kind == KeyEventKind::Press
        {
            let current_mode = player.lock().unwrap().mode.clone();

            match current_mode {
                InputMode::Normal => match key.code {
                    KeyCode::Char('q') => break,
                    KeyCode::Char('d') => {
                        let mut ps = player.lock().unwrap();
                        ps.mode = InputMode::Dispute;
                        ps.input.clear();
                    }
                    KeyCode::Char('c') => {
                        let mut ps = player.lock().unwrap();
                        ps.mode = InputMode::Chargeback;
                        ps.input.clear();
                    }
                    KeyCode::Char('a') => {
                        let mut ps = player.lock().unwrap();
                        ps.mode = InputMode::Account;
                        ps.input.clear();
                    }
                    KeyCode::Up => {
                        let mut ps = player.lock().unwrap();
                        let max_scroll = ps.transactions.len().saturating_sub(1);
                        ps.scroll = (ps.scroll + 1).min(max_scroll);
                    }
                    KeyCode::Down => {
                        let mut ps = player.lock().unwrap();
                        ps.scroll = ps.scroll.saturating_sub(1);
                    }
                    _ => {}
                },
                // In a command mode: type digits, Enter to submit, Esc to cancel.
                _ => match key.code {
                    KeyCode::Esc => {
                        let mut ps = player.lock().unwrap();
                        ps.mode = InputMode::Normal;
                        ps.input.clear();
                    }
                    KeyCode::Char(c) if c.is_ascii_digit() => {
                        player.lock().unwrap().input.push(c);
                    }
                    KeyCode::Backspace => {
                        player.lock().unwrap().input.pop();
                    }
                    KeyCode::Enter => {
                        let (mode, input) = {
                            let mut ps = player.lock().unwrap();
                            let mode = ps.mode.clone();
                            let input = ps.input.clone();
                            ps.input.clear();
                            ps.mode = InputMode::Normal;
                            (mode, input)
                        };

                        if let Ok(id) = input.parse::<u32>() {
                            if let Some(action) = mode.to_action(id) {
                                let _ = action_tx
                                    .send(PlayerAction {
                                        action: Some(action),
                                    })
                                    .await;
                            }
                        } else {
                            player
                                .lock()
                                .unwrap()
                                .messages
                                .push((format!("Invalid ID: '{input}'"), Color::Yellow));
                        }
                    }
                    _ => {}
                },
            }
        }
    }

    disable_raw_mode()?;
    io::stdout().execute(LeaveAlternateScreen)?;
    Ok(())
}

fn draw_ui(f: &mut ratatui::Frame, ps: &PlayerState) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3), // Header
            Constraint::Length(6), // Alerts
            Constraint::Min(8),    // Transactions
            Constraint::Length(5), // Messages
            Constraint::Length(3), // Input
        ])
        .split(f.area());

    // Header.
    let header = Paragraph::new(Line::from(vec![
        Span::styled(
            " FRAUD ANALYST ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::White)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("  Score: "),
        Span::styled(
            format!("{}", ps.score),
            Style::default()
                .fg(if ps.score >= 0 {
                    Color::Green
                } else {
                    Color::Red
                })
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(format!(
            "  |  Caught: {}  Missed: {}  FP: {}",
            ps.caught, ps.missed, ps.false_positives
        )),
    ]))
    .block(Block::default().borders(Borders::ALL));
    f.render_widget(header, chunks[0]);

    // Alerts.
    let now = Instant::now();
    let alert_items: Vec<ListItem> = ps
        .alerts
        .iter()
        .filter_map(|a| {
            let elapsed = now.duration_since(a.received_at).as_secs() as u32;
            if elapsed >= a.seconds_total {
                return None;
            }
            let remaining = a.seconds_total - elapsed;
            let urgency = if remaining <= 5 {
                Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::Yellow)
            };
            Some(ListItem::new(Line::from(vec![
                Span::styled("  ⚠ ", urgency),
                Span::styled(
                    format!("${} ", a.amount),
                    Style::default().add_modifier(Modifier::BOLD),
                ),
                Span::styled(format!("— {remaining}s remaining"), urgency),
            ])))
        })
        .collect();
    let alerts =
        List::new(alert_items).block(Block::default().title(" Alerts ").borders(Borders::ALL));
    f.render_widget(alerts, chunks[1]);

    // Transactions (newest first, scrollable with sticky behavior).
    let tx_count = ps.transactions.len();
    let visible_height = chunks[2].height.saturating_sub(2) as usize;
    let scroll = ps.scroll.min(tx_count.saturating_sub(visible_height));
    let end = tx_count.saturating_sub(scroll);
    let start = end.saturating_sub(visible_height);
    let tx_items: Vec<ListItem> = ps.transactions[start..end]
        .iter()
        .rev()
        .map(|line| ListItem::new(Span::raw(format!("  {line}"))))
        .collect();

    let scroll_indicator = if ps.is_following() {
        " [LIVE] ".to_string()
    } else {
        format!(" [↑{}] ", scroll)
    };
    let transactions = List::new(tx_items).block(
        Block::default()
            .title(format!(" Transactions ({tx_count}){scroll_indicator}"))
            .borders(Borders::ALL),
    );
    f.render_widget(transactions, chunks[2]);

    // Messages (last 3).
    let msg_items: Vec<ListItem> = ps
        .messages
        .iter()
        .rev()
        .take(3)
        .map(|(msg, color)| {
            ListItem::new(Span::styled(
                format!("  {msg}"),
                Style::default().fg(*color),
            ))
        })
        .collect();
    let messages =
        List::new(msg_items).block(Block::default().title(" Log ").borders(Borders::ALL));
    f.render_widget(messages, chunks[3]);

    // Input bar.
    if let Some(go) = &ps.game_over {
        let text = format!(
            " GAME OVER — Score: {}  Caught: {}  Missed: {}  FP: {}",
            go.final_score, go.caught, go.missed, go.false_positives
        );
        let widget = Paragraph::new(Span::styled(
            text,
            Style::default()
                .fg(Color::White)
                .bg(Color::Red)
                .add_modifier(Modifier::BOLD),
        ))
        .block(Block::default().borders(Borders::ALL));
        f.render_widget(widget, chunks[4]);
    } else {
        let prompt_text = if ps.mode == InputMode::Normal {
            Line::from(vec![
                Span::styled(" > ", Style::default().fg(Color::DarkGray)),
                Span::styled("_", Style::default().fg(Color::DarkGray)),
            ])
        } else {
            Line::from(vec![
                Span::styled(
                    format!(" {} > ", ps.mode.label()),
                    Style::default()
                        .fg(Color::Black)
                        .bg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(&ps.input, Style::default().add_modifier(Modifier::BOLD)),
                Span::styled("_", Style::default().fg(Color::DarkGray)),
            ])
        };
        let widget = Paragraph::new(prompt_text).block(
            Block::default()
                .title(ps.mode.prompt_hint())
                .borders(Borders::ALL),
        );
        f.render_widget(widget, chunks[4]);
    }
}
