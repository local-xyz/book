use alloy_primitives::{Address, B256, Bytes, U256};
use serde::{Deserialize, Serialize};

use super::{ConditionId, Order, OrderEntry, OrderStatus, OrderType, PriceLevels, Side, Trade};

/// Largest page accepted by the order book protocol.
pub const MAX_LIMIT: u64 = 1_000;
/// Minimum GTD expiration lead time in seconds; checked against the server clock.
pub const MIN_EXPIRATION_LEAD: u64 = 60;

/// Request parameters for `orderbook_submitOrder`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubmitOrderParameters {
    /// Required for GTD and forbidden for the other order types.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expiration: Option<u64>,
    /// Complete signed Exchange order.
    pub order: Order,
    /// Requested execution and lifetime policy.
    pub order_type: OrderType,
    /// Reject a GTC or GTD order if it would cross on arrival.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub post_only: Option<bool>,
    /// Offer the part of a `fak` order the book cannot fill to the LMSR backstop pool of its
    /// condition. Absent means book-only, today's behaviour. Ignored for other order types.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backstop: Option<BackstopRequest>,
}

/// Response for `orderbook_submitOrder`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubmitOrderResponse {
    /// Accepted order and its resulting state.
    pub entry: OrderEntry,
    /// Confirmed trades produced by submission, empty if none crossed.
    pub trades: Vec<Trade>,
    /// Permit for the backstop pool covering the residual, when one was requested and
    /// issued. Absent when the backstop was not requested, no pool is registered, the pool
    /// declined (price, revert, closed, cap), or the trader already holds an outstanding
    /// permit. The permit is best effort: the trader executes it, nothing is reserved on the
    /// pool, and `entry`/`trades` describe the book leg only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backstop: Option<BackstopQuote>,
}

/// Backstop routing requested with `orderbook_submitOrder`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackstopRequest {
    /// Output discount the trader accepts below the quoted output, in basis points. Must not
    /// exceed the pool's policy `maxSlippageBps` (`-32602` otherwise). The order's limit price
    /// is enforced independently: the permit minimum is the stricter of the two.
    pub slippage_bps: u16,
}

/// A signed `TradingPolicy` permit the trader passes verbatim to `BinaryLmsr.buy` or `sell`.
///
/// All amounts are six-decimal atoms: for a `buy`, `amount` is collateral and the outputs are
/// shares; for a `sell`, `amount` is shares and the outputs are collateral. Every field was
/// read or derived at `blockHash`; the pool re-quotes at execution and enforces
/// `minimumOutput`. The permit reserves nothing on the pool and is invalid after `deadline`,
/// after the trader's pool nonce moves, or after a policy generation or pool epoch change.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackstopQuote {
    /// Exact input the permit covers: collateral (buy) or shares (sell).
    pub amount: U256,
    /// Hex bytes of `abi.encode(Permit, signature)`: the `authorization` argument.
    pub authorization: Bytes,
    /// Canonical block every field was read at.
    pub block_hash: B256,
    /// Inclusive last execution timestamp in Unix seconds; strictly before the pool cutoff.
    pub deadline: u64,
    /// `TradingPolicy.generation(pool)` at `blockHash`.
    pub generation: U256,
    /// Pinned block timestamp in Unix seconds (not the server clock).
    pub issued_at: u64,
    /// Permit output floor: the stricter of the order limit and the accepted slippage.
    pub minimum_output: U256,
    /// `pool.nonces(trader)` at `blockHash`; the `nonce` argument.
    pub nonce: U256,
    /// Native outcome index: `0` YES, `1` NO.
    pub outcome: u8,
    /// `TradingPolicy` that signed the permit.
    pub policy: Address,
    /// `BinaryLmsr` pool to call.
    pub pool: Address,
    /// Quoted output at `blockHash` for `amount`.
    pub quoted_output: U256,
    /// `buy` calls `pool.buy`, `sell` calls `pool.sell`.
    pub side: Side,
}

/// Executable one-share marginal prices of a backstop pool for one outcome, six decimals of
/// collateral per share. A side the pool refuses to quote (dust, numerical limits) is `null`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackstopMarginal {
    /// Collateral per share for buying exactly one share (`quoteBuy(outcome, SHARE)`,
    /// rounded up).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ask: Option<U256>,
    /// Collateral received for selling exactly one share (`quoteSell(outcome, SHARE)`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bid: Option<U256>,
}

/// Backstop pool state reported with `orderbook_getBook`, read at one canonical block. The
/// marginals are executable for one share; larger trades move along the LMSR curve, which a
/// client can reconstruct from `reserves` and `bWad`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackstopDepth {
    /// Liquidity parameter in atomic collateral units scaled by 1e18.
    pub b_wad: U256,
    /// Canonical block the state was read at.
    pub block_hash: B256,
    /// One-share marginals for outcome 1 (`NO`).
    pub no: BackstopMarginal,
    /// `BinaryLmsr` pool registered for the condition.
    pub pool: Address,
    /// Accounted YES and NO inventory in six-decimal atoms.
    pub reserves: [U256; 2],
    /// One-share marginals for outcome 0 (`YES`).
    pub yes: BackstopMarginal,
}

/// Request parameters for `orderbook_getOrder`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GetOrderParameters {
    /// Hash of the accepted order.
    pub hash: B256,
}

/// Response for `orderbook_getOrder`. An unknown hash is an RPC error, not null.
pub type GetOrderResponse = OrderEntry;

/// Direction of sequence-based pagination, following Relay's history API.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SortDirection {
    /// Oldest first; entries strictly after the cursor.
    Asc,
    /// Newest first; entries strictly before the cursor.
    Desc,
}

/// Sequence cursor and page size, flattened into list requests.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PageParameters {
    /// Exclusive sequence cursor, encoded as a JSON number.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index: Option<u64>,
    /// Page size, from one through [`MAX_LIMIT`].
    pub limit: u64,
    /// Sequence order.
    pub sort: SortDirection,
}

/// Request parameters for `orderbook_getOrders`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GetOrdersParameters {
    /// Restrict results to one condition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub condition_id: Option<ConditionId>,
    /// Restrict results to one maker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maker: Option<Address>,
    /// Restrict results to one lifecycle state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<OrderStatus>,
    /// Required pagination fields.
    #[serde(flatten)]
    pub page: PageParameters,
}

/// Response for `orderbook_getOrders`.
pub type GetOrdersResponse = Vec<OrderEntry>;

/// Request parameters for `orderbook_getTrades`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GetTradesParameters {
    /// Restrict results to trades with this maker or taker account.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<Address>,
    /// Restrict results to one condition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub condition_id: Option<ConditionId>,
    /// Restrict results to one order, as maker or taker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hash: Option<B256>,
    /// Required pagination fields.
    #[serde(flatten)]
    pub page: PageParameters,
}

/// Response for `orderbook_getTrades`.
pub type GetTradesResponse = Vec<Trade>;

/// Request parameters for `orderbook_getBook`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GetBookParameters {
    /// Condition whose book is requested; any market module, including a negative-risk
    /// event's "Other" condition.
    pub condition_id: ConditionId,
}

/// Response for `orderbook_getBook`.
/// Levels describe orders placed on each outcome, without synthetic mint/merge depth.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GetBookResponse {
    /// Condition identifier the levels belong to.
    pub condition_id: ConditionId,
    /// Depth on outcome 1 (`NO`).
    pub no: PriceLevels,
    /// Last assigned event sequence, encoded as a JSON number.
    pub sequence: u64,
    /// Snapshot time in Unix seconds.
    pub timestamp: u64,
    /// Depth on outcome 0 (`YES`).
    pub yes: PriceLevels,
    /// Backstop pool marginals and reserves; absent when no pool is registered for the
    /// condition or the backstop is disabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backstop: Option<BackstopDepth>,
}

/// Response for `orderbook_getCapabilities`. Every field is always present so clients need no
/// optional handling beyond the documented nullable values.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Capabilities {
    /// LMSR backstop status; `enabled: false` with null addresses when not configured.
    pub backstop: CapabilitiesBackstop,
    /// Chain ID, encoded as a JSON number in this protocol.
    pub chain_id: u64,
    /// Exchange contract address.
    pub exchange: Address,
    /// Operator account address.
    pub operator: Address,
    /// Number of live orders.
    pub orders: u64,
    /// Whether the service accepts requests; `false` once shutdown has started.
    pub ready: bool,
    /// Settlement recovery worker status.
    pub recovery: CapabilitiesRecovery,
    /// Last assigned event sequence, encoded as a JSON number.
    pub sequence: u64,
    /// Unresolved settlement counts.
    pub settlements: CapabilitiesSettlements,
    /// Server time in Unix seconds.
    pub timestamp: u64,
}

/// Unresolved settlements reported by `orderbook_getCapabilities`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapabilitiesSettlements {
    /// Settlements with an unfinalized receipt.
    pub mined: u64,
    /// Seconds since the oldest unmined (`pending` or `retrying`) settlement was committed;
    /// `null` when none is unmined.
    pub oldest_pending_age: Option<u64>,
    /// Committed settlements whose original envelope has no receipt yet.
    pub pending: u64,
    /// Settlements whose current envelope is a fee-bumped replacement without a receipt.
    pub retrying: u64,
}

/// Settlement recovery worker status reported by `orderbook_getCapabilities`. Counters and times
/// are process-local and reset on restart.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapabilitiesRecovery {
    /// Whether this process currently holds the recovery lease for its chain and Exchange.
    /// Instances sharing a database elect one owner; the others stand by and report `false`
    /// with no passes.
    #[serde(default)]
    pub owner: bool,
    /// Broadcast attempts that failed since the process started.
    pub broadcast_failures: u64,
    /// Unix seconds of the last recovery pass that logged an error; `null` if none has.
    pub last_error_at: Option<u64>,
    /// Unix seconds when the last recovery pass finished; `null` before the first pass.
    pub last_pass_at: Option<u64>,
    /// Duration of the last recovery pass in milliseconds; `null` before the first pass.
    pub last_pass_duration_ms: Option<u64>,
}

/// LMSR backstop status reported by `orderbook_getCapabilities`. Clients decide from `enabled`
/// whether to send `backstop` with `orderbook_submitOrder`; an older server without the
/// field ignores the request and returns a book-only fill.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapabilitiesBackstop {
    /// Whether a policy, signer, and at least one pool are configured and were verified.
    pub enabled: bool,
    /// Issued permit counts.
    pub permits: CapabilitiesBackstopPermits,
    /// `TradingPolicy` address; `null` when disabled.
    pub policy: Option<Address>,
    /// Registered pools.
    pub pools: u64,
    /// Policy signer address, for operators to compare with `settings(pool).signer`; `null`
    /// when disabled.
    pub signer: Option<Address>,
}

/// Backstop permit counts reported by `orderbook_getCapabilities`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapabilitiesBackstopPermits {
    /// Permits whose trader nonce was observed consumed on chain.
    pub consumed: u64,
    /// Permits whose deadline passed, or whose generation or epoch moved, without execution.
    pub expired: u64,
    /// Permits signed and recorded, awaiting resolution.
    pub issued: u64,
}
