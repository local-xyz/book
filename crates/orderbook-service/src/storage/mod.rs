//! Persistent accepted orders and settlements. The database is the authoritative arrival
//! ledger and the only source of order and trade lifecycle state.

use alloy_primitives::{Address, B256, U256};
use book_types::{ConditionId, SignedOrder};
use serde::{Deserialize, Serialize};

use crate::types::rpc::{OrderStatus, OrderType};

mod pg;
pub use pg::{BookCounts, OrderBookStorage};
mod settlement;
pub use settlement::{
    AssetReservation, Envelope, MinedReceipt, NewEnvelope, NewSettlement, OrderReservation,
    SettlementFees, SettlementGuard, SettlementReceipt, SettlementRecord, SettlementStatus,
    UnresolvedSummary,
};
mod backstop;
pub use backstop::{NewPermit, PermitCounts, PermitRecord, PermitStatus};
mod lease;
pub use lease::RecoveryLease;

/// Failure to read or commit accepted orders.
#[derive(Debug, thiserror::Error)]
pub enum StorageError {
    /// A database operation failed.
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    /// Database migrations failed.
    #[error(transparent)]
    Migration(#[from] sqlx::migrate::MigrateError),
    /// The condition has reached its configured storage limit.
    #[error("condition has reached its order limit")]
    BookFull,
    /// A settlement conflicts with durable pending work or available quantities.
    #[error("settlement conflict: {0} ({detail})", detail = .0.detail())]
    SettlementConflict(SettlementConflict),
    /// No settlement has the requested transaction hash.
    #[error("settlement not found")]
    SettlementNotFound,
    /// An `issued` or `consumed` backstop permit with the same pool, trader, and nonce is
    /// already recorded on this chain: the nonce reservation is taken.
    #[error("backstop permit already recorded for this trader nonce")]
    PermitConflict,
}

/// Why a write conflicted with durable state. [`Display`](std::fmt::Display) renders a
/// message safe to forward to clients; [`Self::detail`] is the operator-facing reason, for
/// logs only. Each variant carries that detail so call sites stay self-describing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SettlementConflict {
    /// An order in the plan is missing or no longer has the quantity the plan spends.
    OrderUnavailable(&'static str),
    /// An asset spend exceeds the owner's balance net of other unresolved reservations.
    AssetReserved(&'static str),
    /// An order in the plan is in a state that can never be settled (cancelled, expired,
    /// invalid, or already fully matched elsewhere).
    OrderNotReservable(&'static str),
    /// The reservations do not describe the plan; the caller built an inconsistent request.
    PlanMismatch(&'static str),
    /// The operator's unmined settlements on this chain already fill the pipeline, or one
    /// of them belongs to another Exchange.
    OperatorBusy(&'static str),
    /// The settlement's current envelope is no longer the one the caller observed: another
    /// writer advanced it first. Re-read the record before deciding again.
    Superseded(&'static str),
    /// A durable invariant was violated; the request cannot be retried meaningfully.
    Internal(&'static str),
}

impl SettlementConflict {
    /// Operator-facing reason for logs. Never forward this to clients.
    pub fn detail(self) -> &'static str {
        match self {
            Self::OrderUnavailable(detail)
            | Self::AssetReserved(detail)
            | Self::OrderNotReservable(detail)
            | Self::PlanMismatch(detail)
            | Self::OperatorBusy(detail)
            | Self::Superseded(detail)
            | Self::Internal(detail) => detail,
        }
    }
}

impl std::fmt::Display for SettlementConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::OrderUnavailable(_) | Self::AssetReserved(_) | Self::OrderNotReservable(_) => {
                "liquidity changed; resubmit"
            }
            Self::OperatorBusy(_) => "a settlement is pending; resubmit later",
            Self::Superseded(_) => "settlement already advanced",
            Self::PlanMismatch(_) | Self::Internal(_) => "internal error",
        })
    }
}

impl From<SettlementConflict> for StorageError {
    fn from(conflict: SettlementConflict) -> Self {
        Self::SettlementConflict(conflict)
    }
}

/// Admission evidence, stored independently of public RPC response types.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderRecord {
    /// EIP-712 order hash for this chain and Exchange.
    pub id: B256,
    /// Condition the order trades in, for any market module.
    pub condition: ConditionId,
    /// The full signed order as accepted.
    pub order: SignedOrder,
    /// Canonical block hash the order was validated against.
    pub validation_block: B256,
    /// On-chain remaining maker amount at the validation block.
    pub remaining_at_validation: U256,
    /// Requested lifetime and execution policy.
    #[serde(default = "default_order_type")]
    pub order_type: OrderType,
    /// Unix seconds at acceptance; zero for rows persisted before lifecycle tracking.
    #[serde(default)]
    pub received_at: u64,
    /// Off-chain expiration in Unix seconds, for `gtd` orders only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expiration: Option<u64>,
}

fn default_order_type() -> OrderType {
    OrderType::Gtc
}

/// A committed order with its durable arrival sequence and lifecycle state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredOrder {
    /// Position in the shared event sequence.
    pub sequence: i64,
    /// Maker-asset spend from locally confirmed settlements.
    pub settled_amount: U256,
    /// Maker-asset spend reserved by unresolved (unmined or mined) settlements.
    pub pending_amount: U256,
    /// Maker asset confirmed settlements gave up as slack: a buy filled below its limit
    /// got its shares for less than it offered, and the book no longer counts the
    /// difference as unfilled, although the chain still does.
    pub slack_amount: U256,
    /// Maker asset unresolved settlements gave up as slack; released with their
    /// reservations if they fail, applied to [`Self::slack_amount`] when they confirm.
    pub pending_slack: U256,
    /// Stored lifecycle state; see [`Self::status_at`] for the reported state.
    pub status: OrderStatus,
    /// Admission evidence.
    pub record: OrderRecord,
}

impl StoredOrder {
    /// Unfilled size in the maker's asset, net of committed trades and the slack they gave
    /// up: `remaining_at_validation − settled − pending − slack_amount − pending_slack`,
    /// saturating at zero. The chain still counts the slack, so its remaining is
    /// `remaining + pending + slack_amount + pending_slack`. The strict half of
    /// [`SettlementGuard::committed_asset`] sums this same expression in SQL over the
    /// maker's live orders; keep the two definitions in step.
    pub fn remaining(&self) -> U256 {
        self.record
            .remaining_at_validation
            .saturating_sub(self.settled_amount)
            .saturating_sub(self.pending_amount)
            .saturating_sub(self.slack_amount)
            .saturating_sub(self.pending_slack)
    }

    /// Everything unresolved settlements hold against the order: their reservations
    /// (`pending_amount`, the `reserved` reported to clients) plus the slack they gave up.
    pub fn pending_total(&self) -> U256 {
        self.pending_amount.saturating_add(self.pending_slack)
    }

    /// Sequence as the unsigned value reported to clients. Sequences come from a `BIGSERIAL`
    /// or `events_seq`, both of which start at 1, so a negative value cannot be stored.
    pub fn sequence_u64(&self) -> u64 {
        u64::try_from(self.sequence).unwrap_or_default()
    }

    /// Reported status: the stored status, except a live order whose expiration has
    /// passed reports `Expired` before the sweeper persists it.
    pub fn status_at(&self, now: u64) -> OrderStatus {
        match (self.status, self.record.expiration) {
            (OrderStatus::Live, Some(expiration)) if expiration <= now => OrderStatus::Expired,
            (status, _) => status,
        }
    }
}

impl OrderStatus {
    /// Column value stored for this status.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::Matched => "matched",
            Self::Cancelled => "cancelled",
            Self::Expired => "expired",
            Self::Invalid => "invalid",
        }
    }

    /// Parse a stored column value.
    pub(crate) fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "live" => Self::Live,
            "matched" => Self::Matched,
            "cancelled" => Self::Cancelled,
            "expired" => Self::Expired,
            "invalid" => Self::Invalid,
            _ => return None,
        })
    }
}

/// Optional predicates for order listings; absent fields match everything.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OrderFilter {
    /// Only orders in this condition.
    pub condition: Option<ConditionId>,
    /// Only orders supplied by this maker.
    pub maker: Option<Address>,
    /// Only orders currently in this state. `Expired` includes live orders past their
    /// expiration; `Live` excludes them.
    pub status: Option<OrderStatus>,
}

/// Optional predicates for settlement listings; absent fields match everything.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TradeFilter {
    /// Only settlements where this account is the taker or a maker.
    pub account: Option<Address>,
    /// Only settlements in this condition.
    pub condition: Option<ConditionId>,
    /// Only settlements that include this order hash.
    pub hash: Option<B256>,
    /// Only the settlement with this public trade id.
    pub id: Option<B256>,
    /// Only settlements in one of these states.
    pub statuses: Option<&'static [SettlementStatus]>,
}

/// Cursor pagination over the shared event sequence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Page {
    /// Exclusive cursor: ascending pages return `sequence > index`, descending pages
    /// `sequence < index`. Absent means no cursor.
    pub index: Option<i64>,
    /// Maximum rows returned.
    pub limit: i64,
    /// Walk the sequence upwards instead of downwards.
    pub ascending: bool,
}
