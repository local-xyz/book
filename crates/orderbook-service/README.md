# Book order book service

This crate serves the Better Infra `orderbook_*` protocol over HTTP JSON-RPC:
signed-order admission, matching, cancellation, book and trade reads, and
asynchronous settlement. PostgreSQL, an HTTP chain endpoint, the Exchange
address, and an operator key are all required. There is no quote-only mode.

`rpc::OrderBookApi` and `types::rpc` define the protocol using Relay's trait
and Serde patterns. `rpc::OrderBookRpc` serves it over `BookService`. The
[executable README](../../docs/service.md) documents the methods, wire
rules, book math, cancel type strings, error codes, and configuration.

`QuoteService` owns matching limits and worker permits. `BookService` owns
admission, cancels, reads, and settlement commitment. The admission judgement
itself is pure: `book::admission` decides over gathered facts (policy, stored
status and tombstones, funding net of the maker's commitment, maker caps, the
order-type policy over the converged plan, and the unfilled shares with what
funds them and the slack), with
unit tests that need neither Postgres nor a chain; `book.rs` only gathers facts
and applies decisions. Admission performs every chain read before the
settlement lock, pinned to one canonical block: the Exchange context (pause
flag, module addresses, combinatorial preparation), the taker, the makers the
plan selects (concurrently), the `matchOrders` simulation, and the gas
estimate. Stored projections are netted of unresolved reservations before
planning; when the chain disagrees, affected makers are capped or closed and
the match is re-planned, and stale makers are closed whether or not the taker
is accepted. Under the lock it re-checks the order's status, tombstone,
reservations, and funding, enforces the unmined-settlement limit, signs with
the next consecutive nonce, and commits the settlement with its reservations
before the response. The returned trades are `matched`: durable, not yet on
chain. ABI conversion and Exchange revert decoding stay at the `exchange`
adapter boundary. Submissions and reads use separate permit pools.

`backstop` is the optional LMSR leg of a hybrid fill: a registry of managed
`BinaryLmsr` pools verified against one `TradingPolicy` at startup, pure quote
math (limit comparison and minimum output in six-decimal integers), and
EIP-712 `GridTradePolicy` permit signing with a key distinct from the operator's.
It holds no provider: every pool and policy read (startup verification, the
quote, the digests it signs over, and the depth for `orderbook_getBook`) goes
through the `chain::Chain` port, so quoting and every decline reason are tested
against a scripted chain. Admission offers it only the residual of a `fak` that
opted in, at the same pinned block, and records the permit under the chain lock
in the order's transaction (`storage::backstop`); the trader executes the pool
trade itself, and the recovery worker resolves permits from the pool nonce, the
deadline, and the policy generation and pool epoch. Nothing is ever reserved on
the pool.

PostgreSQL owns arrival order, order status, reservations, signed envelopes,
parties, and settled fills. A reservation carries the taker's slack (collateral a
buy filled below its limit no longer needs but the chain still holds) beside its
amount, and an order carries the slack of its confirmed settlements, so
`StoredOrder::remaining` and the strict funding sums net both out while the wire's
`reserved` stays the pending amount. Orders and trades share one event sequence. The
operator (`operator`) signs locally; every chain read and send outside the
Exchange adapter goes through the `chain::Chain` port, implemented over alloy by
`AlloyChain` and replaceable by a scripted chain in tests. `BookService::new`
takes these as `Dependencies`; `BookService::connect` builds them from a
`Config`. The recovery worker (`book::settlement`) runs under a per-chain,
per-Exchange PostgreSQL session lease so instances sharing a database never
race, and each pass gathers chain evidence, decides one transition per
settlement in pure code (`book::settlement::decide`), and applies it with
writes that name the envelope decided on. It rebroadcasts stored bytes with
exponential backoff, fee-bumps envelopes that stay unmined past `stuck_after`
(same calldata and nonce; the trade becomes `retrying`), records `mined`
receipts for any envelope of a settlement, returns a `mined` settlement to
unmined only after `max_receipt_misses` consecutive missing receipts, applies
fills once when a receipt is in a finalized canonical block, and abandons a
settlement only when a different finalized transaction has consumed its nonce.
`cancel` verifies EIP-712 cancellations for EOA and ERC-1271 makers. Matching
does not own settlement state.

`error` maps `BookError` to JSON-RPC codes with `data.rejection` for client
rejections. Order reads return the stored order, settled amount, and pending
reservations in one database query. `metrics` names the counters, histograms,
and gauges recorded through the `metrics` facade; the embedding process installs
a recorder and calls `metrics::describe()`.

`Config` sets request and read limits, settlement pipelining and fee-bump
policy, and shutdown deadlines around the required `AdmissionConfig`. Matching
runs in bounded blocking jobs. Excess jobs are rejected. Shutdown stops
admission and the recovery worker, then waits for accepted work; `getCapabilities` keeps
answering with `ready: false`. On timeout, library callers receive
`Error::ShutdownTimeout`. Blocking jobs can continue on the caller's Tokio
runtime. The executable stops waiting for that runtime when its deadline
expires.
