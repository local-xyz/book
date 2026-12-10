use alloy_primitives::{Address, B256, Bytes, U256};
use serde::{Deserialize, Serialize};

use super::{ConditionId, MatchKind, Order, Side, SignatureType};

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

/// Where a taker may fill: the book alone, or the book then the condition's pool.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Routing {
    /// The book alone; what an absent `routing` means.
    Book,
    /// The book, then the condition's pool for the remainder. This service settles no pool
    /// leg itself, so a `hybrid` order fills from the book alone, as a `hybrid` order on a
    /// condition without a pool does. It is refused with `postOnly`.
    Hybrid,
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

/// The signed order of an [`OrderEntry`]: [`Order`] with `signature` present only for its
/// maker (a request carrying the maker's `authorization`, the maker's own submission, or its
/// signed cancel), so nobody else can resubmit a withdrawn order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EntryOrder {
    /// Signed builder code.
    pub builder: B256,
    /// Account supplying the maker asset.
    pub maker: Address,
    /// Maximum maker asset spend.
    pub maker_amount: U256,
    /// Signed metadata hash.
    pub metadata: B256,
    /// Unique salt.
    pub salt: U256,
    /// Asset direction.
    pub side: Side,
    /// Signature bytes; absent for readers other than the maker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<Bytes>,
    /// Signature verification method.
    pub signature_type: SignatureType,
    /// Signer; Exchange requires this to equal the maker.
    pub signer: Address,
    /// Target taker asset amount at the limit price.
    pub taker_amount: U256,
    /// Signed creation timestamp; this is not an expiry.
    pub timestamp: U256,
    /// ERC1155 position identifier.
    pub token_id: U256,
}

impl EntryOrder {
    /// `order` as its maker sees it, with the signature.
    pub fn signed(order: &Order) -> Self {
        Self { signature: Some(order.signature.clone()), ..Self::redacted(order) }
    }

    /// `order` as anyone but its maker sees it, without the signature.
    pub fn redacted(order: &Order) -> Self {
        Self {
            builder: order.builder,
            maker: order.maker,
            maker_amount: order.maker_amount,
            metadata: order.metadata,
            salt: order.salt,
            side: order.side,
            signature: None,
            signature_type: order.signature_type,
            signer: order.signer,
            taker_amount: order.taker_amount,
            timestamp: order.timestamp,
            token_id: order.token_id,
        }
    }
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
    /// Original signed order; `signature` only for its maker.
    pub order: EntryOrder,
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

/// One party's contribution to a trade (`Party` in the TS schema).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TradeParty {
    /// Maker account address.
    pub address: Address,
    /// Asset quantity spent by this order: collateral for a buy, positions for a sell.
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

/// Where a trade's settlement is, as `getTrades` filters on it (`TradeStatus` in the TS
/// schema). Each is a [`TradeSettlement`] variant.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TradeStatus {
    /// Committed and signed; no receipt has been observed and the committed envelope has
    /// not been replaced.
    Pending,
    /// A receipt was observed but is not finalized, or the envelope was fee-bumped.
    Submitted,
    /// The finalized receipt succeeded and the fills are applied.
    Confirmed,
    /// The settlement reverted in a finalized block, or its nonce was consumed by another
    /// transaction; the reservations went back to the book.
    Failed,
}

/// The pool leg of a trade whose maker is the operator's own order (`Backstop` in the TS
/// schema). This service settles no pool leg, so it never reports one; the type decodes
/// trades of operators that do.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TradeBackstop {
    /// Collateral the pool took (`buy`) or paid (`sell`), in collateral base units.
    pub collateral: U256,
    /// Pool address.
    pub pool: Address,
    /// Shares the pool minted (`buy`) or burned (`sell`).
    pub shares: U256,
}

/// The fields a trade carries in each status; the wire discriminates on `status`.
///
/// `bundleId` is the TS operator's relay bundle id. This operator settles directly with its
/// own signed `matchOrders` transaction, so the identifier it reports is that settlement's
/// transaction hash: the current envelope's, which changes on each fee bump, and once the
/// trade is decided, the one that was included.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum TradeSettlement {
    /// Committed and signed; not yet observed on chain.
    Pending {},
    /// Observed but not final, or replaced by a fee-bumped envelope.
    #[serde(rename_all = "camelCase")]
    Submitted {
        /// Hash of the settlement transaction's current envelope.
        bundle_id: String,
    },
    /// Landed on chain in a finalized block.
    #[serde(rename_all = "camelCase")]
    Confirmed {
        /// Hash of the included settlement transaction.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bundle_id: Option<String>,
        /// Operator clock when the finalized receipt was applied, in Unix seconds.
        timestamp: u64,
        /// The included settlement transaction.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        transaction_hash: Option<B256>,
    },
    /// Did not land; the fills returned to the book.
    #[serde(rename_all = "camelCase")]
    Failed {
        /// Hash of the reverted settlement transaction; absent when no envelope of the
        /// settlement was included.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bundle_id: Option<String>,
        /// Why the settlement failed.
        reason: String,
    },
}

impl TradeSettlement {
    /// The status this variant is reported under.
    pub const fn status(&self) -> TradeStatus {
        match self {
            Self::Pending {} => TradeStatus::Pending,
            Self::Submitted { .. } => TradeStatus::Submitted,
            Self::Confirmed { .. } => TradeStatus::Confirmed,
            Self::Failed { .. } => TradeStatus::Failed,
        }
    }
}

/// One committed `matchOrders` settlement: a taker order against the maker orders it
/// crossed, and how far its settlement got.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Trade {
    /// Pool leg; never set by this service (see [`TradeBackstop`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backstop: Option<TradeBackstop>,
    /// Condition the trade settles in, for any market module.
    pub condition_id: ConditionId,
    /// `keccak256(abi.encode(takerHash, makerHashes, makerFillAmounts, sequence))`, the TS
    /// operator's proposal id. Stable across restarts.
    pub id: B256,
    /// Maker contributions in matching order.
    pub makers: Vec<MakerParty>,
    /// Trade event sequence, encoded as a JSON number.
    pub sequence: u64,
    /// The operator account that signs and pays for the settlement transaction.
    pub settler: Address,
    /// Taker contribution.
    pub taker: TradeParty,
    /// Status and the fields it carries, flattened into the wire object.
    #[serde(flatten)]
    pub settlement: TradeSettlement,
}

impl Trade {
    /// Reported status.
    pub const fn status(&self) -> TradeStatus {
        self.settlement.status()
    }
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

/// Width of a candle.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Interval {
    /// One minute.
    #[serde(rename = "1m")]
    OneMinute,
    /// Five minutes.
    #[serde(rename = "5m")]
    FiveMinutes,
    /// Fifteen minutes.
    #[serde(rename = "15m")]
    FifteenMinutes,
    /// One hour.
    #[serde(rename = "1h")]
    OneHour,
    /// Four hours.
    #[serde(rename = "4h")]
    FourHours,
    /// One day.
    #[serde(rename = "1d")]
    OneDay,
}

impl Interval {
    /// Seconds a candle of this interval spans.
    pub const fn seconds(self) -> u64 {
        match self {
            Self::OneMinute => 60,
            Self::FiveMinutes => 300,
            Self::FifteenMinutes => 900,
            Self::OneHour => 3_600,
            Self::FourHours => 14_400,
            Self::OneDay => 86_400,
        }
    }
}

/// The confirmed trades of one condition whose settlement confirmed inside one interval.
/// Prices are YES prices in collateral per share scaled to six decimals: what each taker
/// paid or received per share as the Exchange settled it, and its complement for a trade on
/// NO.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Candle {
    /// Price of the last trade confirmed in the interval.
    pub close: U256,
    /// Collateral the takers paid or received, in collateral base units.
    pub collateral: U256,
    /// Highest price in the interval.
    pub high: U256,
    /// Lowest price in the interval.
    pub low: U256,
    /// Price of the first trade confirmed in the interval.
    pub open: U256,
    /// Shares the takers bought or sold, of either outcome, in share base units.
    pub shares: U256,
    /// When the interval opens: a multiple of its width in seconds.
    pub timestamp: u64,
}
