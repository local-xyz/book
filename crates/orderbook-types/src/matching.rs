use alloy_primitives::{Address, B256, U256};
use serde::{Deserialize, Serialize};

use crate::{RestingOrder, TakerFill};

/// Contract operation required for a pair of orders.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchKind {
    /// Transfer existing positions between a buyer and seller.
    Complementary,
    /// Create paired positions for opposite-outcome buyers.
    Mint,
    /// Combine paired positions from opposite-outcome sellers.
    Merge,
}

/// Maker contribution to a proposed Exchange call.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MakerFill {
    /// Full hash used to retrieve the original signed order.
    pub order_id: B256,
    /// Account supplying the maker asset.
    /// Plans persisted before this field existed decode as [`Address::ZERO`].
    #[serde(default)]
    pub maker: Address,
    /// Required contract operation.
    pub kind: MatchKind,
    /// Maker asset to spend, in base units.
    pub maker_fill_amount: U256,
    /// Maker fee in collateral base units; currently zero.
    pub maker_fee_amount: U256,
}

/// Zero-fee proposal for Exchange.matchOrders. This does not prove settlement.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    /// Original taker projection and available amount.
    pub taker: RestingOrder,
    /// Maker fills in matching order.
    pub makers: Vec<MakerFill>,
    /// Actual taker maker-asset spend, including price improvement: collateral for a buy,
    /// position units for a sell ([`Self::taker_fill`]).
    pub taker_fill_amount: U256,
    /// Actual taker receipts in base units: position units for a buy, collateral for a sell
    /// ([`Self::taker_fill`]).
    pub taker_receive_amount: U256,
    /// Taker fee in collateral base units; currently zero.
    pub taker_fee_amount: U256,
}

impl Plan {
    /// `taker_fill_amount` and `taker_receive_amount` in the assets the taker's side gives
    /// and wants.
    pub fn taker_fill(&self) -> TakerFill {
        TakerFill::from_raw(
            self.taker.order.side,
            self.taker_fill_amount,
            self.taker_receive_amount,
        )
    }
}
