//! Per-condition summary folds: the best quotes on the YES axis over live orders, and the
//! last price, window-opening price, taker volume, and hourly trend over confirmed trades,
//! walked newest first so the walk stops at the first trade at or before the window.

use alloy::primitives::U256;
use book_types::{SHARE, Side};

use super::candles::{Candles, Fill};
use crate::{storage::StoredOrder, types::rpc::SUMMARY_WINDOW};

/// Hourly candle width of a summary's trend.
const TREND_WIDTH: u64 = 3_600;
/// Most hourly candles the window can touch: a partial hour at each end.
const TREND_LIMIT: usize = (SUMMARY_WINDOW / TREND_WIDTH) as usize + 1;

/// Best `(bid, ask)` on the YES axis over `orders`, pricing each order the way
/// [`super::BookService::depth`] does and folding the complementary outcome the way the
/// engine matches it: a NO order takes the opposite YES side at `SHARE` minus its price.
pub(super) fn quotes(orders: &[StoredOrder]) -> (Option<U256>, Option<U256>) {
    let share = U256::from(SHARE);
    let mut bid: Option<U256> = None;
    let mut ask: Option<U256> = None;
    for stored in orders {
        let order = &stored.record.order;
        if stored.remaining().is_zero()
            || order.maker_amount.is_zero()
            || order.taker_amount.is_zero()
        {
            continue;
        }
        // Collateral per share, as `depth` prices a bid (`Buy`) or an ask (`Sell`).
        let price = match order.side {
            Side::Buy => order
                .maker_amount
                .checked_mul(share)
                .and_then(|scaled| scaled.checked_div(order.taker_amount)),
            Side::Sell => order
                .taker_amount
                .checked_mul(share)
                .and_then(|scaled| scaled.checked_div(order.maker_amount)),
        };
        let Some(price) = price else { continue };
        let (buys, price) = match (order.token_id.to_be_bytes::<32>()[31], order.side) {
            (0, Side::Buy) => (true, price),
            (0, Side::Sell) => (false, price),
            (1, Side::Buy) => (false, share.saturating_sub(price)),
            (1, Side::Sell) => (true, share.saturating_sub(price)),
            _ => continue,
        };
        if buys {
            if bid.is_none_or(|best| price > best) {
                bid = Some(price);
            }
        } else if ask.is_none_or(|best| price < best) {
            ask = Some(price);
        }
    }
    (bid, ask)
}

/// What a summary reads off one condition's confirmed trades.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct TradeSummary {
    /// YES price of the latest confirmed trade, inside the window or not.
    pub last: Option<U256>,
    /// YES price of the latest trade confirmed at or before the window opened.
    pub previous: Option<U256>,
    /// Closes of the hourly candles inside the window, oldest first.
    pub trend: Vec<U256>,
    /// Taker collateral confirmed inside the window.
    pub volume: U256,
}

/// Folds one condition's confirmed trades, newest first, into a [`TradeSummary`] whose
/// window opens at `cutoff`.
#[derive(Debug)]
pub(super) struct Trades {
    cutoff: u64,
    last: Option<U256>,
    previous: Option<U256>,
    volume: U256,
    candles: Candles,
}

impl Trades {
    /// A fold over the window `(cutoff, now]`.
    pub(super) fn new(cutoff: u64) -> Self {
        Self {
            cutoff,
            last: None,
            previous: None,
            volume: U256::ZERO,
            candles: Candles::new(TREND_WIDTH, None, TREND_LIMIT),
        }
    }

    /// Fold the next older fill. `false` once a trade at or before `cutoff` answered
    /// `previous`: nothing older can change the summary.
    pub(super) fn push(&mut self, fill: Fill) -> bool {
        let Some(price) = fill.price() else { return true };
        if self.last.is_none() {
            self.last = Some(price);
        }
        if fill.timestamp > self.cutoff {
            self.volume = self.volume.saturating_add(fill.collateral);
            self.candles.push(fill);
            true
        } else {
            self.previous = Some(price);
            false
        }
    }

    /// The summary of the fills folded so far.
    pub(super) fn finish(self) -> TradeSummary {
        TradeSummary {
            last: self.last,
            previous: self.previous,
            trend: self.candles.finish().into_iter().map(|candle| candle.close).collect(),
            volume: self.volume,
        }
    }
}

#[cfg(test)]
mod tests {
    use alloy::primitives::{Address, B256, Bytes, FixedBytes};
    use book_types::{ConditionId, SignatureType, SignedOrder};

    use super::*;
    use crate::{
        storage::{OrderRecord, StoredOrder},
        types::rpc::{OrderStatus, OrderType},
    };

    fn fill(timestamp: u64, collateral: u64, shares: u64, no: bool) -> Fill {
        Fill { timestamp, collateral: U256::from(collateral), shares: U256::from(shares), no }
    }

    /// Fold `fills`, given oldest first, from the newest, as `scan_confirmed` visits them.
    fn fold(fills: &[Fill], cutoff: u64) -> TradeSummary {
        let mut trades = Trades::new(cutoff);
        for fill in fills.iter().rev() {
            if !trades.push(*fill) {
                break;
            }
        }
        trades.finish()
    }

    fn prices(values: &[u64]) -> Vec<U256> {
        values.iter().copied().map(U256::from).collect()
    }

    #[test]
    fn window_splits_last_previous_volume_and_trend() {
        // Cutoff 10_000. One older trade at 0.45, then 0.48 and 0.52 inside the window in
        // different hours.
        let fills = [
            fill(9_000, 4_500_000, 10_000_000, false),
            fill(10_500, 2_400_000, 5_000_000, false),
            fill(14_200, 5_200_000, 10_000_000, false),
        ];
        assert_eq!(
            fold(&fills, 10_000),
            TradeSummary {
                last: Some(U256::from(520_000)),
                previous: Some(U256::from(450_000)),
                trend: prices(&[480_000, 520_000]),
                volume: U256::from(7_600_000),
            }
        );
    }

    #[test]
    fn a_trade_at_the_cutoff_is_previous_not_volume() {
        let fills = [fill(10_000, 4_500_000, 10_000_000, false)];
        assert_eq!(
            fold(&fills, 10_000),
            TradeSummary {
                last: Some(U256::from(450_000)),
                previous: Some(U256::from(450_000)),
                trend: Vec::new(),
                volume: U256::ZERO,
            }
        );
    }

    #[test]
    fn a_condition_without_trades_is_quiet() {
        assert_eq!(
            fold(&[], 10_000),
            TradeSummary { last: None, previous: None, trend: Vec::new(), volume: U256::ZERO }
        );
    }

    #[test]
    fn an_idle_condition_reports_its_stale_last_as_previous_too() {
        // The only trade is older than the window: `last` and `previous` agree and the
        // 24h change is zero.
        let fills = [fill(1_000, 6_000_000, 10_000_000, true)];
        assert_eq!(
            fold(&fills, 10_000),
            TradeSummary {
                last: Some(U256::from(400_000)),
                previous: Some(U256::from(400_000)),
                trend: Vec::new(),
                volume: U256::ZERO,
            }
        );
    }

    /// A live order of `size` share base units at `price` micro-collateral per share on
    /// `outcome`, nothing settled or pending.
    fn stored(side: Side, outcome: u8, size: u64, price: u64) -> StoredOrder {
        let size = U256::from(size);
        let collateral = size * U256::from(price) / U256::from(SHARE);
        let (maker_amount, taker_amount) = match side {
            Side::Buy => (collateral, size),
            Side::Sell => (size, collateral),
        };
        StoredOrder {
            sequence: 1,
            settled_amount: U256::ZERO,
            pending_amount: U256::ZERO,
            slack_amount: U256::ZERO,
            pending_slack: U256::ZERO,
            status: OrderStatus::Live,
            record: OrderRecord {
                id: B256::repeat_byte(1),
                condition: ConditionId(FixedBytes::ZERO),
                order: SignedOrder {
                    salt: U256::ZERO,
                    maker: Address::repeat_byte(2),
                    signer: Address::repeat_byte(2),
                    token_id: U256::from(outcome),
                    maker_amount,
                    taker_amount,
                    side,
                    signature_type: SignatureType::Eoa,
                    timestamp: U256::ZERO,
                    metadata: B256::ZERO,
                    builder: B256::ZERO,
                    signature: Bytes::new(),
                },
                validation_block: B256::ZERO,
                remaining_at_validation: maker_amount,
                order_type: OrderType::Gtc,
                received_at: 0,
                expiration: None,
            },
        }
    }

    #[test]
    fn quotes_fold_no_orders_to_the_yes_axis_at_the_complement() {
        // YES bid 0.49, YES ask 0.52, NO bid 0.46 (a YES ask at 0.54), NO ask 0.47 (a YES
        // bid at 0.53): the folded book is 0.53 bid, 0.52 ask.
        let orders = [
            stored(Side::Buy, 0, 1_000_000, 490_000),
            stored(Side::Sell, 0, 1_000_000, 520_000),
            stored(Side::Buy, 1, 1_000_000, 460_000),
            stored(Side::Sell, 1, 1_000_000, 470_000),
        ];
        assert_eq!(quotes(&orders), (Some(U256::from(530_000)), Some(U256::from(520_000))));
    }

    #[test]
    fn quotes_skip_exhausted_and_malformed_orders() {
        let mut exhausted = stored(Side::Buy, 0, 1_000_000, 490_000);
        exhausted.settled_amount = exhausted.record.order.maker_amount;
        let zero = stored(Side::Sell, 0, 0, 500_000);
        assert_eq!(quotes(&[exhausted, zero]), (None, None));
    }
}
