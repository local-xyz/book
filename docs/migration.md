# Grid order book migration

Source: `local-xyz/grid` commit `08ed4d6c40cf87ba22adbe6ed67b6494ad7814ae`,
reviewed on 2026-10-15. The migration reads committed files; Grid's staged removals
and other local changes are not part of the source and were left untouched.

## What the previous implementation does

| Layer | Previous Grid location | Book location |
| --- | --- | --- |
| Process, CLI, metrics, shutdown | `bin/orderbook` | `src/`, binary `book` |
| Price-time matching | `crates/orderbook` | Same path, crate `book-core` |
| Signed orders and amount types | `crates/orderbook-types` | Same path, crate `book-types` |
| RPC, admission, storage, settlement | `crates/orderbook-service` | Same path, crate `book-service` |

The matching engine builds a deterministic price-time ladder for a condition.
It supports direct trades, minting from complementary buys, and merging from
complementary sells, with integer arithmetic, FIFO at equal prices, maker limits,
and self-trade exclusion. It proposes fills; it does not own persistence or chain
settlement.

The service validates order signatures, balances, approvals, and market state at
a pinned canonical block. PostgreSQL holds orders, arrival order, reservations,
signed settlement envelopes, and confirmed fills. Admission commits a signed
settlement before replying; a matched response does not mean a trade is finalized.
Recovery broadcasts persisted bytes, manages consecutive operator nonces, replaces
stuck envelopes with higher-fee envelopes, handles reorgs, and applies finalized
fills. These responsibilities and the seven SQL migrations are retained.

The operator is a funded signer authorized directly by Exchange. Settlement goes
to the chain RPC, not through Relay. Porto accounts can sign orders through the
ERC-1271 path. The optional LMSR backstop returns a TradingPolicy permit for the
trader to execute a residual fill; it does not turn the service into Better Infra's
Relay-backed hybrid operator. Cancellation domains and JSON-RPC method names are
preserved.

## Adaptations and compatibility findings

- The executable and internal Rust crates are renamed for Book. Only their actual
  workspace dependencies are retained; no Relay Rust dependency or old generated
  contracts crate is imported. The existing dependency lock is reused and pruned
  for this workspace.
- The old signing domain was `Grid Market Exchange`, version `1`. The pinned
  Exchange uses `Polymarket CTF Exchange`, version `3`. A regression comparing
  Rust's digest with the deployed Exchange failed before this correction.
- The old signature enum encoded ERC-1271 as `3`; the pinned Exchange encodes it as
  `1`. Both typed-data hashing and ABI encoding now use the pinned contract's
  enum. The original delegated-account cancellation and pipelined settlement tests
  exposed this incompatibility. An on-chain digest check covers both signature
  types, and a separate account check verifies the delegated key/checker state.
- BinaryModule and NegRiskModule error declarations included errors absent from
  the pinned contracts. The existing ABI tests exposed these differences; the
  obsolete declarations were removed. Function and error selectors are checked
  against locally built market and LMSR artifacts.
- The integration fixture used Grid's former combined Solidity tree. It now uses
  the pinned market/LMSR sources and deploys the account artifact compiled with
  the account repository's own configuration. The combined Exchange/LMSR fixture
  retains the previous harness's Solidity 0.8.34, Prague, 200 optimizer-run settings;
  its exported addresses and bytecode are test fixtures, not production deployment
  records. One market source tree is used for the combined fixture's types.
- Make targets now cover all workspace crates, ABI comparisons, and the ignored
  database/chain tests. Docker includes the Rust crates and embedded migrations,
  while contract submodules remain outside the service image.

The previously created YAML is retained as an unimplemented Relay-backed proposal.
[The service reference](service.md) describes the implemented CLI/environment
configuration. Changing persistence or settlement transport is a separate change.

## Verification

`make pr` checks formatting, Clippy, and default workspace tests. `make test-abi`
builds the pinned contracts and compares the Rust interfaces with their ABIs.
`make test-integration` additionally needs Foundry on PATH and a disposable
`ORDERBOOK_TEST_DATABASE_URL` whose role can create databases. It exercises
PostgreSQL migrations/storage, matching settlement, EOA and ERC-1271 signatures,
cancels, recovery, reorgs, fee replacement, pipelined transactions, market modules,
and LMSR permits against Anvil.

Database tests must never use an application database: some recreate the
`orderbook` schema. Migration verification uses a fresh isolated local PostgreSQL
cluster. Passing these tests establishes the covered behavior for these pins;
it does not deploy Book or certify a production environment.

Verification on 2026-10-15 passed with Rust 1.95.0, Foundry 1.8.5, and an isolated
PostgreSQL 17 cluster: 113 default workspace tests (including both ABI checks),
59 PostgreSQL/Anvil integration tests, formatting, and Clippy. The Docker image
built successfully and its `book --help` entry point ran successfully. The local
verification image is `book:migration-check`; it was not published.
