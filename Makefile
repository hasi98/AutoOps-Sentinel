.PHONY: build test fmt lint

build:
	cargo build --release --locked

test:
	cargo test --locked

fmt:
	cargo fmt

lint:
	cargo clippy --all-targets --locked -- -D warnings
