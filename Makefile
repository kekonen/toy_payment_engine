.PHONY: build test lint fmt bench clean run run-async run-logging fast run-fast grpc-server grpc-client game-server game-traffic game-player doc

# --- Core ---

build:
	cargo build

test:
	cargo test

lint:
	cargo fmt --check
	cargo clippy -- -W clippy::all

fmt:
	cargo fmt

# --- Run variants ---

# Usage: make run FILE=transactions.csv
run:
	cargo run --release -- $(FILE)

run-logging:
	cargo run --release --features logging -- $(FILE)

run-async:
	cargo run --release --features async-io --bin async_engine -- $(FILE)

# --- Fast engine ---

fast:
	cargo build --release --features fast
	@echo "Binary: target/release/fast_engine"

# Usage: make run-fast FILE=transactions.csv
run-fast:
	cargo run --release --features fast --bin fast_engine -- $(FILE)

# --- gRPC ---

grpc-server:
	cargo run --release --features grpc --bin grpc_server

# Usage: make grpc-client ARGS="--count 1000000"
grpc-client:
	cargo run --release --features grpc --bin grpc_client -- $(ARGS)

# --- Fraud Analyst Game ---
# Terminal 1: make game-server
# Terminal 2: make game-traffic
# Terminal 3: make game-player

game-server:
	cargo run --release --features game --bin game_server

game-traffic:
	cargo run --release --features game --bin game_traffic -- $(ARGS)

game-player:
	cargo run --release --features game --bin game_player

# --- Other ---

bench:
	cargo bench

doc:
	cargo doc --open

clean:
	cargo clean
