use std::collections::{BTreeMap, HashSet};

use alloy_primitives::{B256, U256};

use crate::Error;
use book_types::{
    Collateral, MakerFill, MatchKind, Plan, RestingOrder, SHARE, Shares, Side, TakerFill,
};

/// Quotes one condition's prevalidated liquidity in seeded arrival order.
/// Each quote builds a disposable price-time ladder and leaves the supplied amounts unchanged.
#[derive(Clone, Debug)]
pub struct Engine {
    condition: U256,
    /// Seeded liquidity in arrival order; the index into this vector is the time priority.
    orders: Vec<RestingOrder>,
    /// Admitted order hashes, for O(1) duplicate detection.
    ids: HashSet<B256>,
}

/// One maker eligible to trade against a given taker, keyed into the ladder by effective price.
struct Candidate<'a> {
    maker: &'a RestingOrder,
    kind: MatchKind,
    /// Maker asset per whole share: the maker's price for a buy, [`SHARE`] for a sell.
    maker_unit: u64,
    /// Whole units the maker can still supply. Dust below one unit is never filled.
    lots: U256,
}

impl Engine {
    /// Create an empty quote adapter for a 31-byte condition.
    pub fn new(condition: U256) -> Result<Self, Error> {
        if condition >> 248 != U256::ZERO {
            return Err(Error::InvalidOrder("condition must fit 31 bytes"));
        }
        Ok(Self { condition, orders: Vec::new(), ids: HashSet::new() })
    }

    /// Seed prevalidated maker liquidity. This does not automatically cross incoming orders.
    pub fn rest(&mut self, order: RestingOrder) -> Result<(), Error> {
        self.validate_new(&order)?;
        self.ids.insert(order.order.id);
        self.orders.push(order);
        Ok(())
    }

    fn validate_new(&self, order: &RestingOrder) -> Result<u64, Error> {
        let price = validate(order, self.condition)?;
        if order.remaining == U256::ZERO {
            return Err(Error::InvalidOrder("remaining amount must be positive"));
        }
        if self.ids.contains(&order.order.id) {
            return Err(Error::DuplicateOrder);
        }
        Ok(price)
    }

    /// Propose fills without reserving liquidity or changing seeded amounts and priority.
    /// The caller owns validation freshness, durable reservations, and settlement.
    ///
    /// Makers are swept in price-time order: best effective price for the taker first, and
    /// FIFO by arrival within a price level. The sweep is deterministic for identical inputs.
    pub fn prepare(&self, taker: RestingOrder) -> Result<Option<Plan>, Error> {
        self.prepare_bounded(taker, usize::MAX)
    }

    /// [`Self::prepare`] with at most `max_makers` maker fills. The sweep is the same
    /// price-time walk and stops after the `max_makers`-th maker, so the plan is a prefix of
    /// the unbounded plan: the makers kept are the best-priced, earliest-arrived ones, and the
    /// taker's remainder beyond them stays unfilled. A bound of zero matches nothing.
    pub fn prepare_bounded(
        &self,
        taker: RestingOrder,
        max_makers: usize,
    ) -> Result<Option<Plan>, Error> {
        let taker_price = self.validate_new(&taker)?;

        // Effective price -> eligible makers in arrival order. `BTreeMap` keeps the price walk
        // sorted and the per-level `Vec` keeps FIFO, so nothing depends on hash iteration order.
        let mut ladder = BTreeMap::<u64, Vec<Candidate<'_>>>::new();
        for maker in &self.orders {
            if maker.order.maker == taker.order.maker {
                continue;
            }
            let kind = if maker.order.side != taker.order.side {
                if maker.order.token_id != taker.order.token_id {
                    continue;
                }
                MatchKind::Complementary
            } else {
                if maker.order.token_id == taker.order.token_id {
                    continue;
                }
                match taker.order.side {
                    Side::Buy => MatchKind::Mint,
                    Side::Sell => MatchKind::Merge,
                }
            };
            let price = validate(maker, self.condition)?;
            let effective = if kind == MatchKind::Complementary { price } else { SHARE - price };
            let maker_unit = match maker.order.side {
                Side::Buy => price,
                Side::Sell => SHARE,
            };
            // A maker is only ever filled in whole units (see the sweep below), so remaining
            // dust below one unit contributes nothing and the maker is skipped entirely.
            let lots = maker.remaining / U256::from(maker_unit);
            if lots.is_zero() {
                continue;
            }
            ladder.entry(effective).or_default().push(Candidate { maker, kind, maker_unit, lots });
        }

        // Only crossing levels, best for the taker first: a buyer walks ascending prices up to
        // its limit, a seller walks descending prices down to its limit.
        let levels: Vec<(&u64, &Vec<Candidate<'_>>)> = match taker.order.side {
            Side::Buy => ladder.range(..=taker_price).collect(),
            Side::Sell => ladder.range(taker_price..).rev().collect(),
        };

        let side = taker.order.side;
        let mut makers = Vec::new();
        // What the taker has paid and received so far, in the assets its side gives and
        // wants; a fill of the other side cannot be added to it.
        let mut total = TakerFill::zero(side);
        let mut remaining = taker.available();
        'sweep: for (effective, level) in levels {
            // Taker asset spent per whole share at this level: the effective price in collateral
            // for a buyer, one share for a seller.
            let unit = U256::from(match side {
                Side::Buy => *effective,
                Side::Sell => SHARE,
            });
            for candidate in level {
                // The maker bound truncates the walk in price-time order; everything past it
                // is the taker's unfilled remainder.
                if makers.len() >= max_makers {
                    break 'sweep;
                }
                // Price improvement may buy more lots than the original target quantity, but a
                // buyer can never overspend: a level is only entered while a whole share is
                // still affordable, and every later level costs at least as much per share.
                let affordable = remaining.raw() / unit;
                if affordable.is_zero() {
                    break 'sweep;
                }
                let maker = candidate.maker;
                // Fills are whole multiples of `maker_unit`. Validation guarantees
                // `maker_amount = price * lots` and `taker_amount = SHARE * lots` (or the
                // reverse for a sell), so for a whole-unit fill the Exchange's integer
                // `_calculateTakingAmount` below divides exactly and cannot round against
                // either party. Any remainder below one unit is left unfilled.
                let lots = candidate.lots.min(affordable);
                let fill =
                    lots.checked_mul(U256::from(candidate.maker_unit)).ok_or(Error::Arithmetic)?;
                // Mirror Exchange._calculateTakingAmount and the SDK's contribution().
                let taking = fill.checked_mul(maker.order.taker_amount).ok_or(Error::Arithmetic)?
                    / maker.order.maker_amount;
                let fills = taker_fill(side, candidate.kind, fill, taking)?;
                remaining = remaining.checked_sub(fills.paid()).ok_or(Error::Arithmetic)?;
                total = total.checked_add(fills).ok_or(Error::Arithmetic)?;
                makers.push(MakerFill {
                    order_id: maker.order.id,
                    maker: maker.order.maker,
                    kind: candidate.kind,
                    maker_fill_amount: fill,
                    maker_fee_amount: U256::ZERO,
                });
            }
        }
        if makers.is_empty() {
            return Ok(None);
        }
        Ok(Some(Plan {
            taker,
            makers,
            taker_fill_amount: total.paid().raw(),
            taker_receive_amount: total.received().raw(),
            taker_fee_amount: U256::ZERO,
        }))
    }
}

/// What the taker pays and receives for one maker fill, in the assets of its `side`. `fill`
/// is the maker asset spent and `taking` the maker's taking amount for it, both raw.
///
/// A complementary match swaps the two directly. A mint pairs two buyers: the maker's
/// `taking` is the shares minted, one collateral each, of which the maker contributes `fill`
/// and the taker the rest. A merge pairs two sellers: the taker gives as many shares as the
/// maker's `fill`, the pairs release one collateral each, and the maker takes `taking` of it.
/// A mint or merge fill is a buy or sell respectively whatever `side` says; adding it to a
/// total of the other side fails, so an inconsistent kind is caught as [`Error::Arithmetic`].
fn taker_fill(side: Side, kind: MatchKind, fill: U256, taking: U256) -> Result<TakerFill, Error> {
    Ok(match kind {
        MatchKind::Complementary => TakerFill::from_raw(side, taking, fill),
        MatchKind::Mint => {
            let minted = Shares(taking);
            let paid =
                minted.pair_collateral().checked_sub(Collateral(fill)).ok_or(Error::Arithmetic)?;
            TakerFill::Buy { paid, received: minted }
        }
        MatchKind::Merge => {
            let merged = Shares(fill);
            let received = merged
                .pair_collateral()
                .checked_sub(Collateral(taking))
                .ok_or(Error::Arithmetic)?;
            TakerFill::Sell { paid: merged, received }
        }
    })
}

/// Admit only exact whole-share quotes. No rounding of arbitrary signed ratios is allowed.
fn validate(resting: &RestingOrder, condition: U256) -> Result<u64, Error> {
    let order = &resting.order;
    if order.token_id & U256::from(255) > U256::from(1) {
        return Err(Error::InvalidOrder("position outcome byte must be 0 or 1"));
    }
    if order.token_id >> 8 != condition {
        return Err(Error::WrongCondition);
    }
    if resting.remaining > order.maker_amount {
        return Err(Error::InvalidOrder("remaining exceeds maker amount"));
    }
    let (shares, collateral) = match order.side {
        Side::Buy => (order.taker_amount, order.maker_amount),
        Side::Sell => (order.maker_amount, order.taker_amount),
    };
    let scale = U256::from(SHARE);
    if shares == U256::ZERO || shares % scale != U256::ZERO {
        return Err(Error::InvalidOrder("size must be a positive whole-share multiple"));
    }
    let lots = shares / scale;
    u64::try_from(lots).map_err(|_| Error::InvalidOrder("size exceeds u64 lots"))?;
    if collateral % lots != U256::ZERO {
        return Err(Error::InvalidOrder("price must be exact in six-decimal ticks"));
    }
    let price =
        u64::try_from(collateral / lots).map_err(|_| Error::InvalidOrder("price out of range"))?;
    if price == 0 || price >= SHARE {
        return Err(Error::InvalidOrder("price must be strictly between zero and one"));
    }
    Ok(price)
}
