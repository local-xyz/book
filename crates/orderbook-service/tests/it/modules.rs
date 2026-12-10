//! Market-module coverage on the real contracts: negative-risk candidates and "Other",
//! prepared and unprepared combinatorial conditions, and the local condition shape checks.
//!
//! Every test here is `#[ignore]`d like the rest of the real-contract suite; see
//! `exchange.rs` for the environment it needs.

use alloy::{primitives::U256, providers::Provider, rpc::types::TransactionRequest, sol};
use anyhow::{Context, Result, ensure};
use book_service::{
    QuoteService,
    contracts::market::CombinatorialModule,
    exchange::Exchange,
    rpc::OrderBookApiClient,
    types::rpc::{
        GetBookParameters, GetOrderParameters, NOT_FOUND_CODE, OrderStatus, PriceLevel, Rejection,
    },
};
use book_types::{ConditionId, MatchKind, Module, SHARE, Side};
use jsonrpsee::types::error::INVALID_PARAMS_CODE;

use crate::exchange::{Chain, Harness, gtc, rejection};

sol! {
    #[sol(rpc)]
    interface Balances {
        function balanceOf(address owner) external view returns (uint256);
        function balanceOf(address owner, uint256 id) external view returns (uint256);
    }
}

fn shares(count: u64) -> U256 {
    U256::from(count * SHARE)
}

fn level(price: u64, size: u64) -> PriceLevel {
    PriceLevel { price: U256::from(price), size: shares(size) }
}

/// Public message of a JSON-RPC call failure.
fn message(error: &jsonrpsee::core::client::Error) -> String {
    match error {
        jsonrpsee::core::client::Error::Call(object) => object.message().to_owned(),
        other => panic!("expected a JSON-RPC call error, got {other:?}"),
    }
}

/// Complementary, mint, and merge matches on `condition` through the adapter and the
/// Exchange, as `signed_quotes_execute_direct_mint_and_merge` does for the binary condition.
/// The taker pays 0.6 per share on buys and receives 0.4 per share on sells.
async fn execute_matrix(chain: &Chain, condition: ConditionId) -> Result<()> {
    let fixture = &chain.fixture;
    let provider = &chain.provider;
    let exchange = Exchange::new(fixture.exchange, provider.clone());
    let contract = chain.exchange();
    let positions = Balances::new(fixture.positions, provider.clone());
    let quotes = QuoteService::new(&chain.config("postgres://unused/unused")?)?;
    let (bob, carla) = (&chain.bob, &chain.carla);
    let (yes, no) = (condition.position_id(0), condition.position_id(1));
    for (kind, taker_side, maker_token, maker) in [
        (MatchKind::Complementary, Side::Buy, yes, chain.sell(carla, yes, 10, 600_000)?),
        (MatchKind::Mint, Side::Buy, no, chain.buy(carla, no, 10, 400_000)?),
        (MatchKind::Merge, Side::Sell, no, chain.sell(carla, no, 10, 600_000)?),
    ] {
        let (taker, spend) = match taker_side {
            Side::Buy => (chain.buy(bob, yes, 10, 600_000)?, U256::from(6_000_000)),
            Side::Sell => (chain.sell(bob, yes, 10, 400_000)?, shares(10)),
        };
        let block = provider
            .get_block_by_number(Default::default())
            .await?
            .context("missing latest block")?
            .header
            .hash;
        let before_taker = positions.balanceOf_1(bob.address(), yes).call().await?;
        let before_maker = positions.balanceOf_1(carla.address(), maker_token).call().await?;
        let prepared = exchange
            .prepare_match(
                &quotes,
                condition,
                taker.clone(),
                vec![maker.clone()],
                fixture.operator,
                block,
            )
            .await?
            .with_context(|| format!("no {kind:?} match on {condition:?}"))?;
        assert_eq!(prepared.plan().makers[0].kind, kind);
        assert_eq!(prepared.plan().makers[0].maker, carla.address());
        assert_eq!(prepared.plan().taker_fill_amount, spend);
        let receipt = provider
            .send_transaction(
                TransactionRequest::default()
                    .from(prepared.operator())
                    .to(prepared.exchange())
                    .input(prepared.calldata().into()),
            )
            .await?
            .get_receipt()
            .await?;
        ensure!(receipt.status(), "{kind:?} settlement reverted on {condition:?}");
        assert!(contract.getOrderStatus(chain.hash(&taker)).call().await?.filled);
        assert!(contract.getOrderStatus(chain.hash(&maker)).call().await?.filled);
        let after_taker = positions.balanceOf_1(bob.address(), yes).call().await?;
        let after_maker = positions.balanceOf_1(carla.address(), maker_token).call().await?;
        match taker_side {
            Side::Buy => assert_eq!(after_taker - before_taker, shares(10)),
            Side::Sell => assert_eq!(before_taker - after_taker, shares(10)),
        }
        match maker.side {
            Side::Buy => assert_eq!(after_maker - before_maker, shares(10)),
            Side::Sell => assert_eq!(before_maker - after_maker, shares(10)),
        }
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires forge, anvil, and pinned contract submodules"]
async fn neg_risk_candidate_executes_complementary_mint_and_merge() -> Result<()> {
    let chain = Chain::new().await?;
    let candidate = chain.candidates[0];
    assert_eq!(candidate.module(), Some(Module::NegRisk));
    assert_eq!(candidate.index(), 0);
    execute_matrix(&chain, candidate).await
}

#[tokio::test]
#[ignore = "requires forge, anvil, and pinned contract submodules"]
async fn neg_risk_other_executes_complementary_mint_and_merge() -> Result<()> {
    let chain = Chain::new().await?;
    assert!(chain.other.is_other());
    execute_matrix(&chain, chain.other).await
}

#[tokio::test]
#[ignore = "requires forge, anvil, and pinned contract submodules"]
async fn prepared_combinatorial_condition_executes_complementary_mint_and_merge() -> Result<()> {
    let chain = Chain::new().await?;
    let module =
        CombinatorialModule::new(chain.fixture.combinatorial_module, chain.provider.clone());
    assert!(module.isConditionPrepared(chain.combo_prepared.0).call().await?);
    execute_matrix(&chain, chain.combo_prepared).await
}

/// An unprepared combinatorial condition is refused as `unprepared` for buys and sells
/// alike, before any funding check; once anyone prepares it the same order is accepted and
/// a mint settles through the service.
#[tokio::test]
#[ignore = "requires forge, anvil, pinned contract submodules, and ORDERBOOK_TEST_DATABASE_URL"]
async fn unprepared_combinatorial_condition_is_rejected_until_prepared() -> Result<()> {
    let harness = Harness::new("unprepared").await?;
    let result = unprepared_until_prepared(&harness).await;
    harness.finish().await?;
    result
}

async fn unprepared_until_prepared(h: &Harness) -> Result<()> {
    let (service, client) = h.start().await?;
    let condition = h.combo_unprepared;
    let (yes, no) = (condition.position_id(0), condition.position_id(1));
    let module = CombinatorialModule::new(h.fixture.combinatorial_module, h.provider.clone());
    assert!(!module.isConditionPrepared(condition.0).call().await?);

    let buy = h.buy(&h.bob, yes, 10, 600_000)?;
    let refused = gtc(&client, buy.clone()).await.unwrap_err();
    assert_eq!(rejection(&refused), (-32003, Some(Rejection::Unprepared)));
    assert!(message(&refused).contains("not prepared"), "{}", message(&refused));
    // A sell has no positions either, but the reason reported is still preparation.
    let refused = gtc(&client, h.sell(&h.carla, yes, 10, 600_000)?).await.unwrap_err();
    assert_eq!(rejection(&refused), (-32003, Some(Rejection::Unprepared)));
    let unknown = client
        .get_order(GetOrderParameters { authorization: None, hash: h.hash(&buy) })
        .await
        .unwrap_err();
    assert_eq!(rejection(&unknown), (NOT_FOUND_CODE, None));

    // Preparation is permissionless; bob does it through the binding.
    h.impersonate(h.bob.address()).await?;
    let receipt = module
        .prepareCondition(h.combo_unprepared_legs.clone())
        .from(h.bob.address())
        .send()
        .await?
        .get_receipt()
        .await?;
    ensure!(receipt.status(), "prepareCondition reverted");
    assert!(module.isConditionPrepared(condition.0).call().await?);

    // The identical order is accepted now and rests: nothing else is on the condition.
    let rested = gtc(&client, buy).await?;
    assert_eq!(rested.entry.status, OrderStatus::Live);
    assert!(rested.trades.is_empty());
    // A NO buyer completes the collateral (0.6 + 0.4) and the match mints the pair.
    let matched = gtc(&client, h.buy(&h.carla, no, 10, 400_000)?).await?;
    assert_eq!(matched.entry.status, OrderStatus::Matched);
    assert_eq!(matched.trades.len(), 1);
    assert_eq!(matched.trades[0].condition_id, condition);
    assert_eq!(matched.trades[0].makers[0].kind, MatchKind::Mint);
    assert_eq!(matched.trades[0].makers[0].party.hash, rested.entry.hash);
    let book = client.get_book(GetBookParameters { condition_id: condition }).await?;
    assert!(book.yes.bids.is_empty() && book.no.bids.is_empty());
    service.stop().await?;
    Ok(())
}

/// Condition shapes no module can produce are refused as `invalid` before any chain read.
#[tokio::test]
#[ignore = "requires forge, anvil, pinned contract submodules, and ORDERBOOK_TEST_DATABASE_URL"]
async fn malformed_conditions_are_invalid_without_chain_reads() -> Result<()> {
    let harness = Harness::new("shape").await?;
    let result = malformed_conditions(&harness).await;
    harness.finish().await?;
    result
}

async fn malformed_conditions(h: &Harness) -> Result<()> {
    let (service, client) = h.start().await?;
    let with = |token: U256, edit: fn(&mut [u8; 32])| {
        let mut raw = token.to_be_bytes::<32>();
        edit(&mut raw);
        U256::from_be_bytes(raw)
    };
    let candidate = h.candidates[0].position_id(0);
    let cases: [(&str, U256, &str); 6] = [
        // Module byte 4 names no module. Had the chain been asked, `moduleById(4)` is zero and
        // the order would have come back `unfunded`; `invalid` proves the local decision.
        ("unknown module", with(h.yes, |raw| raw[0] = 4), "unknown market module"),
        ("module byte zero", with(h.yes, |raw| raw[0] = 0), "unknown market module"),
        ("reserved bits", with(h.yes, |raw| raw[20] = 1), "reserved bits"),
        ("binary with an index", with(h.yes, |raw| raw[30] = 1), "binary condition"),
        (
            "negative-risk index beyond Other",
            h.event.condition(h.event.arity() + 1).position_id(0),
            "index exceeds",
        ),
        (
            "negative-risk arity one",
            with(candidate, |raw| raw[17..19].copy_from_slice(&1u16.to_be_bytes())),
            "at least two",
        ),
    ];
    for (label, token, expected) in cases {
        let error = gtc(&client, h.buy(&h.bob, token, 10, 600_000)?).await.unwrap_err();
        assert_eq!(rejection(&error), (INVALID_PARAMS_CODE, Some(Rejection::Invalid)), "{label}");
        assert!(message(&error).contains(expected), "{label}: {}", message(&error));
    }
    // The valid neighbours of those shapes are accepted: Other itself and a candidate.
    for condition in [h.other, h.candidates[2]] {
        let rested = gtc(&client, h.buy(&h.bob, condition.position_id(0), 10, 400_000)?).await?;
        assert_eq!(rested.entry.status, OrderStatus::Live);
    }
    service.stop().await?;
    Ok(())
}

/// Books are kept per condition: a negative-risk candidate and the event's "Other" each have
/// their own levels, and a crossing taker on "Other" settles through the service.
#[tokio::test]
#[ignore = "requires forge, anvil, pinned contract submodules, and ORDERBOOK_TEST_DATABASE_URL"]
async fn neg_risk_conditions_have_independent_books() -> Result<()> {
    let harness = Harness::new("negrisk_book").await?;
    let result = neg_risk_books(&harness).await;
    harness.finish().await?;
    result
}

async fn neg_risk_books(h: &Harness) -> Result<()> {
    let (service, client) = h.start().await?;
    for condition in [h.candidates[0], h.other] {
        let (yes, no) = (condition.position_id(0), condition.position_id(1));
        // Nothing crosses: YES 0.40 bid vs 0.65 ask; no NO bid for a mint; asks sum above 1.
        gtc(&client, h.buy(&h.bob, yes, 10, 400_000)?).await?;
        gtc(&client, h.sell(&h.carla, yes, 5, 650_000)?).await?;
        gtc(&client, h.sell(&h.carla, no, 10, 700_000)?).await?;
        let book = client.get_book(GetBookParameters { condition_id: condition }).await?;
        assert_eq!(book.condition_id, condition);
        assert_eq!(book.yes.bids, vec![level(400_000, 10)]);
        assert_eq!(book.yes.asks, vec![level(650_000, 5)]);
        assert!(book.no.bids.is_empty());
        assert_eq!(book.no.asks, vec![level(700_000, 10)]);
    }
    let untouched = client.get_book(GetBookParameters { condition_id: h.candidates[1] }).await?;
    assert!(untouched.yes.bids.is_empty() && untouched.yes.asks.is_empty());
    assert!(untouched.no.bids.is_empty() && untouched.no.asks.is_empty());

    let matched = gtc(&client, h.buy(&h.bob, h.other.position_id(0), 5, 650_000)?).await?;
    assert_eq!(matched.entry.status, OrderStatus::Matched);
    assert_eq!(matched.trades.len(), 1);
    assert_eq!(matched.trades[0].condition_id, h.other);
    assert_eq!(matched.trades[0].makers[0].kind, MatchKind::Complementary);
    let book = client.get_book(GetBookParameters { condition_id: h.other }).await?;
    assert!(book.yes.asks.is_empty());
    assert_eq!(book.yes.bids, vec![level(400_000, 10)]);
    service.stop().await?;
    Ok(())
}
