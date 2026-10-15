# Book

Repository: https://github.com/local-xyz/book

This is an empty Rust 2024 order book scaffold. The binary entry point is
`src/bin/book.rs`. No application behavior or dependencies have been added yet.

## Development commands

- `make build` — build the release binary.
- `make run` — run the binary.
- `make fmt` — format Rust source.
- `make lint` — run Clippy.
- `make test` — run tests.
- `make pr` — check formatting, lint, and tests.

Use the toolchain pinned in `rust-toolchain.toml`. Keep changes focused and add
dependencies only when required by implemented functionality.
