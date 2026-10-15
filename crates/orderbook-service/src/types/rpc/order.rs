use alloy_primitives::{Address, B256, U256};
use serde::{Deserialize, Serialize};

use super::{ConditionId, MatchKind, Order};

/// Requested lifetime and execution policy for an order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OrderType {
    /// Rest until filled or cancelled.
    Gtc,
    /// Rest until filled, cancelled, or expired.
    Gtd,
    /// Fill the complete order on arrival or reject it.
    Fok,
    /// Fill available liquidity on arrival and cancel the remainder.
    Fak,
}

/// Current lifecycle state of an accepted order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OrderStatus {
    /// In the book with a remaining quantity.
    Live,
    /// Nothing left to fill: every remaining unit is committed to a trade (pending or
    /// confirmed). A failed trade returns the order to `live`.
    Matched,
    /// Withdrawn by the maker or cancelled by execution policy.
    Cancelled,
    /// Removed from the book at expiration.
    Expired,
    /// Removed because it cannot currently be funded.
    Invalid,
}

/// An accepted order and its current lifecycle state (`Entry` in the TS schema).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrderEntry {
    /// Off-chain expiration in Unix seconds, for GTD orders only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expiration: Option<u64>,
    /// EIP-712 order hash.
    pub hash: B256,
    /// Original signed order.
    pub order: Order,
    /// Requested order policy.
    pub order_type: OrderType,
    /// Acceptance time in Unix seconds.
    pub received_at: u64,
    /// Unfilled size in the maker's asset, net of committed trades (settled or reserved).
    pub remaining: U256,
    /// Size in the maker's asset held by trades that are committed but not yet finalized.
    /// Excluded from `remaining`; released back to it if the trade fails.
    pub reserved: U256,
    /// Arrival sequence, encoded as a JSON number.
    pub sequence: u64,
    /// Current order state.
    pub status: OrderStatus,
}

/// One party's contribution to a confirmed trade.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TradeParty {
    /// Maker account address.
    pub address: Address,
    /// Asset quantity spent by this order.
    pub amount: U256,
    /// Order hash.
    pub hash: B256,
}

/// A maker contribution and its contract operation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MakerParty {
    /// Maker's contribution; fields are flattened into the wire object.
    #[serde(flatten)]
    pub party: TradeParty,
    /// Direct transfer, mint, or merge.
    pub kind: MatchKind,
}

/// Settlement lifecycle state of a trade: `matched → mined → confirmed | failed`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TradeStatus {
    /// The signed settlement is persisted with its reservations, before or after broadcast.
    Matched,
    /// A receipt was observed at `latest`; not yet finalized and may still reorg.
    Mined,
    /// The receipt is in a finalized canonical block and the fills are applied.
    Confirmed,
    /// No receipt yet and the current envelope is a fee-bumped replacement of the committed
    /// bytes (same calldata and nonce); `transactionHash` names the replacement.
    Retrying,
    /// The settlement reverted in a finalized block and its reservations were released.
    Failed,
}

/// One committed `matchOrders` settlement and its current lifecycle state.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Trade {
    /// Fee-bumped replacements of the settlement transaction so far. Omitted while zero,
    /// which is the committed envelope.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub attempt: u32,
    /// Condition the trade settles in, for any market module.
    pub condition_id: ConditionId,
    /// Operator clock when the finalized receipt was applied, in Unix seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmed_at: Option<u64>,
    /// Maker contributions in matching order.
    pub makers: Vec<MakerParty>,
    /// Trade event sequence, encoded as a JSON number.
    pub sequence: u64,
    /// Current settlement state.
    pub status: TradeStatus,
    /// Taker contribution.
    pub taker: TradeParty,
    /// When the operator committed the settlement, in Unix seconds.
    pub timestamp: u64,
    /// Hash of the settlement's current transaction envelope. It changes on each fee bump
    /// (while `matched` or `retrying`) and is fixed once the trade is `confirmed` or `failed`,
    /// when it names the envelope that was included.
    pub transaction_hash: B256,
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

/// Aggregate resting shares at one price (`Level` in the TS schema).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PriceLevel {
    /// Collateral per share, scaled to six decimals.
    pub price: U256,
    /// Resting shares in base units.
    pub size: U256,
}

/// Price levels for one outcome, best price first (`Levels` in the TS schema).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PriceLevels {
    /// Asks in ascending price order.
    pub asks: Vec<PriceLevel>,
    /// Bids in descending price order.
    pub bids: Vec<PriceLevel>,
}
