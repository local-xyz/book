//! Errors from the matching engine.

/// An invalid order or matching failure.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The order cannot be represented by this engine.
    #[error("unsupported order: {0}")]
    InvalidOrder(&'static str),
    /// The position belongs to another condition.
    #[error("order belongs to a different condition")]
    WrongCondition,
    /// Seeded liquidity already contains this order hash.
    #[error("order ID has already been admitted")]
    DuplicateOrder,
    /// An amount overflowed or violated accounting rules.
    #[error("arithmetic overflow or inconsistent fill")]
    Arithmetic,
    /// A matching failure reported by the engine.
    ///
    /// The in-crate ladder no longer produces this variant. It is retained for API
    /// compatibility with callers that map it to an internal error.
    #[error("matching engine failed: {0}")]
    Matching(String),
}
