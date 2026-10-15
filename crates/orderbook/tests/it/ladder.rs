//! Price-time ladder semantics: level ordering, FIFO, whole-unit fills, and a brute-force
//! reference comparison over random books.

use alloy_primitives::{Address, B256, U256};
use book_core::Engine;
use book_types::{MakerFill, MatchKind, Order, Plan, RestingOrder, SHARE, Side};

use crate::matching::order;

fn fills(plan: &Plan) -> Vec<(u8, MatchKind, u64)> {
    plan.makers
        .iter()
        .map(|f| (f.order_id[0], f.kind, u64::try_from(f.maker_fill_amount).unwrap()))
        .collect()
}

#[test]
fn fills_fifo_within_a_level_and_partially_fills_the_last_maker() {
    // Arrival order (7, 3, 5) wins over hash order at a single price level.
    let mut engine = Engine::new(U256::from(1)).unwrap();
    engine.rest(order(7, 0, Side::Sell, 600_000, 10)).unwrap();
    engine.rest(order(3, 0, Side::Sell, 600_000, 10)).unwrap();
    engine.rest(order(5, 0, Side::Sell, 600_000, 10)).unwrap();
    let plan = engine.prepare(order(2, 0, Side::Buy, 600_000, 25)).unwrap().unwrap();
    assert_eq!(
        fills(&plan),
        vec![
            (7, MatchKind::Complementary, 10_000_000),
            (3, MatchKind::Complementary, 10_000_000),
            (5, MatchKind::Complementary, 5_000_000),
        ]
    );
    assert_eq!(plan.taker_fill_amount, U256::from(15_000_000));
    assert_eq!(plan.taker_receive_amount, U256::from(25_000_000));
}

#[test]
fn buyer_takes_cheapest_asks_first_across_levels() {
    let mut engine = Engine::new(U256::from(1)).unwrap();
    engine.rest(order(1, 0, Side::Sell, 600_000, 3)).unwrap();
    engine.rest(order(2, 0, Side::Sell, 500_000, 3)).unwrap();
    engine.rest(order(4, 0, Side::Sell, 700_000, 3)).unwrap();
    let plan = engine.prepare(order(3, 0, Side::Buy, 700_000, 9)).unwrap().unwrap();
    assert_eq!(
        fills(&plan),
        vec![
            (2, MatchKind::Complementary, 3_000_000),
            (1, MatchKind::Complementary, 3_000_000),
            (4, MatchKind::Complementary, 3_000_000),
        ]
    );
    assert_eq!(plan.taker_fill_amount, U256::from(1_500_000 + 1_800_000 + 2_100_000));
    assert_eq!(plan.taker_receive_amount, U256::from(9_000_000));
}

#[test]
fn seller_takes_highest_bids_first_across_levels() {
    let mut engine = Engine::new(U256::from(1)).unwrap();
    engine.rest(order(1, 0, Side::Buy, 400_000, 3)).unwrap();
    engine.rest(order(2, 0, Side::Buy, 600_000, 3)).unwrap();
    engine.rest(order(4, 0, Side::Buy, 500_000, 3)).unwrap();
    let plan = engine.prepare(order(3, 0, Side::Sell, 400_000, 9)).unwrap().unwrap();
    assert_eq!(
        fills(&plan),
        vec![
            (2, MatchKind::Complementary, 1_800_000),
            (4, MatchKind::Complementary, 1_500_000),
            (1, MatchKind::Complementary, 1_200_000),
        ]
    );
    assert_eq!(plan.taker_fill_amount, U256::from(9_000_000));
    assert_eq!(plan.taker_receive_amount, U256::from(4_500_000));
}

#[test]
fn price_improvement_buys_more_shares_than_targeted_without_overspending() {
    let mut engine = Engine::new(U256::from(1)).unwrap();
    engine.rest(order(1, 0, Side::Sell, 500_000, 10)).unwrap();
    engine.rest(order(2, 0, Side::Sell, 600_000, 10)).unwrap();
    // Ten shares targeted at 0.70 funds ten at 0.50 plus three more at 0.60.
    let plan = engine.prepare(order(3, 0, Side::Buy, 700_000, 10)).unwrap().unwrap();
    assert_eq!(
        fills(&plan),
        vec![(1, MatchKind::Complementary, 10_000_000), (2, MatchKind::Complementary, 3_000_000)]
    );
    assert_eq!(plan.taker_fill_amount, U256::from(6_800_000));
    assert_eq!(plan.taker_receive_amount, U256::from(13_000_000));
    // 0.20 of collateral is left: not enough for a fourth share at 0.60.
    assert_eq!(plan.taker.remaining - plan.taker_fill_amount, U256::from(200_000));
    assert!(plan.taker_fill_amount <= plan.taker.remaining);
}

#[test]
fn ranks_mint_liquidity_by_effective_price_with_direct_asks() {
    let mut engine = Engine::new(U256::from(1)).unwrap();
    // Opposite-outcome bids at 0.30 and 0.50 are effective asks at 0.70 and 0.50.
    engine.rest(order(1, 1, Side::Buy, 300_000, 3)).unwrap();
    engine.rest(order(2, 0, Side::Sell, 600_000, 3)).unwrap();
    engine.rest(order(4, 1, Side::Buy, 500_000, 3)).unwrap();
    let plan = engine.prepare(order(3, 0, Side::Buy, 700_000, 9)).unwrap().unwrap();
    assert_eq!(
        fills(&plan),
        vec![
            (4, MatchKind::Mint, 1_500_000),
            (2, MatchKind::Complementary, 3_000_000),
            (1, MatchKind::Mint, 900_000),
        ]
    );
    assert_eq!(plan.taker_fill_amount, U256::from(1_500_000 + 1_800_000 + 2_100_000));
    assert_eq!(plan.taker_receive_amount, U256::from(9_000_000));
}

#[test]
fn ranks_merge_liquidity_by_effective_price_with_direct_bids() {
    let mut engine = Engine::new(U256::from(1)).unwrap();
    // Opposite-outcome asks at 0.60 and 0.40 are effective bids at 0.40 and 0.60.
    engine.rest(order(1, 1, Side::Sell, 600_000, 3)).unwrap();
    engine.rest(order(2, 0, Side::Buy, 500_000, 3)).unwrap();
    engine.rest(order(4, 1, Side::Sell, 400_000, 3)).unwrap();
    let plan = engine.prepare(order(3, 0, Side::Sell, 400_000, 9)).unwrap().unwrap();
    assert_eq!(
        fills(&plan),
        vec![
            (4, MatchKind::Merge, 3_000_000),
            (2, MatchKind::Complementary, 1_500_000),
            (1, MatchKind::Merge, 3_000_000),
        ]
    );
    assert_eq!(plan.taker_fill_amount, U256::from(9_000_000));
    assert_eq!(plan.taker_receive_amount, U256::from(1_800_000 + 1_500_000 + 1_200_000));
}

#[test]
fn leaves_remainders_below_one_maker_unit_unfilled() {
    // A 0.30 bid with 2.999999 collateral left funds nine whole shares. Filling the full
    // 2_999_999 would make Exchange._calculateTakingAmount round 9_999_996.67 shares.
    let mut engine = Engine::new(U256::from(1)).unwrap();
    let mut bid = order(1, 0, Side::Buy, 300_000, 10);
    bid.remaining = U256::from(2_999_999);
    engine.rest(bid).unwrap();
    let plan = engine.prepare(order(3, 0, Side::Sell, 300_000, 10)).unwrap().unwrap();
    assert_eq!(fills(&plan), vec![(1, MatchKind::Complementary, 2_700_000)]);
    assert_eq!(plan.taker_fill_amount, U256::from(9_000_000));
    assert_eq!(plan.taker_receive_amount, U256::from(2_700_000));

    // A maker holding only dust is skipped entirely.
    let mut engine = Engine::new(U256::from(1)).unwrap();
    let mut dust = order(1, 0, Side::Buy, 300_000, 10);
    dust.remaining = U256::from(299_999);
    engine.rest(dust).unwrap();
    assert!(engine.prepare(order(3, 0, Side::Sell, 300_000, 10)).unwrap().is_none());

    // Taker-side dust is left unspent as well.
    let mut engine = Engine::new(U256::from(1)).unwrap();
    engine.rest(order(1, 0, Side::Sell, 600_000, 3)).unwrap();
    let mut taker = order(3, 0, Side::Buy, 600_000, 3);
    taker.remaining = U256::from(1_300_000);
    let plan = engine.prepare(taker).unwrap().unwrap();
    assert_eq!(fills(&plan), vec![(1, MatchKind::Complementary, 2_000_000)]);
    assert_eq!(plan.taker_fill_amount, U256::from(1_200_000));
    assert_eq!(plan.taker.remaining - plan.taker_fill_amount, U256::from(100_000));
}

#[test]
fn identical_inputs_produce_identical_plans() {
    let makers = [
        order(1, 0, Side::Sell, 600_000, 4),
        order(2, 1, Side::Buy, 500_000, 2),
        order(4, 0, Side::Sell, 500_000, 1),
        order(5, 1, Side::Buy, 400_000, 7),
        order(6, 0, Side::Sell, 600_000, 2),
    ];
    let taker = order(3, 0, Side::Buy, 650_000, 12);
    let build = || {
        let mut engine = Engine::new(U256::from(1)).unwrap();
        for maker in &makers {
            engine.rest(maker.clone()).unwrap();
        }
        engine
    };
    let first = build().prepare(taker.clone()).unwrap().unwrap();
    let engine = build();
    for _ in 0..3 {
        assert_eq!(engine.prepare(taker.clone()).unwrap().unwrap(), first);
    }
    // 0.50 level in arrival order, then 0.60 until the 7.80 budget runs below one share.
    assert_eq!(
        fills(&first),
        vec![
            (2, MatchKind::Mint, 1_000_000),
            (4, MatchKind::Complementary, 1_000_000),
            (1, MatchKind::Complementary, 4_000_000),
            (5, MatchKind::Mint, 2_400_000),
        ]
    );
    assert_eq!(first.taker_fill_amount, U256::from(7_500_000));
}

/// Small deterministic generator so the property test needs no extra dependency.
struct XorShift(u64);

impl XorShift {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn chance(&mut self, out_of: u64) -> bool {
        self.below(out_of) == 0
    }

    fn side(&mut self) -> Side {
        if self.chance(2) { Side::Buy } else { Side::Sell }
    }

    fn price(&mut self) -> u64 {
        if self.chance(3) { self.below(SHARE - 1) + 1 } else { (self.below(9) + 1) * 100_000 }
    }

    /// A random resting order; `remaining` may carry dust or sit below one unit.
    fn resting(&mut self, id: u64) -> RestingOrder {
        let mut resting = order(0, self.below(2), self.side(), self.price(), self.below(6) + 1);
        resting.order.id = B256::from(U256::from(id));
        resting.order.maker = Address::repeat_byte(u8::try_from(self.below(4) + 1).unwrap());
        if !self.chance(3) {
            let max = u64::try_from(resting.order.maker_amount).unwrap();
            resting.remaining = U256::from(self.below(max) + 1);
        }
        resting
    }
}

fn price_of(order: &Order) -> u64 {
    let (shares, collateral) = match order.side {
        Side::Buy => (order.taker_amount, order.maker_amount),
        Side::Sell => (order.maker_amount, order.taker_amount),
    };
    u64::try_from(collateral / (shares / U256::from(SHARE))).unwrap()
}

/// Brute-force reference: sort eligible makers by effective price then arrival and greedily
/// fill whole units. Costs are derived per unit, independently of the engine's Exchange mirror.
fn reference(makers: &[RestingOrder], taker: &RestingOrder) -> Option<Plan> {
    struct Row<'a> {
        index: usize,
        effective: u64,
        kind: MatchKind,
        maker_unit: u64,
        lots: U256,
        maker: &'a RestingOrder,
    }
    let side = taker.order.side;
    let mut rows = Vec::new();
    for (index, maker) in makers.iter().enumerate() {
        if maker.order.maker == taker.order.maker {
            continue;
        }
        let same_token = maker.order.token_id == taker.order.token_id;
        let kind = match (side, maker.order.side, same_token) {
            (Side::Buy, Side::Sell, true) | (Side::Sell, Side::Buy, true) => {
                MatchKind::Complementary
            }
            (Side::Buy, Side::Buy, false) => MatchKind::Mint,
            (Side::Sell, Side::Sell, false) => MatchKind::Merge,
            _ => continue,
        };
        let price = price_of(&maker.order);
        let effective = if kind == MatchKind::Complementary { price } else { SHARE - price };
        let maker_unit = if maker.order.side == Side::Buy { price } else { SHARE };
        let lots = maker.remaining / U256::from(maker_unit);
        if lots.is_zero() {
            continue;
        }
        rows.push(Row { index, effective, kind, maker_unit, lots, maker });
    }
    rows.sort_by_key(|row| {
        let rank = match side {
            Side::Buy => row.effective,
            Side::Sell => SHARE - row.effective,
        };
        (rank, row.index)
    });

    let limit = price_of(&taker.order);
    let mut remaining = taker.remaining;
    let mut plan = Plan {
        taker: taker.clone(),
        makers: Vec::new(),
        taker_fill_amount: U256::ZERO,
        taker_receive_amount: U256::ZERO,
        taker_fee_amount: U256::ZERO,
    };
    for row in rows {
        let crosses = match side {
            Side::Buy => row.effective <= limit,
            Side::Sell => row.effective >= limit,
        };
        if !crosses {
            break;
        }
        let unit = U256::from(match side {
            Side::Buy => row.effective,
            Side::Sell => SHARE,
        });
        let affordable = remaining / unit;
        if affordable.is_zero() {
            break;
        }
        let lots = row.lots.min(affordable);
        let (cost, receive) = match side {
            Side::Buy => (lots * U256::from(row.effective), lots * U256::from(SHARE)),
            Side::Sell => (lots * U256::from(SHARE), lots * U256::from(row.effective)),
        };
        remaining -= cost;
        plan.taker_fill_amount += cost;
        plan.taker_receive_amount += receive;
        plan.makers.push(MakerFill {
            order_id: row.maker.order.id,
            maker: row.maker.order.maker,
            kind: row.kind,
            maker_fill_amount: lots * U256::from(row.maker_unit),
            maker_fee_amount: U256::ZERO,
        });
    }
    (!plan.makers.is_empty()).then_some(plan)
}

#[test]
fn matches_a_brute_force_reference_on_random_books() {
    let mut rng = XorShift(0x9E37_79B9_7F4A_7C15);
    let mut plans = 0;
    for round in 0..400u64 {
        let makers: Vec<_> =
            (0..rng.below(8) + 1).map(|i| rng.resting(round * 16 + i + 1)).collect();
        let taker = rng.resting(round * 16 + 15);
        let mut engine = Engine::new(U256::from(1)).unwrap();
        for maker in &makers {
            engine.rest(maker.clone()).unwrap();
        }
        let plan = engine.prepare(taker.clone()).unwrap();
        assert_eq!(plan, reference(&makers, &taker), "round {round}");
        assert_eq!(engine.prepare(taker.clone()).unwrap(), plan, "round {round} determinism");
        let Some(plan) = plan else {
            continue;
        };
        plans += 1;
        assert!(plan.taker_fill_amount <= taker.remaining, "round {round} overspent");
        let mut seen = std::collections::HashSet::new();
        for fill in &plan.makers {
            assert!(seen.insert(fill.order_id), "round {round} filled a maker twice");
            let maker = makers.iter().find(|m| m.order.id == fill.order_id).unwrap();
            assert!(fill.maker_fill_amount <= maker.remaining, "round {round} over-filled");
            let unit = match maker.order.side {
                Side::Buy => price_of(&maker.order),
                Side::Sell => SHARE,
            };
            assert!(
                (fill.maker_fill_amount % U256::from(unit)).is_zero(),
                "round {round} filled a fraction of a maker unit"
            );
        }
    }
    assert!(plans > 100, "only {plans} rounds produced a plan");
}
