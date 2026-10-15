use alloy_primitives::{Address, B256, U256};
use book_core::{Engine, Error};
use book_types::{MatchKind, Order, RestingOrder, SHARE, Side};

pub(crate) fn order(id: u8, outcome: u64, side: Side, price: u64, lots: u64) -> RestingOrder {
    let collateral = U256::from(price) * U256::from(lots);
    let shares = U256::from(SHARE) * U256::from(lots);
    let (maker_amount, taker_amount) = match side {
        Side::Buy => (collateral, shares),
        Side::Sell => (shares, collateral),
    };
    RestingOrder {
        order: Order {
            id: B256::repeat_byte(id),
            maker: Address::repeat_byte(id),
            token_id: U256::from(256 + outcome),
            side,
            maker_amount,
            taker_amount,
        },
        remaining: maker_amount,
    }
}

#[test]
fn translates_all_six_pairings_into_contract_asset_units() {
    // Hand-calculated amounts for ten shares; this catches reversed mint/merge accounting.
    for (t_side, t_outcome, t_price, m_side, m_outcome, m_price, kind, give, receive, maker_fill) in [
        (
            Side::Buy,
            0,
            700_000,
            Side::Sell,
            0,
            600_000,
            MatchKind::Complementary,
            6_000_000,
            10_000_000,
            10_000_000,
        ),
        (
            Side::Sell,
            0,
            500_000,
            Side::Buy,
            0,
            600_000,
            MatchKind::Complementary,
            10_000_000,
            6_000_000,
            6_000_000,
        ),
        (
            Side::Buy,
            0,
            700_000,
            Side::Buy,
            1,
            400_000,
            MatchKind::Mint,
            6_000_000,
            10_000_000,
            4_000_000,
        ),
        (
            Side::Sell,
            0,
            500_000,
            Side::Sell,
            1,
            400_000,
            MatchKind::Merge,
            10_000_000,
            6_000_000,
            10_000_000,
        ),
        (
            Side::Buy,
            1,
            700_000,
            Side::Buy,
            0,
            400_000,
            MatchKind::Mint,
            6_000_000,
            10_000_000,
            4_000_000,
        ),
        (
            Side::Sell,
            1,
            500_000,
            Side::Sell,
            0,
            400_000,
            MatchKind::Merge,
            10_000_000,
            6_000_000,
            10_000_000,
        ),
    ] {
        let mut engine = Engine::new(U256::from(1)).unwrap();
        engine.rest(order(1, m_outcome, m_side, m_price, 10)).unwrap();
        let plan = engine.prepare(order(2, t_outcome, t_side, t_price, 10)).unwrap().unwrap();
        assert_eq!(plan.makers[0].kind, kind);
        assert_eq!(plan.makers[0].maker, Address::repeat_byte(1));
        assert_eq!(plan.makers[0].maker_fill_amount, U256::from(maker_fill));
        assert_eq!(plan.taker_fill_amount, U256::from(give));
        assert_eq!(plan.taker_receive_amount, U256::from(receive));
        assert_eq!(plan.taker_fee_amount, U256::ZERO);
    }
}

#[test]
fn ranks_mint_and_direct_liquidity_together_and_spends_actual_buy_budget() {
    let mut engine = Engine::new(U256::from(1)).unwrap();
    engine.rest(order(1, 0, Side::Sell, 600_000, 10)).unwrap();
    engine.rest(order(2, 1, Side::Buy, 500_000, 10)).unwrap();
    let plan = engine.prepare(order(3, 0, Side::Buy, 700_000, 10)).unwrap().unwrap();
    assert_eq!(
        plan.makers.iter().map(|f| (f.order_id, f.maker)).collect::<Vec<_>>(),
        vec![
            (B256::repeat_byte(2), Address::repeat_byte(2)),
            (B256::repeat_byte(1), Address::repeat_byte(1)),
        ]
    );
    assert_eq!(plan.taker_fill_amount, U256::from(6_800_000));
    assert_eq!(plan.taker_receive_amount, U256::from(13_000_000));
    assert_eq!(plan.taker.remaining - plan.taker_fill_amount, U256::from(200_000));
    assert_eq!(plan.makers[1].maker_fill_amount, U256::from(3_000_000));
}

#[test]
fn repeated_quotes_preserve_amounts_and_fifo_without_reserving_liquidity() {
    let mut engine = Engine::new(U256::from(1)).unwrap();
    engine.rest(order(1, 0, Side::Sell, 600_000, 10)).unwrap();
    engine.rest(order(2, 0, Side::Sell, 600_000, 10)).unwrap();
    let taker = order(3, 0, Side::Buy, 600_000, 5);
    let plan = engine.prepare(taker.clone()).unwrap().unwrap();
    assert_eq!(engine.prepare(taker).unwrap().unwrap(), plan);
    assert_eq!(plan.makers.len(), 1);
    assert_eq!(plan.makers[0].order_id, B256::repeat_byte(1));
    assert_eq!(plan.makers[0].maker, Address::repeat_byte(1));
    let larger = engine.prepare(order(3, 0, Side::Buy, 600_000, 15)).unwrap().unwrap();
    assert_eq!(
        larger
            .makers
            .iter()
            .map(|fill| (fill.order_id, fill.maker, fill.maker_fill_amount))
            .collect::<Vec<_>>(),
        vec![
            (B256::repeat_byte(1), Address::repeat_byte(1), U256::from(10_000_000)),
            (B256::repeat_byte(2), Address::repeat_byte(2), U256::from(5_000_000)),
        ]
    );
}

#[test]
fn excludes_non_crossing_wrong_pairs_and_self_trades() {
    for mut maker in [
        order(1, 0, Side::Sell, 800_000, 10),
        order(1, 1, Side::Sell, 400_000, 10),
        order(2, 0, Side::Sell, 500_000, 10),
    ] {
        if maker.order.id == B256::repeat_byte(2) {
            maker.order.id = B256::repeat_byte(4);
        }
        let mut engine = Engine::new(U256::from(1)).unwrap();
        engine.rest(maker).unwrap();
        assert!(engine.prepare(order(2, 0, Side::Buy, 700_000, 10)).unwrap().is_none());
    }
}

#[test]
fn rejects_incompatible_amounts_and_wrong_conditions_without_truncation() {
    let mut engine = Engine::new(U256::from(1)).unwrap();
    let mut invalid = order(1, 0, Side::Sell, 600_000, 10);
    invalid.order.maker_amount += U256::from(1);
    assert!(matches!(engine.rest(invalid), Err(Error::InvalidOrder(_))));
    let mut wrong = order(1, 0, Side::Sell, 600_000, 10);
    wrong.order.token_id = U256::from(512);
    assert!(matches!(engine.rest(wrong), Err(Error::WrongCondition)));
    let mut overflow = order(1, 0, Side::Buy, 600_000, 10);
    overflow.order.taker_amount = U256::MAX;
    assert!(engine.rest(overflow).is_err());
}

#[test]
fn partial_maker_budget_and_seller_price_priority_use_correct_units() {
    let mut engine = Engine::new(U256::from(1)).unwrap();
    // 2.50 collateral remaining funds five shares at this maker's 0.50 bid.
    let mut bid = order(1, 0, Side::Buy, 500_000, 10);
    bid.remaining = U256::from(2_500_000);
    engine.rest(bid).unwrap();
    // Complementary sell offers the taker a better effective price of 0.60.
    engine.rest(order(2, 1, Side::Sell, 400_000, 2)).unwrap();
    let plan = engine.prepare(order(3, 0, Side::Sell, 400_000, 10)).unwrap().unwrap();
    assert_eq!(
        plan.makers.iter().map(|f| (f.order_id, f.maker)).collect::<Vec<_>>(),
        vec![
            (B256::repeat_byte(2), Address::repeat_byte(2)),
            (B256::repeat_byte(1), Address::repeat_byte(1)),
        ]
    );
    assert_eq!(plan.taker_fill_amount, U256::from(7_000_000));
    assert_eq!(plan.taker_receive_amount, U256::from(3_700_000));
    assert_eq!(plan.makers[1].maker_fill_amount, U256::from(2_500_000));
    assert_eq!(plan.taker.remaining - plan.taker_fill_amount, U256::from(3_000_000));
}

#[test]
fn rejects_duplicate_order_hashes_when_seeding_or_quoting() {
    let mut engine = Engine::new(U256::from(1)).unwrap();
    let maker = order(1, 0, Side::Sell, 600_000, 10);
    engine.rest(maker.clone()).unwrap();
    assert!(matches!(engine.rest(maker.clone()), Err(Error::DuplicateOrder)));
    assert!(matches!(engine.prepare(maker), Err(Error::DuplicateOrder)));
}

#[test]
fn rejected_orders_leave_quotes_unchanged() {
    let mut engine = Engine::new(U256::from(1)).unwrap();
    engine.rest(order(9, 0, Side::Sell, 600_000, 10)).unwrap();
    let taker = order(2, 0, Side::Buy, 700_000, 10);
    let baseline = engine.prepare(taker.clone()).unwrap();
    let mut fractional = order(1, 0, Side::Buy, 600_000, 3);
    fractional.order.maker_amount += U256::from(1);
    let mut too_much_remaining = order(1, 0, Side::Buy, 600_000, 3);
    too_much_remaining.remaining += U256::from(1);
    for invalid in [
        fractional,
        too_much_remaining,
        order(1, 0, Side::Buy, 0, 10),
        order(1, 0, Side::Sell, 1_000_000, 10),
        order(1, 2, Side::Sell, 600_000, 10),
    ] {
        assert!(matches!(engine.prepare(invalid.clone()), Err(Error::InvalidOrder(_))));
        assert!(matches!(engine.rest(invalid), Err(Error::InvalidOrder(_))));
        assert_eq!(engine.prepare(taker.clone()).unwrap(), baseline);
    }
}

#[test]
fn aggregate_depth_above_u64_limit_fills_a_small_taker_in_fifo_order() {
    let mut engine = Engine::new(U256::from(1)).unwrap();
    engine.rest(order(1, 0, Side::Sell, 500_000, u64::MAX)).unwrap();
    engine.rest(order(2, 0, Side::Sell, 500_000, u64::MAX)).unwrap();
    let plan = engine.prepare(order(3, 0, Side::Buy, 600_000, 1)).unwrap().unwrap();
    assert_eq!(plan.makers.len(), 1);
    assert_eq!(plan.makers[0].order_id, B256::repeat_byte(1));
    assert_eq!(plan.taker_fill_amount, U256::from(500_000));
}

#[test]
fn extreme_price_improvement_sweeps_all_affordable_liquidity_beyond_u64_lots() {
    // The OrderBook-rs adapter capped every plan at u64::MAX lots and returned only the first
    // maker here. The U256 ladder has no such bound: the taker's 900_000 * u64::MAX budget
    // affords all three makers (3 * u64::MAX lots) in price-time order.
    let max = U256::from(u64::MAX);
    let mut engine = Engine::new(U256::from(1)).unwrap();
    engine.rest(order(1, 0, Side::Sell, 1, u64::MAX)).unwrap();
    engine.rest(order(2, 0, Side::Sell, 1, u64::MAX)).unwrap();
    engine.rest(order(4, 0, Side::Sell, 2, u64::MAX)).unwrap();
    let plan = engine.prepare(order(3, 0, Side::Buy, 900_000, u64::MAX)).unwrap().unwrap();
    assert_eq!(
        plan.makers.iter().map(|f| (f.order_id, f.maker_fill_amount)).collect::<Vec<_>>(),
        vec![
            (B256::repeat_byte(1), max * U256::from(SHARE)),
            (B256::repeat_byte(2), max * U256::from(SHARE)),
            (B256::repeat_byte(4), max * U256::from(SHARE)),
        ]
    );
    assert_eq!(plan.taker_receive_amount, max * U256::from(3 * SHARE));
    assert_eq!(plan.taker_fill_amount, max * U256::from(4));
}

#[test]
fn maker_bound_truncates_the_plan_to_a_price_time_prefix() {
    let mut engine = Engine::new(U256::from(1)).unwrap();
    // Two makers at the best level in arrival order, one at a worse level, and a mint
    // candidate priced between them: the bounded plan keeps the price-time prefix.
    engine.rest(order(1, 0, Side::Sell, 600_000, 5)).unwrap();
    engine.rest(order(2, 0, Side::Sell, 600_000, 5)).unwrap();
    engine.rest(order(3, 1, Side::Buy, 350_000, 5)).unwrap(); // mint at 0.65 effective
    engine.rest(order(4, 0, Side::Sell, 700_000, 5)).unwrap();
    let taker = order(9, 0, Side::Buy, 700_000, 100);
    let full = engine.prepare(taker.clone()).unwrap().unwrap();
    assert_eq!(full.makers.len(), 4);
    for bound in 1..=4 {
        let plan = engine.prepare_bounded(taker.clone(), bound).unwrap().unwrap();
        assert_eq!(plan.makers, full.makers[..bound]);
        // Taker collateral per maker: five shares at the maker's effective price.
        let fill: U256 = full.makers[..bound]
            .iter()
            .map(|fill| match fill.order_id.0[0] {
                1 | 2 => 5 * 600_000,
                3 => 5 * 650_000,
                4 => 5 * 700_000,
                _ => unreachable!(),
            })
            .map(U256::from)
            .sum();
        assert_eq!(plan.taker_fill_amount, fill, "bound {bound}");
        assert!(plan.taker_fill_amount <= full.taker_fill_amount);
    }
    // A bound at or above the unbounded plan size changes nothing.
    assert_eq!(engine.prepare_bounded(taker.clone(), 4).unwrap().unwrap(), full);
    assert_eq!(engine.prepare_bounded(taker.clone(), usize::MAX).unwrap().unwrap(), full);
    // A zero bound matches nothing, like an empty book.
    assert_eq!(engine.prepare_bounded(taker, 0).unwrap(), None);
}

#[test]
fn maker_bound_keeps_fifo_within_a_level_and_leaves_the_remainder_unfilled() {
    let mut engine = Engine::new(U256::from(1)).unwrap();
    for id in 1..=3 {
        engine.rest(order(id, 0, Side::Sell, 500_000, 10)).unwrap();
    }
    let taker = order(9, 0, Side::Buy, 500_000, 30);
    let plan = engine.prepare_bounded(taker.clone(), 2).unwrap().unwrap();
    assert_eq!(
        plan.makers.iter().map(|fill| fill.order_id).collect::<Vec<_>>(),
        vec![B256::repeat_byte(1), B256::repeat_byte(2)]
    );
    // Two of three makers fill: 20 shares at 0.5 spends 10 collateral of the 15 offered.
    assert_eq!(plan.taker_fill_amount, U256::from(10_000_000));
    assert_eq!(plan.taker_receive_amount, U256::from(20 * SHARE));
    assert_eq!(taker.remaining - plan.taker_fill_amount, U256::from(5_000_000));
}
