# Book order book core

This crate matches orders within one two-outcome condition (binary,
negative-risk candidate or "Other", or combinatorial) with a hand-rolled,
deterministic price-time ladder working directly in `U256`. It keeps a ledger
of original order projections in arrival order and builds a temporary ladder
for each quote. It supports direct buy/sell trades, minting from
opposite-outcome buys, and merging from opposite-outcome sells.

`Engine::rest` loads trusted maker projections in arrival order.
`Engine::prepare` calculates a proposed plan without changing those projections.
The service owns durable orders, reservations, and settlement results.

Original orders must use whole-share quantities, six-decimal prices strictly
between zero and one, and zero fees. Remaining maker amounts can include dust.
The engine excludes self trades by maker address. It retains full order hashes
and position IDs.

Each quote classifies every eligible maker, computes its effective price for
the taker, and groups makers by that price in arrival order. A buyer sweeps
ascending prices up to its limit and a seller sweeps descending prices down to
its limit. Within a level, makers fill FIFO. Fills are whole multiples of the
maker's unit (its price for a buy, one share for a sell), so the Exchange's
integer taking-amount calculation divides exactly and never rounds against a
party. Any remainder below one unit stays unfilled. Price improvement lets a
taker buy more shares than its original target, and a buyer never overspends.
There is no `u64` lot bound: aggregate depth and plan size are limited only
by `U256` arithmetic.

This is a correctness-oriented engine. The ladder is rebuilt for each
proposal. It does not provide signature validation, account-wide collateral
reservations, persisted admission, or chain settlement. The service builds a
fresh engine for every submitted order from projections that are already net of
unresolved reservations. Each `MakerFill` records the maker's account, which
the service uses for trade parties and trade responses.

The initial engine and regression tests were ported from the Better Infra
experiment at commit `62a5436`. The ladder is checked against a brute-force
reference in the integration tests. The
[service crate](../orderbook-service/README.md) describes how quotes feed
admission and settlement.
`Engine::prepare_bounded` is the same sweep stopped after a given number of
makers, so a bounded plan is a price-time prefix of the unbounded one.
