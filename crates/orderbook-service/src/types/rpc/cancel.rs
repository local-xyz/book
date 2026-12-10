use alloy_primitives::{Address, B256, Bytes};
use serde::{Deserialize, Serialize};

use super::{ConditionId, OrderEntry, SignatureType};

/// Maximum order hashes in a single cancel request.
pub const MAX_HASHES: usize = 100;
/// Maximum future lead for a cancellation timestamp, in seconds.
pub const MAX_TIMESTAMP_LEAD: u64 = 60;

/// Maker-signed cancellation of named orders.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CancelOrders {
    /// One through [`MAX_HASHES`] order hashes.
    pub hashes: Vec<B256>,
    /// Maker authorizing cancellation.
    pub maker: Address,
    /// EIP-712 cancellation signature, not an order signature.
    pub signature: Bytes,
    /// Signature validation method.
    pub signature_type: SignatureType,
}

/// Maker-signed cancellation of orders accepted at or before a timestamp.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CancelAll {
    /// Maker authorizing cancellation.
    pub maker: Address,
    /// EIP-712 cancellation signature.
    pub signature: Bytes,
    /// Signature validation method.
    pub signature_type: SignatureType,
    /// Inclusive acceptance cutoff in Unix seconds.
    pub timestamp: u64,
}

/// Maker-signed EIP-712 `Authorize(uint256 timestamp)`: lets the operator show the maker its
/// own orders' signatures. Valid while `timestamp` is within [`MAX_TIMESTAMP_LEAD`] seconds
/// of the server clock, either side.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Authorization {
    /// Maker authorizing the request.
    pub maker: Address,
    /// EIP-712 authorization signature.
    pub signature: Bytes,
    /// Signature validation method.
    pub signature_type: SignatureType,
    /// Signing time in Unix seconds.
    pub timestamp: u64,
}

/// Maker-signed cancellation in one condition, with an acceptance cutoff.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CancelMarket {
    /// Condition to cancel within.
    pub condition_id: ConditionId,
    /// Maker authorization and cutoff, flattened into the wire object.
    #[serde(flatten)]
    pub cancel: CancelAll,
}

/// Request parameters for `orderbook_cancelOrders`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CancelOrdersParameters {
    /// Signed cancellation request.
    pub cancel: CancelOrders,
}

/// Request parameters for `orderbook_cancelMarket`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CancelMarketParameters {
    /// Signed cancellation request.
    pub cancel: CancelMarket,
}

/// Request parameters for `orderbook_cancelAll`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CancelAllParameters {
    /// Signed cancellation request.
    pub cancel: CancelAll,
}

/// Why a named order was not cancelled.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum NotCancelledReason {
    /// Already cancelled.
    Cancelled,
    /// Already fully matched.
    Matched,
    /// The signer is not the order's maker.
    NotMaker,
    /// The order hash was never accepted.
    Unknown,
}

/// A requested hash left unchanged by cancellation.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NotCancelled {
    /// Requested order hash.
    pub hash: B256,
    /// Reason the order was left unchanged.
    pub reason: NotCancelledReason,
}

/// Shared response for cancellation methods (`CancelResult` in the TS schema).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CancelResponse {
    /// Newly cancelled entries in sequence order.
    pub cancelled: Vec<OrderEntry>,
    /// Unchanged named orders; empty for market-wide and account-wide cancellation.
    pub not_cancelled: Vec<NotCancelled>,
}

/// Response for `orderbook_cancelOrders`.
pub type CancelOrdersResponse = CancelResponse;
/// Response for `orderbook_cancelMarket`.
pub type CancelMarketResponse = CancelResponse;
/// Response for `orderbook_cancelAll`.
pub type CancelAllResponse = CancelResponse;
