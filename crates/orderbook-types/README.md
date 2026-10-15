# Book order book types

Shared order projections, sides, maker fills, proposed plans, condition
identifiers, and full signed Exchange orders. These types depend on Alloy
primitives and Serde, not the matching engine, RPC server, database, or
provider.

An `Order` is a matching projection, not a complete signed Exchange order. Its
hash and amounts are supplied by the caller. This crate does not authenticate
those values. `SignedOrder` carries every signed field and computes the EIP-712
hash for a chain and Exchange. Amounts serialize as hexadecimal quantities;
addresses and hashes retain their full width.

`ConditionId` is the 31-byte identifier shared by every market module. Its
accessors read the on-chain layout (module byte, arity, reserved bits,
resolution chain, condition index) without validating it; `Module` names the
binary, negative-risk, and combinatorial modules, and `EventId` derives a
negative-risk event's conditions, including the synthetic "Other" at index
`arity`. Validation belongs to admission, not to these constructors.

A `MakerFill` names the maker order hash, the maker account (`maker`), the
contract operation (`kind`), and the maker-asset spend. `maker` defaults to the
zero address when decoding plans persisted before the field existed.

Amounts on the serialized types stay bare `U256` values whose asset follows the
order's `side`. `Collateral`, `Shares`, and `Price` are `serde(transparent)`
newtypes for that asset; `Amount` carries either and refuses arithmetic across
assets; `TakerFill` pairs what a taker paid with what it received by side.
`Order::gives`, `Order::wants`, `RestingOrder::available`, and
`Plan::taker_fill` read the serialized fields with their asset attached.
