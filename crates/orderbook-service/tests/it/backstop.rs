//! LMSR backstop scenarios over HTTP against the fixture's `TradingPolicy` and `BinaryLmsr`
//! on Anvil: a `fak` order's residual is quoted and permitted, the trader executes the
//! permit on the pool, and the recovery worker resolves the permit from finalized state.
//!
//! Every test here is `#[ignore]`d: it needs `forge` and `anvil` on `PATH`, initialized
//! contract submodules under `tests/`, and `ORDERBOOK_TEST_DATABASE_URL`.

use std::time::Duration;

use alloy::{
    primitives::{Address, B256, U256},
    providers::{Provider, ext::AnvilApi},
    signers::local::PrivateKeySigner,
    sol,
};
use anyhow::{Context, Result, ensure};
use book_service::{
    rpc::OrderBookApiClient,
    storage::{OrderBookStorage, PermitStatus},
    types::rpc::{
        BackstopQuote, CapabilitiesPool, GetBookParameters, HealthBackstopPermits, HealthPool,
        OrderStatus, OrderType, Rejection, SubmitOrderResponse,
    },
};
use book_types::{SHARE, Side};
use jsonrpsee::{http_client::HttpClient, types::error::INVALID_PARAMS_CODE};

use crate::exchange::{
    CHAIN_ID, Harness, WAIT, diagnostics, gtc, rejection, submit, submit_backstop,
};

sol! {
    #[sol(rpc)]
    interface Balances {
        function balanceOf(address owner) external view returns (uint256);
        function balanceOf(address owner, uint256 id) external view returns (uint256);
    }

    #[sol(rpc)]
    interface Approvals {
        function approve(address spender, uint256 amount) external returns (bool);
        function setApprovalForAll(address operator, bool approved) external;
    }
}

/// Permit lifetime the harness configures (`Chain::backstop_config`).
const LIFETIME: u64 = 30;
/// Blocks to mine so that Anvil's `finalized` head (`latest − 64`) passes the latest block.
const FINALITY: u64 = 70;

fn shares(count: u64) -> U256 {
    U256::from(count * SHARE)
}

/// Mine one block so the admission snapshot carries a fresh timestamp: Anvil only mines on
/// transactions, and a stale pinned block would put `deadline` in the past.
async fn fresh_block(h: &Harness) -> Result<()> {
    h.provider.anvil_mine(Some(1), None).await?;
    Ok(())
}

/// Rest one ask of ten YES at `price` from carla so a `fak` buy of twenty has a cross and a
/// residual of ten shares' worth.
async fn thin_ask(h: &Harness, client: &HttpClient, price: u64) -> Result<B256> {
    let ask = gtc(client, h.sell(&h.carla, h.yes, 10, price)?).await?;
    ensure!(ask.entry.status == OrderStatus::Live);
    Ok(ask.entry.hash)
}

/// Submit a `fak` buy of twenty YES at `price` from bob with a backstop request.
async fn fak_buy(
    h: &Harness,
    client: &HttpClient,
    price: u64,
    slippage_bps: u16,
) -> Result<SubmitOrderResponse> {
    fresh_block(h).await?;
    Ok(submit_backstop(client, h.buy(&h.bob, h.yes, 20, price)?, OrderType::Fak, slippage_bps)
        .await?)
}

/// Poll `getCapabilities` until the permit counts equal `expected`.
async fn await_permits(client: &HttpClient, expected: HealthBackstopPermits) -> Result<()> {
    tokio::time::timeout(WAIT, async {
        loop {
            if diagnostics(client).await?.backstop.permits == expected {
                return Ok::<_, anyhow::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .with_context(|| format!("permit counts never reached {expected:?}"))?
}

/// Grant the pool the allowance the permit needs and execute it from `trader` as the
/// client batch would; returns the trade's transaction hash.
async fn execute_permit(
    h: &Harness,
    trader: &PrivateKeySigner,
    permit: &BackstopQuote,
) -> Result<B256> {
    let pool = h.backstop_pool();
    let from = trader.address();
    h.impersonate(from).await?;
    let receipt = match permit.side {
        Side::Buy => {
            Approvals::new(h.fixture.collateral, h.provider.clone())
                .approve(permit.pool, permit.amount)
                .from(from)
                .send()
                .await?
                .get_receipt()
                .await?;
            pool.buy(
                permit.outcome,
                permit.amount,
                permit.minimum_output,
                U256::from(permit.deadline),
                permit.nonce,
                permit.authorization.clone(),
            )
            .from(from)
            .send()
            .await?
            .get_receipt()
            .await?
        }
        Side::Sell => {
            Approvals::new(h.fixture.positions, h.provider.clone())
                .setApprovalForAll(permit.pool, true)
                .from(from)
                .send()
                .await?
                .get_receipt()
                .await?;
            pool.sell(
                permit.outcome,
                permit.amount,
                permit.minimum_output,
                U256::from(permit.deadline),
                permit.nonce,
                permit.authorization.clone(),
            )
            .from(from)
            .send()
            .await?
            .get_receipt()
            .await?
        }
    };
    ensure!(receipt.status(), "permit execution reverted");
    Ok(receipt.transaction_hash)
}

/// Every permit field is consistent with the chain at the pinned block and with the order.
async fn check_permit(
    h: &Harness,
    permit: &BackstopQuote,
    trader: Address,
    side: Side,
    residual: U256,
    limit: u64,
) -> Result<()> {
    let (policy, pool) = (h.backstop_policy(), h.backstop_pool());
    assert_eq!(permit.pool, h.fixture.backstop_pool);
    assert_eq!(permit.policy, h.fixture.backstop_policy);
    assert_eq!(permit.side, side);
    assert_eq!(permit.outcome, 0);
    assert_eq!(permit.amount, residual);
    assert_eq!(permit.nonce, pool.nonces(trader).call().await?);
    assert_eq!(permit.generation, policy.generation(h.fixture.backstop_pool).call().await?);
    let pinned = h
        .provider
        .get_block_by_hash(permit.block_hash)
        .await?
        .context("pinned block is unknown to the node")?;
    assert_eq!(permit.issued_at, pinned.header.timestamp);
    assert_eq!(permit.deadline, permit.issued_at + LIFETIME);
    assert!(permit.deadline < h.fixture.backstop_cutoff);
    assert!(!permit.quoted_output.is_zero());
    assert!(permit.minimum_output <= permit.quoted_output);
    // The floor honours the order limit and the accepted slippage (50 bps).
    let share = U256::from(SHARE);
    let by_limit = match side {
        Side::Buy => residual * share / U256::from(limit),
        Side::Sell => residual * U256::from(limit) / share,
    };
    assert!(permit.minimum_output >= by_limit, "{} < {by_limit}", permit.minimum_output);
    assert!(permit.minimum_output >= permit.quoted_output * U256::from(9_950) / U256::from(10_000));
    assert_eq!(permit.authorization.len(), 448);
    Ok(())
}

/// Scenario (a) and (b): a thin book leaves a residual on a `fak` buy and later a `fak` sell;
/// each gets a permit the trader executes on the pool, and recovery marks it consumed once
/// the trade is finalized.
#[tokio::test]
#[ignore = "requires forge, anvil, pinned contract submodules, and ORDERBOOK_TEST_DATABASE_URL"]
async fn fak_residual_is_permitted_executed_and_consumed() -> Result<()> {
    let harness = Harness::new("backstop_exec").await?.with_backstop();
    let result = executes(&harness).await;
    harness.finish().await?;
    result
}

async fn executes(h: &Harness) -> Result<()> {
    let (_service, client) = h.start().await?;
    let bob = h.bob.address();
    let positions = Balances::new(h.fixture.positions, h.provider.clone());
    let collateral = Balances::new(h.fixture.collateral, h.provider.clone());
    let pool = h.backstop_pool();
    let storage = OrderBookStorage::connect(
        &h.config.admission.database_url,
        CHAIN_ID,
        h.fixture.exchange,
        2,
    )
    .await?;

    // (a) Buy: ten of twenty YES at 0.60 come from the book; six collateral is left for the
    // pool, whose average price near 0.50 honours the limit.
    let ask = thin_ask(h, &client, 600_000).await?;
    let buy = fak_buy(h, &client, 600_000, 50).await?;
    assert_eq!(buy.entry.status, OrderStatus::Cancelled);
    assert_eq!(buy.entry.remaining, U256::from(6_000_000));
    assert_eq!(buy.trades.len(), 1);
    assert_eq!(buy.trades[0].makers[0].party.hash, ask);
    assert_eq!(buy.trades[0].taker.amount, U256::from(6_000_000));
    let permit = buy.backstop.clone().context("buy residual was not permitted")?;
    check_permit(h, &permit, bob, Side::Buy, U256::from(6_000_000), 600_000).await?;
    assert_eq!(permit.nonce, U256::ZERO);
    await_permits(&client, HealthBackstopPermits { consumed: 0, expired: 0, issued: 1 }).await?;
    let recorded = storage.permits_for_order(buy.entry.hash).await?;
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].status, PermitStatus::Issued);
    assert_eq!(recorded[0].nonce, permit.nonce);
    assert_eq!(recorded[0].authorization, permit.authorization);

    let yes_before = positions.balanceOf_1(bob, h.yes).call().await?;
    let executed = execute_permit(h, &h.bob, &permit).await?;
    assert_eq!(pool.nonces(bob).call().await?, U256::from(1));
    let bought = positions.balanceOf_1(bob, h.yes).call().await? - yes_before;
    assert!(bought >= permit.minimum_output, "{bought} < {}", permit.minimum_output);
    assert!(bought >= shares(10), "the pool sold at least the limit-implied shares");
    // Not finalized yet: still issued.
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(
        diagnostics(&client).await?.backstop.permits,
        HealthBackstopPermits { consumed: 0, expired: 0, issued: 1 }
    );
    h.finalize_transaction(executed).await?;
    await_permits(&client, HealthBackstopPermits { consumed: 1, expired: 0, issued: 0 }).await?;
    let recorded = storage.permits_for_order(buy.entry.hash).await?;
    assert_eq!(recorded[0].status, PermitStatus::Consumed);
    assert!(recorded[0].resolved_at.is_some());

    // (b) Sell: ten of twenty YES at 0.40 go to carla's bid; ten shares are left for the
    // pool, which pays near 0.50 for them.
    let bid = gtc(&client, h.buy(&h.carla, h.yes, 10, 400_000)?).await?.entry.hash;
    fresh_block(h).await?;
    let sell =
        submit_backstop(&client, h.sell(&h.bob, h.yes, 20, 400_000)?, OrderType::Fak, 50).await?;
    assert_eq!(sell.entry.status, OrderStatus::Cancelled);
    assert_eq!(sell.trades.len(), 1);
    assert_eq!(sell.trades[0].makers[0].party.hash, bid);
    let permit = sell.backstop.clone().context("sell residual was not permitted")?;
    check_permit(h, &permit, bob, Side::Sell, shares(10), 400_000).await?;
    assert_eq!(permit.nonce, U256::from(1));
    let collateral_before = collateral.balanceOf_0(bob).call().await?;
    let executed = execute_permit(h, &h.bob, &permit).await?;
    assert_eq!(pool.nonces(bob).call().await?, U256::from(2));
    let received = collateral.balanceOf_0(bob).call().await? - collateral_before;
    assert!(received >= permit.minimum_output, "{received} < {}", permit.minimum_output);
    assert!(received >= U256::from(4_000_000));
    h.finalize_transaction(executed).await?;
    await_permits(&client, HealthBackstopPermits { consumed: 2, expired: 0, issued: 0 }).await?;
    Ok(())
}

/// Scenarios (c), (d), (f), (g), (h): health and book reporting, invalid requests, a price
/// decline, a permit expired by a policy generation change, and a decline once the policy
/// stopped the pool.
#[tokio::test]
#[ignore = "requires forge, anvil, pinned contract submodules, and ORDERBOOK_TEST_DATABASE_URL"]
async fn backstop_reports_declines_and_stops() -> Result<()> {
    let harness = Harness::new("backstop_decline").await?.with_backstop();
    let result = declines(&harness).await;
    harness.finish().await?;
    result
}

async fn declines(h: &Harness) -> Result<()> {
    let (_service, client) = h.start().await?;

    // (h) Capabilities lists the one pool and the operator fronting it; health reads the
    // fixture's funded, unpaused pool on chain, and the diagnostics name the signer and
    // policy.
    let operator = h.signer.address();
    let capabilities = client.get_capabilities(None).await?;
    assert_eq!(
        capabilities[&format!("{CHAIN_ID:#x}")].pools,
        [CapabilitiesPool {
            address: h.fixture.backstop_pool,
            condition_id: h.condition,
            settler: operator,
        }]
    );
    let health = client.health().await?;
    assert_eq!(
        health.pools,
        [HealthPool {
            address: h.fixture.backstop_pool,
            condition_id: h.condition,
            funded: true,
            paused: false,
            settler: operator,
        }]
    );
    let backstop = health.diagnostics.context("health carries diagnostics")?.backstop;
    assert!(backstop.enabled);
    assert_eq!(backstop.signer, Some(h.fixture.backstop_signer));
    assert_eq!(backstop.policy, Some(h.fixture.backstop_policy));
    assert_eq!(backstop.pools, 1);
    assert_eq!(backstop.permits, HealthBackstopPermits::default());

    // (g) The book carries the pool's one-share marginals; a condition without a pool does
    // not.
    let book = client.get_book(GetBookParameters { condition_id: h.condition }).await?;
    let depth = book.backstop.context("binary book has no backstop depth")?;
    assert_eq!(depth.pool, h.fixture.backstop_pool);
    let (yes_ask, yes_bid) = (depth.yes.ask.context("yes ask")?, depth.yes.bid.context("yes bid")?);
    assert!(yes_ask > yes_bid, "{yes_ask} <= {yes_bid}");
    assert!(yes_ask > U256::from(450_000) && yes_ask < U256::from(550_000), "{yes_ask}");
    let (no_ask, no_bid) = (depth.no.ask.context("no ask")?, depth.no.bid.context("no bid")?);
    assert!(no_ask > no_bid);
    assert_eq!(depth.reserves, [U256::from(1_000_000_000u64); 2]);
    assert!(!depth.b_wad.is_zero());
    let head = h.provider.get_block_by_number(Default::default()).await?.context("head")?;
    assert_eq!(depth.block_hash, head.header.hash);
    let neg_risk = client.get_book(GetBookParameters { condition_id: h.candidates[0] }).await?;
    assert!(neg_risk.backstop.is_none());

    // (f) A backstop request on a resting order, and a slippage above the policy maximum,
    // are invalid parameters; neither order is accepted.
    let resting = h.buy(&h.bob, h.yes, 10, 400_000)?;
    let error = submit_backstop(&client, resting, OrderType::Gtc, 50).await.unwrap_err();
    assert_eq!(rejection(&error), (INVALID_PARAMS_CODE, Some(Rejection::Invalid)));
    let error = submit_backstop(&client, h.buy(&h.bob, h.yes, 10, 400_000)?, OrderType::Fok, 50)
        .await
        .unwrap_err();
    assert_eq!(rejection(&error), (INVALID_PARAMS_CODE, Some(Rejection::Invalid)));
    let error = submit_backstop(&client, h.buy(&h.bob, h.yes, 20, 600_000)?, OrderType::Fak, 500)
        .await
        .unwrap_err();
    assert_eq!(rejection(&error), (INVALID_PARAMS_CODE, Some(Rejection::Invalid)));
    assert_eq!(client.health().await?.orders, 0);

    // (c) A limit below the pool's price: the book leg fills and the remainder is cancelled
    // as without a backstop; no permit.
    let cheap_ask = thin_ask(h, &client, 300_000).await?;
    let declined = fak_buy(h, &client, 300_000, 50).await?;
    assert!(declined.backstop.is_none());
    assert_eq!(declined.entry.status, OrderStatus::Cancelled);
    assert_eq!(declined.entry.remaining, U256::from(3_000_000));
    assert_eq!(declined.trades.len(), 1);
    assert_eq!(declined.trades[0].makers[0].party.hash, cheap_ask);
    assert_eq!(diagnostics(&client).await?.backstop.permits, HealthBackstopPermits::default());

    // A permit at a fair limit, then the guardian stops the pool on the policy: the
    // generation moves, and once that is finalized the unexecuted permit is expired.
    thin_ask(h, &client, 600_000).await?;
    let permitted = fak_buy(h, &client, 600_000, 50).await?;
    let permit = permitted.backstop.context("fair residual was not permitted")?;
    assert_eq!(permit.generation, U256::from(1));
    await_permits(&client, HealthBackstopPermits { consumed: 0, expired: 0, issued: 1 }).await?;
    let guardian = h.fixture.backstop_guardian;
    h.impersonate(guardian).await?;
    let stopped = h
        .backstop_policy()
        .stop(h.fixture.backstop_pool)
        .from(guardian)
        .send()
        .await?
        .get_receipt()
        .await?;
    ensure!(stopped.status(), "policy stop reverted");
    assert_eq!(
        h.backstop_policy().generation(h.fixture.backstop_pool).call().await?,
        U256::from(2)
    );
    h.provider.anvil_mine(Some(FINALITY), None).await?;
    await_permits(&client, HealthBackstopPermits { consumed: 0, expired: 1, issued: 0 }).await?;

    // (d) With the pool stopped, `checkMarket` reverts: the book leg still fills, no permit.
    let ask = thin_ask(h, &client, 600_000).await?;
    let book_only = fak_buy(h, &client, 600_000, 50).await?;
    assert!(book_only.backstop.is_none());
    assert_eq!(book_only.entry.status, OrderStatus::Cancelled);
    assert_eq!(book_only.trades[0].makers[0].party.hash, ask);
    assert_eq!(
        diagnostics(&client).await?.backstop.permits,
        HealthBackstopPermits { consumed: 0, expired: 1, issued: 0 }
    );
    // Book-only requests are unaffected by the stop.
    let plain =
        submit(&client, h.buy(&h.bob, h.yes, 5, 400_000)?, OrderType::Gtc, None, None).await?;
    assert_eq!(plain.entry.status, OrderStatus::Live);
    Ok(())
}

/// Scenario (e): one outstanding permit per trader and pool. A second request while the
/// first is unexecuted gets a book-only fill; once a finalized block passes the deadline,
/// recovery expires the first and a third request is permitted again.
#[tokio::test]
#[ignore = "requires forge, anvil, pinned contract submodules, and ORDERBOOK_TEST_DATABASE_URL"]
async fn one_outstanding_permit_per_trader_until_expiry() -> Result<()> {
    let harness = Harness::new("backstop_outstanding").await?.with_backstop();
    let result = outstanding(&harness).await;
    harness.finish().await?;
    result
}

async fn outstanding(h: &Harness) -> Result<()> {
    let (_service, client) = h.start().await?;
    let bob = h.bob.address();

    thin_ask(h, &client, 600_000).await?;
    let first = fak_buy(h, &client, 600_000, 50).await?;
    let permit = first.backstop.context("first residual was not permitted")?;
    assert_eq!(permit.nonce, U256::ZERO);
    await_permits(&client, HealthBackstopPermits { consumed: 0, expired: 0, issued: 1 }).await?;

    // Second request from the same trader while the first permit is outstanding: book leg
    // only, never an error.
    let ask = thin_ask(h, &client, 600_000).await?;
    let second = fak_buy(h, &client, 600_000, 50).await?;
    assert!(second.backstop.is_none());
    assert_eq!(second.entry.status, OrderStatus::Cancelled);
    assert_eq!(second.trades[0].makers[0].party.hash, ask);
    assert_eq!(
        diagnostics(&client).await?.backstop.permits,
        HealthBackstopPermits { consumed: 0, expired: 0, issued: 1 }
    );
    // Another trader is not blocked by bob's permit.
    let bob_ask = gtc(&client, h.sell(&h.bob, h.yes, 10, 600_000)?).await?;
    assert_eq!(bob_ask.entry.status, OrderStatus::Live);
    fresh_block(h).await?;
    let other =
        submit_backstop(&client, h.buy(&h.carla, h.yes, 20, 600_000)?, OrderType::Fak, 50).await?;
    let other_permit = other.backstop.context("carla's residual was not permitted")?;
    assert_eq!(other_permit.nonce, U256::ZERO);
    await_permits(&client, HealthBackstopPermits { consumed: 0, expired: 0, issued: 2 }).await?;

    // The deadline passes in a finalized block: both unexecuted permits expire.
    let deadline = permit.deadline.max(other_permit.deadline);
    h.provider.anvil_set_next_block_timestamp(deadline + 1).await?;
    h.provider.anvil_mine(Some(FINALITY), None).await?;
    await_permits(&client, HealthBackstopPermits { consumed: 0, expired: 2, issued: 0 }).await?;
    assert_eq!(h.backstop_pool().nonces(bob).call().await?, U256::ZERO);

    // A third request is permitted again, under the same (never consumed) nonce: the new
    // permit supersedes bob's expired row, carla's stays expired.
    thin_ask(h, &client, 600_000).await?;
    let third = fak_buy(h, &client, 600_000, 50).await?;
    let renewed = third.backstop.context("third residual was not permitted")?;
    assert_eq!(renewed.nonce, U256::ZERO);
    assert!(renewed.issued_at > deadline);
    await_permits(&client, HealthBackstopPermits { consumed: 0, expired: 1, issued: 1 }).await?;
    Ok(())
}
