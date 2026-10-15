//! Better Infra order book RPC request and response types.
//!
//! Like Relay, Serde defines the wire representation and jsonrpsee defines dispatch.
//! Quantities use hexadecimal strings; sequence numbers and timestamps use JSON numbers.
//! Decoding a request does not authenticate it or apply order lifecycle policy.

mod order;
pub use order::*;

mod calls;
pub use calls::*;

mod cancel;
pub use cancel::*;

mod error;
pub use error::*;

pub use book_types::{ConditionId, MatchKind, Side, SignatureType, SignedOrder as Order};
