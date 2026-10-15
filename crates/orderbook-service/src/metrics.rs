//! Metrics emitted through the [`metrics`] facade.
//!
//! The service only records; the process that embeds it installs a recorder (for example a
//! Prometheus exporter) and calls [`describe`] once so units and help text are attached.
//! Without a recorder every call here is a no-op.

use std::time::Instant;

use metrics::{
    Unit, counter, describe_counter, describe_gauge, describe_histogram, gauge, histogram,
};

use crate::{
    storage::UnresolvedSummary,
    types::rpc::{OrderStatus, Rejection},
};

/// Counter: orders accepted by `orderbook_submitOrder`, labelled by the `status` they were
/// accepted with (`live`, `matched`, or `cancelled` for an immediate order's remainder).
pub const ORDERS_ACCEPTED: &str = "orderbook_orders_accepted_total";
/// Counter: submissions refused with a structured reason, labelled by `rejection`.
pub const REJECTIONS: &str = "orderbook_rejections_total";
/// Counter: settlement lifecycle transitions, labelled by `event` (see [`SettlementEvent`]).
pub const SETTLEMENTS: &str = "orderbook_settlements_total";
/// Counter: broadcast decisions, labelled by `result`: `ok`, `error`, or `skipped` (backoff).
pub const BROADCASTS: &str = "orderbook_broadcasts_total";
/// Counter: parties of a reverted settlement the chain no longer accepts, closed by the
/// recovery worker, labelled by the `status` they were closed with (`matched` or `invalid`).
pub const BLAMED_ORDERS: &str = "orderbook_blamed_orders_total";
/// Histogram: seconds spent inside the book service for one `orderbook_submitOrder`.
pub const SUBMIT_SECONDS: &str = "orderbook_submit_seconds";
/// Histogram: seconds one submission held the chain-wide settlement lock.
pub const SUBMIT_LOCK_SECONDS: &str = "orderbook_submit_lock_seconds";
/// Histogram: seconds of one settlement recovery pass.
pub const RECOVERY_PASS_SECONDS: &str = "orderbook_recovery_pass_seconds";
/// Gauge: unresolved settlements by `status` (`pending`, `retrying`, `mined`), refreshed
/// every recovery pass.
pub const SETTLEMENTS_UNRESOLVED: &str = "orderbook_settlements_unresolved";
/// Counter: backstop quotes attempted for an immediate order's residual, labelled by `result`
/// (see [`BackstopQuoteResult`]).
pub const BACKSTOP_QUOTES: &str = "orderbook_backstop_quotes_total";
/// Counter: issued backstop permits resolved by the recovery worker, labelled by `status`
/// (see [`BackstopPermitOutcome`]).
pub const BACKSTOP_PERMITS: &str = "orderbook_backstop_permits_total";
/// Gauge: issued backstop permits not yet observed consumed or expired, refreshed every
/// recovery pass.
pub const BACKSTOP_PERMITS_UNRESOLVED: &str = "orderbook_backstop_permits_unresolved";

/// Attach units and help text to every metric. Call once after installing a recorder.
pub fn describe() {
    describe_counter!(
        ORDERS_ACCEPTED,
        Unit::Count,
        "Orders accepted by orderbook_submitOrder, by the status they were accepted with"
    );
    describe_counter!(
        REJECTIONS,
        Unit::Count,
        "Submissions refused with a structured rejection, by rejection"
    );
    describe_counter!(
        SETTLEMENTS,
        Unit::Count,
        "Settlement lifecycle transitions: committed, mined, confirmed, failed, abandoned, bumped"
    );
    describe_counter!(
        BROADCASTS,
        Unit::Count,
        "Settlement broadcast decisions: ok, error, or skipped by backoff"
    );
    describe_counter!(
        BLAMED_ORDERS,
        Unit::Count,
        "Parties of a reverted settlement closed by recovery, by the status they were closed with"
    );
    describe_histogram!(
        SUBMIT_SECONDS,
        Unit::Seconds,
        "Time spent in the book service for one orderbook_submitOrder"
    );
    describe_histogram!(
        SUBMIT_LOCK_SECONDS,
        Unit::Seconds,
        "Time one submission held the chain-wide settlement lock"
    );
    describe_histogram!(
        RECOVERY_PASS_SECONDS,
        Unit::Seconds,
        "Duration of one settlement recovery pass"
    );
    describe_gauge!(
        SETTLEMENTS_UNRESOLVED,
        Unit::Count,
        "Unresolved settlements by status, refreshed every recovery pass"
    );
    describe_counter!(
        BACKSTOP_QUOTES,
        Unit::Count,
        "Backstop quotes for an immediate order's residual: accepted, declined_price, \
         declined_revert, declined_outstanding, declined_cap, declined_closed, declined_no_pool"
    );
    describe_counter!(
        BACKSTOP_PERMITS,
        Unit::Count,
        "Issued backstop permits resolved by recovery: consumed or expired"
    );
    describe_gauge!(
        BACKSTOP_PERMITS_UNRESOLVED,
        Unit::Count,
        "Issued backstop permits not yet consumed or expired, refreshed every recovery pass"
    );
}

/// Outcome of one backstop quote recorded in [`BACKSTOP_QUOTES`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackstopQuoteResult {
    /// A permit was issued for the whole (capped) residual.
    Accepted,
    /// The pool's average price was worse than the order's limit.
    DeclinedPrice,
    /// The pool's quote reverted (numerical limits, dust, not funded, ...).
    DeclinedRevert,
    /// The trader already holds an outstanding permit on this pool.
    DeclinedOutstanding,
    /// The residual capped at the policy's `maxAmount` was zero.
    DeclinedCap,
    /// `checkMarket` reverted or the permit could not expire before the pool's cutoff.
    DeclinedClosed,
    /// No pool is registered for the order's condition.
    DeclinedNoPool,
}

impl BackstopQuoteResult {
    /// Label value.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::DeclinedPrice => "declined_price",
            Self::DeclinedRevert => "declined_revert",
            Self::DeclinedOutstanding => "declined_outstanding",
            Self::DeclinedCap => "declined_cap",
            Self::DeclinedClosed => "declined_closed",
            Self::DeclinedNoPool => "declined_no_pool",
        }
    }
}

/// Terminal state of an issued backstop permit recorded in [`BACKSTOP_PERMITS`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackstopPermitOutcome {
    /// The trader's pool nonce advanced past the permit's nonce.
    Consumed,
    /// The deadline passed in a finalized block, or the policy generation or pool epoch moved.
    Expired,
}

impl BackstopPermitOutcome {
    /// Label value.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Consumed => "consumed",
            Self::Expired => "expired",
        }
    }
}

/// Settlement lifecycle transition recorded in [`SETTLEMENTS`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettlementEvent {
    /// Signed, reserved, and committed at admission.
    Committed,
    /// An unfinalized receipt was recorded.
    Mined,
    /// A finalized successful receipt was applied.
    Confirmed,
    /// A finalized reverted receipt was applied.
    Failed,
    /// The nonce was consumed by another finalized transaction.
    Abandoned,
    /// A fee-bumped replacement envelope was committed.
    Bumped,
}

impl SettlementEvent {
    /// Label value.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Committed => "committed",
            Self::Mined => "mined",
            Self::Confirmed => "confirmed",
            Self::Failed => "failed",
            Self::Abandoned => "abandoned",
            Self::Bumped => "bumped",
        }
    }
}

/// Outcome of one broadcast decision recorded in [`BROADCASTS`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BroadcastResult {
    /// The node accepted the bytes.
    Ok,
    /// The send failed; the recovery worker retries.
    Error,
    /// The send was skipped because the envelope's backoff has not elapsed.
    Skipped,
}

impl BroadcastResult {
    /// Label value.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Error => "error",
            Self::Skipped => "skipped",
        }
    }
}

pub(crate) fn order_accepted(status: OrderStatus) {
    counter!(ORDERS_ACCEPTED, "status" => status.as_str()).increment(1);
}

pub(crate) fn rejected(rejection: Rejection) {
    counter!(REJECTIONS, "rejection" => format!("{rejection:?}").to_lowercase()).increment(1);
}

pub(crate) fn settlement(event: SettlementEvent) {
    counter!(SETTLEMENTS, "event" => event.as_str()).increment(1);
}

pub(crate) fn broadcast(result: BroadcastResult) {
    counter!(BROADCASTS, "result" => result.as_str()).increment(1);
}

pub(crate) fn blamed(status: OrderStatus, count: usize) {
    if count > 0 {
        counter!(BLAMED_ORDERS, "status" => status.as_str()).increment(count as u64);
    }
}

pub(crate) fn unresolved(summary: &UnresolvedSummary) {
    gauge!(SETTLEMENTS_UNRESOLVED, "status" => "pending").set(summary.pending as f64);
    gauge!(SETTLEMENTS_UNRESOLVED, "status" => "retrying").set(summary.retrying as f64);
    gauge!(SETTLEMENTS_UNRESOLVED, "status" => "mined").set(summary.mined as f64);
}

/// Record one backstop quote attempt in [`BACKSTOP_QUOTES`]. The quote path does not record
/// its own outcome; the caller that decides it (including `declined_outstanding`, which the
/// quote path never sees) does.
pub fn backstop_quote(result: BackstopQuoteResult) {
    counter!(BACKSTOP_QUOTES, "result" => result.as_str()).increment(1);
}

/// Record a permit the recovery worker resolved in [`BACKSTOP_PERMITS`].
pub fn backstop_permit(status: BackstopPermitOutcome) {
    counter!(BACKSTOP_PERMITS, "status" => status.as_str()).increment(1);
}

/// Refresh [`BACKSTOP_PERMITS_UNRESOLVED`] with the count of issued permits still awaiting
/// resolution.
pub fn backstop_unresolved(count: u64) {
    gauge!(BACKSTOP_PERMITS_UNRESOLVED).set(count as f64);
}

/// Records the seconds since it was started into a histogram when dropped, so every exit
/// path of a scope (including `?`) is measured.
pub(crate) struct Timer {
    name: &'static str,
    started: Instant,
}

impl Timer {
    pub(crate) fn start(name: &'static str) -> Self {
        Self { name, started: Instant::now() }
    }
}

impl Drop for Timer {
    fn drop(&mut self) {
        histogram!(self.name).record(self.started.elapsed().as_secs_f64());
    }
}
