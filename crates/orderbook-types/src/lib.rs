//! Shared prediction market order and fill types.

#![cfg_attr(not(test), warn(unused_crate_dependencies))]
#![cfg_attr(docsrs, feature(doc_cfg))]

mod order;
pub use order::{Order, RestingOrder, SHARE, Side};

mod matching;
pub use matching::{MakerFill, MatchKind, Plan};

mod condition;
pub use condition::{ConditionId, EventId, Module, NonCanonical};

mod signed_order;
pub use signed_order::{SignatureType, SignedOrder};

mod units;
pub use units::{Amount, Asset, Collateral, Price, Shares, TakerFill, Unit};
