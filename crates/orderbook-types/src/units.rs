//! Asset-tagged amounts.
//!
//! Every quantity the book handles is a six-decimal integer in one of two assets: collateral
//! or outcome positions (shares). Which one a given `U256` means depends on the order's
//! [`Side`], so the serialised types ([`Order`](crate::Order), [`Plan`](crate::Plan)) keep
//! bare `U256` fields while the arithmetic goes through these newtypes. [`Collateral`] and
//! [`Shares`] cannot be added to each other; [`Amount`] carries either and refuses to
//! combine two different assets; [`TakerFill`] pairs what a taker paid with what it
//! received, typed by side; [`Price`] is the only bridge between the two assets.
//!
//! All three newtypes are `serde(transparent)`, so a field that adopts one serialises
//! exactly as the `U256` it wraps.

use alloy_primitives::U256;
use serde::{Deserialize, Serialize};

use crate::{SHARE, Side};

/// Overflow-checked arithmetic shared by the newtypes, for helpers generic over the asset.
pub trait Unit: Copy + Ord + Default {
    /// Wrap a raw six-decimal quantity.
    fn from_raw(raw: U256) -> Self;
    /// The raw six-decimal quantity.
    fn raw(self) -> U256;
    /// Whether the quantity is zero.
    fn is_zero(self) -> bool {
        self.raw().is_zero()
    }
    /// `self + other`, or `None` on overflow.
    fn checked_add(self, other: Self) -> Option<Self> {
        self.raw().checked_add(other.raw()).map(Self::from_raw)
    }
    /// `self − other`, or `None` when `other` is larger.
    fn checked_sub(self, other: Self) -> Option<Self> {
        self.raw().checked_sub(other.raw()).map(Self::from_raw)
    }
    /// `self − other`, or zero when `other` is larger.
    fn saturating_sub(self, other: Self) -> Self {
        Self::from_raw(self.raw().saturating_sub(other.raw()))
    }
}

macro_rules! unit {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(
            Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
        )]
        #[serde(transparent)]
        pub struct $name(pub U256);

        impl $name {
            /// Zero.
            pub const ZERO: Self = Self(U256::ZERO);

            /// The raw six-decimal quantity.
            pub fn raw(self) -> U256 {
                self.0
            }

            /// Whether the quantity is zero.
            pub fn is_zero(self) -> bool {
                self.0.is_zero()
            }

            /// `self + other`, or `None` on overflow.
            pub fn checked_add(self, other: Self) -> Option<Self> {
                Unit::checked_add(self, other)
            }

            /// `self − other`, or `None` when `other` is larger.
            pub fn checked_sub(self, other: Self) -> Option<Self> {
                Unit::checked_sub(self, other)
            }

            /// `self − other`, or zero when `other` is larger.
            pub fn saturating_sub(self, other: Self) -> Self {
                Unit::saturating_sub(self, other)
            }
        }

        impl Unit for $name {
            fn from_raw(raw: U256) -> Self {
                Self(raw)
            }

            fn raw(self) -> U256 {
                self.0
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                std::fmt::Display::fmt(&self.0, f)
            }
        }
    };
}

unit! {
    /// Collateral in six-decimal base units; [`SHARE`] of them buy one share at a price of one.
    Collateral
}

unit! {
    /// Outcome positions in six-decimal base units; [`SHARE`] of them are one whole share.
    Shares
}

unit! {
    /// Collateral per whole share, six decimals: strictly between zero and [`SHARE`] for any
    /// order the engine admits.
    Price
}

impl Shares {
    /// Collateral that mints this many complete outcome pairs, or that merging them releases:
    /// one unit of collateral per pair, so the raw quantity is unchanged.
    pub fn pair_collateral(self) -> Collateral {
        Collateral(self.0)
    }
}

impl Price {
    /// The price `collateral` for `shares` implies, truncated: `collateral · SHARE / shares`.
    /// `None` for zero shares or on overflow.
    pub fn of(collateral: Collateral, shares: Shares) -> Option<Self> {
        collateral.0.checked_mul(U256::from(SHARE))?.checked_div(shares.0).map(Self)
    }

    /// Collateral that pays for `shares` at this price, rounded up:
    /// `ceil(shares · price / SHARE)`. `None` on overflow.
    pub fn collateral_for(self, shares: Shares) -> Option<Collateral> {
        shares.0.checked_mul(self.0).map(|scaled| Collateral(scaled.div_ceil(U256::from(SHARE))))
    }

    /// Shares that `collateral` must buy at this price, rounded up:
    /// `ceil(collateral · SHARE / price)`. `None` for a zero price or on overflow.
    pub fn shares_for(self, collateral: Collateral) -> Option<Shares> {
        if self.is_zero() {
            return None;
        }
        collateral.0.checked_mul(U256::from(SHARE)).map(|scaled| Shares(scaled.div_ceil(self.0)))
    }
}

/// The asset of an [`Amount`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Asset {
    /// Collateral.
    Collateral,
    /// Outcome positions.
    Shares,
}

impl Asset {
    /// The asset an order of `side` gives: collateral for a buy, shares for a sell.
    pub fn given(side: Side) -> Self {
        match side {
            Side::Buy => Self::Collateral,
            Side::Sell => Self::Shares,
        }
    }

    /// The asset an order of `side` wants: shares for a buy, collateral for a sell.
    pub fn wanted(side: Side) -> Self {
        match side {
            Side::Buy => Self::Shares,
            Side::Sell => Self::Collateral,
        }
    }
}

/// A quantity whose asset is known. Arithmetic between two amounts of different assets has
/// no result rather than a wrong one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Amount {
    /// Collateral.
    Collateral(Collateral),
    /// Outcome positions.
    Shares(Shares),
}

impl Amount {
    /// `raw` in the asset an order of `side` gives.
    pub fn given(side: Side, raw: U256) -> Self {
        Self::new(Asset::given(side), raw)
    }

    /// `raw` in the asset an order of `side` wants.
    pub fn wanted(side: Side, raw: U256) -> Self {
        Self::new(Asset::wanted(side), raw)
    }

    /// `raw` in `asset`.
    pub fn new(asset: Asset, raw: U256) -> Self {
        match asset {
            Asset::Collateral => Self::Collateral(Collateral(raw)),
            Asset::Shares => Self::Shares(Shares(raw)),
        }
    }

    /// The asset.
    pub fn asset(self) -> Asset {
        match self {
            Self::Collateral(_) => Asset::Collateral,
            Self::Shares(_) => Asset::Shares,
        }
    }

    /// The raw six-decimal quantity, for storage, the wire, and the ABI.
    pub fn raw(self) -> U256 {
        match self {
            Self::Collateral(amount) => amount.0,
            Self::Shares(amount) => amount.0,
        }
    }

    /// Whether the quantity is zero.
    pub fn is_zero(self) -> bool {
        self.raw().is_zero()
    }

    /// `self + other`; `None` when the assets differ or on overflow.
    pub fn checked_add(self, other: Self) -> Option<Self> {
        match (self, other) {
            (Self::Collateral(a), Self::Collateral(b)) => a.checked_add(b).map(Self::Collateral),
            (Self::Shares(a), Self::Shares(b)) => a.checked_add(b).map(Self::Shares),
            _ => None,
        }
    }

    /// `self − other`; `None` when the assets differ or `other` is larger.
    pub fn checked_sub(self, other: Self) -> Option<Self> {
        match (self, other) {
            (Self::Collateral(a), Self::Collateral(b)) => a.checked_sub(b).map(Self::Collateral),
            (Self::Shares(a), Self::Shares(b)) => a.checked_sub(b).map(Self::Shares),
            _ => None,
        }
    }

    /// `self − other`, zero when `other` is larger; `None` when the assets differ.
    pub fn saturating_sub(self, other: Self) -> Option<Self> {
        match (self, other) {
            (Self::Collateral(a), Self::Collateral(b)) => {
                Some(Self::Collateral(a.saturating_sub(b)))
            }
            (Self::Shares(a), Self::Shares(b)) => Some(Self::Shares(a.saturating_sub(b))),
            _ => None,
        }
    }

    /// The smaller of this quantity and a raw bound that applies whatever the asset is.
    pub fn min_raw(self, bound: U256) -> Self {
        Self::new(self.asset(), self.raw().min(bound))
    }
}

impl std::fmt::Display for Amount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.raw(), f)
    }
}

/// What a taker paid and received, typed by side: a buyer pays collateral for shares and a
/// seller the reverse, so the two legs cannot be confused for each other.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TakerFill {
    /// A buy: collateral out, shares in.
    Buy {
        /// Collateral the taker spent.
        paid: Collateral,
        /// Shares the taker received.
        received: Shares,
    },
    /// A sell: shares out, collateral in.
    Sell {
        /// Shares the taker spent.
        paid: Shares,
        /// Collateral the taker received.
        received: Collateral,
    },
}

impl TakerFill {
    /// Nothing paid or received on `side`.
    pub fn zero(side: Side) -> Self {
        Self::from_raw(side, U256::ZERO, U256::ZERO)
    }

    /// Raw paid and received quantities of a fill on `side`: the paid asset is the one
    /// `side` gives and the received asset the one it wants.
    pub fn from_raw(side: Side, paid: U256, received: U256) -> Self {
        match side {
            Side::Buy => Self::Buy { paid: Collateral(paid), received: Shares(received) },
            Side::Sell => Self::Sell { paid: Shares(paid), received: Collateral(received) },
        }
    }

    /// A trade that spends `paid` for a raw `received` quantity of the counter-asset, as a
    /// pool quotes it: shares for collateral in, collateral for shares in.
    pub fn quoted(paid: Amount, received: U256) -> Self {
        match paid {
            Amount::Collateral(paid) => Self::Buy { paid, received: Shares(received) },
            Amount::Shares(paid) => Self::Sell { paid, received: Collateral(received) },
        }
    }

    /// The side of the fill.
    pub fn side(self) -> Side {
        match self {
            Self::Buy { .. } => Side::Buy,
            Self::Sell { .. } => Side::Sell,
        }
    }

    /// What the taker spent, in the asset its side gives.
    pub fn paid(self) -> Amount {
        match self {
            Self::Buy { paid, .. } => Amount::Collateral(paid),
            Self::Sell { paid, .. } => Amount::Shares(paid),
        }
    }

    /// What the taker received, in the asset its side wants.
    pub fn received(self) -> Amount {
        match self {
            Self::Buy { received, .. } => Amount::Shares(received),
            Self::Sell { received, .. } => Amount::Collateral(received),
        }
    }

    /// Both legs added; `None` when the sides differ or either leg overflows.
    pub fn checked_add(self, other: Self) -> Option<Self> {
        match (self, other) {
            (
                Self::Buy { paid, received },
                Self::Buy { paid: more_paid, received: more_received },
            ) => Some(Self::Buy {
                paid: paid.checked_add(more_paid)?,
                received: received.checked_add(more_received)?,
            }),
            (
                Self::Sell { paid, received },
                Self::Sell { paid: more_paid, received: more_received },
            ) => Some(Self::Sell {
                paid: paid.checked_add(more_paid)?,
                received: received.checked_add(more_received)?,
            }),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u(value: u64) -> U256 {
        U256::from(value)
    }

    #[test]
    fn newtype_arithmetic_is_checked() {
        let six = Collateral(u(6));
        let four = Collateral(u(4));
        assert_eq!(six.to_string(), "6");
        assert_eq!(six.checked_add(four), Some(Collateral(u(10))));
        assert_eq!(six.checked_sub(four), Some(Collateral(u(2))));
        assert_eq!(four.checked_sub(six), None);
        assert_eq!(four.saturating_sub(six), Collateral::ZERO);
        assert_eq!(Collateral(U256::MAX).checked_add(Collateral(u(1))), None);
        assert!(Shares::ZERO.is_zero() && !Shares(u(1)).is_zero());
        assert_eq!(Shares(u(3)).raw(), u(3));
        assert_eq!(Shares(u(3)).pair_collateral(), Collateral(u(3)));
    }

    #[test]
    fn amounts_refuse_to_mix_assets() {
        let collateral = Amount::Collateral(Collateral(u(5)));
        let shares = Amount::Shares(Shares(u(3)));
        assert_eq!(collateral.checked_add(shares), None);
        assert_eq!(collateral.checked_sub(shares), None);
        assert_eq!(collateral.saturating_sub(shares), None);
        assert_eq!(
            collateral.checked_add(Amount::Collateral(Collateral(u(1)))),
            Some(Amount::Collateral(Collateral(u(6))))
        );
        assert_eq!(
            shares.checked_sub(Amount::Shares(Shares(u(1)))),
            Some(Amount::Shares(Shares(u(2))))
        );
        assert_eq!(shares.checked_sub(Amount::Shares(Shares(u(4)))), None);
        assert_eq!(
            shares.saturating_sub(Amount::Shares(Shares(u(4)))),
            Some(Amount::Shares(Shares::ZERO))
        );
        assert_eq!(collateral.min_raw(u(2)), Amount::Collateral(Collateral(u(2))));
        assert_eq!(shares.min_raw(u(9)), shares);
        assert_eq!((collateral.asset(), shares.asset()), (Asset::Collateral, Asset::Shares));
        assert_eq!(collateral.raw(), u(5));
        assert_eq!(collateral.to_string(), "5");
    }

    #[test]
    fn side_selects_the_given_and_wanted_assets() {
        assert_eq!(Amount::given(Side::Buy, u(1)), Amount::Collateral(Collateral(u(1))));
        assert_eq!(Amount::wanted(Side::Buy, u(1)), Amount::Shares(Shares(u(1))));
        assert_eq!(Amount::given(Side::Sell, u(1)), Amount::Shares(Shares(u(1))));
        assert_eq!(Amount::wanted(Side::Sell, u(1)), Amount::Collateral(Collateral(u(1))));
    }

    #[test]
    fn taker_fills_pair_the_legs_by_side() {
        let buy = TakerFill::from_raw(Side::Buy, u(6), u(10));
        assert_eq!(buy, TakerFill::Buy { paid: Collateral(u(6)), received: Shares(u(10)) });
        assert_eq!(buy.side(), Side::Buy);
        assert_eq!(buy.paid(), Amount::Collateral(Collateral(u(6))));
        assert_eq!(buy.received(), Amount::Shares(Shares(u(10))));
        let sell = TakerFill::from_raw(Side::Sell, u(10), u(4));
        assert_eq!(sell, TakerFill::Sell { paid: Shares(u(10)), received: Collateral(u(4)) });
        assert_eq!(sell.paid(), Amount::Shares(Shares(u(10))));
        assert_eq!(sell.received(), Amount::Collateral(Collateral(u(4))));
        assert_eq!(TakerFill::quoted(Amount::Collateral(Collateral(u(6))), u(10)), buy);
        assert_eq!(TakerFill::quoted(Amount::Shares(Shares(u(10))), u(4)), sell);
        assert_eq!(TakerFill::zero(Side::Sell), TakerFill::from_raw(Side::Sell, u(0), u(0)));
        assert_eq!(
            buy.checked_add(TakerFill::from_raw(Side::Buy, u(1), u(2))),
            Some(TakerFill::from_raw(Side::Buy, u(7), u(12)))
        );
        assert_eq!(buy.checked_add(sell), None);
        assert_eq!(buy.checked_add(TakerFill::from_raw(Side::Buy, U256::MAX, u(0))), None);
    }

    #[test]
    fn price_bridges_collateral_and_shares() {
        let price = Price(u(600_000));
        assert_eq!(Price::of(Collateral(u(6 * SHARE)), Shares(u(10 * SHARE))), Some(price));
        assert_eq!(Price::of(Collateral(u(1)), Shares::ZERO), None);
        assert_eq!(Price::of(Collateral(U256::MAX), Shares(u(1))), None);
        // Ten shares at 0.60 cost six collateral; 10.000001 shares round up to one more atom.
        assert_eq!(price.collateral_for(Shares(u(10 * SHARE))), Some(Collateral(u(6 * SHARE))));
        assert_eq!(
            price.collateral_for(Shares(u(10 * SHARE + 1))),
            Some(Collateral(u(6 * SHARE + 1)))
        );
        assert_eq!(price.collateral_for(Shares(U256::MAX)), None);
        // Seven collateral at 0.60 must buy ceil(11.666…) shares.
        assert_eq!(price.shares_for(Collateral(u(7 * SHARE))), Some(Shares(u(11_666_667))));
        assert_eq!(price.shares_for(Collateral(u(6 * SHARE))), Some(Shares(u(10 * SHARE))));
        assert_eq!(Price::ZERO.shares_for(Collateral(u(1))), None);
        assert_eq!(price.shares_for(Collateral(U256::MAX)), None);
    }
}
