use std::collections::{HashMap, HashSet};

use book_types::{Plan, Side, SignatureType, SignedOrder};

use super::{ExchangeContract, ExchangeError, ValidatedOrder};

pub(super) fn contract_order(order: &SignedOrder) -> ExchangeContract::Order {
    ExchangeContract::Order {
        salt: order.salt,
        maker: order.maker,
        signer: order.signer,
        tokenId: order.token_id,
        makerAmount: order.maker_amount,
        takerAmount: order.taker_amount,
        side: match order.side {
            Side::Buy => ExchangeContract::Side::BUY,
            Side::Sell => ExchangeContract::Side::SELL,
        },
        signatureType: match order.signature_type {
            SignatureType::Eoa => ExchangeContract::SignatureType::EOA,
            SignatureType::Erc1271 => ExchangeContract::SignatureType::ERC1271,
        },
        timestamp: order.timestamp,
        metadata: order.metadata,
        builder: order.builder,
        signature: order.signature.clone(),
    }
}

pub(super) fn match_call(
    plan: &Plan,
    taker: &ValidatedOrder,
    makers: &[ValidatedOrder],
) -> Result<ExchangeContract::matchOrdersCall, ExchangeError> {
    // The plan's taker is the engine projection: the same order, offered at or below the
    // chain remaining because unresolved reservations are already committed against it.
    if plan.taker.order != taker.resting.order
        || plan.taker.remaining > taker.resting.remaining
        || plan.makers.is_empty()
    {
        return Err(ExchangeError::InvalidPlan);
    }
    let mut by_hash = HashMap::with_capacity(makers.len());
    for maker in makers {
        let hash = maker.resting.order.id;
        if hash == plan.taker.order.id || by_hash.insert(hash, maker).is_some() {
            return Err(ExchangeError::InvalidPlan);
        }
    }
    let mut selected = Vec::with_capacity(plan.makers.len());
    let mut seen = HashSet::new();
    for fill in &plan.makers {
        let order = by_hash.get(&fill.order_id).ok_or(ExchangeError::InvalidPlan)?;
        if !seen.insert(fill.order_id) {
            return Err(ExchangeError::InvalidPlan);
        }
        selected.push(contract_order(&order.signed));
    }
    Ok(ExchangeContract::matchOrdersCall {
        takerOrder: contract_order(&taker.signed),
        makerOrders: selected,
        makerFillAmounts: plan.makers.iter().map(|fill| fill.maker_fill_amount).collect(),
        makerFeeAmounts: plan.makers.iter().map(|fill| fill.maker_fee_amount).collect(),
        // The ABI takes the taker legs raw; `Plan::taker_fill` names their assets (the
        // taker's give asset for the fill, its want asset for the receipt).
        takerAmounts: ExchangeContract::TakerAmounts {
            takerFillAmount: plan.taker_fill_amount,
            takerReceiveAmount: plan.taker_receive_amount,
            takerFeeAmount: plan.taker_fee_amount,
        },
    })
}
