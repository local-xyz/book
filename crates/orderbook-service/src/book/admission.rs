//! Admission decisions over gathered facts. Nothing here performs I/O.
//!
//! [`BookService::admit`](super::BookService::admit) owns the orchestration: it gathers chain
//! and storage facts at one pinned block, calls [`offer`] and [`decide`], prepares the
//! settlement, and after taking the settlement lock re-reads the lock-dependent facts for
//! [`recheck`]. Every function here is total over its inputs and is unit-tested without a
//! database or a chain, so the rejection rules and their public messages live in one place.

use std::collections::HashMap;

use alloy::primitives::{B256, U256};
use book_types::{
    Amount, Collateral, Module, Order, Plan, Price, RestingOrder, Shares, Side, TakerFill,
};

use super::{AssetKey, BookError};
use crate::{
    exchange::{ExchangeError, RevertClass, ValidatedOrder},
    storage::{AssetReservation, OrderRecord, OrderReservation, StorageError, StoredOrder},
    types::rpc::{
        BackstopRequest, MIN_EXPIRATION_LEAD, OrderStatus, OrderType, Rejection, Routing,
        SubmitOrderParameters,
    },
};

/// Public message for a combinatorial condition without legs on chain.
pub(super) const UNPREPARED: &str =
    "combinatorial condition is not prepared on chain; prepare it and resubmit";
/// Public message for a cancelled or tombstoned hash.
const CANCELLED: &str = "order was cancelled";
/// Public message for an expired hash, which is never accepted again.
const EXPIRED: &str = "order expired and is never accepted again";
const UNAUTHORIZED: &str = "order was invalidated; resubmit with the maker's authorization";
/// Public message for a taker that cannot fund its offer under strict funding.
const OVERCOMMITTED: &str = "maker balance is committed to resting orders or unresolved trades";
/// Public message for a taker that cannot fund its offer when only reservations count.
const RESERVED: &str = "maker balance is reserved by unresolved trades";
/// Public message for a backstop request on an order type other than `fak`.
const BACKSTOP_FAK_ONLY: &str = "backstop routing is only available for fak orders";
/// Public message for a post-only order routed to the pool as well as the book.
const HYBRID_POST_ONLY: &str = "a hybrid order cannot be post-only";

/// Execution and lifetime policy, carrying only the options its order type can take.
///
/// Parsed once from the flat wire shape by [`Execution::parse`]; every later decision
/// matches on the variant instead of re-validating option combinations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Execution {
    /// Rest until filled or cancelled.
    Gtc {
        /// Refuse the order if it would cross on arrival.
        post_only: bool,
    },
    /// Rest until filled, cancelled, or expired off chain.
    Gtd {
        /// Off-chain expiration in unix seconds, at least [`MIN_EXPIRATION_LEAD`] ahead.
        expiration: u64,
        /// Refuse the order if it would cross on arrival.
        post_only: bool,
    },
    /// Fill the whole offer on arrival or refuse it.
    Fok,
    /// Fill what crosses on arrival and cancel the rest.
    Fak {
        /// Offer the unfilled rest to the LMSR backstop pool of the condition.
        backstop: Option<BackstopRequest>,
    },
}

impl Execution {
    /// Parse the request's policy against the clock at entry: a `gtd` order needs an
    /// expiration at least [`MIN_EXPIRATION_LEAD`] seconds ahead, no other type takes one,
    /// an immediate order cannot be post-only, and only a `fak` order may ask for the
    /// backstop (so a client asking for one on another type is told, rather than silently
    /// filled book-only), and a `hybrid` order cannot be post-only. An absent `postOnly`
    /// means `false`; this is the only place that reads the option. `routing` is otherwise
    /// book-only: see [`Routing::Hybrid`].
    pub(super) fn parse(params: &SubmitOrderParameters, now: u64) -> Result<Self, BookError> {
        let SubmitOrderParameters { order_type, expiration, post_only, routing, backstop, .. } =
            *params;
        if backstop.is_some() && order_type != OrderType::Fak {
            return Err(BookError::invalid(BACKSTOP_FAK_ONLY));
        }
        let post_only = post_only.unwrap_or(false);
        if post_only && routing == Some(Routing::Hybrid) {
            return Err(BookError::invalid(HYBRID_POST_ONLY));
        }
        match order_type {
            OrderType::Gtd => match expiration {
                None => Err(BookError::invalid("a gtd order needs an expiration")),
                Some(expiration) if expiration < now + MIN_EXPIRATION_LEAD => {
                    Err(BookError::invalid(format!(
                        "expiration must be at least {MIN_EXPIRATION_LEAD} seconds ahead"
                    )))
                }
                Some(expiration) => Ok(Self::Gtd { expiration, post_only }),
            },
            _ if expiration.is_some() => {
                Err(BookError::invalid("only a gtd order takes an expiration"))
            }
            OrderType::Fok | OrderType::Fak if post_only => {
                Err(BookError::invalid("a fok or fak order cannot be post-only"))
            }
            OrderType::Gtc => Ok(Self::Gtc { post_only }),
            OrderType::Fok => Ok(Self::Fok),
            OrderType::Fak => Ok(Self::Fak { backstop }),
        }
    }

    /// The wire tag, for the stored row and the response.
    pub(super) fn order_type(self) -> OrderType {
        self.into()
    }

    /// Whether the order refuses to cross on arrival; only a resting order can.
    pub(super) fn post_only(self) -> bool {
        match self {
            Self::Gtc { post_only } | Self::Gtd { post_only, .. } => post_only,
            Self::Fok | Self::Fak { .. } => false,
        }
    }
}

impl From<Execution> for OrderType {
    fn from(execution: Execution) -> Self {
        match execution {
            Execution::Gtc { .. } => Self::Gtc,
            Execution::Gtd { .. } => Self::Gtd,
            Execution::Fok => Self::Fok,
            Execution::Fak { .. } => Self::Fak,
        }
    }
}

/// Service limits the decisions apply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Limits {
    /// Live orders one condition may hold; more is a full book.
    pub max_live_orders: usize,
    /// Settlements that may be unmined at once.
    pub max_unmined: u32,
    /// Count the maker's other live orders in the asset against its balance.
    pub strict_funding: bool,
}

/// Facts about the taker's hash and its maker's balance, gathered from the pool before
/// planning or re-read under the settlement lock.
#[derive(Clone, Copy, Debug)]
pub(super) struct TakerFacts<'a> {
    /// Stored row for this hash, if any.
    pub existing: Option<&'a StoredOrder>,
    /// The maker named this hash in a signed cancel before the book ever accepted it. Only
    /// read when no row exists.
    pub tombstoned: bool,
    /// The submission carried the maker's verified authorization.
    pub authorized: bool,
    /// What the maker has already promised in the asset this order gives: live `remaining`
    /// of its other orders (strict funding) plus the asset reserved by unresolved trades.
    pub committed: U256,
}

/// What the taker actually offers to the book this round, in the asset it gives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Offer {
    /// What unresolved trades already hold against this hash: their reservations and the
    /// slack they gave up ([`StoredOrder::pending_total`]).
    pub pending: Amount,
    /// `remaining_on_chain − pending`: the projection the engine sees.
    pub offered: Amount,
}

/// Result of validating one stored maker at the pinned block.
#[derive(Debug)]
pub(super) enum MakerVerdict {
    /// Still acceptable; carries the chain evidence for capping and reservations.
    Valid(Box<ValidatedOrder>),
    /// The chain reports it filled; close as `matched`.
    Matched,
    /// The Exchange no longer accepts it; close as `invalid`.
    Invalid,
}

/// New remaining per selected maker after one replan iteration.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Caps {
    /// Capped remaining per maker hash; zero removes the maker from the projections.
    pub caps: HashMap<B256, U256>,
    /// Some maker was matched, invalid, or capped: the plan must be recomputed.
    pub changed: bool,
}

/// Stored makers the chain says are gone, discovered while planning. Closed whether or not
/// the taker is accepted.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Stale {
    pub matched: Vec<B256>,
    pub invalid: Vec<B256>,
}

impl Stale {
    pub(super) fn is_empty(&self) -> bool {
        self.matched.is_empty() && self.invalid.is_empty()
    }
}

/// Result of planning against the stored book and validating the selected makers.
#[derive(Debug)]
pub(super) struct Planned {
    /// Converged plan (`None` when nothing crosses), or why planning failed.
    pub outcome: Result<Option<Plan>, BookError>,
    /// Every maker validated while planning; a plan references a subset by hash.
    pub makers: Vec<ValidatedOrder>,
    /// Makers found matched or invalid along the way, even when `outcome` is an error.
    pub stale: Stale,
}

/// Everything the settlement section needs, decided before the lock is taken.
#[derive(Debug)]
pub(super) struct Decision {
    pub verdict: Result<Accepted, BookError>,
    /// Applied by the orchestrator in one place, on success and on every rejection path.
    pub stale: Stale,
}

/// An admitted order and how to settle it.
#[derive(Debug)]
pub(super) struct Accepted {
    /// Settlement to prepare, simulate, sign, and persist; `None` rests the order.
    pub plan: Option<Plan>,
    /// Validated makers the plan references.
    pub makers: Vec<ValidatedOrder>,
    /// What happens to the part of the taker the book did not fill.
    pub remainder: Remainder,
    /// What the book left unfilled, counted in shares.
    pub unfilled: Unfilled,
}

/// What happens to the part of the taker the book did not fill.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Remainder {
    /// `gtc` / `gtd`: it rests; `gtd` carries its off-chain expiration.
    Rest {
        /// Off-chain expiration in unix seconds; only a `gtd` order has one.
        expiration: Option<u64>,
    },
    /// `fok` / `fak`: cancelled before commit; a `fak` may carry the backstop request it
    /// asked for.
    Kill {
        /// Offer [`Unfilled::kept`] to the LMSR backstop pool before cancelling.
        backstop: Option<BackstopRequest>,
    },
}

/// What a submission leaves to fill, counted in shares: an order is for its shares, under
/// every order type and on both sides. A complementary fill settles at the maker's price,
/// so a buy filled below its limit gets its shares for less collateral than it offered;
/// that is price improvement, not a partial fill. See [`unfilled`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Unfilled {
    /// Shares the taker still wants after the plan: zero means the order is whole.
    pub missing: Shares,
    /// The give asset that funds `missing` at the taker's limit (collateral for a buy
    /// rounded up to the atom, `missing` itself for a sell): what the order keeps on the
    /// book when it rests, and what a [`Remainder::Kill`] carrying a backstop request has
    /// the orchestrator offer at no worse than `limit` to the policy-permitted LMSR pool
    /// ([`BookService::quote_backstop`](super::BookService::quote_backstop)).
    pub kept: Amount,
    /// Give asset the book gives up with the plan's settlement: what is left of the offer
    /// after the fill beyond `kept`. The chain still counts it (the Exchange has nothing to
    /// fill it with), so the stored order keeps it apart from `remaining` and `reserved`.
    /// Zero for a sell and for a buy filled at its limit.
    pub slack: Amount,
    /// Collateral per share: the most a buyer pays or the least a seller accepts.
    pub limit: Price,
}

/// Reject a resubmission by the stored order's current status. Only an invalid order may be
/// resubmitted (its maker may have funded it since), and only with the maker's
/// authorization: anyone who read the signed order could otherwise put it back on the book.
/// An expired one is refused for good so that nobody can revive it under a new lifetime.
pub(super) fn check_resubmission(
    existing: &StoredOrder,
    authorized: bool,
    now: u64,
) -> Result<(), BookError> {
    match existing.status_at(now) {
        OrderStatus::Live => {
            Err(BookError::rejected(Rejection::Duplicate, "order is already live"))
        }
        OrderStatus::Matched => {
            Err(BookError::rejected(Rejection::Matched, "order is already matched"))
        }
        OrderStatus::Cancelled => Err(BookError::rejected(Rejection::Cancelled, CANCELLED)),
        OrderStatus::Expired => Err(BookError::rejected(Rejection::Cancelled, EXPIRED)),
        OrderStatus::Invalid if authorized => Ok(()),
        OrderStatus::Invalid => Err(BookError::invalid(UNAUTHORIZED)),
    }
}

/// Admit the hash itself: its stored status, then a maker-signed tombstone. Returns what
/// unresolved trades still hold against it (a reopened order may carry some): their
/// reservations and the slack they gave up, [`StoredOrder::pending_total`].
///
/// Runs before chain validation so that a resubmission is reported by its stored status
/// even when its signature bytes differ (they are not part of the order's identity).
pub(super) fn check_identity(
    existing: Option<&StoredOrder>,
    tombstoned: bool,
    authorized: bool,
    now: u64,
) -> Result<U256, BookError> {
    if let Some(existing) = existing {
        check_resubmission(existing, authorized, now)?;
    }
    if tombstoned {
        return Err(BookError::rejected(Rejection::Cancelled, CANCELLED));
    }
    Ok(existing.map_or(U256::ZERO, StoredOrder::pending_total))
}

/// [`check_identity`] over gathered facts.
pub(super) fn check_hash(facts: &TakerFacts<'_>, now: u64) -> Result<U256, BookError> {
    check_identity(facts.existing, facts.tombstoned, facts.authorized, now)
}

/// The maker's balance net of everything it has already promised must cover the offer.
/// `committed` and the balance are raw storage and chain reads of the asset the taker gives.
pub(super) fn check_funding(
    taker: &ValidatedOrder,
    committed: U256,
    offered: Amount,
    strict: bool,
) -> Result<(), BookError> {
    if taker.asset.available.saturating_sub(committed) < offered.raw() {
        let message = if strict { OVERCOMMITTED } else { RESERVED };
        return Err(BookError::rejected(Rejection::Unfunded, message));
    }
    Ok(())
}

/// Decide what the taker offers the book, before planning: hash status and tombstone, what
/// unresolved trades still hold against it, a full condition, and funding net of the maker's
/// other commitments.
pub(super) fn offer(
    taker: &ValidatedOrder,
    facts: &TakerFacts<'_>,
    live_count: usize,
    limits: &Limits,
    now: u64,
) -> Result<Offer, BookError> {
    // The stored reservations and the chain remaining are both raw reads of the asset the
    // order gives; the offer carries that asset from here on.
    let side = taker.resting.order.side;
    let pending = check_hash(facts, now)?;
    let offered = Amount::given(side, taker.resting.remaining.saturating_sub(pending));
    if offered.is_zero() {
        return Err(BookError::rejected(
            Rejection::Matched,
            "order is fully committed to unresolved trades",
        ));
    }
    // A lower limit after restart must not silently omit better-priced makers.
    if live_count > limits.max_live_orders {
        return Err(StorageError::BookFull.into());
    }
    check_funding(taker, facts.committed, offered, limits.strict_funding)?;
    Ok(Offer { pending: Amount::given(side, pending), offered })
}

/// Engine projection of the taker: its chain remaining net of pending reservations.
pub(super) fn projection(taker: &ValidatedOrder, offer: Offer) -> RestingOrder {
    RestingOrder { order: taker.resting.order.clone(), remaining: offer.offered.raw() }
}

/// Classify a stored maker's validation at the pinned block. Transport and provider
/// failures are not verdicts and are returned as errors.
pub(super) fn classify_maker(
    result: Result<ValidatedOrder, ExchangeError>,
    module: Option<Module>,
) -> Result<MakerVerdict, ExchangeError> {
    match result {
        Ok(valid) => Ok(MakerVerdict::Valid(Box::new(valid))),
        Err(ExchangeError::Filled(_)) => Ok(MakerVerdict::Matched),
        Err(error) if rejected_order(&error, module) => Ok(MakerVerdict::Invalid),
        Err(error) => Err(error),
    }
}

/// Cap each selected maker to what the chain says it can still give: its chain remaining
/// net of what is held against it (the reservations of unresolved trades, the slack they
/// gave up, and the slack confirmed trades gave up, which the chain still counts), and its
/// owner's asset room (balance at the pinned block net of the owner's chain-wide
/// reservations), consumed in plan order by the owner's selected makers. A maker absent
/// from `validated` (matched or invalid) is capped to zero. `reserved` must hold every
/// validated plan maker's asset key.
pub(super) fn cap_makers(
    plan: &Plan,
    validated: &HashMap<B256, ValidatedOrder>,
    stored: &HashMap<B256, &StoredOrder>,
    reserved: &HashMap<AssetKey, U256>,
) -> Result<Caps, ExchangeError> {
    let mut caps = HashMap::new();
    let mut room: HashMap<AssetKey, U256> = HashMap::new();
    let mut changed = false;
    for fill in &plan.makers {
        let Some(valid) = validated.get(&fill.order_id) else {
            caps.insert(fill.order_id, U256::ZERO);
            changed = true;
            continue;
        };
        let stored = stored.get(&fill.order_id).ok_or(ExchangeError::InvalidPlan)?;
        let key = asset_key(valid);
        let held = reserved.get(&key).copied().ok_or(ExchangeError::InvalidPlan)?;
        let room = room.entry(key).or_insert_with(|| valid.asset.available.saturating_sub(held));
        let free = valid
            .resting
            .remaining
            .saturating_sub(stored.pending_total())
            .saturating_sub(stored.slack_amount)
            .min(*room);
        let spend = free.min(fill.maker_fill_amount);
        *room = room.saturating_sub(spend);
        if spend < fill.maker_fill_amount {
            caps.insert(fill.order_id, spend);
            changed = true;
        }
    }
    Ok(Caps { caps, changed })
}

/// Owner, token, and position identifier of the asset a validated order gives.
pub(super) fn asset_key(valid: &ValidatedOrder) -> AssetKey {
    (valid.signed.maker, valid.asset.token, valid.asset.token_id)
}

/// Apply [`Caps`] to the projections offered to the engine: a zero cap removes the maker,
/// any other cap shrinks its remaining.
pub(super) fn apply_caps(projections: &mut Vec<RestingOrder>, caps: &Caps) {
    projections.retain_mut(|resting| match caps.caps.get(&resting.order.id) {
        None => true,
        Some(cap) if cap.is_zero() => false,
        Some(cap) => {
            resting.remaining = *cap;
            true
        }
    });
}

/// Collateral per share the order trades at; zero for degenerate amounts.
pub(super) fn limit_price(order: &Order) -> Price {
    let (collateral, shares) = match order.side {
        Side::Buy => (Collateral(order.maker_amount), Shares(order.taker_amount)),
        Side::Sell => (Collateral(order.taker_amount), Shares(order.maker_amount)),
    };
    Price::of(collateral, shares).unwrap_or_default()
}

/// What the book left of the offer, counted in shares. `missing` is the shares `offered`
/// stands for at the taker's own ratio ([`Order::shares_in`]) less the shares the plan moves
/// for the taker (received by a buy, paid by a sell), floored at zero. `kept` is the give
/// asset that funds `missing` at the limit ([`Order::gives_for`]); `slack` is what is left
/// of the offer after the plan's fill beyond `kept`, zero when nothing is. Mint and merge
/// pricing is already folded into the plan's fill, and both differences floor at zero. A plan
/// for an order of the other side is invalid.
pub(super) fn unfilled(
    taker: &Order,
    offered: Amount,
    plan: Option<&Plan>,
) -> Result<Unfilled, ExchangeError> {
    let fill = match plan {
        None => TakerFill::zero(taker.side),
        Some(plan) if plan.taker.order.side == taker.side => plan.taker_fill(),
        Some(_) => return Err(ExchangeError::InvalidPlan),
    };
    let moved = match fill {
        TakerFill::Buy { received, .. } => received,
        TakerFill::Sell { paid, .. } => paid,
    };
    let target = taker.shares_in(offered).ok_or(ExchangeError::InvalidPlan)?;
    let missing = target.saturating_sub(moved);
    let kept = taker.gives_for(missing).ok_or(ExchangeError::InvalidPlan)?;
    let left = offered.saturating_sub(fill.paid()).ok_or(ExchangeError::InvalidPlan)?;
    let slack = left.saturating_sub(kept).ok_or(ExchangeError::InvalidPlan)?;
    Ok(Unfilled { missing, kept, slack, limit: limit_price(taker) })
}

/// Apply the execution policy to the converged plan. An immediate order needs a cross; a
/// post-only order must not cross; a `fok` order must be whole: no share still
/// [`Unfilled::missing`] after the plan, on either side and whatever it paid. A resting
/// order's remainder keeps the `gtd` expiration, and an immediate order's remainder is
/// killed before commit, carrying the backstop request a `fak` made.
///
/// The backstop is offered [`Unfilled::kept`] by the orchestrator after this decision, for
/// `fak` only; the `fok` test stays book-only because the backstop leg is best effort and
/// cannot make a fill-or-kill promise.
pub(super) fn resolve_policy(
    execution: Execution,
    offer: Offer,
    taker: &Order,
    plan: Option<Plan>,
    makers: Vec<ValidatedOrder>,
) -> Result<Accepted, BookError> {
    let unfilled = unfilled(taker, offer.offered, plan.as_ref())?;
    let remainder = match (execution, plan.as_ref()) {
        (Execution::Fok | Execution::Fak { .. }, None) => {
            return Err(BookError::rejected(
                Rejection::Unmatched,
                "no crossing liquidity for an immediate order",
            ));
        }
        (_, Some(_)) if execution.post_only() => {
            return Err(BookError::invalid("post-only order crosses the book"));
        }
        (Execution::Fok, Some(_)) if !unfilled.missing.is_zero() => {
            return Err(BookError::rejected(
                Rejection::Unmatched,
                "fok order cannot be matched in full",
            ));
        }
        (Execution::Fok, Some(_)) => Remainder::Kill { backstop: None },
        (Execution::Fak { backstop }, Some(_)) => Remainder::Kill { backstop },
        (Execution::Gtc { .. }, _) => Remainder::Rest { expiration: None },
        (Execution::Gtd { expiration, .. }, _) => Remainder::Rest { expiration: Some(expiration) },
    };
    Ok(Accepted { plan, makers, remainder, unfilled })
}

/// Conclude the pre-lock section: the planning outcome through [`resolve_policy`], always
/// carrying the stale makers so the orchestrator closes them on every path.
pub(super) fn decide(
    execution: Execution,
    offer: Offer,
    taker: &Order,
    planned: Planned,
) -> Decision {
    let Planned { outcome, makers, stale } = planned;
    let verdict = outcome.and_then(|plan| resolve_policy(execution, offer, taker, plan, makers));
    Decision { verdict, stale }
}

/// Re-check under the settlement lock what may have moved since the pre-lock reads: the
/// hash's status and tombstone, the reservations and pending slack held against it (a
/// change means the offer was planned on stale numbers), funding against the locked
/// commitment, and, when a settlement is about to be committed, the pipeline gate.
pub(super) fn recheck(
    taker: &ValidatedOrder,
    before: Offer,
    locked: &TakerFacts<'_>,
    unmined: Option<u64>,
    limits: &Limits,
    now: u64,
) -> Result<(), BookError> {
    let pending = check_hash(locked, now)?;
    if pending != before.pending.raw() {
        return Err(BookError::retry("order reservations changed; retry"));
    }
    check_funding(taker, locked.committed, before.offered, limits.strict_funding)?;
    if unmined.is_some_and(|unmined| unmined >= u64::from(limits.max_unmined)) {
        return Err(BookError::rejected(
            Rejection::Pending,
            "settlement pipeline is full; retry after a settlement is mined",
        ));
    }
    Ok(())
}

/// Engine projection of a stored order. `record.id` is the hash verified against the
/// Exchange's `hashOrder` at admission, so no hashing is repeated here.
pub(super) fn stored_projection(record: &OrderRecord) -> Order {
    let order = &record.order;
    Order {
        id: record.id,
        maker: order.maker,
        token_id: order.token_id,
        side: order.side,
        maker_amount: order.maker_amount,
        taker_amount: order.taker_amount,
    }
}

/// Order and asset reservations for a plan, carrying the chain quantities each was
/// validated against so the commit can re-check them. The taker's order reservation also
/// carries the `slack` the plan gives up ([`Unfilled::slack`], in the asset the taker
/// gives); makers never have any. Slack is not an asset reservation: the chain still holds
/// it and nothing spends it.
pub(super) fn reservations(
    plan: &Plan,
    taker: &ValidatedOrder,
    makers: &[ValidatedOrder],
    slack: Amount,
) -> Result<(Vec<OrderReservation>, Vec<AssetReservation>), BookError> {
    let by_id: HashMap<_, _> = makers.iter().map(|maker| (maker.resting.order.id, maker)).collect();
    // Each party reserves what it spends, in the asset its side gives.
    let paid = plan.taker_fill().paid();
    if slack.asset() != paid.asset() {
        return Err(ExchangeError::InvalidPlan.into());
    }
    let mut reserve: Vec<(&ValidatedOrder, Amount, Amount)> =
        Vec::with_capacity(plan.makers.len() + 1);
    reserve.push((taker, paid, slack));
    for fill in &plan.makers {
        let maker = by_id.get(&fill.order_id).ok_or(ExchangeError::InvalidPlan)?;
        let side = maker.resting.order.side;
        let given = Amount::given(side, fill.maker_fill_amount);
        reserve.push((*maker, given, Amount::given(side, U256::ZERO)));
    }
    let mut orders = Vec::with_capacity(reserve.len());
    let mut assets = Vec::with_capacity(reserve.len());
    for (order, amount, slack) in reserve {
        // The reservation rows are the storage boundary: amounts are keyed by the order and
        // by `(owner, token, token_id)`, which name the asset.
        orders.push(OrderReservation {
            order_id: order.resting.order.id,
            amount: amount.raw(),
            slack: slack.raw(),
            available: order.resting.remaining,
        });
        assets.push(AssetReservation {
            owner: order.signed.maker,
            token: order.asset.token,
            token_id: order.asset.token_id,
            amount: amount.raw(),
            available: order.asset.available,
        });
    }
    Ok((orders, assets))
}

/// Whether a stored maker's validation failure means the Exchange no longer accepts it. A
/// decoded revert is logged by name; clients never see maker-side detail.
pub(super) fn rejected_order(error: &ExchangeError, module: Option<Module>) -> bool {
    if matches!(error, ExchangeError::Filled(_) | ExchangeError::Unavailable) {
        return true;
    }
    match error.revert(module) {
        Some(revert) => {
            tracing::debug!(revert = %revert.name(), "Exchange rejects a stored maker");
            true
        }
        None => false,
    }
}

/// Classify a taker's validation failure the way Better Infra reports it. Messages are fixed
/// public sentences with the decoded error name appended; provider text is never forwarded.
pub(super) fn admission_rejection(error: ExchangeError, module: Option<Module>) -> BookError {
    match error {
        ExchangeError::Filled(_) => {
            BookError::rejected(Rejection::Matched, "order is already matched on chain")
        }
        ExchangeError::Unavailable => {
            BookError::rejected(Rejection::Unfunded, "maker cannot fund the order")
        }
        ExchangeError::HashMismatch => {
            BookError::invalid("order hash differs from the Exchange schema")
        }
        error => match error.revert(module) {
            Some(revert) => match revert.class() {
                RevertClass::Paused => BookError::Paused,
                RevertClass::Unregistered => BookError::invalid(format!(
                    "market module is not registered: {}",
                    revert.name()
                )),
                _ => BookError::invalid(format!(
                    "Exchange rejects the order signature or parameters: {}",
                    revert.name()
                )),
            },
            None => error.into(),
        },
    }
}

/// Classify an Exchange revert during simulation of the only available match. Errors the
/// engine and encoder are meant to make impossible are logged at `error` before the client
/// is told to resubmit.
pub(super) fn simulation_rejection(error: ExchangeError, module: Option<Module>) -> BookError {
    let Some(revert) = error.revert(module) else {
        return error.into();
    };
    let name = revert.name();
    match revert.class() {
        RevertClass::Unprepared => BookError::rejected(Rejection::Unprepared, UNPREPARED),
        RevertClass::Paused => BookError::Paused,
        RevertClass::Unfunded => BookError::rejected(
            Rejection::Unfunded,
            format!("a party cannot fund the only available match: {name}"),
        ),
        RevertClass::Unregistered => {
            BookError::invalid(format!("market module is not registered: {name}"))
        }
        RevertClass::Invariant => {
            tracing::error!(revert = %name, "Exchange rejects a match the engine considered valid");
            BookError::rejected(
                Rejection::Unfillable,
                format!("Exchange rejects the only available match: {name}"),
            )
        }
        RevertClass::Other => BookError::rejected(
            Rejection::Unfillable,
            format!("Exchange rejects the only available match: {name}"),
        ),
    }
}

#[cfg(test)]
mod tests {
    use alloy::{
        primitives::{Address, Bytes},
        transports::TransportErrorKind,
    };
    use book_types::{Asset, ConditionId, MakerFill, MatchKind, SHARE, SignatureType, SignedOrder};

    use super::*;
    use crate::exchange::MakerAsset;

    const NOW: u64 = 1_700_000_000;
    const TOKEN: Address = Address::repeat_byte(0xC0);
    const POSITIONS: Address = Address::repeat_byte(0xA0);

    fn shares(count: u64) -> U256 {
        U256::from(count * SHARE)
    }

    /// `count` whole shares, typed.
    fn positions(count: u64) -> Amount {
        Amount::Shares(Shares(shares(count)))
    }

    /// `raw` collateral atoms, typed.
    fn collateral(raw: u64) -> Amount {
        Amount::Collateral(Collateral(U256::from(raw)))
    }

    /// A buyer's offer of `raw` collateral atoms with nothing pending.
    fn offering(raw: u64) -> Offer {
        Offer { pending: collateral(0), offered: collateral(raw) }
    }

    fn limits() -> Limits {
        Limits { max_live_orders: 1_000, max_unmined: 4, strict_funding: true }
    }

    /// The flat wire shape for a policy; the order itself plays no part in parsing it.
    fn params(
        order_type: OrderType,
        expiration: Option<u64>,
        post_only: Option<bool>,
        backstop: Option<BackstopRequest>,
    ) -> SubmitOrderParameters {
        let order = signed(&order(1, 0xA1, Side::Buy, 10, 600_000));
        SubmitOrderParameters {
            authorization: None,
            expiration,
            order,
            order_type,
            post_only,
            routing: None,
            backstop,
        }
    }

    /// Parse a policy that is expected to be valid.
    #[track_caller]
    fn parsed(
        order_type: OrderType,
        expiration: Option<u64>,
        post_only: Option<bool>,
        backstop: Option<BackstopRequest>,
    ) -> Execution {
        Execution::parse(&params(order_type, expiration, post_only, backstop), NOW).unwrap()
    }

    const GTC: Execution = Execution::Gtc { post_only: false };
    const GTD: Execution = Execution::Gtd { expiration: NOW + 3_600, post_only: false };
    const FAK: Execution = Execution::Fak { backstop: None };

    /// `shares` of outcome 0 at `price` micro-collateral per share.
    fn order(id: u8, maker: u8, side: Side, shares: u64, price: u64) -> Order {
        let (maker_amount, taker_amount) = match side {
            Side::Buy => (shares * price, shares * SHARE),
            Side::Sell => (shares * SHARE, shares * price),
        };
        Order {
            id: B256::repeat_byte(id),
            maker: Address::repeat_byte(maker),
            token_id: U256::from(1u64 << 8),
            side,
            maker_amount: U256::from(maker_amount),
            taker_amount: U256::from(taker_amount),
        }
    }

    fn signed(order: &Order) -> SignedOrder {
        SignedOrder {
            salt: U256::from(order.id.0[0]),
            maker: order.maker,
            signer: order.maker,
            token_id: order.token_id,
            maker_amount: order.maker_amount,
            taker_amount: order.taker_amount,
            side: order.side,
            signature_type: SignatureType::Eoa,
            timestamp: U256::ZERO,
            metadata: B256::ZERO,
            builder: B256::ZERO,
            signature: Bytes::new(),
        }
    }

    /// Chain evidence: `remaining` of the order left and `available` of its asset.
    fn validated(order: &Order, remaining: U256, available: U256) -> ValidatedOrder {
        let (token, token_id) = match order.side {
            Side::Buy => (TOKEN, None),
            Side::Sell => (POSITIONS, Some(order.token_id)),
        };
        ValidatedOrder {
            signed: signed(order),
            resting: RestingOrder { order: order.clone(), remaining },
            asset: MakerAsset { token, token_id, available },
        }
    }

    fn stored(order: &Order, status: OrderStatus, pending: U256) -> StoredOrder {
        StoredOrder {
            sequence: 1,
            settled_amount: U256::ZERO,
            pending_amount: pending,
            slack_amount: U256::ZERO,
            pending_slack: U256::ZERO,
            status,
            record: OrderRecord {
                id: order.id,
                condition: ConditionId::from_position(order.token_id),
                order: signed(order),
                validation_block: B256::ZERO,
                remaining_at_validation: order.maker_amount,
                order_type: OrderType::Gtc,
                received_at: NOW - 10,
                expiration: None,
            },
        }
    }

    /// A complementary plan: the taker pays `taker_fill` of its asset and receives what the
    /// makers give, the sum of their fill amounts.
    fn plan(taker: &Order, offered: U256, fills: &[(&Order, u64)], taker_fill: u64) -> Plan {
        Plan {
            taker: RestingOrder { order: taker.clone(), remaining: offered },
            makers: fills
                .iter()
                .map(|(maker, amount)| MakerFill {
                    order_id: maker.id,
                    maker: maker.maker,
                    kind: MatchKind::Complementary,
                    maker_fill_amount: U256::from(*amount),
                    maker_fee_amount: U256::ZERO,
                })
                .collect(),
            taker_fill_amount: U256::from(taker_fill),
            taker_receive_amount: fills.iter().map(|(_, amount)| U256::from(*amount)).sum(),
            taker_fee_amount: U256::ZERO,
        }
    }

    #[track_caller]
    fn rejection<T: std::fmt::Debug>(result: Result<T, BookError>) -> (Rejection, String) {
        match result {
            Err(BookError::Rejected(rejection, message)) => (rejection, message),
            other => panic!("expected a rejection, got {other:?}"),
        }
    }

    fn facts(existing: Option<&StoredOrder>) -> TakerFacts<'_> {
        TakerFacts { existing, tombstoned: false, authorized: true, committed: U256::ZERO }
    }

    #[test]
    fn policy_rejects_bad_expiration_and_post_only_combinations() {
        let cases = [
            (OrderType::Gtd, None, None, "a gtd order needs an expiration"),
            (
                OrderType::Gtd,
                Some(NOW + MIN_EXPIRATION_LEAD - 1),
                None,
                "expiration must be at least 60 seconds ahead",
            ),
            (OrderType::Gtc, Some(NOW + 3_600), None, "only a gtd order takes an expiration"),
            (OrderType::Fok, Some(NOW + 3_600), None, "only a gtd order takes an expiration"),
            (OrderType::Fok, None, Some(true), "a fok or fak order cannot be post-only"),
            (OrderType::Fak, None, Some(true), "a fok or fak order cannot be post-only"),
        ];
        for (order_type, expiration, post_only, message) in cases {
            let params = params(order_type, expiration, post_only, None);
            assert_eq!(
                rejection(Execution::parse(&params, NOW)),
                (Rejection::Invalid, message.to_owned()),
                "{order_type:?} {expiration:?} {post_only:?}"
            );
        }
        assert_eq!(
            parsed(OrderType::Gtd, Some(NOW + 60), Some(true), None),
            Execution::Gtd { expiration: NOW + 60, post_only: true }
        );
        assert_eq!(
            parsed(OrderType::Gtc, None, Some(true), None),
            Execution::Gtc { post_only: true }
        );
        // An absent `postOnly` is `false`, and so is an explicit `false`.
        assert_eq!(parsed(OrderType::Gtc, None, None, None), GTC);
        assert_eq!(parsed(OrderType::Gtc, None, Some(false), None), GTC);
        assert_eq!(parsed(OrderType::Gtd, Some(NOW + 3_600), Some(false), None), GTD);
        assert_eq!(parsed(OrderType::Fok, None, None, None), Execution::Fok);
        assert_eq!(parsed(OrderType::Fok, None, Some(false), None), Execution::Fok);
        assert_eq!(parsed(OrderType::Fak, None, None, None), FAK);
        assert_eq!(parsed(OrderType::Fak, None, Some(false), None), FAK);
        // The wire tag round-trips through the variant.
        for order_type in [OrderType::Gtc, OrderType::Gtd, OrderType::Fok, OrderType::Fak] {
            let expiration = (order_type == OrderType::Gtd).then_some(NOW + 3_600);
            let execution = parsed(order_type, expiration, None, None);
            assert_eq!(execution.order_type(), order_type);
            assert_eq!(OrderType::from(execution), order_type);
            assert!(!execution.post_only());
        }
        assert!(Execution::Gtc { post_only: true }.post_only());
        assert!(Execution::Gtd { expiration: NOW, post_only: true }.post_only());
    }

    #[test]
    fn policy_allows_the_backstop_for_fak_only() {
        let backstop = Some(BackstopRequest { slippage_bps: 50 });
        assert_eq!(parsed(OrderType::Fak, None, None, backstop), Execution::Fak { backstop });
        for order_type in [OrderType::Fok, OrderType::Gtc] {
            let params = params(order_type, None, None, backstop);
            assert_eq!(
                rejection(Execution::parse(&params, NOW)),
                (Rejection::Invalid, BACKSTOP_FAK_ONLY.to_owned()),
                "{order_type:?}"
            );
        }
        let gtd = params(OrderType::Gtd, Some(NOW + 3_600), None, backstop);
        assert_eq!(rejection(Execution::parse(&gtd, NOW)).0, Rejection::Invalid);
        // The backstop check comes first: a fak that is also post-only reports the backstop
        // only when it is not a fak, so the post-only message is kept for a fak.
        let post_only = params(OrderType::Fak, None, Some(true), backstop);
        assert_eq!(
            rejection(Execution::parse(&post_only, NOW)),
            (Rejection::Invalid, "a fok or fak order cannot be post-only".to_owned())
        );
    }

    #[test]
    fn hybrid_routing_is_book_only_and_never_post_only() {
        let routed = |order_type, expiration, post_only, routing| SubmitOrderParameters {
            routing,
            ..params(order_type, expiration, post_only, None)
        };
        for routing in [None, Some(Routing::Book), Some(Routing::Hybrid)] {
            let fak = routed(OrderType::Fak, None, None, routing);
            assert_eq!(Execution::parse(&fak, NOW).unwrap(), FAK, "{routing:?}");
            let gtc = routed(OrderType::Gtc, None, None, routing);
            assert_eq!(Execution::parse(&gtc, NOW).unwrap(), GTC, "{routing:?}");
        }
        let book = routed(OrderType::Gtc, None, Some(true), Some(Routing::Book));
        assert_eq!(Execution::parse(&book, NOW).unwrap(), Execution::Gtc { post_only: true });
        for (order_type, expiration) in
            [(OrderType::Gtc, None), (OrderType::Gtd, Some(NOW + 3_600))]
        {
            let hybrid = routed(order_type, expiration, Some(true), Some(Routing::Hybrid));
            assert_eq!(
                rejection(Execution::parse(&hybrid, NOW)),
                (Rejection::Invalid, HYBRID_POST_ONLY.to_owned()),
                "{order_type:?}"
            );
        }
    }

    #[test]
    fn resubmission_is_refused_by_status_except_for_invalid_rows() {
        let order = order(1, 0xA1, Side::Sell, 10, 600_000);
        let cases = [
            (OrderStatus::Live, Rejection::Duplicate, "order is already live"),
            (OrderStatus::Matched, Rejection::Matched, "order is already matched"),
            (OrderStatus::Cancelled, Rejection::Cancelled, CANCELLED),
            (OrderStatus::Expired, Rejection::Cancelled, EXPIRED),
        ];
        for (status, expected, message) in cases {
            let existing = stored(&order, status, U256::ZERO);
            assert_eq!(
                rejection(check_resubmission(&existing, true, NOW)),
                (expected, message.to_owned()),
                "{status:?}"
            );
            assert_eq!(rejection(check_hash(&facts(Some(&existing)), NOW)).0, expected);
        }
        // A live row whose expiration passed reports expired before the sweeper persists it.
        let mut lapsed = stored(&order, OrderStatus::Live, U256::ZERO);
        lapsed.record.expiration = Some(NOW);
        assert_eq!(
            rejection(check_resubmission(&lapsed, true, NOW)),
            (Rejection::Cancelled, EXPIRED.to_owned())
        );
        assert_eq!(rejection(check_resubmission(&lapsed, true, NOW - 1)).0, Rejection::Duplicate);
        let invalid = stored(&order, OrderStatus::Invalid, shares(3));
        assert!(check_resubmission(&invalid, true, NOW).is_ok());
        assert_eq!(check_hash(&facts(Some(&invalid)), NOW).unwrap(), shares(3));
        // Without the maker's authorization an invalid hash stays closed, at entry and under
        // the lock alike.
        assert_eq!(
            rejection(check_resubmission(&invalid, false, NOW)),
            (Rejection::Invalid, UNAUTHORIZED.to_owned())
        );
        let anonymous = TakerFacts { authorized: false, ..facts(Some(&invalid)) };
        assert_eq!(rejection(check_hash(&anonymous, NOW)).0, Rejection::Invalid);
    }

    #[test]
    fn tombstone_refuses_an_unseen_or_invalid_hash_as_cancelled() {
        let order = order(1, 0xA1, Side::Sell, 10, 600_000);
        let tombstoned = TakerFacts {
            existing: None,
            tombstoned: true,
            authorized: true,
            committed: U256::ZERO,
        };
        assert_eq!(
            rejection(check_hash(&tombstoned, NOW)),
            (Rejection::Cancelled, CANCELLED.to_owned())
        );
        assert_eq!(check_hash(&facts(None), NOW).unwrap(), U256::ZERO);
        let invalid = stored(&order, OrderStatus::Invalid, U256::ZERO);
        let revived = TakerFacts {
            existing: Some(&invalid),
            tombstoned: true,
            authorized: true,
            committed: U256::ZERO,
        };
        assert_eq!(rejection(check_hash(&revived, NOW)).0, Rejection::Cancelled);
        // The stored status wins over a tombstone when both exist.
        let live = stored(&order, OrderStatus::Live, U256::ZERO);
        let both = TakerFacts {
            existing: Some(&live),
            tombstoned: true,
            authorized: true,
            committed: U256::ZERO,
        };
        assert_eq!(rejection(check_hash(&both, NOW)).0, Rejection::Duplicate);
        let taker = validated(&order, shares(10), shares(10));
        assert_eq!(
            rejection(offer(&taker, &tombstoned, 0, &limits(), NOW)).0,
            Rejection::Cancelled
        );
    }

    #[test]
    fn offer_subtracts_pending_reservations_and_refuses_a_zero_offer() {
        let order = order(1, 0xA1, Side::Sell, 10, 600_000);
        let taker = validated(&order, shares(10), shares(100));
        assert_eq!(
            offer(&taker, &facts(None), 0, &limits(), NOW).unwrap(),
            Offer { pending: positions(0), offered: positions(10) }
        );
        let reopened = stored(&order, OrderStatus::Invalid, shares(4));
        assert_eq!(
            offer(&taker, &facts(Some(&reopened)), 5, &limits(), NOW).unwrap(),
            Offer { pending: positions(4), offered: positions(6) }
        );
        // Chain remaining already below the reservations (filled elsewhere) saturates to a
        // zero offer instead of wrapping.
        let partly_filled = validated(&order, shares(3), shares(100));
        assert_eq!(
            rejection(offer(&partly_filled, &facts(Some(&reopened)), 0, &limits(), NOW)).0,
            Rejection::Matched
        );
        let committed = stored(&order, OrderStatus::Invalid, shares(10));
        assert_eq!(
            rejection(offer(&taker, &facts(Some(&committed)), 0, &limits(), NOW)),
            (Rejection::Matched, "order is fully committed to unresolved trades".to_owned())
        );
    }

    #[test]
    fn offer_refuses_a_full_condition() {
        let order = order(1, 0xA1, Side::Buy, 10, 600_000);
        let taker = validated(&order, order.maker_amount, shares(100));
        let limits = Limits { max_live_orders: 2, ..limits() };
        assert!(offer(&taker, &facts(None), 2, &limits, NOW).is_ok());
        assert!(matches!(
            offer(&taker, &facts(None), 3, &limits, NOW),
            Err(BookError::Storage(StorageError::BookFull))
        ));
    }

    #[test]
    fn funding_compares_the_offer_against_balance_net_of_commitment() {
        let order = order(1, 0xA1, Side::Buy, 10, 600_000);
        // Six collateral offered against a balance of ten.
        let taker = validated(&order, order.maker_amount, U256::from(10 * SHARE));
        let fits = TakerFacts {
            existing: None,
            tombstoned: false,
            authorized: true,
            committed: U256::from(4 * SHARE),
        };
        assert!(offer(&taker, &fits, 0, &limits(), NOW).is_ok());
        let short = TakerFacts {
            existing: None,
            tombstoned: false,
            authorized: true,
            committed: U256::from(4 * SHARE + 1),
        };
        assert_eq!(
            rejection(offer(&taker, &short, 0, &limits(), NOW)),
            (Rejection::Unfunded, OVERCOMMITTED.to_owned())
        );
        let permissive = Limits { strict_funding: false, ..limits() };
        assert_eq!(
            rejection(offer(&taker, &short, 0, &permissive, NOW)),
            (Rejection::Unfunded, RESERVED.to_owned())
        );
        // Commitment above the balance saturates to zero room instead of wrapping.
        let swamped = TakerFacts {
            existing: None,
            tombstoned: false,
            authorized: true,
            committed: U256::MAX,
        };
        assert_eq!(rejection(offer(&taker, &swamped, 0, &limits(), NOW)).0, Rejection::Unfunded);
        assert!(check_funding(&taker, U256::ZERO, collateral(10 * SHARE), true).is_ok());
        assert!(check_funding(&taker, U256::ZERO, collateral(10 * SHARE + 1), true).is_err());
        // A buyer offers collateral; a seller offers positions.
        assert_eq!(
            offer(&taker, &facts(None), 0, &limits(), NOW).unwrap().offered.asset(),
            Asset::Collateral
        );
        let selling = self::order(2, 0xB2, Side::Sell, 10, 600_000);
        let seller = validated(&selling, shares(10), shares(10));
        assert_eq!(offer(&seller, &facts(None), 0, &limits(), NOW).unwrap().offered, positions(10));
    }

    #[test]
    fn makers_are_classified_by_their_validation_result() {
        let order = order(2, 0xB2, Side::Sell, 10, 600_000);
        let valid = classify_maker(Ok(validated(&order, shares(10), shares(10))), None).unwrap();
        assert!(matches!(valid, MakerVerdict::Valid(valid) if valid.resting.order.id == order.id));
        assert!(matches!(
            classify_maker(Err(ExchangeError::Filled(order.id)), None).unwrap(),
            MakerVerdict::Matched
        ));
        assert!(matches!(
            classify_maker(Err(ExchangeError::Unavailable), None).unwrap(),
            MakerVerdict::Invalid
        ));
        let transport = ExchangeError::Transport(TransportErrorKind::custom_str("down"));
        assert!(matches!(classify_maker(Err(transport), None), Err(ExchangeError::Transport(_))));
        assert!(matches!(
            classify_maker(Err(ExchangeError::HashMismatch), None),
            Err(ExchangeError::HashMismatch)
        ));
    }

    #[test]
    fn caps_share_asset_room_in_plan_order_and_zero_unvalidated_makers() {
        let taker_order = order(9, 0x99, Side::Buy, 30, 600_000);
        let a = order(1, 0xA1, Side::Sell, 10, 600_000);
        let b = order(2, 0xA1, Side::Sell, 10, 600_000); // same owner and asset as `a`
        let c = order(3, 0xC3, Side::Sell, 10, 600_000);
        let plan = plan(
            &taker_order,
            U256::from(18 * SHARE),
            &[(&a, 10 * SHARE), (&b, 10 * SHARE), (&c, 10 * SHARE)],
            18 * SHARE,
        );
        // The owner of `a` and `b` holds 15 shares, 2 of them reserved elsewhere: room 13.
        let chain: HashMap<B256, ValidatedOrder> = [
            (a.id, validated(&a, shares(10), shares(15))),
            (b.id, validated(&b, shares(10), shares(15))),
        ]
        .into_iter()
        .collect();
        let stored_a = stored(&a, OrderStatus::Live, U256::ZERO);
        let stored_b = stored(&b, OrderStatus::Live, shares(1)); // free = 10 − 1
        let stored_c = stored(&c, OrderStatus::Live, U256::ZERO);
        // Slack the chain still counts in `remaining` is not free either.
        let mut slacked_b = stored_b.clone();
        slacked_b.slack_amount = shares(8);
        let by_id: HashMap<B256, &StoredOrder> =
            [(a.id, &stored_a), (b.id, &slacked_b), (c.id, &stored_c)].into_iter().collect();
        let reserved: HashMap<AssetKey, U256> =
            [((a.maker, POSITIONS, Some(a.token_id)), shares(2))].into_iter().collect();
        assert_eq!(
            cap_makers(&plan, &chain, &by_id, &reserved).unwrap().caps.get(&b.id),
            Some(&shares(1)) // min(10 − 1 − 8 free, 3 room)
        );
        let by_id: HashMap<B256, &StoredOrder> =
            [(a.id, &stored_a), (b.id, &stored_b), (c.id, &stored_c)].into_iter().collect();
        let reserved: HashMap<AssetKey, U256> =
            [((a.maker, POSITIONS, Some(a.token_id)), shares(2))].into_iter().collect();
        let caps = cap_makers(&plan, &chain, &by_id, &reserved).unwrap();
        assert!(caps.changed);
        // `a` takes 10 of the 13 room; `b` is capped to min(9 free, 3 room); `c` was never
        // validated (matched or invalid) and is removed.
        assert_eq!(caps.caps.get(&a.id), None);
        assert_eq!(caps.caps.get(&b.id), Some(&shares(3)));
        assert_eq!(caps.caps.get(&c.id), Some(&U256::ZERO));

        let mut projections = vec![
            RestingOrder { order: a.clone(), remaining: shares(10) },
            RestingOrder { order: b.clone(), remaining: shares(10) },
            RestingOrder { order: c.clone(), remaining: shares(10) },
        ];
        apply_caps(&mut projections, &caps);
        assert_eq!(
            projections.iter().map(|p| (p.order.id, p.remaining)).collect::<Vec<_>>(),
            vec![(a.id, shares(10)), (b.id, shares(3))]
        );

        // A plan every maker can honour converges: no caps, nothing changed.
        let plan = plan.clone();
        let roomy: HashMap<B256, ValidatedOrder> = [
            (a.id, validated(&a, shares(10), shares(100))),
            (b.id, validated(&b, shares(10), shares(100))),
            (c.id, validated(&c, shares(10), shares(100))),
        ]
        .into_iter()
        .collect();
        let stored_b = stored(&b, OrderStatus::Live, U256::ZERO);
        let by_id: HashMap<B256, &StoredOrder> =
            [(a.id, &stored_a), (b.id, &stored_b), (c.id, &stored_c)].into_iter().collect();
        let reserved: HashMap<AssetKey, U256> = [
            ((a.maker, POSITIONS, Some(a.token_id)), U256::ZERO),
            ((c.maker, POSITIONS, Some(c.token_id)), U256::ZERO),
        ]
        .into_iter()
        .collect();
        assert_eq!(cap_makers(&plan, &roomy, &by_id, &reserved).unwrap(), Caps::default());
        // A validated maker without a stored row or a pre-read reservation is a caller bug.
        let missing: HashMap<AssetKey, U256> = HashMap::new();
        assert!(matches!(
            cap_makers(&plan, &roomy, &by_id, &missing),
            Err(ExchangeError::InvalidPlan)
        ));
        let no_rows: HashMap<B256, &StoredOrder> = HashMap::new();
        assert!(matches!(
            cap_makers(&plan, &roomy, &no_rows, &reserved),
            Err(ExchangeError::InvalidPlan)
        ));
    }

    /// The unfilled part of a buy of ten at 0.60 (6.00 offered) under `plan`.
    #[track_caller]
    fn buy_unfilled(buy: &Order, plan: Option<&Plan>) -> Unfilled {
        unfilled(buy, collateral(6 * SHARE), plan).unwrap()
    }

    #[test]
    fn unfilled_counts_missing_shares_and_the_collateral_a_cheap_fill_leaves_over() {
        let buy = order(9, 0x99, Side::Buy, 10, 600_000);
        let offered = U256::from(6 * SHARE);
        let limit = Price(U256::from(600_000));
        // Nothing moves: every share is missing and the whole offer funds them.
        assert_eq!(
            buy_unfilled(&buy, None),
            Unfilled {
                missing: Shares(shares(10)),
                kept: collateral(6 * SHARE),
                slack: collateral(0),
                limit
            }
        );
        // Four shares at the limit: six missing, 3.60 keeps them, nothing left over.
        let maker = order(1, 0xA1, Side::Sell, 10, 600_000);
        let direct = plan(&buy, offered, &[(&maker, 4 * SHARE)], 2_400_000);
        assert_eq!(
            buy_unfilled(&buy, Some(&direct)),
            Unfilled {
                missing: Shares(shares(6)),
                kept: collateral(3_600_000),
                slack: collateral(0),
                limit
            }
        );
        // All ten shares for 5.00: the order has what it is for, and the 1.00 it did not
        // need is slack, not a remainder.
        let improved = plan(&buy, offered, &[(&maker, 10 * SHARE)], 5_000_000);
        assert_eq!(
            buy_unfilled(&buy, Some(&improved)),
            Unfilled {
                missing: Shares::ZERO,
                kept: collateral(0),
                slack: collateral(SHARE),
                limit
            }
        );
        let full = plan(&buy, offered, &[(&maker, 10 * SHARE)], 6 * SHARE);
        assert_eq!(
            buy_unfilled(&buy, Some(&full)),
            Unfilled { missing: Shares::ZERO, kept: collateral(0), slack: collateral(0), limit }
        );
        // Nine shares for 4.95: one share missing, kept at the limit (0.60, rounded up),
        // and only what is left beyond that (1.05 − 0.60) is slack.
        let ask = order(2, 0xA2, Side::Sell, 10, 550_000);
        let short = plan(&buy, offered, &[(&ask, 9 * SHARE)], 4_950_000);
        assert_eq!(
            buy_unfilled(&buy, Some(&short)),
            Unfilled {
                missing: Shares(shares(1)),
                kept: collateral(600_000),
                slack: collateral(450_000),
                limit
            }
        );
        // A sell offers positions: its missing shares are its unsold ones, kept as they
        // are, and the price it fetched never leaves slack.
        let sell = order(8, 0x88, Side::Sell, 10, 400_000);
        let bid = order(3, 0xB3, Side::Buy, 10, 700_000);
        let sold = plan(&sell, shares(10), &[(&bid, 2_100_000)], 3 * SHARE);
        assert_eq!(
            unfilled(&sell, positions(10), Some(&sold)).unwrap(),
            Unfilled {
                missing: Shares(shares(7)),
                kept: positions(7),
                slack: positions(0),
                limit: Price(U256::from(400_000))
            }
        );
        let all = plan(&sell, shares(10), &[(&bid, 7_000_000)], 10 * SHARE);
        assert_eq!(unfilled(&sell, positions(10), Some(&all)).unwrap().missing, Shares::ZERO);
        // A plan for the other side moves the other asset and cannot be counted.
        assert!(matches!(
            unfilled(&sell, positions(10), Some(&full)),
            Err(ExchangeError::InvalidPlan)
        ));
        assert!(matches!(unfilled(&buy, positions(10), None), Err(ExchangeError::InvalidPlan)));
        // Degenerate amounts never panic.
        let mut broken = buy.clone();
        broken.taker_amount = U256::ZERO;
        assert_eq!(limit_price(&broken), Price::ZERO);
        assert!(matches!(
            unfilled(&broken, collateral(6 * SHARE), None),
            Err(ExchangeError::InvalidPlan)
        ));
    }

    #[test]
    fn unfilled_rounds_shares_down_and_collateral_up_like_the_operator_pool() {
        // `Pool.remainderShares` / `remainderFor`: 4.50 at 0.90 is five shares, and five
        // shares at 0.90 are 4.50 again.
        let buy = Order {
            maker_amount: U256::from(4_500_000),
            taker_amount: U256::from(5_000_000),
            ..order(9, 0x99, Side::Buy, 1, 900_000)
        };
        let whole = unfilled(&buy, collateral(4_500_000), None).unwrap();
        assert_eq!(
            (whole.missing, whole.kept),
            (Shares(U256::from(5_000_000)), collateral(4_500_000))
        );
        assert_eq!(whole.slack, collateral(0));
        // 1.00 at 0.90 buys 1.111111 shares (floored); keeping them costs 1.00 (ceiled), so
        // the floor and the ceiling leave nothing over.
        let odd = unfilled(&buy, collateral(1_000_000), None).unwrap();
        assert_eq!((odd.missing, odd.kept), (Shares(U256::from(1_111_111)), collateral(1_000_000)));
        assert_eq!(odd.slack, collateral(0));
        // One share bought for 0.90 of that 1.00: 0.111111 shares missing keep 0.10 (ceiled
        // from 0.0999999), exactly what is left.
        let ask = order(1, 0xA1, Side::Sell, 1, 900_000);
        let one = plan(&buy, U256::from(1_000_000), &[(&ask, SHARE)], 900_000);
        let after = unfilled(&buy, collateral(1_000_000), Some(&one)).unwrap();
        assert_eq!((after.missing, after.kept), (Shares(U256::from(111_111)), collateral(100_000)));
        assert_eq!(after.slack, collateral(0));
    }

    #[test]
    fn fok_is_complete_only_when_no_share_is_missing() {
        // Buy 10 at 0.60 (6.00 offered) against an ask at 0.55: ten shares cost 5.50 and
        // the order is whole; the 0.50 it did not need is slack.
        let buy = order(9, 0x99, Side::Buy, 10, 600_000);
        let offer = offering(6 * SHARE);
        let ask = order(1, 0xA1, Side::Sell, 10, 550_000);
        let improved = plan(&buy, U256::from(6 * SHARE), &[(&ask, 10 * SHARE)], 5_500_000);
        let accepted =
            resolve_policy(Execution::Fok, offer, &buy, Some(improved.clone()), vec![]).unwrap();
        assert_eq!(accepted.remainder, Remainder::Kill { backstop: None });
        assert_eq!(accepted.unfilled.missing, Shares::ZERO);
        assert_eq!(accepted.unfilled.kept, collateral(0));
        assert_eq!(accepted.unfilled.slack, collateral(500_000));
        // Nine shares for 4.95 leave one share missing, whatever the 1.05 left could buy.
        let short = plan(&buy, U256::from(6 * SHARE), &[(&ask, 9 * SHARE)], 4_950_000);
        assert_eq!(
            rejection(resolve_policy(Execution::Fok, offer, &buy, Some(short), vec![])),
            (Rejection::Unmatched, "fok order cannot be matched in full".to_owned())
        );
        // A seller paid more than its limit for eight of ten shares still holds two: no
        // price completes it, only selling every share does.
        let sell = order(8, 0x88, Side::Sell, 10, 500_000);
        let bid = order(2, 0xB2, Side::Buy, 10, 700_000);
        let sell_offer = Offer { pending: positions(0), offered: positions(10) };
        let rich = plan(&sell, shares(10), &[(&bid, 5_600_000)], 8 * SHARE);
        assert_eq!(
            unfilled(&sell, sell_offer.offered, Some(&rich)).unwrap().missing,
            Shares(shares(2))
        );
        assert_eq!(
            rejection(resolve_policy(Execution::Fok, sell_offer, &sell, Some(rich), vec![])),
            (Rejection::Unmatched, "fok order cannot be matched in full".to_owned())
        );
        let all = plan(&sell, shares(10), &[(&bid, 7_000_000)], 10 * SHARE);
        let sold = resolve_policy(Execution::Fok, sell_offer, &sell, Some(all), vec![]).unwrap();
        assert_eq!(sold.unfilled.missing, Shares::ZERO);
        assert_eq!(sold.unfilled.slack, positions(0));
    }

    #[test]
    fn policy_matrix_decides_immediate_post_only_and_resting_orders() {
        let taker_order = order(9, 0x99, Side::Buy, 10, 600_000);
        let offered = U256::from(6 * SHARE);
        let offer = offering(6 * SHARE);
        let maker = order(1, 0xA1, Side::Sell, 10, 600_000);
        let partial = plan(&taker_order, offered, &[(&maker, 4 * SHARE)], 2_400_000);
        let full = plan(&taker_order, offered, &[(&maker, 10 * SHARE)], 6 * SHARE);

        let backstop = Some(BackstopRequest { slippage_bps: 50 });

        for execution in [Execution::Fok, FAK, Execution::Fak { backstop }] {
            assert_eq!(
                rejection(resolve_policy(execution, offer, &taker_order, None, vec![])),
                (Rejection::Unmatched, "no crossing liquidity for an immediate order".to_owned())
            );
        }
        for (execution, expiration) in [(GTC, None), (GTD, Some(NOW + 3_600))] {
            let rested = resolve_policy(execution, offer, &taker_order, None, vec![]).unwrap();
            assert!(rested.plan.is_none());
            assert_eq!(rested.remainder, Remainder::Rest { expiration });
            assert_eq!(rested.unfilled.missing, Shares(shares(10)));
            assert_eq!(rested.unfilled.kept, collateral(6 * SHARE));
        }
        for post_only in [
            Execution::Gtc { post_only: true },
            Execution::Gtd { expiration: NOW + 3_600, post_only: true },
        ] {
            assert_eq!(
                rejection(resolve_policy(
                    post_only,
                    offer,
                    &taker_order,
                    Some(full.clone()),
                    vec![]
                )),
                (Rejection::Invalid, "post-only order crosses the book".to_owned())
            );
            assert!(resolve_policy(post_only, offer, &taker_order, None, vec![]).is_ok());
        }
        assert_eq!(
            rejection(resolve_policy(
                Execution::Fok,
                offer,
                &taker_order,
                Some(partial.clone()),
                vec![]
            )),
            (Rejection::Unmatched, "fok order cannot be matched in full".to_owned())
        );
        let filled =
            resolve_policy(Execution::Fok, offer, &taker_order, Some(full.clone()), vec![])
                .unwrap();
        assert_eq!(filled.remainder, Remainder::Kill { backstop: None });
        assert_eq!(filled.unfilled.missing, Shares::ZERO);
        let fak = resolve_policy(FAK, offer, &taker_order, Some(partial.clone()), vec![]).unwrap();
        assert_eq!(fak.remainder, Remainder::Kill { backstop: None });
        assert_eq!(fak.plan.as_ref().map(|plan| plan.makers.len()), Some(1));
        assert_eq!(fak.unfilled.missing, Shares(shares(6)));
        assert_eq!(fak.unfilled.kept, collateral(3_600_000));
        // A fak carries its backstop request to the kill, even when nothing is left to quote.
        let routed = Execution::Fak { backstop };
        let routed_partial =
            resolve_policy(routed, offer, &taker_order, Some(partial.clone()), vec![]).unwrap();
        assert_eq!(routed_partial.remainder, Remainder::Kill { backstop });
        let routed_full =
            resolve_policy(routed, offer, &taker_order, Some(full.clone()), vec![]).unwrap();
        assert_eq!(routed_full.remainder, Remainder::Kill { backstop });
        assert_eq!(routed_full.unfilled.missing, Shares::ZERO);
        let gtc = resolve_policy(GTC, offer, &taker_order, Some(partial), vec![]).unwrap();
        assert_eq!(gtc.remainder, Remainder::Rest { expiration: None });
        let dated = resolve_policy(GTD, offer, &taker_order, Some(full), vec![]).unwrap();
        assert_eq!(dated.remainder, Remainder::Rest { expiration: Some(NOW + 3_600) });
    }

    #[test]
    fn decision_carries_stale_makers_on_success_and_failure() {
        let taker_order = order(9, 0x99, Side::Buy, 10, 600_000);
        let offer = offering(6 * SHARE);
        let stale =
            || Stale { matched: vec![B256::repeat_byte(1)], invalid: vec![B256::repeat_byte(2)] };
        let accepted = decide(
            GTC,
            offer,
            &taker_order,
            Planned { outcome: Ok(None), makers: vec![], stale: stale() },
        );
        assert!(accepted.verdict.is_ok());
        assert_eq!(accepted.stale, stale());
        let refused = decide(
            Execution::Fok,
            offer,
            &taker_order,
            Planned { outcome: Ok(None), makers: vec![], stale: stale() },
        );
        assert_eq!(rejection(refused.verdict).0, Rejection::Unmatched);
        assert_eq!(refused.stale, stale());
        let failed = decide(
            GTC,
            offer,
            &taker_order,
            Planned {
                outcome: Err(BookError::retry("liquidity changed; retry")),
                makers: vec![],
                stale: stale(),
            },
        );
        assert_eq!(
            rejection(failed.verdict),
            (Rejection::Unfillable, "liquidity changed; retry".to_owned())
        );
        assert_eq!(failed.stale, stale());
        assert!(Stale::default().is_empty() && !stale().is_empty());
    }

    #[test]
    fn recheck_detects_drift_funding_and_a_full_pipeline() {
        let order = order(1, 0xA1, Side::Buy, 10, 600_000);
        let taker = validated(&order, order.maker_amount, U256::from(6 * SHARE));
        let before = offering(6 * SHARE);
        assert!(recheck(&taker, before, &facts(None), None, &limits(), NOW).is_ok());
        assert!(recheck(&taker, before, &facts(None), Some(3), &limits(), NOW).is_ok());
        assert_eq!(
            rejection(recheck(&taker, before, &facts(None), Some(4), &limits(), NOW)),
            (
                Rejection::Pending,
                "settlement pipeline is full; retry after a settlement is mined".to_owned()
            )
        );
        // No settlement to commit: the pipeline is not consulted.
        assert!(recheck(&taker, before, &facts(None), None, &limits(), NOW).is_ok());
        let drifted = stored(&order, OrderStatus::Invalid, U256::from(SHARE));
        assert_eq!(
            rejection(recheck(&taker, before, &facts(Some(&drifted)), None, &limits(), NOW)),
            (Rejection::Unfillable, "order reservations changed; retry".to_owned())
        );
        // Pending slack is held like a pending fill: its arrival is drift too.
        let mut slacked = stored(&order, OrderStatus::Invalid, U256::ZERO);
        slacked.pending_slack = U256::from(SHARE);
        assert_eq!(
            rejection(recheck(&taker, before, &facts(Some(&slacked)), None, &limits(), NOW)),
            (Rejection::Unfillable, "order reservations changed; retry".to_owned())
        );
        assert_eq!(check_identity(Some(&slacked), false, true, NOW).unwrap(), U256::from(SHARE));
        let now_live = stored(&order, OrderStatus::Live, U256::ZERO);
        assert_eq!(
            rejection(recheck(&taker, before, &facts(Some(&now_live)), None, &limits(), NOW)).0,
            Rejection::Duplicate
        );
        let tombstoned = TakerFacts {
            existing: None,
            tombstoned: true,
            authorized: true,
            committed: U256::ZERO,
        };
        assert_eq!(
            rejection(recheck(&taker, before, &tombstoned, None, &limits(), NOW)).0,
            Rejection::Cancelled
        );
        let committed = TakerFacts {
            existing: None,
            tombstoned: false,
            authorized: true,
            committed: U256::from(1),
        };
        assert_eq!(
            rejection(recheck(&taker, before, &committed, None, &limits(), NOW)),
            (Rejection::Unfunded, OVERCOMMITTED.to_owned())
        );
    }

    #[test]
    fn reservations_carry_the_validated_quantities_for_taker_and_makers() {
        let taker_order = order(9, 0x99, Side::Buy, 10, 600_000);
        let maker = order(1, 0xA1, Side::Sell, 10, 600_000);
        let taker = validated(&taker_order, taker_order.maker_amount, U256::from(50 * SHARE));
        let makers = vec![validated(&maker, shares(10), shares(12))];
        let plan = plan(&taker_order, taker_order.maker_amount, &[(&maker, 10 * SHARE)], 6 * SHARE);
        let (orders, assets) = reservations(&plan, &taker, &makers, collateral(0)).unwrap();
        assert_eq!(orders.len(), 2);
        assert_eq!((orders[0].order_id, orders[0].amount), (taker_order.id, U256::from(6 * SHARE)));
        assert_eq!((orders[0].slack, orders[0].available), (U256::ZERO, taker_order.maker_amount));
        assert_eq!((orders[1].order_id, orders[1].amount), (maker.id, shares(10)));
        assert_eq!((orders[1].slack, orders[1].available), (U256::ZERO, shares(10)));
        // Slack rides on the taker's reservation only, in the taker's asset.
        let (slacked, _) = reservations(&plan, &taker, &makers, collateral(500_000)).unwrap();
        assert_eq!((slacked[0].slack, slacked[1].slack), (U256::from(500_000), U256::ZERO));
        assert!(matches!(
            reservations(&plan, &taker, &makers, positions(1)),
            Err(BookError::Exchange(ExchangeError::InvalidPlan))
        ));
        assert_eq!(
            (assets[0].owner, assets[0].token, assets[0].token_id),
            (taker_order.maker, TOKEN, None)
        );
        assert_eq!(assets[0].available, U256::from(50 * SHARE));
        assert_eq!(
            (assets[1].owner, assets[1].token, assets[1].token_id),
            (maker.maker, POSITIONS, Some(maker.token_id))
        );
        assert_eq!(assets[1].available, shares(12));
        assert!(matches!(
            reservations(&plan, &taker, &[], collateral(0)),
            Err(BookError::Exchange(ExchangeError::InvalidPlan))
        ));
        assert_eq!(projection(&taker, offering(1)).remaining, U256::from(1));
        assert_eq!(stored_projection(&stored(&maker, OrderStatus::Live, U256::ZERO).record), maker);
    }
}
