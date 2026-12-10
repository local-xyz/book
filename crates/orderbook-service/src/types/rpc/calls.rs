use alloy_primitives::{Address, B256, Bytes, U256};
use serde::{Deserialize, Serialize};

use std::collections::BTreeMap;

use super::{
    Authorization, Candle, ConditionId, Interval, Order, OrderEntry, OrderStatus, OrderType,
    PriceLevels, Routing, Side, Trade, TradeStatus,
};

/// Largest page accepted by the order book protocol.
pub const MAX_LIMIT: u64 = 1_000;
/// Minimum GTD expiration lead time in seconds; checked against the server clock.
pub const MIN_EXPIRATION_LEAD: u64 = 60;

/// Request parameters for `orderbook_submitOrder`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubmitOrderParameters {
    /// The maker's authorization. When present it must verify and be the order's maker;
    /// it does not change admission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authorization: Option<Authorization>,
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
    /// Book only or book then pool; absent means `book`. See [`Routing::Hybrid`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routing: Option<Routing>,
    /// Rust extension: offer the part of a `fak` order the book cannot fill to the LMSR
    /// backstop pool of its condition as a signed permit the trader executes. Absent means
    /// book-only. Refused on other order types.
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
    /// The maker's authorization; its own entry then includes `order.signature`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authorization: Option<Authorization>,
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
    /// The maker's authorization; its own entries then include `order.signature`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authorization: Option<Authorization>,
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
    /// Restrict results to the trade with this `id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<B256>,
    /// Restrict results to trades in this status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<TradeStatus>,
    /// Required pagination fields.
    #[serde(flatten)]
    pub page: PageParameters,
}

/// Response for `orderbook_getTrades`.
pub type GetTradesResponse = Vec<Trade>;

/// Request parameters for `orderbook_getCandles`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GetCandlesParameters {
    /// Only candles that open before this time; absent for the latest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<u64>,
    /// Condition whose confirmed trades are aggregated.
    pub condition_id: ConditionId,
    /// Candle width.
    pub interval: Interval,
    /// Candles to return, from one through [`MAX_LIMIT`].
    pub limit: u64,
}

/// Response for `orderbook_getCandles`: the latest `limit` candles, oldest first. An
/// interval without a confirmed trade has no candle.
pub type GetCandlesResponse = Vec<Candle>;

/// Seconds the trailing window of a [`Summary`] spans.
pub const SUMMARY_WINDOW: u64 = 86_400;

/// Request parameters for `orderbook_getSummaries`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GetSummariesParameters {
    /// Conditions to summarize; absent means every condition with a live order or a trade
    /// inside the window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub condition_ids: Option<Vec<ConditionId>>,
}

/// One condition's market at a glance, on the YES axis so a catalogue row renders without
/// further reads: quotes fold the complementary outcome the way the engine matches it (a NO
/// bid at `p` takes the YES side at `SHARE - p`), trade prices are the candles' YES prices,
/// and the window is the trailing [`SUMMARY_WINDOW`] seconds.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Summary {
    /// Best ask on the YES axis: the lowest of the YES asks and the NO bids' complements;
    /// absent with nothing live to take.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ask: Option<U256>,
    /// Best bid on the YES axis: the highest of the YES bids and the NO asks' complements;
    /// absent with nothing live to hit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bid: Option<U256>,
    /// Condition the summary describes.
    pub condition_id: ConditionId,
    /// YES price of the latest confirmed trade; absent for a condition that never traded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last: Option<U256>,
    /// YES price when the window opened: the latest trade confirmed at or before it; absent
    /// when none. The 24h change is `last - previous`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous: Option<U256>,
    /// Closes of the `1h` candles inside the window, oldest first; a quiet hour has no entry.
    pub trend: Vec<U256>,
    /// Collateral the takers paid or received inside the window, in collateral base units.
    pub volume24h: U256,
}

/// Response for `orderbook_getSummaries`: one [`Summary`] per condition, in
/// `conditionIds` order when given, else by condition id; a named condition the book never
/// saw yields a quiet summary.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GetSummariesResponse {
    /// Last assigned event sequence when the summaries were read.
    pub sequence: u64,
    /// One summary per condition.
    pub summaries: Vec<Summary>,
    /// When the summaries were read; the window is the [`SUMMARY_WINDOW`] seconds before it.
    pub timestamp: u64,
}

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

/// The market stack the operator settles on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Contracts {
    /// Binary market module (`PositionManager.moduleById(1)`).
    pub binary_module: Address,
    /// Collateral offramp.
    pub collateral_offramp: Address,
    /// Collateral onramp.
    pub collateral_onramp: Address,
    /// Collateral token (`Exchange.COLLATERAL_TOKEN()`).
    pub collateral_token: Address,
    /// Combinatorial market module (`PositionManager.moduleById(3)`).
    pub combinatorial_module: Address,
    /// Exchange the operator settles on.
    pub exchange: Address,
    /// Negative-risk market module (`PositionManager.moduleById(2)`).
    pub neg_risk_module: Address,
    /// Position manager (`Exchange.POSITION_MANAGER()`).
    pub position_manager: Address,
    /// Market router.
    pub router: Address,
}

impl Contracts {
    /// Each field by its wire name.
    pub const fn named(&self) -> [(&'static str, Address); 9] {
        [
            ("binaryModule", self.binary_module),
            ("collateralOfframp", self.collateral_offramp),
            ("collateralOnramp", self.collateral_onramp),
            ("collateralToken", self.collateral_token),
            ("combinatorialModule", self.combinatorial_module),
            ("exchange", self.exchange),
            ("negRiskModule", self.neg_risk_module),
            ("positionManager", self.position_manager),
            ("router", self.router),
        ]
    }
}

/// Admission limits: an order outside them is rejected `invalid` without a chain call.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Limits {
    /// Most live orders one maker may hold at once; absent is unbounded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_live_orders: Option<u64>,
    /// Highest price, inclusive, in six-decimal price units.
    pub max_price: U256,
    /// Least collateral an order moves (`price × shares`), inclusive, in base units.
    pub min_collateral: U256,
    /// Lowest price, inclusive, in six-decimal price units.
    pub min_price: U256,
    /// Fewest shares an order moves, inclusive, in share base units.
    pub min_shares: U256,
}

/// A pool that backs `hybrid` orders, and the account that fronts its leg.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapabilitiesPool {
    /// Pool address.
    pub address: Address,
    /// Condition the pool quotes.
    pub condition_id: ConditionId,
    /// Account that fronts the pool's leg.
    pub settler: Address,
}

/// One chain's configuration in `orderbook_getCapabilities`. Static for the process.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Capabilities {
    /// The market stack the operator settles on.
    pub contracts: Contracts,
    /// Admission limits.
    pub limits: Limits,
    /// The settlement accounts, the principal first; a trade's `settler` is one of them.
    pub operators: Vec<Address>,
    /// Registered backstop pools; empty when the backstop is disabled.
    pub pools: Vec<CapabilitiesPool>,
}

/// Response for `orderbook_getCapabilities`: keyed by `0x`-prefixed hex chain id.
pub type GetCapabilitiesResponse = BTreeMap<String, Capabilities>;

/// A settlement account and the collateral it holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HealthAccount {
    /// Account address.
    pub address: Address,
    /// Collateral balance in base units.
    pub float: U256,
}

/// A backstop pool and its state as read now.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HealthPool {
    /// Pool address.
    pub address: Address,
    /// Condition the pool quotes.
    pub condition_id: ConditionId,
    /// Whether the pool's liquidity parameter is nonzero.
    pub funded: bool,
    /// Whether the pool is paused.
    pub paused: bool,
    /// Account that fronts the pool's leg.
    pub settler: Address,
}

/// Response for `orderbook_health`: what changes while the operator runs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Health {
    /// The settlement accounts and their collateral balances, the principal first.
    pub accounts: Vec<HealthAccount>,
    /// Sum of the accounts' collateral balances.
    pub float: U256,
    /// Whether new orders are refused: `true` once shutdown has started.
    pub halted: bool,
    /// The principal settlement account.
    pub operator: Address,
    /// Live order count.
    pub orders: u64,
    /// Committed trades whose settlement is not yet decided.
    pub pending: u64,
    /// Registered backstop pools as read now; empty when the backstop is disabled.
    pub pools: Vec<HealthPool>,
    /// Last assigned event sequence.
    pub sequence: u64,
    /// Server time in Unix seconds.
    pub timestamp: u64,
    /// Rust extension: settlement, recovery, and backstop diagnostics for operators.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostics: Option<HealthDiagnostics>,
}

/// Operator diagnostics carried by `orderbook_health` beyond the TS schema.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HealthDiagnostics {
    /// LMSR backstop status.
    pub backstop: HealthBackstop,
    /// Settlement recovery worker status.
    pub recovery: HealthRecovery,
    /// Unresolved settlement counts.
    pub settlements: HealthSettlements,
}

/// Unresolved settlements by internal status.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HealthSettlements {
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

/// Settlement recovery worker status. Counters and times are process-local and reset on
/// restart.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HealthRecovery {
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

/// LMSR backstop status. Clients decide from `enabled` whether to send `backstop` with
/// `orderbook_submitOrder`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HealthBackstop {
    /// Whether a policy, signer, and at least one pool are configured and were verified.
    pub enabled: bool,
    /// Issued permit counts.
    pub permits: HealthBackstopPermits,
    /// `TradingPolicy` address; `null` when disabled.
    pub policy: Option<Address>,
    /// Registered pools.
    pub pools: u64,
    /// Policy signer address, for operators to compare with `settings(pool).signer`; `null`
    /// when disabled.
    pub signer: Option<Address>,
}

/// Backstop permit counts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HealthBackstopPermits {
    /// Permits whose trader nonce was observed consumed on chain.
    pub consumed: u64,
    /// Permits whose deadline passed, or whose generation or epoch moved, without execution.
    pub expired: u64,
    /// Permits signed and recorded, awaiting resolution.
    pub issued: u64,
}
