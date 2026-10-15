# Book

Repository: https://github.com/local-xyz/book

This is an empty Rust 2024 order book scaffold. The binary entry point is
`src/bin/book.rs`. No application behavior or dependencies have been added yet.

`book.example.yaml` is a configuration specification, not a supported runtime
format. Keep `README.md`, `docs/configuration.md`, and `docs/integration.md` aligned
with that status. The intended reference is Better Infra's relay-backed operator;
do not mix in Grid's direct-transaction/PostgreSQL service configuration. Never
copy private keys into the example or rename the deployed Exchange signing domain.

Follow `docs/contract-releases.md` when adding contract dependencies or release
automation: pin the full tested contract set and Relay image, regenerate artifacts
and fixtures together, and verify compatibility before publishing. Runtime ABI
requirements do not replace pinned contract sources for reproducible tests.

## Development commands

- `make contracts-init` — initialize pinned contract sources and nested dependencies.
- `make contracts` — build integration artifacts with Foundry v1.8.5.
- `make build` — build the release binary.
- `make run` — run the binary.
- `make fmt` — format Rust source.
- `make lint` — run Clippy.
- `make test` — run tests.
- `make pr` — check formatting, lint, and tests.

Use the toolchain pinned in `rust-toolchain.toml`. Keep changes focused and add
dependencies only when required by implemented functionality.
