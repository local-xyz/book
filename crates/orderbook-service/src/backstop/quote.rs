//! Pricing arithmetic for the backstop: integer, six decimals, no I/O.
//!
//! Units follow the pool. `SHARE` (`1_000_000`) is one share and also one unit of collateral;
//! a [`Price`] is collateral per share in the same six decimals. A quoted trade is a
//! [`TakerFill`]: for a buy the input is collateral and the output shares, for a sell the
//! reverse, so an output is only ever compared with a limit through the [`Price`] bridge.
//! Every function is total: an overflow or a degenerate limit declines.

use alloy::primitives::U256;
use book_types::{Amount, Price, Shares, TakerFill, Unit};

/// Basis points in one.
const BPS: u64 = 10_000;

/// Cap the book's residual at the policy's `maxAmount`, a bound on the input in whichever
/// asset it is. `None` when nothing is routable: the residual was zero or the cap is zero.
pub fn cap(residual: Amount, max_amount: U256) -> Option<Amount> {
    let amount = residual.min_raw(max_amount);
    (!amount.is_zero()).then_some(amount)
}

/// Whether the quoted trade is no worse than `limit` on average.
///
/// Buy (collateral paid, shares received): the shares the limit requires for the collateral,
/// `ceil(paid · SHARE / limit)`, are received, so the average price paid is at most the
/// limit. Sell (shares paid, collateral received): the collateral the limit requires for the
/// shares, `ceil(paid · limit / SHARE)`, is received, so the average price received is at
/// least the limit. A zero limit accepts no buy and every sell.
pub fn accepts(trade: TakerFill, limit: Price) -> bool {
    match trade {
        TakerFill::Buy { paid, received } => {
            limit.shares_for(paid).is_some_and(|required| required <= received)
        }
        TakerFill::Sell { paid, received } => {
            limit.collateral_for(paid).is_some_and(|required| required <= received)
        }
    }
}

/// Permit output floor, in the asset the trade receives: the stricter of the limit-implied
/// floor and the accepted slippage below the quoted output.
///
/// Buy: `max(ceil(paid · SHARE / limit), ceil(received · (10000 − bps) / 10000))`.
/// Sell: `max(ceil(paid · limit / SHARE), ceil(received · (10000 − bps) / 10000))`.
///
/// `None` when the floor is zero (the policy rejects a zero minimum), exceeds the quoted
/// output (the limit test already failed), the limit is zero, or `slippage_bps` exceeds
/// 100%.
pub fn minimum(trade: TakerFill, limit: Price, slippage_bps: u16) -> Option<Amount> {
    match trade {
        TakerFill::Buy { paid, received } => {
            floor(limit.shares_for(paid)?, received, slippage_bps).map(Amount::Shares)
        }
        TakerFill::Sell { paid, received } => {
            floor(limit.collateral_for(paid)?, received, slippage_bps).map(Amount::Collateral)
        }
    }
}

/// The stricter of `by_limit` and the slippage floor below `output`, when positive and at
/// most `output`.
fn floor<T: Unit>(by_limit: T, output: T, slippage_bps: u16) -> Option<T> {
    let retained = BPS.checked_sub(u64::from(slippage_bps))?;
    let by_slippage =
        T::from_raw(output.raw().checked_mul(U256::from(retained))?.div_ceil(U256::from(BPS)));
    let floor = by_limit.max(by_slippage);
    (!floor.is_zero() && floor <= output).then_some(floor)
}

/// Collateral per share, rounded up, for a buy of exactly one share's worth of collateral
/// that returns `shares_out` shares: `ceil(SHARE · SHARE / shares_out)`. `None` for a zero
/// output, which the pool reports as a revert anyway.
pub fn marginal_ask(shares_out: Shares) -> Option<Price> {
    if shares_out.is_zero() {
        return None;
    }
    let share = U256::from(book_types::SHARE);
    Some(Price(share.checked_mul(share)?.div_ceil(shares_out.raw())))
}

#[cfg(test)]
mod tests {
    use book_types::{Collateral, SHARE, Side};

    use super::*;

    fn u(value: u64) -> U256 {
        U256::from(value)
    }

    fn collateral(value: u64) -> Amount {
        Amount::Collateral(Collateral(u(value)))
    }

    fn shares(value: u64) -> Amount {
        Amount::Shares(Shares(u(value)))
    }

    /// A buy of `paid` collateral quoted `received` shares.
    fn buy(paid: U256, received: U256) -> TakerFill {
        TakerFill::from_raw(Side::Buy, paid, received)
    }

    /// A sell of `paid` shares quoted `received` collateral.
    fn sell(paid: U256, received: U256) -> TakerFill {
        TakerFill::from_raw(Side::Sell, paid, received)
    }

    #[test]
    fn cap_takes_the_smaller_amount_and_declines_zero() {
        assert_eq!(cap(collateral(5_000_000), u(1_000_000_000_000)), Some(collateral(5_000_000)));
        assert_eq!(cap(collateral(5_000_000), u(3_000_000)), Some(collateral(3_000_000)));
        assert_eq!(cap(shares(5_000_000), u(3_000_000)), Some(shares(3_000_000)));
        assert_eq!(cap(collateral(0), u(3_000_000)), None);
        assert_eq!(cap(collateral(5_000_000), U256::ZERO), None);
    }

    #[test]
    fn buy_accepts_an_average_price_at_or_below_the_limit() {
        // Spend 6 collateral at a 0.60 limit: at least 10 shares must come back.
        let amount = u(6 * SHARE);
        let limit = Price(u(600_000));
        assert!(accepts(buy(amount, u(10 * SHARE)), limit));
        assert!(accepts(buy(amount, u(10 * SHARE + 1)), limit));
        assert!(!accepts(buy(amount, u(10 * SHARE - 1)), limit));
        // Sub-share collateral residuals are fine for the pool.
        assert!(accepts(buy(u(300_000), u(500_000)), limit));
        assert!(!accepts(buy(u(300_000), u(499_999)), limit));
        assert!(!accepts(buy(amount, u(10 * SHARE)), Price::ZERO));
        assert!(!accepts(buy(U256::MAX, u(1)), limit));
    }

    #[test]
    fn sell_accepts_an_average_price_at_or_above_the_limit() {
        // Sell 7 shares at a 0.40 limit: at least 2.8 collateral must come back.
        let amount = u(7 * SHARE);
        let limit = Price(u(400_000));
        assert!(accepts(sell(amount, u(2_800_000)), limit));
        assert!(accepts(sell(amount, u(2_800_001)), limit));
        assert!(!accepts(sell(amount, u(2_799_999)), limit));
        // A zero limit accepts anything, including zero (the pool refuses zero output).
        assert!(accepts(sell(amount, U256::ZERO), Price::ZERO));
        assert!(!accepts(sell(U256::MAX, u(1)), limit));
    }

    #[test]
    fn buy_minimum_is_the_stricter_of_limit_and_slippage() {
        let amount = u(6 * SHARE);
        let limit = Price(u(600_000));
        // Quote is exactly at the limit: the limit floor (10 shares) binds over 1% slippage.
        assert_eq!(minimum(buy(amount, u(10 * SHARE)), limit, 100), Some(shares(10 * SHARE)));
        // Price improvement: 12 shares quoted, 1% slippage floor 11.88 beats the limit floor.
        assert_eq!(minimum(buy(amount, u(12 * SHARE)), limit, 100), Some(shares(11_880_000)));
        // Slight improvement: the 1% slippage floor (9.9495) is below the limit floor, so the
        // limit still protects.
        assert_eq!(minimum(buy(amount, u(10_050_000)), limit, 100), Some(shares(10 * SHARE)));
        assert_eq!(minimum(buy(amount, u(10_500_000)), limit, 100), Some(shares(10_395_000)));
        // Zero slippage pins the minimum to the quote.
        assert_eq!(minimum(buy(amount, u(12 * SHARE)), limit, 0), Some(shares(12 * SHARE)));
        // Rounding is up: 7 collateral at 0.6 needs ceil(11.666…) = 11_666_667 shares, which
        // the 1% slippage floor of a 12 share quote (11.88) still beats.
        assert_eq!(minimum(buy(u(7 * SHARE), u(12 * SHARE)), limit, 100), Some(shares(11_880_000)));
        assert_eq!(minimum(buy(u(7 * SHARE), u(11_700_000)), limit, 100), Some(shares(11_666_667)));
        // Floor above the quote: the limit test failed and no permit can be issued.
        assert_eq!(minimum(buy(amount, u(10 * SHARE - 1)), limit, 100), None);
        assert_eq!(minimum(buy(amount, u(10 * SHARE)), Price::ZERO, 100), None);
        assert_eq!(minimum(buy(amount, u(10 * SHARE)), limit, 10_001), None);
    }

    #[test]
    fn sell_minimum_is_the_stricter_of_limit_and_slippage() {
        let amount = u(7 * SHARE);
        let limit = Price(u(400_000));
        assert_eq!(minimum(sell(amount, u(2_800_000)), limit, 50), Some(collateral(2_800_000)));
        // 3 collateral quoted: 0.5% slippage floor 2.985 beats the limit floor 2.8.
        assert_eq!(minimum(sell(amount, u(3_000_000)), limit, 50), Some(collateral(2_985_000)));
        assert_eq!(minimum(sell(amount, u(2_810_000)), limit, 100), Some(collateral(2_800_000)));
        // Slippage rounding is up: 2_800_001 · 0.99 = 2_772_000.99 → 2_772_001, below the
        // limit floor, so the limit binds.
        assert_eq!(minimum(sell(amount, u(2_800_001)), limit, 100), Some(collateral(2_800_000)));
        // Limit rounding is up: 1 share at 0.333333 needs 333_333; 3 shares need 999_999.
        let third = Price(u(333_333));
        assert_eq!(minimum(sell(u(SHARE), u(400_000)), third, 100), Some(collateral(396_000)));
        assert_eq!(minimum(sell(u(SHARE + 1), u(400_000)), third, 100), Some(collateral(396_000)));
        assert_eq!(minimum(sell(u(SHARE + 1), u(333_334)), third, 0), Some(collateral(333_334)));
        assert_eq!(minimum(sell(amount, u(2_799_999)), limit, 100), None);
        // A zero quote yields a zero floor, which the policy rejects.
        assert_eq!(minimum(sell(amount, U256::ZERO), Price::ZERO, 100), None);
    }

    #[test]
    fn minimum_never_exceeds_the_quote_when_the_limit_accepts() {
        let limit = Price(u(600_000));
        for (side, amount) in [(Side::Buy, u(6 * SHARE)), (Side::Sell, u(10 * SHARE))] {
            for output in [u(10 * SHARE), u(10 * SHARE + 1), u(10 * SHARE + 999_999), u(20 * SHARE)]
            {
                let trade = TakerFill::from_raw(side, amount, output);
                if !accepts(trade, limit) {
                    continue;
                }
                for bps in [0u16, 1, 50, 100] {
                    let floor = minimum(trade, limit, bps)
                        .unwrap_or_else(|| panic!("{side:?} {output} {bps}"));
                    assert_eq!(floor.asset(), trade.received().asset());
                    assert!(floor.raw() <= output && !floor.is_zero(), "{side:?} {output} {bps}");
                }
            }
        }
    }

    #[test]
    fn marginal_ask_is_the_rounded_up_price_of_one_share() {
        // One collateral buys exactly two shares: 0.50 per share.
        assert_eq!(marginal_ask(Shares(u(2 * SHARE))), Some(Price(u(500_000))));
        // One collateral buys 1.5 shares: 0.666…67 per share, rounded up.
        assert_eq!(marginal_ask(Shares(u(1_500_000))), Some(Price(u(666_667))));
        // Fewer shares than collateral: a price above one (the pool quotes conservatively).
        assert_eq!(marginal_ask(Shares(u(999_999))), Some(Price(u(1_000_002))));
        assert_eq!(marginal_ask(Shares(u(SHARE))), Some(Price(u(SHARE))));
        assert_eq!(marginal_ask(Shares::ZERO), None);
    }
}
