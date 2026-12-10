use jsonrpsee::types::{ErrorObjectOwned, error::INVALID_PARAMS_CODE};
use serde::{Deserialize, Serialize};

/// Resource-not-found code for an order hash that was never accepted.
pub const NOT_FOUND_CODE: i32 = -32001;
/// Limit-exceeded code (EIP-1474) returned when the service has no capacity for the request.
pub const CAPACITY_CODE: i32 = -32005;
/// Server-condition code returned while shutting down or when a request deadline is exceeded.
pub const UNAVAILABLE_CODE: i32 = -32000;

/// Structured reason an order or cancellation was rejected.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Rejection {
    /// The order was cancelled and cannot be accepted again.
    Cancelled,
    /// The order is already live.
    Duplicate,
    /// Settlement reverted or was refused for an otherwise unexplained reason.
    Failed,
    /// Malformed, badly signed, or inconsistent with the requested policy.
    Invalid,
    /// The maker holds the most live orders `limits.maxLiveOrders` allows. This service sets
    /// no per-maker cap, so it never rejects with this.
    Limited,
    /// The order is already fully matched.
    Matched,
    /// Settlement is unresolved and may still execute.
    Pending,
    /// The only available match is rejected by Exchange.
    Unfillable,
    /// The maker lacks sufficient balance or approval.
    Unfunded,
    /// FOK cannot fill completely, or FAK cannot fill at all.
    Unmatched,
    /// The combinatorial condition has not been prepared on chain.
    Unprepared,
}

/// JSON-RPC error `data` understood by the TypeScript client.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RejectionData {
    /// Machine-readable rejection reason.
    pub rejection: Rejection,
}

impl Rejection {
    /// JSON-RPC error code defined by Better Infra's `rejectionCode`.
    pub const fn code(self) -> i32 {
        match self {
            Self::Invalid => INVALID_PARAMS_CODE,
            Self::Cancelled | Self::Duplicate | Self::Matched | Self::Pending => -32002,
            Self::Unfillable | Self::Unfunded | Self::Unmatched | Self::Unprepared => -32003,
            Self::Limited => CAPACITY_CODE,
            Self::Failed => -32015,
        }
    }

    /// Encode a public rejection message with structured client-readable data.
    pub fn into_rpc_error(self, message: impl Into<String>) -> ErrorObjectOwned {
        ErrorObjectOwned::owned(self.code(), message, Some(RejectionData { rejection: self }))
    }
}
