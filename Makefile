.DEFAULT_GOAL := help
PROFILE ?= release

.PHONY: help build build-debug run test fmt fmt-check lint pr contracts-init contracts

help: ## Display available commands.
	@awk 'BEGIN {FS = ":.*##"} /^[a-zA-Z_-]+:.*?##/ {printf "  %-15s %s\n", $$1, $$2}' $(MAKEFILE_LIST)

build: ## Build the book binary.
	cargo build --locked --bin book --profile $(PROFILE)

build-debug: ## Build the debug binary.
	cargo build --locked --bin book

run: ## Run the book binary.
	cargo run --locked --bin book

test: ## Run tests.
	cargo test --locked

contracts-init: ## Initialize contract submodules at their recorded commits.
	git -c url.https://github.com/.insteadOf=git@github.com: submodule update --init --recursive

contracts: ## Build pinned integration contracts with Foundry v1.8.5.
	bash scripts/build-contracts.sh

fmt: ## Format Rust source.
	cargo fmt --all

fmt-check: ## Check Rust formatting.
	cargo fmt --all -- --check

lint: ## Run Clippy with warnings treated as errors.
	cargo clippy --locked --all-targets -- -D warnings

pr: fmt-check lint test ## Run checks before opening a pull request.
