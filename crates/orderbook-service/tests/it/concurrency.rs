//! Concurrency scenarios over HTTP against the real Exchange on Anvil and PostgreSQL.
//!
//! Admission gathers its chain evidence before taking the chain lock, so a cancel, a
//! competing taker, or a balance change can land between the unlocked reads and the locked
//! commit. These tests race real requests against each other and assert that whichever
//! interleaving happens, the wire-visible state (`submitOrder` responses, `getOrder`,
//! `getTrades`, `getBook`, on-chain `getOrderStatus`) stays consistent.
//!
//! Every test here is `#[ignore]`d: it needs `forge` and `anvil` on `PATH`, initialized
//! contract submodules under `tests/`, and `ORDERBOOK_TEST_DATABASE_URL`. Each test owns its own Anvil
//! node and database, so the tests may run in parallel.

use std::time::{Duration, Instant};

use alloy::{
    primitives::{B256, Bytes, U256},
    providers::{Provider, ext::AnvilApi},
    signers::{SignerSync, local::PrivateKeySigner},
    sol,
    sol_types::{Eip712Domain, SolStruct, eip712_domain},
};
use anyhow::{Context, Result, ensure};
use book_service::{
    rpc::OrderBookApiClient,
    storage::SettlementStatus,
    types::rpc::{
        CAPACITY_CODE, CancelAll, CancelAllParameters, CancelOrders, CancelOrdersParameters,
        GetBookParameters, GetOrderParameters, GetOrdersParameters, GetTradesParameters,
        NOT_FOUND_CODE, NotCancelledReason, OrderEntry, OrderStatus, OrderType, PageParameters,
        Rejection, SortDirection, Trade, TradeStatus,
    },
};
use book_types::{SHARE, SignatureType};
use futures::{StreamExt, future::join_all, stream};
use jsonrpsee::http_client::HttpClient;

use crate::exchange::{
    CHAIN_ID, Chain, Harness, Settled, WAIT, all_trades, await_order_status, gtc, rejection, submit,
};

/// Rejection code shared by `unfillable`, `unfunded`, and `unmatched`.
const REFUSED: i32 = -32003;
/// Rejection code shared by `cancelled`, `duplicate`, `matched`, and `pending`.
const CONFLICT: i32 = -32002;

// Cancellation typed data, reproduced independently of the service's private module.
mod typed {
    alloy::sol! {
        struct CancelAll { uint256 timestamp; }
        struct CancelOrders { bytes32[] orderHashes; }
    }
}

sol! {
    #[sol(rpc)]
    interface Collateral {
        function transfer(address to, uint256 amount) external returns (bool);
        function approve(address spender, uint256 amount) external returns (bool);
    }

    #[sol(rpc)]
    interface Positions {
        function safeTransferFrom(address from, address to, uint256 id, uint256 amount, bytes data) external;
        function balanceOf(address owner, uint256 id) external view returns (uint256);
    }
}

fn cancel_domain(chain: &Chain) -> Eip712Domain {
    eip712_domain! {
        name: "localxyz Orderbook",
        version: "1",
        chain_id: CHAIN_ID,
        verifying_contract: chain.fixture.exchange,
    }
}

fn eoa_cancel_orders(
    chain: &Chain,
    signer: &PrivateKeySigner,
    hashes: Vec<B256>,
) -> Result<CancelOrders> {
    let digest = typed::CancelOrders { orderHashes: hashes.clone() }
        .eip712_signing_hash(&cancel_domain(chain));
    Ok(CancelOrders {
        hashes,
        maker: signer.address(),
        signature: signer.sign_hash_sync(&digest)?.as_bytes().into(),
        signature_type: SignatureType::Eoa,
    })
}

fn eoa_cancel_all(chain: &Chain, signer: &PrivateKeySigner, timestamp: u64) -> Result<CancelAll> {
    let digest = typed::CancelAll { timestamp: U256::from(timestamp) }
        .eip712_signing_hash(&cancel_domain(chain));
    Ok(CancelAll {
        maker: signer.address(),
        signature: signer.sign_hash_sync(&digest)?.as_bytes().into(),
        signature_type: SignatureType::Eoa,
        timestamp,
    })
}

fn shares(count: u64) -> U256 {
    U256::from(count * SHARE)
}

fn everything() -> PageParameters {
    PageParameters { index: None, limit: 1000, sort: SortDirection::Asc }
}

async fn get_order(client: &HttpClient, hash: B256) -> Result<OrderEntry> {
    Ok(client.get_order(GetOrderParameters { authorization: None, hash }).await?)
}

/// A refused immediate order was never accepted, so it has no entry.
async fn assert_not_found(client: &HttpClient, hash: B256) {
    let error =
        client.get_order(GetOrderParameters { authorization: None, hash }).await.unwrap_err();
    assert_eq!(rejection(&error), (NOT_FOUND_CODE, None));
}

/// Trades referencing `hash` as maker or taker, oldest first.
async fn trades_for(client: &HttpClient, hash: B256) -> Result<Vec<Trade>> {
    Ok(client
        .get_trades(GetTradesParameters {
            account: None,
            condition_id: None,
            hash: Some(hash),
            id: None,
            status: None,
            page: everything(),
        })
        .await?)
}

/// Maker asset committed to trades referencing `maker_hash` as a maker.
fn maker_fills(trades: &[Trade], maker_hash: B256) -> U256 {
    trades
        .iter()
        .flat_map(|trade| trade.makers.iter())
        .filter(|maker| maker.party.hash == maker_hash)
        .fold(U256::ZERO, |total, maker| total + maker.party.amount)
}

/// Deterministic signers beyond the fixture's `bob` and `carla`, funded with collateral from
/// `bob` and approved for the Exchange so each can take as an independent buyer. Needs
/// auto-mine on.
async fn fund_buyers(
    chain: &Chain,
    count: u64,
    collateral_each: u64,
) -> Result<Vec<PrivateKeySigner>> {
    let collateral = Collateral::new(chain.fixture.collateral, chain.provider.clone());
    chain.impersonate(chain.bob.address()).await?;
    let mut buyers = Vec::with_capacity(count as usize);
    for index in 0..count {
        let signer = PrivateKeySigner::from_bytes(&B256::from(U256::from(0x7A4E_0000 + index)))?;
        let funded = collateral
            .transfer(signer.address(), U256::from(collateral_each))
            .from(chain.bob.address())
            .send()
            .await?
            .get_receipt()
            .await?;
        ensure!(funded.status(), "collateral transfer reverted");
        chain.impersonate(signer.address()).await?;
        let approved = collateral
            .approve(chain.fixture.exchange, U256::MAX)
            .from(signer.address())
            .send()
            .await?
            .get_receipt()
            .await?;
        ensure!(approved.status(), "collateral approval reverted");
        buyers.push(signer);
    }
    Ok(buyers)
}

/// Eight takers from eight accounts hit one resting maker at once. Exactly one trade is
/// committed; the rest are refused as `unmatched` (planned after the reservation was
/// visible) or `pending` (planned before it, then gated under the lock). The maker is never
/// reserved beyond its size.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires forge, anvil, pinned contract submodules, and ORDERBOOK_TEST_DATABASE_URL"]
async fn concurrent_takers_against_one_maker_never_over_reserve() -> Result<()> {
    let harness = Harness::new("race_takers").await?;
    let result = concurrent_takers(&harness).await;
    harness.finish().await?;
    result
}

async fn concurrent_takers(h: &Harness) -> Result<()> {
    let buyers = fund_buyers(h, 8, 50_000_000).await?;
    let (service, client) = h.start().await?;
    h.provider.anvil_set_auto_mine(false).await?;
    let maker = h.sell(&h.carla, h.yes, 10, 600_000)?;
    let maker_hash = h.hash(&maker);
    assert_eq!(gtc(&client, maker).await?.entry.status, OrderStatus::Live);

    let takers =
        buyers.iter().map(|buyer| h.buy(buyer, h.yes, 10, 600_000)).collect::<Result<Vec<_>>>()?;
    let results = tokio::time::timeout(
        WAIT,
        join_all(
            takers.iter().cloned().map(|taker| submit(&client, taker, OrderType::Fok, None, None)),
        ),
    )
    .await
    .context("concurrent takers did not complete")?;

    let (mut matched, mut unmatched, mut pending) = (Vec::new(), 0, 0);
    for (taker, result) in takers.iter().zip(results) {
        match result {
            Ok(response) => {
                assert_eq!(response.entry.status, OrderStatus::Matched);
                assert_eq!(response.entry.remaining, U256::ZERO);
                assert_eq!(response.trades.len(), 1);
                assert_eq!(response.trades[0].status(), TradeStatus::Pending);
                assert_eq!(response.trades[0].taker.hash, h.hash(taker));
                assert_eq!(response.trades[0].makers[0].party.hash, maker_hash);
                matched.push(response);
            }
            Err(error) => match rejection(&error) {
                (REFUSED, Some(Rejection::Unmatched | Rejection::Unfillable)) => unmatched += 1,
                (CONFLICT, Some(Rejection::Pending)) => pending += 1,
                other => panic!("unexpected taker outcome {other:?}"),
            },
        }
    }
    eprintln!(
        "concurrent takers: {} matched, {unmatched} unmatched/unfillable, {pending} pending",
        matched.len()
    );
    assert_eq!(matched.len(), 1, "exactly one taker may fill the maker");
    assert_eq!(unmatched + pending, 7);

    // Durable invariant: reservations against the maker never exceed its size, and the
    // remaining the service reports is the size net of those reservations.
    let maker_trades = trades_for(&client, maker_hash).await?;
    assert_eq!(maker_trades.len(), 1);
    assert_eq!(maker_trades[0].id, matched[0].trades[0].id);
    let filled = maker_fills(&maker_trades, maker_hash);
    assert!(filled <= shares(10), "maker over-reserved: {filled}");
    let entry = get_order(&client, maker_hash).await?;
    assert_eq!(entry.remaining, shares(10) - filled);
    assert_eq!(
        entry.status,
        if filled == shares(10) { OrderStatus::Matched } else { OrderStatus::Live }
    );
    assert_eq!(all_trades(&client).await?.len(), 1);
    // Refused takers were never accepted.
    for taker in &takers {
        let hash = h.hash(taker);
        if hash != matched[0].entry.hash {
            assert_not_found(&client, hash).await;
        }
    }
    let book = client.get_book(GetBookParameters { condition_id: h.condition }).await?;
    assert!(book.yes.asks.is_empty() && book.yes.bids.is_empty());
    service.stop().await?;
    Ok(())
}

/// The same signed order submitted eight times at once is accepted exactly once; the other
/// submissions are refused as duplicates by the locked re-check even though the unlocked
/// duplicate read may have seen nothing.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires forge, anvil, pinned contract submodules, and ORDERBOOK_TEST_DATABASE_URL"]
async fn concurrent_identical_submissions_yield_one_order() -> Result<()> {
    let harness = Harness::new("race_duplicate").await?;
    let result = identical_submissions(&harness).await;
    harness.finish().await?;
    result
}

async fn identical_submissions(h: &Harness) -> Result<()> {
    let (service, client) = h.start().await?;
    let order = h.buy(&h.bob, h.yes, 10, 400_000)?;
    let hash = h.hash(&order);
    let results = tokio::time::timeout(WAIT, join_all((0..8).map(|_| gtc(&client, order.clone()))))
        .await
        .context("concurrent submissions did not complete")?;
    let (mut accepted, mut duplicate) = (Vec::new(), 0);
    for result in results {
        match result {
            Ok(response) => {
                assert_eq!(response.entry.hash, hash);
                assert_eq!(response.entry.status, OrderStatus::Live);
                assert!(response.trades.is_empty());
                accepted.push(response.entry);
            }
            Err(error) => match rejection(&error) {
                (CONFLICT, Some(Rejection::Duplicate | Rejection::Matched)) => duplicate += 1,
                other => panic!("unexpected duplicate outcome {other:?}"),
            },
        }
    }
    eprintln!("identical submissions: {} accepted, {duplicate} duplicate", accepted.len());
    assert_eq!(accepted.len(), 1);
    assert_eq!(duplicate, 7);

    let listed = client
        .get_orders(GetOrdersParameters {
            authorization: None,
            condition_id: None,
            maker: Some(h.bob.address()),
            status: None,
            page: everything(),
        })
        .await?;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].hash, hash);
    assert_eq!(listed[0].sequence, accepted[0].sequence);
    assert_eq!(get_order(&client, hash).await?.sequence, accepted[0].sequence);
    assert_eq!(client.health().await?.orders, 1);
    let book = client.get_book(GetBookParameters { condition_id: h.condition }).await?;
    assert_eq!(book.yes.bids.len(), 1);
    assert_eq!(book.yes.bids[0].size, shares(10));
    service.stop().await?;
    Ok(())
}

/// Wall-clock latency of one crossing FOK submission against this node and database, used to
/// spread race delays across the taker's in-flight window instead of guessing at machine
/// speed. Returns the committed trade's transaction hash once it is mined.
async fn crossing_latency(h: &Harness, client: &HttpClient) -> Result<(Duration, B256)> {
    let maker = h.sell(&h.carla, h.yes, 10, 600_000)?;
    assert_eq!(gtc(client, maker).await?.entry.status, OrderStatus::Live);
    let taker = h.buy(&h.bob, h.yes, 10, 600_000)?;
    let started = Instant::now();
    let response = submit(client, taker, OrderType::Fok, None, None).await?;
    let elapsed = started.elapsed();
    assert_eq!(response.trades.len(), 1);
    let transaction_hash = h.settled(&response.trades[0]).await?.transaction_hash;
    h.await_trade(client, transaction_hash, SettlementStatus::Mined).await?;
    eprintln!("crossing submission latency: {elapsed:?}");
    Ok((elapsed, transaction_hash))
}

/// Outcome of one maker-side race against a crossing FOK taker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RaceOutcome {
    /// The maker left the book first; the taker was refused and nothing references the maker.
    MakerGone,
    /// The taker committed first; the maker is matched and the later request saw that.
    TakerWon,
}

/// Rest a fresh maker, race `contend` (a cancellation or other maker-side change) against a
/// crossing FOK taker, and assert the round ended in exactly one consistent state. Returns
/// which side won and the committed trade, if any, after it has been mined so the pending
/// gate does not leak into the next round.
async fn race_maker<F, Fut>(
    h: &Harness,
    client: &HttpClient,
    delay: Duration,
    contend: F,
) -> Result<(RaceOutcome, Option<Settled>)>
where
    F: FnOnce(OrderEntry) -> Fut,
    Fut: Future<Output = Result<Vec<B256>>>,
{
    let maker = h.sell(&h.carla, h.yes, 10, 600_000)?;
    let maker_hash = h.hash(&maker);
    let rested = gtc(client, maker).await?.entry;
    assert_eq!(rested.status, OrderStatus::Live);
    let taker = h.buy(&h.bob, h.yes, 10, 600_000)?;
    let taker_hash = h.hash(&taker);
    let (taken, cancelled) = tokio::time::timeout(
        WAIT,
        futures::future::join(submit(client, taker, OrderType::Fok, None, None), async {
            tokio::time::sleep(delay).await;
            contend(rested).await
        }),
    )
    .await
    .context("race did not complete")?;
    let cancelled = cancelled?;
    let entry = get_order(client, maker_hash).await?;
    let trades = trades_for(client, maker_hash).await?;
    match taken {
        Ok(response) => {
            assert_eq!(response.entry.status, OrderStatus::Matched);
            assert_eq!(response.trades.len(), 1);
            let trade = &response.trades[0];
            assert_eq!(trade.makers.len(), 1);
            assert_eq!(trade.makers[0].party.hash, maker_hash);
            assert_eq!(trade.makers[0].party.amount, shares(10));
            assert!(cancelled.is_empty(), "a matched maker must not also be cancelled");
            assert_eq!(entry.status, OrderStatus::Matched);
            assert_eq!(entry.remaining, U256::ZERO);
            assert_eq!(trades.len(), 1);
            assert_eq!(trades[0].id, trade.id);
            assert_eq!(get_order(client, taker_hash).await?.status, OrderStatus::Matched);
            let transaction_hash = h.settled(trade).await?.transaction_hash;
            let mined = h.await_trade(client, transaction_hash, SettlementStatus::Mined).await?;
            Ok((RaceOutcome::TakerWon, Some(mined)))
        }
        Err(error) => {
            match rejection(&error) {
                (REFUSED, Some(Rejection::Unmatched | Rejection::Unfillable)) => {}
                other => panic!("unexpected taker outcome {other:?}"),
            }
            assert_eq!(cancelled, vec![maker_hash], "the refused taker's maker must be gone");
            assert_eq!(entry.status, OrderStatus::Cancelled);
            assert_eq!(entry.remaining, shares(10));
            assert!(trades.is_empty(), "a cancelled maker must not be referenced by a trade");
            assert_not_found(client, taker_hash).await;
            Ok((RaceOutcome::MakerGone, None))
        }
    }
}

/// `cancelOrders` on a resting maker races a crossing taker. Ten rounds give the taker a head
/// start spread across its own measured latency so both orders of arrival occur; each round
/// ends either with the maker cancelled and the taker refused, or with the trade committed
/// and the cancel reporting the maker as `matched`. Never both.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires forge, anvil, pinned contract submodules, and ORDERBOOK_TEST_DATABASE_URL"]
async fn cancel_racing_a_crossing_taker_is_consistent() -> Result<()> {
    let harness = Harness::new("race_cancel").await?;
    let result = cancel_race(&harness).await;
    harness.finish().await?;
    result
}

async fn cancel_race(h: &Harness) -> Result<()> {
    let (service, client) = h.start().await?;
    let client = &client;
    let (latency, _) = crossing_latency(h, client).await?;
    let (mut maker_gone, mut taker_won) = (0, 0);
    for round in 0..10u32 {
        let (outcome, _) = race_maker(h, client, latency * round / 10, |rested| async move {
            let response = client
                .cancel_orders(CancelOrdersParameters {
                    cancel: eoa_cancel_orders(h, &h.carla, vec![rested.hash])?,
                })
                .await?;
            if response.cancelled.is_empty() {
                assert_eq!(response.not_cancelled.len(), 1);
                assert_eq!(response.not_cancelled[0].hash, rested.hash);
                assert_eq!(response.not_cancelled[0].reason, NotCancelledReason::Matched);
            } else {
                assert!(response.not_cancelled.is_empty());
                assert_eq!(response.cancelled[0].status, OrderStatus::Cancelled);
            }
            Ok(response.cancelled.iter().map(|entry| entry.hash).collect())
        })
        .await?;
        match outcome {
            RaceOutcome::MakerGone => maker_gone += 1,
            RaceOutcome::TakerWon => taker_won += 1,
        }
    }
    eprintln!("cancelOrders race: {maker_gone} cancel-first, {taker_won} taker-first");
    assert_eq!(maker_gone + taker_won, 10);
    let trades = h.all_settled(client).await?;
    assert_eq!(trades.len(), taker_won + 1);
    assert!(trades.iter().all(|trade| trade.status == SettlementStatus::Mined));
    assert_eq!(client.health().await?.orders, 0);
    service.stop().await?;
    Ok(())
}

/// `cancelAll` with a cutoff at the maker's acceptance second races a crossing taker. The
/// storage rule is the same one an expiry sweep relies on: a live row may only be reserved if
/// the locked re-read still finds it live.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires forge, anvil, pinned contract submodules, and ORDERBOOK_TEST_DATABASE_URL"]
async fn cancel_all_racing_a_crossing_taker_is_consistent() -> Result<()> {
    let harness = Harness::new("race_cancel_all").await?;
    let result = cancel_all_race(&harness).await;
    harness.finish().await?;
    result
}

async fn cancel_all_race(h: &Harness) -> Result<()> {
    let (service, client) = h.start().await?;
    let client = &client;
    let (latency, _) = crossing_latency(h, client).await?;
    let (mut maker_gone, mut taker_won) = (0, 0);
    for round in 0..10u32 {
        let (outcome, _) = race_maker(h, client, latency * round / 10, |rested| async move {
            let response = client
                .cancel_all(CancelAllParameters {
                    cancel: eoa_cancel_all(h, &h.carla, rested.received_at)?,
                })
                .await?;
            assert!(response.not_cancelled.is_empty());
            // Earlier rounds left every other carla order matched or cancelled.
            assert!(response.cancelled.len() <= 1);
            Ok(response.cancelled.iter().map(|entry| entry.hash).collect())
        })
        .await?;
        match outcome {
            RaceOutcome::MakerGone => maker_gone += 1,
            RaceOutcome::TakerWon => taker_won += 1,
        }
    }
    eprintln!("cancelAll race: {maker_gone} cancel-first, {taker_won} taker-first");
    assert_eq!(maker_gone + taker_won, 10);
    assert_eq!(all_trades(client).await?.len(), taker_won + 1);
    assert_eq!(client.health().await?.orders, 0);
    service.stop().await?;
    Ok(())
}

/// With a single submission permit, a burst of submissions is partly refused with the
/// capacity code while reads, which own their own permits, all succeed.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires forge, anvil, pinned contract submodules, and ORDERBOOK_TEST_DATABASE_URL"]
async fn reads_are_served_while_submits_saturate_their_permits() -> Result<()> {
    let mut harness = Harness::new("race_permits").await?;
    harness.config.admission.max_concurrent_requests = 1;
    harness.config.max_concurrent_reads = 8;
    let result = reads_under_saturation(&harness).await;
    harness.finish().await?;
    result
}

async fn reads_under_saturation(h: &Harness) -> Result<()> {
    let (service, client) = h.start().await?;
    let client = &client;
    h.provider.anvil_set_auto_mine(false).await?;
    let resting = gtc(client, h.buy(&h.bob, h.yes, 1, 400_000)?).await?.entry.hash;
    let (mut accepted, mut capacity, mut reads) = (0usize, 0usize, 0usize);
    // One burst almost always collides on the single permit; a few are allowed so the
    // assertion does not depend on request scheduling.
    for _wave in 0..5 {
        let submits =
            (0..6).map(|_| h.buy(&h.bob, h.yes, 1, 400_000)).collect::<Result<Vec<_>>>()?;
        let reading = stream::iter((0..20u64).map(|index| async move {
            match index % 4 {
                0 => client
                    .get_book(GetBookParameters { condition_id: h.condition })
                    .await
                    .map(|_| ()),
                1 => client
                    .get_order(GetOrderParameters { authorization: None, hash: resting })
                    .await
                    .map(|_| ()),
                2 => client.health().await.map(|_| ()),
                _ => client
                    .get_orders(GetOrdersParameters {
                        authorization: None,
                        condition_id: Some(h.condition),
                        maker: None,
                        status: Some(OrderStatus::Live),
                        page: everything(),
                    })
                    .await
                    .map(|_| ()),
            }
        }))
        // Never more in flight than the read permits, so a capacity error can only come
        // from reads being starved by submissions.
        .buffer_unordered(8)
        .collect::<Vec<_>>();
        let submitting = join_all(
            submits.into_iter().map(|order| submit(client, order, OrderType::Gtc, None, None)),
        );
        let (read, submitted) =
            tokio::time::timeout(WAIT, futures::future::join(reading, submitting))
                .await
                .context("burst did not complete")?;
        for result in read {
            if let Err(error) = &result {
                panic!("read failed during submission burst: {:?}", rejection(error));
            }
            reads += 1;
        }
        for result in submitted {
            match result {
                Ok(response) => {
                    assert_eq!(response.entry.status, OrderStatus::Live);
                    accepted += 1;
                }
                Err(error) => {
                    let (code, data) = rejection(&error);
                    assert_eq!((code, data), (CAPACITY_CODE, None));
                    capacity += 1;
                }
            }
        }
        if capacity > 0 {
            break;
        }
    }
    eprintln!("permit saturation: {accepted} accepted, {capacity} capacity, {reads} reads");
    assert!(capacity > 0, "no submission was refused for capacity");
    assert!(accepted > 0, "the single permit admitted nothing");
    assert_eq!(client.health().await?.orders, accepted as u64 + 1);
    service.stop().await?;
    Ok(())
}

/// A maker's positions are transferred away while a crossing taker is in flight. Depending
/// on where the transfer lands relative to the taker's pinned snapshot, the taker is refused
/// (`unmatched` when the maker was validated after the drain and closed as invalid,
/// `unfillable` when only the Exchange simulation refused it), or the trade commits and then
/// either confirms (the transfer came too late and reverted) or fails at finality (the
/// transfer came first). A confirmed trade and a successful drain are mutually exclusive,
/// and the order statuses track the finalized receipt.
///
/// Gas estimation is pinned to the same snapshot block as validation and simulation, so a
/// drain landing after the snapshot commits the trade and resolves at finality instead of
/// surfacing as an estimation error.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires forge, anvil, pinned contract submodules, and ORDERBOOK_TEST_DATABASE_URL"]
async fn maker_drained_while_a_crossing_taker_is_in_flight_is_consistent() -> Result<()> {
    let harness = Harness::new("race_drain").await?;
    let result = drained_maker(&harness).await;
    harness.finish().await?;
    result
}

async fn drained_maker(h: &Harness) -> Result<()> {
    let (service, client) = h.start().await?;
    let positions = Positions::new(h.fixture.positions, h.provider.clone());
    let carla = h.carla.address();
    let sink = PrivateKeySigner::from_bytes(&B256::from(U256::from(0x51_4Eu64)))?.address();
    h.impersonate(carla).await?;
    h.impersonate(sink).await?;
    // Calibrate, and finalize the calibration trade so only this test's races are unresolved.
    let (latency, warm_up) = crossing_latency(h, &client).await?;
    assert!(h.finalize_transaction(warm_up).await?.status());
    h.await_trade(&client, warm_up, SettlementStatus::Confirmed).await?;
    let (mut confirmed, mut failed, mut unmatched, mut unfillable) = (0, 0, 0, 0);
    const ROUNDS: u32 = 8;
    for round in 0..ROUNDS {
        let maker = h.sell(&h.carla, h.yes, 10, 600_000)?;
        let maker_hash = h.hash(&maker);
        assert_eq!(gtc(&client, maker).await?.entry.status, OrderStatus::Live);
        let before = positions.balanceOf(carla, h.yes).call().await?;
        assert!(before >= shares(10));
        let sink_before = positions.balanceOf(sink, h.yes).call().await?;
        let taker = h.buy(&h.bob, h.yes, 10, 600_000)?;
        let taker_hash = h.hash(&taker);
        // Spread the drain from the taker's start to past its completion.
        let delay = latency * 2 * round / ROUNDS;
        let (taken, _drain) = tokio::time::timeout(
            WAIT,
            futures::future::join(submit(&client, taker, OrderType::Fok, None, None), async {
                tokio::time::sleep(delay).await;
                // A transfer of the whole balance after the trade executed cannot be
                // estimated or mined; either way the balances below tell what happened.
                // Wait for inclusion so the balance read is not ahead of the pool. Poll the
                // receipt directly and bound the wait: when the drain and the settlement
                // reach Anvil's auto-miner together, the drain has been observed to stay
                // in the pool without a block of its own. Force one block, then give up;
                // the balance reads below decide what actually happened.
                let pending = positions
                    .safeTransferFrom(carla, sink, h.yes, before, Bytes::new())
                    .from(carla)
                    .send()
                    .await
                    .ok()?;
                let hash = *pending.tx_hash();
                for attempt in 0..80u32 {
                    if let Ok(Some(receipt)) = h.provider.get_transaction_receipt(hash).await {
                        return Some(receipt.status());
                    }
                    if attempt == 40 {
                        h.provider.anvil_mine(Some(1), None).await.ok()?;
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                None
            }),
        )
        .await
        .context("drain race did not complete")?;
        let drained = positions.balanceOf(sink, h.yes).call().await? > sink_before;
        let maker_trades = trades_for(&client, maker_hash).await?;
        match taken {
            Ok(response) => {
                assert_eq!(response.trades.len(), 1);
                let transaction_hash = h.settled(&response.trades[0]).await?.transaction_hash;
                assert_eq!(maker_trades.len(), 1);
                assert_eq!(get_order(&client, maker_hash).await?.status, OrderStatus::Matched);
                let receipt = h.finalize_transaction(transaction_hash).await?;
                let drained_now = positions.balanceOf(sink, h.yes).call().await? > sink_before;
                assert_ne!(
                    receipt.status(),
                    drained_now,
                    "the maker cannot both settle and move its whole balance"
                );
                if receipt.status() {
                    let trade = h
                        .await_trade(&client, transaction_hash, SettlementStatus::Confirmed)
                        .await?;
                    assert!(trade.confirmed_at.is_some());
                    assert_eq!(h.order_status(maker_hash).await?, (true, U256::ZERO));
                    assert_eq!(get_order(&client, maker_hash).await?.status, OrderStatus::Matched);
                    assert_eq!(get_order(&client, taker_hash).await?.status, OrderStatus::Matched);
                    confirmed += 1;
                } else {
                    let trade = h
                        .await_trade(&client, transaction_hash, SettlementStatus::Reverted)
                        .await?;
                    assert_eq!(trade.status(), TradeStatus::Failed);
                    assert!(trade.confirmed_at.is_some());
                    assert_eq!(h.order_status(maker_hash).await?, (false, U256::ZERO));
                    // The drain is still in effect, so recovery blames the reopened maker
                    // and closes it as invalid with its size intact.
                    let reopened =
                        await_order_status(&client, maker_hash, OrderStatus::Invalid).await?;
                    assert_eq!(reopened.remaining, shares(10));
                    assert_eq!(reopened.reserved, U256::ZERO);
                    let taker_entry = get_order(&client, taker_hash).await?;
                    assert_eq!(taker_entry.status, OrderStatus::Cancelled);
                    failed += 1;
                }
            }
            Err(error) => {
                assert!(maker_trades.is_empty());
                let status = get_order(&client, maker_hash).await?.status;
                match rejection(&error) {
                    (REFUSED, Some(Rejection::Unmatched)) => {
                        // The maker was validated after the drain and closed as invalid.
                        assert!(drained, "a taker was refused although the maker was funded");
                        assert_eq!(status, OrderStatus::Invalid);
                        unmatched += 1;
                    }
                    (REFUSED, Some(Rejection::Unfillable)) => {
                        // The Exchange refused the match; the maker rests unfunded.
                        assert!(drained, "a taker was refused although the maker was funded");
                        assert_eq!(status, OrderStatus::Live);
                        unfillable += 1;
                    }
                    other => panic!("unexpected taker outcome {other:?} after drain {drained}"),
                }
                assert_not_found(&client, taker_hash).await;
            }
        }
        // Restore the maker's funding and clear the book for the next round.
        let stranded = positions.balanceOf(sink, h.yes).call().await?;
        if !stranded.is_zero() {
            let restored = positions
                .safeTransferFrom(sink, carla, h.yes, stranded, Bytes::new())
                .from(sink)
                .send()
                .await?
                .get_receipt()
                .await?;
            ensure!(restored.status(), "restoring the maker balance reverted");
        }
        let cleared = client
            .cancel_orders(CancelOrdersParameters {
                cancel: eoa_cancel_orders(h, &h.carla, vec![maker_hash])?,
            })
            .await?;
        let status = get_order(&client, maker_hash).await?.status;
        assert!(matches!(status, OrderStatus::Cancelled | OrderStatus::Matched), "{status:?}");
        assert_eq!(cleared.cancelled.len() + cleared.not_cancelled.len(), 1);
    }
    eprintln!(
        "drain race: {confirmed} confirmed, {failed} failed, {unmatched} unmatched, {unfillable} unfillable"
    );
    assert_eq!(confirmed + failed + unmatched + unfillable, ROUNDS as usize);
    let trades = h.all_settled(&client).await?;
    assert_eq!(trades.len(), confirmed + failed + 1);
    assert!(trades.iter().all(|trade| {
        matches!(trade.status, SettlementStatus::Confirmed | SettlementStatus::Reverted)
    }));
    assert_eq!(client.health().await?.orders, 0);
    service.stop().await?;
    Ok(())
}
