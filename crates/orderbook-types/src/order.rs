use alloy_primitives::{Address, B256, U256};
use serde::{Deserialize, Serialize};

use crate::{Amount, Collateral, Shares};

/// One share in six-decimal collateral and position units.
pub const SHARE: u64 = 1_000_000;

/// The asset direction of an order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    /// Spend collateral to receive positions.
    Buy,
    /// Spend positions to receive collateral.
    Sell,
}

/// Matching projection of an already validated Exchange order, not a signed ABI struct.
/// Signatures and original signed fields remain the caller's responsibility.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Order {
    /// Full EIP-712 order hash supplied by the caller.
    pub id: B256,
    /// Account that supplies the maker asset.
    pub maker: Address,
    /// Position ID: a 31-byte condition followed by the outcome byte.
    pub token_id: U256,
    /// Direction of the exchange.
    pub side: Side,
    /// Original maximum maker asset amount, in base units: collateral for a buy, position
    /// units for a sell ([`Self::gives`]).
    pub maker_amount: U256,
    /// Original target taker asset amount, in base units: position units for a buy,
    /// collateral for a sell ([`Self::wants`]).
    pub taker_amount: U256,
}

impl Order {
    /// `maker_amount` in the asset this side gives.
    pub fn gives(&self) -> Amount {
        Amount::given(self.side, self.maker_amount)
    }

    /// `taker_amount` in the asset this side wants.
    pub fn wants(&self) -> Amount {
        Amount::wanted(self.side, self.taker_amount)
    }

    /// The shares `given` of this order's give asset stands for: a sell gives shares, so
    /// `given` as it is; a buy gives collateral, converted at the order's own ratio
    /// (`given · taker_amount / maker_amount`) and rounded down. The exact signed amounts
    /// are used rather than a rounded price, so the result matches the Exchange to the
    /// atom. `None` when `given` is in the other asset, for a buy without `maker_amount`,
    /// or on overflow.
    pub fn shares_in(&self, given: Amount) -> Option<Shares> {
        match (self.side, given) {
            (Side::Sell, Amount::Shares(shares)) => Some(shares),
            (Side::Buy, Amount::Collateral(collateral)) => collateral
                .raw()
                .checked_mul(self.taker_amount)?
                .checked_div(self.maker_amount)
                .map(Shares),
            _ => None,
        }
    }

    /// The give asset that funds `shares` at this order's limit: `shares` for a sell; for a
    /// buy, `shares · maker_amount / taker_amount` of collateral rounded up, so what is kept
    /// for them is never short. The inverse of [`Self::shares_in`] up to that rounding.
    /// `None` for a buy without `taker_amount` or on overflow.
    pub fn gives_for(&self, shares: Shares) -> Option<Amount> {
        match self.side {
            Side::Sell => Some(Amount::Shares(shares)),
            Side::Buy => {
                if self.taker_amount.is_zero() {
                    return None;
                }
                let scaled = shares.raw().checked_mul(self.maker_amount)?;
                Some(Amount::Collateral(Collateral(scaled.div_ceil(self.taker_amount))))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u(value: u64) -> U256 {
        U256::from(value)
    }

    /// `shares` of outcome 0 at `price` micro-collateral per share.
    fn order(side: Side, shares: u64, price: u64) -> Order {
        let (maker_amount, taker_amount) = match side {
            Side::Buy => (shares * price, shares * SHARE),
            Side::Sell => (shares * SHARE, shares * price),
        };
        Order {
            id: B256::ZERO,
            maker: Address::ZERO,
            token_id: U256::from(1u64 << 8),
            side,
            maker_amount: u(maker_amount),
            taker_amount: u(taker_amount),
        }
    }

    fn collateral(raw: u64) -> Amount {
        Amount::Collateral(Collateral(u(raw)))
    }

    #[test]
    fn shares_in_converts_a_buy_at_its_own_ratio_and_passes_a_sell_through() {
        // The TS operator's `Pool.remainderShares` example: 4.50 collateral at 0.90 is five
        // shares.
        let buy = order(Side::Buy, 10, 900_000);
        assert_eq!(buy.shares_in(collateral(4_500_000)), Some(Shares(u(5_000_000))));
        assert_eq!(buy.shares_in(buy.gives()), Some(Shares(u(10 * SHARE))));
        // Rounded down: 4.500001 still buys five shares and a fraction the engine cannot.
        assert_eq!(buy.shares_in(collateral(4_500_001)), Some(Shares(u(5_000_001))));
        assert_eq!(buy.shares_in(collateral(4_499_999)), Some(Shares(u(4_999_998))));
        assert_eq!(buy.shares_in(collateral(0)), Some(Shares::ZERO));
        let sell = order(Side::Sell, 10, 900_000);
        assert_eq!(sell.shares_in(Amount::Shares(Shares(u(7)))), Some(Shares(u(7))));
        // The other asset is not this order's give asset.
        assert_eq!(buy.shares_in(Amount::Shares(Shares(u(1)))), None);
        assert_eq!(sell.shares_in(collateral(1)), None);
        // Degenerate amounts never panic.
        let mut broken = buy.clone();
        broken.maker_amount = U256::ZERO;
        assert_eq!(broken.shares_in(collateral(1)), None);
        assert_eq!(buy.shares_in(Amount::Collateral(Collateral(U256::MAX))), None);
    }

    #[test]
    fn gives_for_rounds_a_buy_up_and_inverts_shares_in() {
        // The TS operator's `Pool.remainderFor` example: five shares at 0.90 keep 4.50.
        let buy = order(Side::Buy, 10, 900_000);
        assert_eq!(buy.gives_for(Shares(u(5_000_000))), Some(collateral(4_500_000)));
        // One atom of shares more rounds up to one more atom of collateral.
        assert_eq!(buy.gives_for(Shares(u(5_000_001))), Some(collateral(4_500_001)));
        assert_eq!(buy.gives_for(Shares::ZERO), Some(collateral(0)));
        // What a buy keeps for the shares its collateral stands for never exceeds that
        // collateral and still stands for exactly those shares.
        for raw in [1u64, 7, 4_499_999, 4_500_000, 4_500_001, 9_000_000] {
            let shares = buy.shares_in(collateral(raw)).unwrap();
            let kept = buy.gives_for(shares).unwrap();
            assert!(kept.raw() <= u(raw), "{raw}");
            assert_eq!(buy.shares_in(kept), Some(shares), "{raw}");
        }
        let sell = order(Side::Sell, 10, 900_000);
        assert_eq!(sell.gives_for(Shares(u(7))), Some(Amount::Shares(Shares(u(7)))));
        let mut broken = buy.clone();
        broken.taker_amount = U256::ZERO;
        assert_eq!(broken.gives_for(Shares(u(1))), None);
        assert_eq!(buy.gives_for(Shares(U256::MAX)), None);
    }
}

/// An order projection with its available maker asset amount.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RestingOrder {
    /// Original matching projection.
    pub order: Order,
    /// Remaining collateral for a buy, remaining position units for a sell
    /// ([`Self::available`]).
    pub remaining: U256,
}

impl RestingOrder {
    /// `remaining` in the asset the order gives.
    pub fn available(&self) -> Amount {
        Amount::given(self.order.side, self.remaining)
    }
}
