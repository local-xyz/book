# Book

A prediction-market order book extracted from Grid. Book accepts signed Exchange
orders over HTTP JSON-RPC, matches them by price and arrival time, stores orders
and settlements in PostgreSQL, and submits settlement transactions to the chain.

The migration preserves Grid's matching, admission, cancellation, settlement
recovery, and optional LMSR backstop behavior. The operator signs transactions
locally. Porto can supply ERC-1271 trader signatures; Book does not send its
settlements through Relay. The backstop returns a policy permit for the trader
to execute the pool leg.

## Run

Book requires PostgreSQL, an Ethereum RPC endpoint, a deployed Exchange, and a
funded operator key authorized by that Exchange. Put the hexadecimal private key
in a file readable only by the service user.

```sh
cargo run --locked --bin book -- --help
```

Supply `ORDERBOOK_DATABASE_URL`, `ORDERBOOK_RPC_URL`, `ORDERBOOK_CHAIN_ID`,
`ORDERBOOK_EXCHANGE`, `ORDERBOOK_CONTRACTS`, and `ORDERBOOK_OPERATOR_KEY_FILE`, then run:

```sh
make run
```

The default listener is `127.0.0.1:8548`. See [configuration and protocol](docs/service.md)
for flags, environment variables, RPC methods, operational requirements, and schema
upgrades. `book.example.yaml` remains an unimplemented proposal for the earlier
Relay-backed design; the imported service accepts CLI arguments and environment
variables, not that YAML. See [configuration status](docs/configuration.md).

## Code layout

- `src/`: the `book` executable, CLI, logging, metrics, and shutdown handling.
- `crates/orderbook`: deterministic matching engine (`book-core`).
- `crates/orderbook-types`: signed orders, matching types, and amount units (`book-types`).
- `crates/orderbook-service`: admission, JSON-RPC, PostgreSQL migrations, direct
  settlement, recovery, and LMSR permits (`book-service`).
- `tests/`: pinned contract source submodules, following Relay's fixture pattern.

See [the migration review](docs/migration.md) for provenance, retained behavior,
and the adaptations to the separate contract repositories.

## Development and contract tests

Use Rust 1.95.0 and Foundry v1.8.5 (with `forge` and `anvil` on PATH).

```sh
make contracts-init
make contracts
make pr
make test-abi
```

`make pr` checks formatting, Clippy, and the default workspace tests. Database and
chain tests are explicitly ignored in that default run. To run them, create a
**disposable** PostgreSQL database and use a role with `CREATEDB` permission:

```sh
ORDERBOOK_TEST_DATABASE_URL=postgres://book_test@127.0.0.1:5432/book_test \
  make test-integration
```

Storage tests drop and recreate the test database's `orderbook` schema. Chain
tests start their own Anvil instances and create isolated databases. Never point
this command at an application database. Contract artifacts are built locally;
no contract release download is needed. Private submodules require GitHub access.
See [contract pins and updates](docs/contract-releases.md).

## Docker

```sh
docker build -t book:local .
```

The image packages the Rust service and embedded SQL migrations. Provide the
runtime environment above, mount the operator key file, and set
`ORDERBOOK_LISTEN_ADDRESS=0.0.0.0:8548` to expose its listener. PostgreSQL and the
chain are external services. Contract sources are test/build inputs and are not
included in the runtime image. No image has been published by this migration.

## License

MIT OR Apache-2.0; see [LICENSE-MIT](LICENSE-MIT) and [LICENSE-APACHE](LICENSE-APACHE).
Contract submodules retain their own licenses.
