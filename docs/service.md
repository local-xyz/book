# Book

This executable serves Grid's `orderbook_*` JSON-RPC protocol for
prediction markets on the Grid Exchange: binary, negative-risk, and combinatorial
conditions. It accepts signed Exchange orders, matches them against the
stored book, commits crossing trades as signed settlement transactions, and
settles them asynchronously. PostgreSQL, a chain endpoint, and a dedicated
operator key are required; there is no quote-only mode.

## Configuration

All six admission settings are required. The process does not start without them.

| Flag | Environment variable | Meaning |
| --- | --- | --- |
| `--database-url` | `ORDERBOOK_DATABASE_URL` | PostgreSQL URL for the durable order and settlement ledger. |
| `--rpc-url` | `ORDERBOOK_RPC_URL` | Ethereum HTTP RPC endpoint used to validate orders and submit settlements. |
| `--chain-id` | `ORDERBOOK_CHAIN_ID` | Expected chain ID. A mismatch prevents startup. |
| `--exchange` | `ORDERBOOK_EXCHANGE` | Exchange proxy address. It must have deployed code. |
| `--contracts` | `ORDERBOOK_CONTRACTS` | The market stack as one JSON object, served as `orderbook_getCapabilities` `contracts` (see [Capabilities and health](#capabilities-and-health)). |
| `--operator-key-file` | `ORDERBOOK_OPERATOR_KEY_FILE` | File containing the dedicated operator's hexadecimal private key. |

Optional settings:

| Flag | Environment variable | Default | Meaning |
| --- | --- | --- | --- |
| `--listen-address` | `ORDERBOOK_LISTEN_ADDRESS` | `127.0.0.1:8548` | HTTP listen address. |
| `--metrics-address` | `ORDERBOOK_METRICS_ADDRESS` | unset | Serve Prometheus metrics at `GET /metrics` on this address. Disabled when unset. |
| `--log-format` | `ORDERBOOK_LOG_FORMAT` | `text` | `text` or `json` (one object per line, span fields flattened). Verbosity comes from `RUST_LOG`, default `info`. |
| `--max-concurrent-book-requests` | | `4` | Simultaneous admission or cancellation requests. |
| `--max-concurrent-book-reads` | | `32` | Simultaneous lookups (`getOrder`, `getOrders`, `getTrades`, `getBook`, `getCandles`, `health`). Reads never wait on submissions. |
| `--book-request-timeout-secs` | | `15` | Deadline for one complete book request, including database and chain calls. |
| `--database-pool-size` | | requests + reads + 2 | PostgreSQL pool size. Must be at least the request limit plus the read limit. |
| `--settlement-poll-interval-secs` | | `1` | Seconds between settlement recovery passes. |
| `--max-unmined-settlements` | `ORDERBOOK_MAX_UNMINED_SETTLEMENTS` | `4` | Settlements that may be unmined at once (1 to 64). `1` serialises settlements. |
| `--settlement-stuck-after-secs` | | `30` | Seconds an envelope may stay unmined before it is fee-bumped. At least the poll interval. |
| `--max-fee-bumps` | | `8` | Fee-bumped replacements per settlement before it is only rebroadcast unchanged. |
| `--max-fee-per-gas-gwei` | | `1000` | A bump that would need more than this per gas is refused and the current bytes are rebroadcast. |
| `--max-receipt-misses` | | `3` | Consecutive recovery passes a `mined` trade's receipt must be missing before it is treated as reorged out and rebroadcast. `1` disables the hysteresis. |
| `--max-live-orders` | | `1000` | Live orders stored per condition (1 to 10000); a fuller condition refuses new orders as `invalid`. `--max-makers` is a deprecated alias. |
| `--max-makers-per-match` | | `20` | Makers one settlement may include (1 to 100). A crossing taker is filled by the best-priced earliest makers up to this count; its remainder rests (`gtc`, `gtd`) or is cancelled (`fak`), and a `fok` that needs more makers is refused as `unmatched`. |
| `--allow-overcommitment` | `ORDERBOOK_ALLOW_OVERCOMMITMENT` | off | Let one balance back several resting orders. By default a maker's live orders in the asset it gives count against its balance (strict funding); with this flag only reservations held by unresolved trades count. |
| `--max-concurrent-quotes` | | `4` | Simultaneous matching jobs. |
| `--shutdown-timeout-secs` | | `10` | Seconds to wait for accepted work during shutdown. |

The database user needs permission to create the `orderbook` schema and run
migrations. The Exchange must authorize the operator address, and the address
must hold gas. The key stays on the server; the process signs locally with Alloy.

LMSR backstop settings (see [Backstop](#backstop)). All three of `--backstop-policy`,
at least one `--backstop-pool`, and `--backstop-signer-key-file` are required
together; without them the backstop is disabled and `submitOrder` is book-only.

| Flag | Environment variable | Default | Meaning |
| --- | --- | --- | --- |
| `--backstop-policy` | `ORDERBOOK_BACKSTOP_POLICY` | unset | `TradingPolicy` address whose permits the service signs. |
| `--backstop-pool` | `ORDERBOOK_BACKSTOP_POOLS` (comma-separated) | unset | Managed `BinaryLmsr` pool admitted by the policy; repeat per pool, one per binary condition. Each pool is verified against the policy at startup: binary condition, `kind` 0, `settings.signer` equal to the configured signer, `policySigner` and `admission` bound to the policy, admitted (`generation > 0`), distinct conditions. Adding a pool requires a restart. |
| `--backstop-signer-key-file` | `ORDERBOOK_BACKSTOP_SIGNER_KEY_FILE` | unset | File containing the policy signer's hexadecimal private key. It must differ from the operator key: the signer is a treasury-risk key, the operator a gas-spending one. |
| `--backstop-lifetime-secs` | | `30` | Permit lifetime in seconds (1 to 60), clamped to each pool's `maxLifetime`. |
RPC providers must support canonical block-hash calls (including
`eth_estimateGas` at a block hash) and the `finalized` block tag.

## Run

From the workspace root:

```sh
export ORDERBOOK_DATABASE_URL='postgres://user:password@localhost/book'
export ORDERBOOK_RPC_URL='http://localhost:8545'
export ORDERBOOK_CHAIN_ID='31337'
export ORDERBOOK_EXCHANGE='0xYourExchangeProxyAddress'
export ORDERBOOK_CONTRACTS='{"binaryModule":"0x…","collateralOfframp":"0x…","collateralOnramp":"0x…","collateralToken":"0x…","combinatorialModule":"0x…","exchange":"0xYourExchangeProxyAddress","negRiskModule":"0x…","positionManager":"0x…","router":"0x…"}'
export ORDERBOOK_OPERATOR_KEY_FILE='/path/to/operator.key'
cargo run --locked -p book
```

Startup checks the chain ID, the Exchange code, `ORDERBOOK_CONTRACTS` against the
Exchange, the database migrations, and `Exchange.isOperator` for the key. Ctrl+C or SIGTERM stops admission, stops the
recovery worker, and waits for accepted work up to `--shutdown-timeout-secs`.
The executable exits with an error if the deadline expires.

Check health:

```sh
curl http://127.0.0.1:8548 -H 'content-type: application/json' \
  --data '{"jsonrpc":"2.0","id":1,"method":"orderbook_health"}'
```

Submit a GTD sell order:

```sh
curl http://127.0.0.1:8548 -H 'content-type: application/json' --data '{
  "jsonrpc": "2.0",
  "id": 1,
  "method": "orderbook_submitOrder",
  "params": [
    {
      "expiration": 1700003600,
      "order": {
        "builder": "0x0000000000000000000000000000000000000000000000000000000000000000",
        "maker": "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "makerAmount": "0x989680",
        "metadata": "0x0000000000000000000000000000000000000000000000000000000000000000",
        "salt": "0x7",
        "side": "sell",
        "signature": "0x2222222222222222222222222222222222222222222222222222222222222222222222222222222222222222222222222222222222222222222222222222222222",
        "signatureType": "erc1271",
        "signer": "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "takerAmount": "0x4c4b40",
        "timestamp": "0x6553f100",
        "tokenId": "0x1212121212121212121212121212121212121212121212121212121212121200"
      },
      "orderType": "gtd"
    }
  ]
}'
```

Replace the order with one signed for your chain and Exchange. The example values
come from the wire fixtures and do not validate against a real Exchange.

## Protocol

The protocol is the TypeScript `RpcSchema.Orderbook` (Grid monorepo
`packages/market`); its wire fixtures are vendored under
`crates/orderbook-service/tests/fixtures/orderbook` and checked by the
workspace test suite (`make pr` / `cargo test`); CI runs only the release
image build. Each
method takes one object in `params`, except `getCapabilities` (an optional
array of chain IDs) and `health` (none). Field names are camelCase. Amounts,
prices, sizes, balances, and the signed order's `timestamp` are hexadecimal
quantities; sequence numbers, page cursors, chain IDs, expirations, counts, and
server timestamps are JSON numbers. Condition IDs are 31 bytes; order and transaction hashes are
32 bytes. Absent optional fields are omitted. Raw signed transaction bytes never
appear in a response. JSON-RPC batches are disabled.

| Method | Parameters | Result |
| --- | --- | --- |
| `orderbook_submitOrder` | `order`, `orderType` (`gtc`, `gtd`, `fok`, `fak`), `expiration?`, `postOnly?`, `routing?` (`book`, `hybrid`), `authorization?`, `backstop?` (`slippageBps`, `fak` only) | `entry`, `trades`, and `backstop?`: the signed LMSR permit for the `fak` remainder, when one was issued. Trades are `pending`, not yet on chain. |
| `orderbook_getOrder` | `hash`, `authorization?` | The order entry. Unknown hashes return `-32001`. |
| `orderbook_getOrders` | `conditionId?`, `maker?`, `status?`, `authorization?`, `index?`, `limit`, `sort` | Entries in sequence order. |
| `orderbook_getTrades` | `account?`, `conditionId?`, `hash?`, `id?`, `status?`, `index?`, `limit`, `sort` | Trades in sequence order (see [Trades](#trades)). |
| `orderbook_getBook` | `conditionId` | Bid and ask levels for `yes` and `no`, and `backstop?`: the pool's state at the pinned block (`pool`, `blockHash`, `bWad`, `reserves`, one-share `yes`/`no` `bid`/`ask`) when the condition has a configured pool. |
| `orderbook_getCandles` | `conditionId`, `interval` (`1m`, `5m`, `15m`, `1h`, `4h`, `1d`), `limit`, `before?` | Candles over confirmed trades, oldest first (see [Candles](#candles)). |
| `orderbook_cancelOrders` | `cancel` with `hashes`, `maker`, `signature`, `signatureType` | `cancelled` and `notCancelled`. |
| `orderbook_cancelMarket` | `cancel` with `conditionId`, `maker`, `signature`, `signatureType`, `timestamp` | `cancelled`. |
| `orderbook_cancelAll` | `cancel` with `maker`, `signature`, `signatureType`, `timestamp` | `cancelled`. |
| `orderbook_getCapabilities` | optional chain IDs | This chain's `contracts`, `limits`, `operators`, and `pools`, keyed by hex chain ID; `{}` when the IDs exclude it. |
| `orderbook_health` | none | `accounts`, `float`, `halted`, `operator`, `orders`, `pending`, `pools`, `sequence`, `timestamp`, and the `diagnostics` extension. |

Protocol limits: `limit` is 1 to 1000, `cancelOrders` names 1 to 100
distinct hashes, a `gtd` `expiration` is at least 60 seconds ahead, and a cancel
`timestamp` is at most 60 seconds ahead of the server clock. `backstop` is
accepted only with `orderType: "fak"`; on any other type the request is `-32602`
`invalid` ("backstop routing is only available for fak orders"), and a
`slippageBps` above the pool's `maxSlippageBps` is `-32602` `invalid` ("backstop
slippage exceeds the pool policy maximum"). Every other reason not to issue a
permit is a decline: the response simply has no `backstop` and the `fak` is
filled from the book alone. `routing: "hybrid"` (book, then the condition's
pool) is accepted but filled from the book alone: this service settles no pool
leg itself, and its pool route is the separate `backstop` permit above.
`hybrid` with `postOnly` is `-32602` `invalid`, as in the TypeScript operator.

### Orders

The signed order contains `salt`, `maker`, `signer`, `tokenId`, `makerAmount`,
`takerAmount`, `side`, `signatureType`, `timestamp`, `metadata`, `builder`, and
`signature`. Use `buy` or `sell` for `side`, and `eoa` or `erc1271` for
`signatureType`. Encode `metadata` and `builder` as 32-byte hashes. Use the
`Polymarket CTF Exchange` signing domain, version `3`. Grid account signatures also
require the account's replay-safe wrapper and Exchange checker permission.
An entry's `order.signature` is present only for its maker, so nobody else can
resubmit a withdrawn order: on the maker's own `submitOrder` and cancel
responses, and on `getOrder` and `getOrders` requests that carry the maker's
`authorization` (see [Cancels](#cancels)). Other readers get the order without
`signature`.
Orders must use whole-share quantities, six-decimal prices strictly between zero
and one, and zero fees. Every order entry returned by `submitOrder`, `getOrder`,
`getOrders`, and the cancel methods carries `remaining` and `reserved` as hex
quantities in the maker's asset (see Lifecycle).

### Book

`getBook` aggregates `live`, unexpired orders in one condition, up to
`max_live_orders + 1` orders. The outcome is the last byte of `tokenId`: `0` is YES,
`1` is NO; for a negative-risk "Other" condition, outcome `0` means none of the
candidates. Prices are collateral per share with six decimals (`SHARE` is
`1000000`). A `buy` order is a bid at `makerAmount * SHARE / takerAmount` with
size `remaining * takerAmount / makerAmount`; a `sell` order is an ask at
`takerAmount * SHARE / makerAmount` with size `remaining`. Bids descend, asks
ascend. Levels describe orders placed on each outcome, without synthetic mint or
merge depth.

### Market modules

Books are kept per condition, for every market module the Exchange settles. The
top byte of a condition identifier names the module: `1` binary, `2` negative
risk, `3` combinatorial. A negative-risk event with `N` candidates has `N + 1`
conditions: the candidates at index `0..N-1` and the synthetic "Other" at index
`N`, which is a normal condition with its own book and its own YES/NO pair; the
service never prices across candidates. A combinatorial condition must be
prepared on chain (`CombinatorialModule.prepareCondition`) before an order on it
is accepted; the service reads `isConditionPrepared` at the pinned block and
rejects an unprepared condition as `unprepared`, before any funding check, so a
sell is not reported as `unfunded` and a buy does not rest against a condition
nobody can mint. A prepared condition stays prepared, so positive answers are
remembered for the life of the process.

Shape checks run locally, before any chain read, and reject as `invalid`: a
module byte other than `1`, `2`, or `3`; non-zero reserved bits; a binary
condition with a non-zero arity or index; a negative-risk condition with fewer
than two candidates or an index past "Other". The chain does not enforce the
binary and negative-risk shapes on the trading path and would settle positions
no resolver can ever report.

### Cancels

Cancellations are signed in the `localxyz Orderbook` EIP-712 domain, version
`1`, with the chain ID and the Exchange as `verifyingContract`:

| Request | Type string |
| --- | --- |
| `cancelOrders` | `CancelOrders(bytes32[] orderHashes)` |
| `cancelMarket` | `CancelMarket(bytes32 conditionId,uint256 timestamp)` |
| `cancelAll` | `CancelAll(uint256 timestamp)` |
| `authorization` | `Authorize(uint256 timestamp)` |

The 31-byte condition is left-padded to `bytes32`. ERC-1271 signatures are
checked by calling `isValidSignature` on the maker at one canonical block. The
Exchange never accepts these types, so a cancel signature cannot be replayed on
chain. `timestamp` is an inclusive acceptance cutoff. `notCancelled` reasons are
`cancelled`, `matched`, `notMaker`, and `unknown`. An `unknown` hash is
remembered for the signing maker: a later submission of that order by anyone is
refused as `cancelled`. Another account's cancel naming the hash has no effect
on it, and repeating the cancel reports `unknown` again.

An `authorization` is `{ maker, signature, signatureType, timestamp }` over
`Authorize`. It is valid while `timestamp` is within 60 seconds of the server
clock, either side, and the signature verifies for `maker` at the latest block.
A stale or unverifiable authorization is refused as `-32602` `invalid`, not
ignored. On `submitOrder` it must name the order's maker. It is optional there,
except to resubmit a hash the book closed as `invalid`: without it that is
refused as `-32602` `invalid` ("order was invalidated; resubmit with the maker's
authorization"), so nobody who read the signed order can put it back on the
book.

### Capabilities and health

`orderbook_getCapabilities` is static for the process. It answers with no I/O:

- `contracts`: `ORDERBOOK_CONTRACTS`, a JSON object with `binaryModule`,
  `collateralOfframp`, `collateralOnramp`, `collateralToken`,
  `combinatorialModule`, `exchange`, `negRiskModule`, `positionManager`, and
  `router`. Every address must be nonzero and `exchange` must equal
  `--exchange`. At startup the service reads the Exchange's `COLLATERAL_TOKEN`
  and `POSITION_MANAGER`, and the position manager's `moduleById` for modules
  1, 2, and 3, and refuses to start on any difference. `router` and the two
  collateral ramps have no on-chain link the service can follow. They are
  served as configured.
- `limits`: what admission enforces before any chain read. `minPrice` `0x1`
  and `maxPrice` `0xf423f` (prices strictly between zero and one on the
  six-decimal grid), `minShares` `0xf4240` (one whole share), and
  `minCollateral` `0x1`. `maxLiveOrders` is absent: the service caps live
  orders per condition (`--max-live-orders`), not per maker.
- `operators`: the operator address, which settles every trade.
- `pools`: one `{ address, conditionId, settler }` per configured backstop
  pool, sorted by pool address. Empty when the backstop is disabled.

`orderbook_health` is read at the latest block. Its fields:

- `accounts` and `float`: the operator's collateral balance.
- `operator`: the operator address.
- `orders`: the live order count.
- `pending`: unresolved settlements, that is, `pending` and `submitted` trades.
- `pools`: each backstop pool's `funded` (`bWad` nonzero) and `paused` state.
- `sequence`: the last event sequence.
- `timestamp`: the server time.
- `halted`: `true` once shutdown has started. Health still answers while
  requests drain; other methods return `-32000`.

It also carries the Rust `diagnostics` extension, which TypeScript clients
ignore:

- `settlements`: `pending`, `retrying`, and `mined` counts for this Exchange,
  and `oldestPendingAge` in seconds since the oldest unmined settlement was
  committed (`null` when none is unmined).
- `recovery`: `owner`, whether this process holds the recovery lease for its
  chain and Exchange (a standby instance reports `false` and runs no passes);
  `lastPassAt` and `lastPassDurationMs` of the last recovery pass,
  `lastErrorAt` of the last pass that logged an error or exceeded its deadline,
  and `broadcastFailures` since the process started. These are process-local
  and reset on restart; `null` means never.
- `backstop`: `enabled`, the `signer` and `policy` addresses (`null` when
  disabled), the number of `pools`, and `permits` counts (`issued`, `consumed`,
  `expired`) for this chain. An expired permit superseded by a new one under
  the same nonce is counted once, as `issued`.

### Trades

A trade is reported by `submitOrder` and `getTrades` as a union on `status`.
Every trade carries `id`, `conditionId`, `sequence`, `settler` (the operator),
`taker`, and `makers` (each with `kind`: `complementary`, `mint`, or `merge`).
The ledger's finer settlement state maps onto the wire like this:

| Ledger state | `status` | Extra fields |
| --- | --- | --- |
| committed, not mined | `pending` | none |
| fee-bumped, not mined (`retrying`), or mined, not final | `submitted` | `bundleId` |
| finalized success | `confirmed` | `bundleId`, `timestamp` (finality time), `transactionHash` |
| finalized revert | `failed` | `bundleId`, `reason`: "settlement transaction reverted on chain" |
| abandoned (nonce consumed by another transaction) | `failed` | `reason`: "settlement nonce was consumed by another transaction" |

- `id` is the TypeScript operator's proposal id:
  `keccak256(abi.encode(takerHash, makerHashes, makerFillAmounts, sequence))`,
  derived from the stored plan.
- `bundleId` is the hash of the settlement's current transaction. This service
  submits plain transactions, not bundles. The hash changes on every fee bump
  while the trade is `submitted`; at finality it is the envelope that was
  included, which may be an older one.
- The commit time, the attempt count, and the envelope history stay in the
  ledger and the logs; they are not on the wire.
- `getTrades` filters by `status` (on the wire value) and by `id`. The id is
  stored with the settlement and indexed, so an `id` lookup is one index probe
  combined with the other filters.

### Candles

`orderbook_getCandles` aggregates a condition's `confirmed` trades, as the
TypeScript book does:

- Buckets are `interval` wide. A trade's bucket is its finality time rounded
  down to a multiple of the width, and a candle's `timestamp` is its bucket.
- A trade's price is collateral per YES share: `collateral * 1e6 / shares`,
  rounded half up, from the taker's side. When the taker traded NO, the price
  is `1e6` minus that.
- `open` and `close` are the first and last price in the bucket; `high` and
  `low` are the extremes. `collateral` and `shares` are the taker sides'
  totals, and trades with zero shares are skipped.
- The response is the latest `limit` candles that open before `before` (no
  bound when absent), oldest first. Empty buckets have no candle.

The query streams the condition's confirmed settlements newest first and stops
once `limit` candles are complete.

### Errors

| Code | `data.rejection` | Meaning |
| --- | --- | --- |
| `-32602` | `invalid` | Malformed order, bad policy, post-only cross, bad cancel signature, bad page or cancel parameters, a full condition, a condition identifier no market module can produce (unknown module byte, reserved bits, malformed binary or negative-risk shape), a `backstop` request on a non-`fak` order, or a `slippageBps` above the pool's policy maximum. |
| `-32602` | none | An input the matching core rejected, for example too many makers. |
| `-32002` | `duplicate` | The order is already live. |
| `-32002` | `matched` | The order is already fully matched, locally or on chain. |
| `-32002` | `cancelled` | The order was cancelled (including by a cancel that named its hash before it was submitted), or it expired; neither is accepted again. The message distinguishes the two. |
| `-32002` | `pending` | The settlement pipeline is full (`--max-unmined-settlements`), or the operator is briefly busy. Retry. |
| `-32003` | `unfunded` | The maker lacks balance or approval, its balance is committed to resting orders or unresolved trades, or the `matchOrders` simulation reverted with a balance, allowance, or approval error of one party (named in the message). |
| `-32003` | `unmatched` | FOK cannot fill completely within `--max-makers-per-match` makers, or FAK cannot fill at all. |
| `-32003` | `unfillable` | The Exchange rejects the only available match (the message names the decoded Exchange error, for example `: NotCrossing`), or the liquidity changed between planning and commit. Resubmit. |
| `-32003` | `unprepared` | The combinatorial condition has not been prepared on chain. Call `CombinatorialModule.prepareCondition` and resubmit. |
| `-32015` | `failed` | Defined by the protocol. Not produced by this service. |
| `-32005` | `limited` | Defined by the protocol: the maker holds as many live orders as the operator allows. Not produced by this service, which caps live orders per condition instead (`invalid`, "condition has reached its live order limit"). |
| `-32001` | none | No accepted order has this hash. |
| `-32005` | none | No book request, read, or matching capacity. |
| `-32000` | none | Shutting down, the request deadline passed, or the Exchange is paused. The order was not accepted unless `getOrder` lists it. |
| `-32603` | none | Internal failure. Details are logged, not returned. |

A deadline can pass after the commit; the order is accepted if `getOrder` lists it.

## Lifecycle

An order is `live`, `matched`, `cancelled`, `expired`, or `invalid`. `remaining`
is the on-chain remaining amount at validation minus locally settled fills minus
`reserved`, the size held by trades that are committed but not yet final, minus
the slack those fills and trades left (below). Reservations are released at
finality, not when a settlement is first mined: `reserved` stays non-zero
through `pending` and `submitted` and drops to `0` when the trade is
`confirmed` or `failed`. An order that expired between its reservation and the
mining of a successful settlement that fills it completely becomes `matched`. A
`gtd` order needs `expiration` at least 60 seconds ahead. `fok` and `fak` never
rest; their unfilled remainder is cancelled before the response. An order is for
its shares, as in the TypeScript operator: a buy of ten at 0.70 is for ten
shares, and it is whole once it holds them, whatever it paid. Its remainder is
counted in shares (the shares it offered at its own limit minus the shares the
trade moves) and kept in its asset at its limit, rounded up; a buy filled below
its limit keeps less collateral than it has left, and the difference is slack:
no longer part of the order on the book, still held by the chain against it, and
released if the trade fails. So a `fok` is matched when no share is missing, a
`gtc` or `gtd` buy filled below its limit rests only what funds the shares it is
still owed, and a whole `fok` or `fak` reads `matched`, never `cancelled`, with
`remaining` `0` and `reserved` what the trade spends. A sell's unsold shares are
its remainder as they are; it never has slack. `postOnly` rejects a `gtc` or
`gtd` order that would cross. An
`invalid` order may be resubmitted with its maker's `authorization` once the
maker has funded it; an `expired`
order is refused for good (`cancelled`, "order expired and is never accepted
again") so that nobody who read it can revive it under a new lifetime.

### Admission

Every chain read happens before the settlement lock, pinned to one canonical
block: the Exchange's pause flag and module addresses, for a combinatorial
condition `CombinatorialModule.isConditionPrepared`, the taker's
`validateOrder`, balance, and allowance, the maker's commitment in the asset it
gives (the remaining size of its other live orders plus the reservations
unresolved trades hold, or only the reservations with `--allow-overcommitment`),
the planned makers' state (only the makers the plan selects, validated
concurrently), the `matchOrders` simulation, and the gas estimate. When the
chain disagrees with the stored book, the affected makers are capped or closed
and the match is re-planned, up to four times. The plan is cut to the first
`--max-makers-per-match` makers in price-time order. The shares the plan leaves
missing, what funds them at the taker's limit (the residual), and the slack are
logged at `debug`; a configured LMSR backstop is offered the residual of a `fak`
that asked for it and is still missing shares, never its slack (see
[Backstop](#backstop)). Under the lock the service re-checks
the order's status and tombstone, its reservations, and its funding against the
locked commitment, confirms the pipeline has room, inserts the order, signs the
settlement with the next consecutive nonce (one above the highest nonce ever
stored for the operator, or the provider's pending count if higher), persists
the transaction and its reservations, and commits. Only then is the transaction
broadcast, best effort; the recovery worker owns retries. Lookups use a separate
permit pool and never queue behind submissions. Policy and identity checks use
the request's arrival clock; every other clock-dependent read (expiry,
tombstones, commitment, `receivedAt`) shares one instant taken after the chain
facts are pinned. Makers the chain reports as filled or no longer valid are
closed whether or not the taker is accepted. Exchange reverts during taker validation and simulation are
decoded against the Exchange, the order's module, the position manager, and the
collateral token ABIs; clients see a fixed sentence plus the error name, never
provider text. A revert the engine is meant to make impossible (`NotCrossing`,
`InvalidComplement`, fee and accounting mismatches) is logged at `error`.

### Backstop

The book fills first; a configured `BinaryLmsr` pool is quoted only for the
residual of a `fak` order that asked for it with `backstop: { slippageBps }`.
Nothing is reserved on the pool and the service never trades: it signs a
`TradingPolicy` permit for the exact residual, and the trader executes
`pool.buy` or `pool.sell` with the `authorization` bytes in its own transaction
before the `deadline` (a Porto account batches the collateral or position
approval with the trade). The two legs are not atomic: the book leg is
committed and broadcast by the operator, the pool leg is best effort, and either
can fail alone. A permit is a nonce reservation: one trader holds at most one
`issued` permit per pool at a time. The AMM never pre-empts a resting maker;
its price is not compared against book levels.

Admission order. The slippage request is checked against the pool's
`maxSlippageBps` with no chain read (`-32602`). Once the plan is decided and the
taker has a residual, and before the settlement lock, the service checks storage
for an outstanding permit (`declined_outstanding`) and quotes the pool at the
same pinned block as every other admission read: `checkMarket`, the block
timestamp, `nonces(trader)`, `generation(pool)`, `policyEpoch`, and
`quoteBuy`/`quoteSell`. The residual is capped at the pool's `maxAmount`; a
quote worse than the order's limit, a deadline past the pool's `cutoff`, or a
stopped or unadmitted pool is a decline. Transport or decoding failures while
quoting are logged at `warn`, counted as `declined_revert`, and the `fak` is
filled from the book alone: a backstop outage never fails an order. The service
recomputes the `GridTradePolicy` EIP-712 digest locally and requires it to equal
the policy's `authorizationDigest` at the pinned block before signing. The
permit is recorded under the lock in the same transaction as the order, after
the outstanding check is repeated; a conflict there (another request for the
same trader won the lock first) is a decline, not an error. The response's
`backstop` is set only after the transaction commits, so a signed permit is
never unrecorded. A residual of zero skips the backstop entirely; a `fak`
without `backstop` is unchanged.

Permit terms. `amount` is the residual in the taker's asset (collateral for a
buy, shares for a sell) and equals the entry's cancelled `remaining`;
`minimumOutput` applies `slippageBps` to `quotedOutput` and never crosses the
order's limit; `deadline` is the pinned block's `issuedAt` plus
`--backstop-lifetime-secs`, clamped to the pool's `maxLifetime`; `nonce` is the
trader's pool nonce at the pinned block; `generation` is the policy generation
the permit was signed under; `authorization` is `abi.encode(Permit, signature)`
to pass verbatim to `buy`/`sell`.

Resolution. The recovery worker examines up to 256 `issued` permits per pass,
oldest first, at the finalized block: a trader nonce above the permit's nonce
marks it `consumed`; a finalized timestamp past the deadline, or a policy
generation or pool epoch different from the signed one (for example after
`TradingPolicy.stop`), marks it `expired`. Each transition logs at `info` and
counts in `orderbook_backstop_permits_total`; the `issued` count is exported as
`orderbook_backstop_permits_unresolved`. Failures while examining a permit are
logged and leave it `issued` for the next pass. An expired permit never consumed
its nonce, so the trader's next permit is signed under the same nonce and
supersedes the expired row; `consumed` rows are kept. Execution of the pool leg
is not yet reported through the protocol beyond the `health` diagnostics counts.

`getBook` reports the pool's state (`bWad`, `reserves`, one-share prices) at the
block the book was read; a failed pool read logs at `warn` and omits `backstop`.
Pool output may be fractional shares, which the Exchange cannot trade; such
dust can only be exited through the pool.

### Settlement

In the ledger a settlement is `pending`, `retrying`, `mined`, `confirmed`, or
`reverted` (abandoned is `reverted` without a receipt); [Trades](#trades) gives
the wire status of each.
`submitOrder` commits the signed transaction, its reservations, and its nonce
before it responds, then broadcasts. Up to `--max-unmined-settlements` may be
unmined at once; they take consecutive nonces and resolve independently. The
recovery worker runs every `--settlement-poll-interval-secs`:

- With no receipt, it rebroadcasts the current bytes. Unchanged rebroadcasts
  back off as `poll_interval × 2^attempts`, capped at
  `--settlement-stuck-after-secs`; the first send after a restart is immediate.
- An envelope unmined for `--settlement-stuck-after-secs` is replaced by a
  fee-bumped envelope with the same calldata and nonce (fees are the higher of
  the current estimate and 112.5% of the previous envelope). The settlement
  becomes `retrying` (`submitted` on the wire) and `bundleId` names the
  replacement. Bumps stop at `--max-fee-bumps` or when the required fee would
  exceed `--max-fee-per-gas-gwei`; the current bytes are then rebroadcast
  unchanged.
- Receipts are checked for the current envelope and every older one, because a
  bump can race the inclusion of the bytes it replaced. A receipt at `latest`
  records `mined`. A `mined` receipt that is missing on `--max-receipt-misses`
  consecutive passes is treated as reorged out: the trade returns to unmined and
  the current bytes are resent at once. Fewer misses are counted and the trade
  stays `mined`, so one lagging RPC read does not trigger a rebroadcast.
- Finality applies once, when the receipt is in a canonical block at or below
  the `finalized` head. A success applies fills; a revert releases reservations
  and returns `gtc` and `gtd` orders to `live`. `bundleId` and
  `transactionHash` are then fixed to the envelope that was included, which may
  be an older one.
- After a revert, every party returned to `live` is re-validated against the
  Exchange at the current head. A party the chain reports filled is closed
  `matched`; one it rejects (unfunded, unapproved, bad signature, disabled
  module) is closed `invalid`; one that validates stays `live`. No re-plan is
  performed: a reopened order that still crosses is matched by the next
  submission. Blame is best effort; a chain or storage error, or a paused
  Exchange, leaves the reopened orders live and is logged.
- A settlement is abandoned (reported `failed`, reservations released) only on
  positive evidence: a finalized transaction from the operator at the same
  nonce whose hash is not one of the settlement's envelopes. Missing receipts,
  RPC errors, and send errors retain reservations.

Restart resumes every unresolved settlement from its stored envelopes. Poll
`orderbook_getTrades` (by `id`) or `orderbook_getOrder` for the outcome. A
`confirmed` trade's `timestamp` is its finality time. Use a dedicated
operator and one database for processes that share assets or an operator.
Instances sharing a database elect one recovery owner per chain and Exchange
through a PostgreSQL session lock; the others skip their passes until the
owner's connection drops. `orderbook_health` reports `diagnostics.recovery.owner`. The
lock is released as soon as the server notices the owner's session is gone,
which is immediate for a crash or clean exit but, for a host that vanishes
without closing its sockets, waits on the server's TCP keepalive
(`tcp_keepalives_idle`, OS default two hours) or `idle_session_timeout`; set
one of them on the database when running more than one instance. Every
recovery write also names the envelope it decided on and is refused if another
writer has since replaced it.

The default listen address is local. Use a trusted access boundary when exposing
the service: an accepted crossing order causes the operator to spend gas.

## Observability

Logs are `tracing` events inside per-request spans (`submit`, `get_order`,
`list_orders`, `list_trades`, `depth`, `candles`, `cancel_orders`,
`cancel_market`, `cancel_all`, `health`) keyed by order hash, maker, or condition, and
per-settlement spans (`broadcast`, `reconcile`, `bump`, `recover`) keyed by
settlement hash, nonce, and attempt. Accepted orders, committed settlements, and
every settlement transition log at `info`; under-lock re-check rejections,
re-plans, and backoff skips at `debug`. Backstop connection at startup, every
issued permit (`submit` span: trader, pool, nonce, amount, deadline), and every
permit resolution (`recover` span) log at `info`; declines log at `debug`,
except quote transport failures, which log at `warn`.

With `--metrics-address` the process exports:

| Metric | Type | Labels |
| --- | --- | --- |
| `orderbook_orders_accepted_total` | counter | `status`: `live`, `matched`, `cancelled` |
| `orderbook_rejections_total` | counter | `rejection`: the `data.rejection` value |
| `orderbook_settlements_total` | counter | `event`: `committed`, `mined`, `confirmed`, `failed`, `abandoned`, `bumped` |
| `orderbook_broadcasts_total` | counter | `result`: `ok`, `error`, `skipped` |
| `orderbook_submit_seconds` | histogram | time in the book service per `submitOrder` |
| `orderbook_submit_lock_seconds` | histogram | time one submission held the settlement lock |
| `orderbook_recovery_pass_seconds` | histogram | duration of one recovery pass |
| `orderbook_settlements_unresolved` | gauge | `status`: `pending`, `retrying`, `mined` |
| `orderbook_blamed_orders_total` | counter | parties of a reverted settlement closed by recovery; `status`: `matched`, `invalid` |
| `orderbook_backstop_quotes_total` | counter | `result`: `accepted`, `declined_price`, `declined_revert`, `declined_outstanding`, `declined_cap`, `declined_closed`, `declined_no_pool` |
| `orderbook_backstop_permits_total` | counter | permits resolved by recovery; `status`: `consumed`, `expired` |
| `orderbook_backstop_permits_unresolved` | gauge | issued permits not yet consumed or expired |

## Integration tests

The ignored tests need PostgreSQL. `ORDERBOOK_TEST_DATABASE_URL` must name a
disposable database: the storage tests drop and recreate its `orderbook` schema.
The real-contract tests also need Foundry v1.8.5 (`forge` and `anvil`) and a
database role with `CREATEDB`. Run `make contracts-init` and `make contracts` first.
The fixture compiles against `tests/markets` and `tests/lmsr`, and deploys the
account artifact built under `tests/account`. It uses one market type universe
for the combined Solidity fixture. Set `BOOK_CONTRACTS_PATH` only for another
clean, initialized directory with the same account/markets/lmsr layout.
Tests create an isolated `grid_ob_*` database and remove it after success.
The fixture deploys a binary condition, a
three-candidate negative-risk event (with its "Other" condition), one prepared
combinatorial condition over the binary YES and candidate 0 YES, and one
single-leg combinatorial condition left unprepared; `tests/it/modules.rs`
covers them.

```sh
ORDERBOOK_TEST_DATABASE_URL=postgres://postgres@localhost/postgres \
cargo test --locked -p book-service -- --ignored
```

## Schema upgrades

Stop older order book processes before starting a new version. Migration `0004`
adds order status, the shared event sequence, the `mined` and `retrying`
settlement states, `nonce`, `condition_id`, `settlement_parties`, an index on
`order_hash`, and `settlement_envelopes`, which holds every signed envelope of a
settlement. Existing settlements are backfilled as attempt `0` with zero
recorded fees, so their first fee bump is priced from the current estimate. It
drops the client attempt identifier. Signed transactions, reservations, and
results are preserved. Maker parties of settlements committed before `0004` are
not backfilled.

Migration `0005` adds the admission facts the service reads at submit time. On
`orders` it adds three generated columns derived from the stored record (`side`,
`token_id`, and `remaining_at_validation`) and a partial index on live rows per
maker, side, and token id, so a maker's outstanding commitment in one asset can
be summed in SQL; existing rows are backfilled by the generated columns
themselves. It creates `order_tombstones`, which records every hash named by a
signed `cancelOrders` that the book had never accepted, bound to the cancelling
maker and never deleted, and an index on `(chain_id, operator, nonce)` across
every settlement status for nonce assignment. The migration defines one
immutable SQL function, `orderbook_hex_to_numeric`, in the `orderbook` schema; a
record whose `remaining_at_validation` is not a hexadecimal quantity makes the
migration fail rather than count as zero. Older processes do not write
tombstones, so a cancel served by one during the upgrade would not refuse the
order later.

Migration `0006` adds `backstop_permits`, the durable nonce reservation behind
every `TradingPolicy` permit the service signs (see [Backstop](#backstop)). Rows
are keyed by `(chain_id, pool, trader, nonce)`, carry the exact signed terms, the
policy generation and pool epoch they were signed under, the pinned block hash,
and the encoded authorization bytes, with a partial index on issued permits and
an index by order hash. A row is `issued`, `consumed`, or `expired`; inserting
for a `(chain_id, pool, trader, nonce)` that is `issued` or `consumed` is
refused, while an `expired` row is superseded because the pool never consumed
that nonce. The table is created empty; a service without backstop
configuration never writes it, and older processes do not read it.

Migration `0007` adds the slack accounting behind "an order is for its shares"
(see [Lifecycle](#lifecycle)): `settlement_order_reservations.slack`, the
maker asset a taker buy filled below its limit gives up with that settlement
beyond the amount it spends, and `orders.slack_amount`, the slack of its
confirmed settlements. Both are `NUMERIC(78,0) NOT NULL DEFAULT 0`, so existing
rows read as having no slack, which is exact: an older process never produced
any. `remaining` and the strict funding commitment subtract both; the entry's
`reserved` stays the pending amount alone. A failed settlement deletes its
reservation rows and so releases its slack; a confirmed one adds it to
`slack_amount`; a resubmission that reopens an `expired` or `invalid` row resets
`slack_amount` with `settled_amount`. Older processes read the new columns as
absent and so count slack as remaining until they are upgraded.

Migration `0008` adds `settlements.trade_id`, the public trade id
(`keccak256(abi.encode(takerHash, makerHashes, makerFillAmounts, sequence))`),
with a unique index per chain and Exchange that serves `getTrades { id }`. The
column is nullable only for rows that predate it: PostgreSQL has no keccak256,
so the service fills those from their stored records when it connects, right
after migrating and before it serves a request. Every settlement written since
carries its id from insertion. Older processes write settlements without an id;
upgrade every process before relying on id lookups.
