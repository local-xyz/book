//! Candle aggregation over confirmed trades, newest first.
//!
//! Mirrors the TS book's `Engine.candles`: a trade falls in the interval its confirmation
//! time opens, its price is what the taker paid or received per share (the complement for a
//! trade on NO), and an interval without a trade has no candle. The fold walks trades from
//! the most recent so a read stops once it has `limit` candles.

use alloy::primitives::U256;
use book_types::{SHARE, Side};

use crate::{storage::SettlementRecord, types::rpc::Candle};

/// One confirmed trade as a candle sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Fill {
    /// Confirmation time in Unix seconds.
    pub timestamp: u64,
    /// Collateral the taker paid (`buy`) or received (`sell`).
    pub collateral: U256,
    /// Shares the taker bought or sold.
    pub shares: U256,
    /// Whether the taker traded the NO outcome.
    pub no: bool,
}

impl Fill {
    /// The taker's side of `record`'s plan, confirmed at `timestamp`.
    pub(super) fn from_record(timestamp: u64, record: &SettlementRecord) -> Self {
        let plan = &record.plan;
        let (collateral, shares) = match plan.taker.order.side {
            Side::Buy => (plan.taker_fill_amount, plan.taker_receive_amount),
            Side::Sell => (plan.taker_receive_amount, plan.taker_fill_amount),
        };
        let no = plan.taker.order.token_id.to_be_bytes::<32>()[31] == 1;
        Self { timestamp, collateral, shares, no }
    }

    /// YES price per share in six-decimal units, rounded to the nearest unit; `None` when
    /// no shares moved.
    pub(super) fn price(&self) -> Option<U256> {
        let scale = U256::from(SHARE);
        let half = self.shares / U256::from(2);
        let paid =
            self.collateral.saturating_mul(scale).saturating_add(half).checked_div(self.shares)?;
        Some(if self.no { scale.saturating_sub(paid) } else { paid })
    }
}

/// Candles of one width, accumulated from the newest trade backwards.
#[derive(Debug)]
pub(super) struct Candles {
    width: u64,
    before: Option<u64>,
    limit: usize,
    /// Newest candle first.
    found: Vec<Candle>,
}

impl Candles {
    /// Up to `limit` candles of `width` seconds that open before `before`.
    pub(super) fn new(width: u64, before: Option<u64>, limit: usize) -> Self {
        Self { width, before, limit, found: Vec::new() }
    }

    /// Exclusive upper bound on confirmation times that can fall in a candle opening before
    /// `before`: the next interval boundary at or after it.
    pub(super) fn until(&self) -> Option<u64> {
        self.before.map(|before| before.div_ceil(self.width).saturating_mul(self.width))
    }

    /// Fold the next older fill. `false` once `limit` candles are complete and `fill`
    /// opens another, older one: nothing older can change the result.
    pub(super) fn push(&mut self, fill: Fill) -> bool {
        let timestamp = fill.timestamp - fill.timestamp % self.width;
        if self.before.is_some_and(|before| timestamp >= before) {
            return true;
        }
        let Some(price) = fill.price() else { return true };
        let full = self.found.len() == self.limit;
        match self.found.last_mut() {
            Some(candle) if candle.timestamp == timestamp => {
                candle.open = price;
                candle.high = candle.high.max(price);
                candle.low = candle.low.min(price);
                candle.collateral = candle.collateral.saturating_add(fill.collateral);
                candle.shares = candle.shares.saturating_add(fill.shares);
            }
            _ if full => return false,
            _ => self.found.push(Candle {
                close: price,
                collateral: fill.collateral,
                high: price,
                low: price,
                open: price,
                shares: fill.shares,
                timestamp,
            }),
        }
        true
    }

    /// The candles, oldest first.
    pub(super) fn finish(mut self) -> Vec<Candle> {
        self.found.reverse();
        self.found
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fill(timestamp: u64, collateral: u64, shares: u64, no: bool) -> Fill {
        Fill { timestamp, collateral: U256::from(collateral), shares: U256::from(shares), no }
    }

    fn candle(timestamp: u64, prices: [u64; 4], collateral: u64, shares: u64) -> Candle {
        let [open, high, low, close] = prices.map(U256::from);
        Candle {
            close,
            collateral: U256::from(collateral),
            high,
            low,
            open,
            shares: U256::from(shares),
            timestamp,
        }
    }

    /// Fold `fills`, given oldest first as the TS book sorts them, from the newest.
    fn fold(fills: &[Fill], width: u64, before: Option<u64>, limit: usize) -> Vec<Candle> {
        let mut candles = Candles::new(width, before, limit);
        for fill in fills.iter().rev() {
            if !candles.push(*fill) {
                break;
            }
        }
        candles.finish()
    }

    #[test]
    fn trades_fold_into_interval_candles_oldest_first() {
        // The golden fixture's candle: two YES buys in the minute opening at 1699999980,
        // 5 shares at 0.48 then 10 at 0.52.
        let fills = [
            fill(1_699_999_990, 2_400_000, 5_000_000, false),
            fill(1_700_000_000, 5_200_000, 10_000_000, false),
        ];
        assert_eq!(
            fold(&fills, 60, Some(1_700_003_600), 180),
            [candle(1_699_999_980, [480_000, 520_000, 480_000, 520_000], 7_600_000, 15_000_000)]
        );
    }

    #[test]
    fn no_trades_price_at_the_complement_and_round_to_the_nearest_unit() {
        // 3 NO shares for 0.749999: 249_999.67 per share rounds to 250_000 paid, so YES is
        // 750_000. Then 3 base units of YES for 1: 333_333.33 rounds to 333_333.
        let fills = [fill(120, 749_999, 3_000_000, true), fill(130, 1, 3, false)];
        assert_eq!(
            fold(&fills, 60, None, 10),
            [candle(120, [750_000, 750_000, 333_333, 333_333], 750_000, 3_000_003)]
        );
    }

    #[test]
    fn empty_intervals_and_zero_share_trades_have_no_candle() {
        let fills =
            [fill(0, 1, 0, false), fill(59, 500_000, 1_000_000, false), fill(300, 1, 1, false)];
        assert_eq!(
            fold(&fills, 60, None, 10),
            [candle(0, [500_000; 4], 500_000, 1_000_000), candle(300, [1_000_000; 4], 1, 1),]
        );
    }

    #[test]
    fn before_excludes_candles_opening_at_or_after_it() {
        let fills = [fill(10, 1, 2, false), fill(70, 1, 4, false), fill(130, 1, 1, false)];
        let opens = |before| {
            fold(&fills, 60, Some(before), 10)
                .iter()
                .map(|candle| candle.timestamp)
                .collect::<Vec<_>>()
        };
        assert_eq!(opens(120), [0, 60]);
        assert_eq!(opens(121), [0, 60, 120]);
        assert_eq!(opens(60), [0]);
        assert_eq!(opens(0), Vec::<u64>::new());
        let candles = Candles::new(60, Some(121), 10);
        assert_eq!(candles.until(), Some(180));
        assert_eq!(Candles::new(60, Some(120), 10).until(), Some(120));
        assert_eq!(Candles::new(60, None, 10).until(), None);
    }

    #[test]
    fn limit_keeps_the_latest_candles_and_stops_the_walk() {
        let fills = [
            fill(0, 1, 1, false),
            fill(60, 1, 2, false),
            fill(120, 1, 4, false),
            fill(125, 1, 5, false),
        ];
        let latest = fold(&fills, 60, None, 2);
        assert_eq!(latest.iter().map(|candle| candle.timestamp).collect::<Vec<_>>(), [60, 120]);
        assert_eq!(latest[1].shares, U256::from(9));
        let mut candles = Candles::new(60, None, 1);
        assert!(candles.push(fills[3]));
        assert!(candles.push(fills[2]));
        assert!(!candles.push(fills[1]));
    }
}
