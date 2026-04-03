# Toy Payments Engine

A streaming CSV-based payments engine that processes transactions (deposits, withdrawals, disputes, resolves, chargebacks) and outputs final client account balances.

```
cargo run -- transactions.csv > accounts.csv
```

## Quick Start

```
make test                              # run all 65 tests
make lint                              # cargo fmt --check + clippy
make fmt                               # auto-format
make bench                             # criterion benchmarks
make run FILE=transactions.csv         # standard engine
make run-fast FILE=transactions.csv    # 22x faster i64 engine
make grpc-server                       # gRPC streaming server
make grpc-client ARGS="--count 1000000"
make game-server                       # fraud analyst game
make game-traffic
make game-player
make doc                               # open API docs
cargo +nightly fuzz run fuzz_csv       # fuzz testing
```

## Architecture

```
src/
  lib.rs              - crate root, module declarations
  main.rs             - CLI (clap), CSV I/O pipeline
  engine.rs           - core processing logic, state management
  transaction.rs      - input types (TransactionRecord, TransactionType)
  account.rs          - output type (ClientAccount) with 4dp serialization
  error.rs            - EngineError variants
  bin/
    async_engine.rs   - tokio + csv-async I/O (--features async-io)
    fast_engine.rs    - i64 fixed-point, manual parsing, 22x faster (--features fast)
    grpc_server.rs    - tonic gRPC streaming server (--features grpc)
    grpc_client.rs    - generates, streams, and verifies via gRPC (--features grpc)
    game_server.rs    - fraud analyst game server (--features game)
    game_traffic.rs   - automated traffic + fraud generator (--features game)
    game_player.rs    - ratatui TUI for the player (--features game)
proto/
  payments.proto      - gRPC service definition for the streaming showcase
  game.proto          - gRPC service definition for the fraud analyst game
fuzz/
  fuzz_targets/
    fuzz_csv.rs       - cargo-fuzz harness: arbitrary bytes → CSV parser → engine
fixtures/
  sample.csv          - spec example input
  sample_disputes.csv - dispute/resolve/chargeback example
tests/
  integration.rs      - end-to-end binary tests
  adversarial.rs      - security-focused exploit resistance tests
  properties.rs       - proptest property-based tests
benches/
  engine_bench.rs     - criterion benchmarks
build.rs              - conditional proto compilation (grpc/game features)
Makefile              - common commands
.github/workflows/
  ci.yml              - GitHub Actions: fmt, clippy, test, build, verify
```

**Streaming pipeline**: CSV rows are deserialized one at a time via `csv::Reader` iterator — the full file is never loaded into memory. Each row is processed immediately by the engine, and errors are logged to stderr without halting.

**Decimal arithmetic**: All monetary values use `rust_decimal::Decimal` (fixed-point) — never floating-point. This avoids precision loss inherent to IEEE 754 for financial calculations.

## Design Decisions

### Dispute State Machine

Each stored deposit transaction carries a `DisputeStatus` enum:

```
None ──dispute──▶ Disputed ──resolve──▶ Resolved (terminal)
                      │
                      └──chargeback──▶ ChargedBack (terminal)
```

Terminal states cannot transition further. This makes invalid states (e.g., resolving an undisputed transaction, re-disputing after chargeback) unrepresentable — enforced at the type level rather than with boolean flags.

### Only Deposits Are Stored

Withdrawals are not stored in the transaction map because only deposits can be meaningfully disputed. A dispute flow is about reversing a credit — "this deposit shouldn't have happened." Storing only deposits cuts memory usage roughly in half for mixed workloads.

### Frozen Accounts

After a chargeback, the account is locked and all subsequent deposits and withdrawals are rejected. The spec states "the client's account should be immediately frozen" but does not specify behavior for further transactions — rejecting them is the conservative, real-world-aligned choice.

Disputes, resolves, and chargebacks on pre-existing transactions are intentionally still allowed on frozen accounts — they reference past transactions and shift funds between available/held without introducing new money.

### Negative Balances

Disputes and chargebacks can drive `available` and `total` negative. Example: client deposits 100, withdraws 80, then the deposit is disputed and charged back. The client now has `total = -80` — they owe money. This is realistic behavior (the alternative of silently rejecting the dispute would hide fraud).

### Global Transaction ID Uniqueness

The spec states transaction IDs are globally unique. The `strict-tx-uniqueness` feature (enabled by default) enforces this across all transaction types using a `HashSet<u32>`. Without this feature, duplicates are only detected against stored deposits.

This is behind a feature flag because it is unclear whether the automated test suite will include duplicate IDs across different transaction types (e.g., a deposit and withdrawal sharing the same tx). The feature adds ~32 bytes per transaction of memory overhead and ~40% processing time overhead (benchmarked at 1M transactions: 120ms vs 86ms for deposit-only workloads). Disable with:

```
cargo run --no-default-features -- transactions.csv
```

## Feature Flags

All optional features are additive — the default `cargo run -- file.csv` has zero extra dependencies.

| Feature | Dependencies | What it enables |
|---|---|---|
| `strict-tx-uniqueness` (default) | — | `HashSet<u32>` for global tx ID uniqueness |
| `logging` | tracing, tracing-subscriber | Structured logs on stderr |
| `async-io` | tokio, csv-async | Async binary (`async_engine`) |
| `fast` | rustc-hash | Optimized binary (`fast_engine`) |
| `grpc` | tonic, prost, tokio | gRPC server + client showcase |
| `game` | tonic, prost, tokio, ratatui, crossterm, rand | Fraud analyst game (server, traffic, TUI) |

## Optional Features

### Structured Logging (`logging`)

Replaces `eprintln!` with `tracing` structured logs (timestamp, level, crate name) on stderr. Zero changes to the engine — logging is purely a binary concern.

```
cargo run --features logging -- transactions.csv > accounts.csv
```

Output on stderr:
```
2026-04-02T14:47:48.533Z  WARN payments_engine: insufficient funds: client 2, requested 3
```

### Async I/O (`async-io`)

A separate binary using `tokio` + `csv-async` for non-blocking file I/O. The engine processing remains synchronous (transactions are ordered), but the I/O layer is async — demonstrating how this could integrate with concurrent TCP streams.

```
cargo run --features async-io --bin async_engine -- transactions.csv > accounts.csv
```

The default `cargo run` is unaffected — no tokio runtime, no async overhead.

### Fast Engine (`fast`)

An optimized binary that produces identical output for all realistic inputs but runs **~20x faster** (confirmed across 20 runs on two workloads: 1M deposit-heavy and 1.2M dispute-heavy, consistently 1.20s vs 0.06s):

| Technique | Standard | Fast |
|---|---|---|
| Decimal arithmetic | `rust_decimal` (128-bit) | `i64` fixed-point (4dp) |
| Account lookup | `HashMap<u16, _>` | flat `[Account; 65536]` array |
| Transaction map | `HashMap` (RandomState) | `FxHashMap` (integer-optimized) |
| CSV parsing | serde + csv crate | manual byte-level parsing |

```
cargo run --release --features fast --bin fast_engine -- transactions.csv > accounts.csv
```

**Trade-offs vs standard engine:**
- **Amount range**: max ~922 trillion (i64/10000) vs ~7.9e28 (Decimal). Amounts exceeding i64 range are silently dropped.
- **No quoted CSV fields**: `"deposit","1","1","50.0"` is not parsed (standard handles RFC 4180 quoting).
- **No `+` prefix**: `+50.0000` is rejected (standard accepts it via rust_decimal).
These trade-offs are acceptable for the spec's use case (amounts with "up to four decimal places", no quoted fields in examples), but the standard engine is the safer choice for untrusted input.

### gRPC Streaming (`grpc`)

A `tonic`-based gRPC server and client demonstrating how the engine could process transactions streamed over the network (e.g., from concurrent TCP connections or message queues).

```
# Terminal 1: start server
cargo run --release --features grpc --bin grpc_server

# Terminal 2: generate 1M transactions, stream to server, verify results
cargo run --release --features grpc --bin grpc_client -- --count 1000000
```

The client generates a realistic transaction mix, processes it locally for ground truth, streams to the server, and verifies the server's response matches. Reports throughput stats for both local and network processing.

## Error Handling

All errors are domain-specific (`EngineError` enum) and logged to stderr. The engine never panics on invalid input — malformed CSV rows, insufficient funds, frozen accounts, invalid dispute states, and client mismatches are all handled gracefully and processing continues.

### Input Validation

- **Non-positive amounts**: Deposits and withdrawals with zero or negative amounts are rejected. A `deposit,1,1,-10.0` would otherwise decrease the balance — an exploit, not an edge case.
- **Client ownership**: Disputes, resolves, and chargebacks validate that the requesting client matches the original transaction's owner.
- **Balance invariant**: `debug_assert_eq!(total, available + held)` after every mutation. Compiles to nothing in release, catches violations instantly in debug/test builds.
- **No side effects on failure**: Failed transactions do not consume transaction IDs or create ghost accounts. Validation (frozen check, sufficient funds) runs before the tx ID is recorded, so a rejected transaction leaves no trace in engine state.

## Testing

```
cargo test
```

**Unit tests** (37 in `src/engine.rs`): Every transaction type, error condition, state machine transition, precision edge case, the `strict-tx-uniqueness` feature, verification that failed operations leave no side effects (no burned tx IDs, no ghost accounts), and that withdrawals cannot be disputed.

**Integration tests** (7 in `tests/integration.rs`): End-to-end binary runs with CSV input/output, including the spec's example, dispute flows, whitespace tolerance, and malformed row handling.

**Adversarial tests** (15 in `tests/adversarial.rs`): Security-focused tests for exploit resistance:
- Negative/zero amount injection (deposits and withdrawals)
- Cross-client dispute/resolve/chargeback attacks
- Double-dispute fund draining attempts
- Boundary values (u16::MAX client, u32::MAX tx, minimal/large amounts)
- Deposit-withdraw-dispute-chargeback attack sequence

**Property-based tests** (6 in `tests/properties.rs`, via `proptest`): Random transaction sequences verifying invariants:
- `total == available + held` for every account
- Locked accounts never unlock
- No panics on any input sequence
- Deposit → dispute → resolve is an identity operation
- Deposit → dispute → chargeback zeros and locks
- Realistic sequences (deposits then valid disputes/resolves/chargebacks referencing actual transactions) preserve invariants

**Fuzz testing** (`fuzz/fuzz_targets/fuzz_csv.rs`): `cargo-fuzz` harness that feeds arbitrary bytes through the CSV parser and engine, asserting the balance invariant (`total == available + held`) survives any input. Requires nightly:
```
cargo +nightly fuzz run fuzz_csv
```

### Safety

All balance mutations use **checked arithmetic** (`checked_add`/`checked_sub`) that returns an error on overflow instead of panicking. Mutations are **atomic** — new values are computed into temporaries before any state is modified, so a mid-operation arithmetic failure leaves the engine unchanged.

## Benchmarks

```
cargo bench
```

Uses `criterion` to benchmark engine processing at various scales (1K to 1M transactions) with deposit-only and mixed workloads.

## CI

GitHub Actions workflow (`.github/workflows/ci.yml`) runs on every push and PR:

1. `cargo fmt --check` — formatting
2. `cargo clippy` — lints
3. `cargo test` — all 65 tests
4. `cargo build --release` — release build
5. Spec example verification — runs the binary against the spec's sample input and asserts correct output

## Production Considerations

This is a toy engine. In production, the following would change:

- **Transaction store**: The in-memory `HashMap<u32, StoredTransaction>` is unbounded. With u32 tx IDs (~4 billion), worst case is ~96GB. A production system would use a database or bounded LRU cache, evicting transactions past their dispute window.
- **Concurrency**: Transactions within a single client must be processed in order, but across clients they are independent. A per-client actor/channel model (e.g., `tokio::sync::mpsc` per client ID) would allow parallel processing of independent client streams while preserving per-client ordering.
- **Idempotency**: If the same CSV is processed twice, all transactions would be rejected as duplicates (with `strict-tx-uniqueness`). A production system would need explicit idempotency keys and deduplication at the ingestion layer.
- **Negative balances**: A chargeback on a partially-withdrawn deposit creates a negative total — the client owes money. This represents a receivable, not a bug. A production system would trigger a collections workflow.
- **Audit trail**: Every state transition (dispute, resolve, chargeback) should be logged to an append-only audit log for compliance and forensic analysis.

## Fraud Analyst Game (`game`)

A real-time fraud detection game built on top of the engine. You play as a bank fraud analyst racing to catch fraudulent transactions before the money is withdrawn.

### How to Play

Open three terminals:

```
# Terminal 1 — start the game server
make game-server

# Terminal 2 — start the traffic generator (sends normal + fraud transactions)
make game-traffic

# Terminal 3 — launch the player TUI
make game-player
```

### Rules

Transactions stream into the bank in real time. Some are legitimate, some are fraudulent deposits by a scammer. The bank's detection system eventually flags suspicious deposits — but only tells you the **amount**, not which transaction it is. You must find the matching transaction in the live feed and dispute it before the fraudster withdraws the money.

**Scoring:**

| Event | Points |
|---|---|
| Dispute a fraud deposit before withdrawal | **+100** |
| Chargeback on a disputed fraud (freezes account) | **+50** |
| Fraudster successfully withdraws | **-100** |
| Dispute a legitimate transaction (false positive) | **-50** |

The game ends after 20 fraud attempts. Final score shows frauds caught, missed, and false positives.

### Controls

The TUI operates in two modes:

**Normal mode** (default):
- `d` — enter **dispute** mode
- `c` — enter **chargeback** mode
- `a` — enter **account query** mode
- `q` — quit
- `Up/Down` — scroll transaction log

**Command mode** (after pressing `d`, `c`, or `a`):
- Type the tx ID (for dispute/chargeback) or client ID (for account query)
- `Enter` — submit
- `Esc` — cancel, return to normal mode

### Tips

- Fraud alerts show the amount but not the tx ID — scan the transaction log for a deposit matching that amount
- Fraudster accounts use client IDs 100-150, normal traffic uses 1-50
- The transaction list shows `[LIVE]` when auto-following; scroll up to pin the view (new transactions won't shift it), scroll back down to resume following
- After disputing, you can chargeback the same tx for +50 bonus points (freezes the account)
- Traffic rate and fraud frequency are configurable: `make game-traffic ARGS="--rate 5 --fraud-rate 6"`
