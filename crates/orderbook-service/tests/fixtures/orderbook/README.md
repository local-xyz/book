# Order book wire fixtures

The base files (`orderbook_<method>.<direction>.json` and `errors.json`) are
copies of the Grid monorepo's `packages/market/test/fixtures/orderbook`, taken on
2026-12-09 at monorepo commit `ca3c1945b2c47e5dc0939a93d838b2e34286cf70`. They
are byte-identical to that directory, and still identical at `5047df9d` (later
commits there changed only comments in `rpcSchema.ts`). The TypeScript schema
(`RpcSchema.Orderbook`) is the contract: every base response must decode in the
TypeScript SDK, so these files are never edited to make Rust pass.

## Rust extensions

A `<method>.<variant>.<direction>.json` file is a Rust-only wire shape for the
same method. A variant with no file for a direction falls back to the base
file. These keys are optional extensions. Zod strips unknown keys, so a
TypeScript client decodes these responses as it decodes the base ones.

- `backstop`: the LMSR backstop.
  - `orderbook_submitOrder.backstop.request.json` adds `backstop: { slippageBps }`.
    It is accepted only with `orderType: "fak"`; on any other type the request
    is `-32602` `invalid`.
  - `orderbook_submitOrder.backstop.response.json` adds `backstop`, the signed
    `TradingPolicy` permit for the remainder. Its trade has the base trade's
    `pending` shape.
  - `orderbook_getBook.backstop.response.json` adds `backstop`: the pool's state
    at the pinned block.
- `diagnostics`: `orderbook_health.diagnostics.response.json` adds
  `diagnostics`, the operator view. It holds three groups:
  - `settlements`: `pending`, `retrying`, `mined`, `oldestPendingAge`.
  - `recovery`: `owner`, `broadcastFailures`, `lastErrorAt`, `lastPassAt`,
    `lastPassDurationMs`.
  - `backstop`: `enabled`, `signer`, `policy`, `pools`, and `permits` counts.

  The service always sends it; the base fixture shows the TypeScript shape
  without it.

## Usage

`tests/it/schema.rs` checks the fixtures in four ways:

- It sends each request through the generated Rust RPC dispatcher and compares
  the complete response with its fixture.
- It does the same through the generated client.
- It decodes every trade in the fixtures into the `status` union.
- It checks each `errors.json` entry against the Rust rejection codes.

Every method of the protocol must have a fixture. The fixture server has no
matching or settlement behavior.

To refresh, copy the monorepo directory over the base files and record the new
commit here. Then review the Rust wire types against any change in the same
change.
