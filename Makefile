.DEFAULT_GOAL := help
PROFILE ?= release

.PHONY: help build build-debug run test test-abi test-integration fmt fmt-check lint pr contracts-init contracts

help: ## Display available commands.
	@awk 'BEGIN {FS = ":.*##"} /^[a-zA-Z_-]+:.*?##/ {printf "  %-15s %s\n", $$1, $$2}' $(MAKEFILE_LIST)

build: ## Build the book binary.
	cargo build --locked --bin book --profile $(PROFILE)

build-debug: ## Build the debug binary.
	cargo build --locked --bin book

run: ## Run the book binary.
	cargo run --locked --bin book -- $(ARGS)

test: ## Run tests.
	cargo test --locked --workspace

test-abi: contracts ## Compare Rust interfaces with the pinned contract artifacts.
	BOOK_MARKET_ARTIFACTS=$(CURDIR)/tests/markets/out BOOK_LMSR_ARTIFACTS=$(CURDIR)/tests/lmsr/out cargo test --locked -p book-service --test abi

test-integration: contracts ## Run PostgreSQL and Anvil tests against the pinned contracts.
	@test -n "$$ORDERBOOK_TEST_DATABASE_URL" || (echo 'Set ORDERBOOK_TEST_DATABASE_URL to a disposable PostgreSQL database (CREATEDB required).' >&2; exit 1)
	cargo test --locked -p book-service --test it -- --ignored --test-threads=1

contracts-init: ## Initialize contract submodules at their recorded commits.
	git -c url.https://github.com/.insteadOf=git@github.com: submodule update --init --recursive

contracts: ## Build pinned integration contracts with Foundry v1.8.5.
	bash scripts/build-contracts.sh

fmt: ## Format Rust source.
	cargo fmt --all

fmt-check: ## Check Rust formatting.
	cargo fmt --all -- --check

lint: ## Run Clippy with warnings treated as errors.
	cargo clippy --locked --workspace --all-targets -- -D warnings

pr: fmt-check lint test ## Run checks before opening a pull request.
