# Book

Repository: https://github.com/local-xyz/book

Book contains the Rust order book migrated from Grid: a root executable and the
book-core, book-types, and book-service crates. Preserve the imported protocol,
SQL migrations, matching rules, and signing domains when changing packaging.

The implemented service uses PostgreSQL and directly signed operator settlement
transactions. `docs/service.md` documents its CLI/environment configuration.
`book.example.yaml` is a retained, unimplemented Relay-backed design proposal;
it is not accepted by this binary. Never put private keys in examples. Run ABI
and Anvil checks when changing handwritten contract interfaces or signing logic.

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
- `make test` — run default workspace tests.
- `make test-abi` — compare Rust interfaces against pinned contract artifacts.
- `make test-integration` — run ignored PostgreSQL/Anvil tests with a disposable test database.
- `make pr` — check formatting, lint, and tests.

Use the toolchain pinned in `rust-toolchain.toml`. Keep changes focused and add
dependencies only when required by implemented functionality.
