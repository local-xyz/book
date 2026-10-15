# Order book wire fixtures

These JSON files were copied from Better Infra's `test/fixtures/orderbook`
directory on 2026-10-13.
The source checkout has HEAD `de1705fc9c0d93eac77cdef9c0a4f9663846f745` and local work.
The files capture that checkout, not a clean upstream release.

## Divergence from the reference checkout

These copies are now AHEAD of the Better Infra checkout `de1705fc` by the
asynchronous settlement and observability delta. The TypeScript schema must
adopt it:

- `Trade.status`: `matched | retrying | mined | confirmed | failed`.
  `orderbook_submitOrder.response.json` reports `matched`;
  `orderbook_getTrades.response.json` reports `confirmed`. `retrying` is
  produced: it means the current envelope is a fee-bumped replacement of the
  committed bytes (same calldata and nonce) and no receipt exists yet.
- `Trade.transactionHash` is not stable until the trade is `confirmed` or
  `failed`. It names the current envelope and changes on every fee bump; at
  finality it is fixed to the envelope that was included, which may be an older
  one. Key client state by `sequence`, not by `transactionHash`.
- `Trade.attempt`: optional number of fee-bumped replacements so far. Omitted
  while zero (the committed envelope), so none of the fixtures show it.
- `Trade.confirmedAt`: optional Unix seconds when the finalized receipt was applied.
  Present only in `orderbook_getTrades.response.json`.
- `Trade.timestamp` is re-documented as when the operator committed the settlement,
  not when it confirmed.
- `orderbook_getCapabilities.response.json` gains three always-present fields:
  `ready` (boolean), `settlements` (`pending`, `retrying`, `mined`,
  `oldestPendingAge | null`), and `recovery` (`owner`, `broadcastFailures`,
  `lastErrorAt | null`, `lastPassAt | null`, `lastPassDurationMs | null`).

Converged with the TypeScript `Entry` schema, which already required it:

- `Entry.reserved`: always-present hex quantity, the size in the maker's asset
  held by committed trades that are not yet finalized (`matched`, `retrying`,
  or `mined`). `remaining` excludes `reserved`; a failed trade releases
  `reserved` back into `remaining`, a confirmed one settles it. Every entry
  fixture (`getOrder`, `getOrders`, `submitOrder`, `cancelOrders`,
  `cancelMarket`, `cancelAll`) carries `"reserved": "0x0"`.
- `Entry.remaining` follows the TypeScript operator's remainder model ("an
  order is for its shares"): a buy filled below its limit drops the collateral
  it no longer needs for the shares it is owed, so a whole `fok`/`fak` reads
  `matched` with `remaining` `0x0`, and a resting buy's `remaining` is what
  funds its missing shares at its limit. `reserved` stays the pending amount
  alone; the slack is not on the wire. No fixture shape changes.

Server-condition error codes also pending on the TypeScript side:

- `-32005` (`CAPACITY_CODE`): capacity exhausted (EIP-1474 limit exceeded).
- `-32000` (`UNAVAILABLE_CODE`): shutting down, request deadline exceeded, or
  the Exchange is paused.
- `-32002` with `data.rejection: "pending"` now means the settlement pipeline
  is full rather than "the operator has one unmined settlement".
- `-32003` with `data.rejection: "unfillable"` is also returned when liquidity
  changed between planning and commit; the client should resubmit.
- `-32003` with `data.rejection: "unprepared"`: the order's combinatorial
  condition has not been prepared on chain (`CombinatorialModule.prepareCondition`).
  Prepare it and resubmit. Not in `errors.json`; `tests/it/schema.rs` checks it
  separately until the TypeScript fixtures carry it.
- `-32602` with `data.rejection: "invalid"` is also returned for a condition no
  market module can produce: an unknown module byte, non-zero reserved bits, a
  binary condition with arity or index, or a negative-risk condition with fewer
  than two candidates or an index past "Other". These are decided locally.

LMSR backstop delta, also pending on the TypeScript side. The base fixtures are
unchanged except `orderbook_getCapabilities.response.json`; the new shapes live in the
`*.backstop.*` variants:

- `orderbook_submitOrder` request gains optional `backstop: { slippageBps }`
  (`orderbook_submitOrder.backstop.request.json`). It is accepted only with
  `orderType: "fak"`; any other order type is `-32602` with `data.rejection:
  "invalid"` ("backstop routing is only available for fak orders"), and a
  `slippageBps` above the pool's policy maximum is `-32602` `invalid` ("backstop
  slippage exceeds the pool policy maximum"). Without a configured backstop or a
  pool for the condition the request is ignored and the fill is book-only.
- The TypeScript discriminated union `{ orderType: 'gtd', expiration } |
  { orderType: 'fak', backstop? } | …` is the intended client-side shape for
  `orderbook_submitOrder`; the server parses the flat wire object (`orderType`,
  `expiration?`, `postOnly?`, `backstop?`) into the same shape, so the wire is
  unchanged and an option on the wrong order type is still `-32602`.
- `orderbook_submitOrder` response gains optional `backstop`
  (`orderbook_submitOrder.backstop.response.json`): the signed permit for the
  `fak` remainder the book could not fill. Fields: `pool`, `policy`, `side`,
  `outcome`, `amount` (hex, equals the entry's cancelled `remaining`),
  `minimumOutput`, `quotedOutput`, `deadline`, `issuedAt`, `nonce`,
  `generation`, `blockHash`, and `authorization` (`abi.encode(Permit,
  signature)`, passed verbatim to `BinaryLmsr.buy`/`sell`). Omitted when no
  permit was issued, including every decline; the entry and trades are the same
  as without the request.
- `orderbook_getBook` response gains optional `backstop`
  (`orderbook_getBook.backstop.response.json`): `pool`, `blockHash`, `bWad`,
  `reserves` (two hex quantities), and one-share `bid`/`ask` for `yes` and `no`.
  Omitted when the backstop is disabled, the condition has no pool, or the read
  failed.
- `orderbook_getCapabilities.response.json` gains the always-present `backstop` object:
  `enabled`, `signer | null`, `policy | null`, `pools`, and `permits`
  (`issued`, `consumed`, `expired`). The base fixture shows it disabled.

## Usage

`tests/it/schema.rs` sends each request through the generated Rust RPC dispatcher.
It compares the complete response with the corresponding response fixture.
It also checks the generated client and structured rejection codes.
The fixture server has no matching or settlement behavior. A `<method>.<variant>.<direction>.json`
file is an alternative wire shape for the same method (today only `backstop`);
a missing variant file falls back to the base fixture.

Update these files from the TypeScript schema tests when the protocol changes.
Review both sides in the same change. Do not change a fixture only to make Rust pass.
CI uses these copies and does not need the reference checkout or Node.js.
