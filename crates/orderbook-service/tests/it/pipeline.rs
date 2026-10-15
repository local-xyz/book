//! Settlement pipelining and fee-bumped replacement scenarios over HTTP against the real
//! Exchange on Anvil.
//!
//! Every test here is `#[ignore]`d: it needs `forge` and `anvil` on `PATH`, initialized
//! contract submodules under `tests/`, and `ORDERBOOK_TEST_DATABASE_URL`. Each test owns its own Anvil
//! node and database, so the tests may run in parallel.

use std::time::Duration;

use alloy::{
    consensus::Transaction as _,
    eips::Encodable2718,
    primitives::{Address, B256, Bytes, U256},
    providers::{Provider, ext::AnvilApi},
    sol,
};
use anyhow::{Context, Result, ensure};
use book_service::{
    rpc::OrderBookApiClient,
    types::rpc::{GetOrderParameters, OrderStatus, Rejection, Trade, TradeStatus},
};
use jsonrpsee::http_client::HttpClient;

use crate::exchange::{Harness, WAIT, all_trades, await_order_status, await_trade, gtc, rejection};

sol! {
    #[sol(rpc)]
    interface Approvals {
        function setApprovalForAll(address operator, bool approved) external;
    }
}

/// How long a settlement may stay unmined before the tests expect a fee bump.
const STUCK_AFTER: Duration = Duration::from_secs(2);

/// Fees and nonce of a transaction the node knows, in the pool or in a block.
struct Envelope {
    nonce: u64,
    max_fee_per_gas: u128,
    max_priority_fee_per_gas: u128,
    raw: Bytes,
}

async fn envelope(h: &Harness, hash: B256) -> Result<Envelope> {
    let transaction = h
        .provider
        .get_transaction_by_hash(hash)
        .await?
        .with_context(|| format!("node does not know {hash}"))?;
    Ok(Envelope {
        nonce: transaction.inner.nonce(),
        max_fee_per_gas: transaction.inner.max_fee_per_gas(),
        max_priority_fee_per_gas: transaction
            .inner
            .max_priority_fee_per_gas()
            .context("settlement is not EIP-1559")?,
        raw: transaction.inner.inner().encoded_2718().into(),
    })
}

/// Poll `getTrades` until the trade with `sequence` satisfies `done`. Trades are located by
/// sequence because a fee bump changes their transaction hash.
async fn await_sequence(
    client: &HttpClient,
    sequence: u64,
    what: &str,
    done: impl Fn(&Trade) -> bool,
) -> Result<Trade> {
    tokio::time::timeout(WAIT, async {
        loop {
            let trades = all_trades(client).await?;
            let trade = trades
                .into_iter()
                .find(|trade| trade.sequence == sequence)
                .context("trade disappeared from getTrades")?;
            if done(&trade) {
                return Ok::<_, anyhow::Error>(trade);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .with_context(|| format!("trade {sequence} never became {what}"))?
}

async fn order_status(client: &HttpClient, hash: B256) -> Result<OrderStatus> {
    Ok(client.get_order(GetOrderParameters { hash }).await?.status)
}

async fn set_position_approval(h: &Harness, owner: Address, approved: bool) -> Result<()> {
    h.impersonate(owner).await?;
    let receipt = Approvals::new(h.fixture.positions, h.provider.clone())
        .setApprovalForAll(h.fixture.exchange, approved)
        .from(owner)
        .send()
        .await?
        .get_receipt()
        .await?;
    ensure!(receipt.status(), "approval change reverted");
    Ok(())
}

/// Whether `bumped` is at least 12.5% above `previous`, the replacement minimum the service
/// applies (nodes require 10%).
fn outbids(bumped: u128, previous: u128) -> bool {
    bumped * 1_000 >= previous * 1_125
}

/// Three crossing pairs commit back to back under consecutive nonces while nothing is mined;
/// the fourth is refused until a slot frees. All three land in one block and confirm.
#[tokio::test]
#[ignore = "requires forge, anvil, pinned contract submodules, and ORDERBOOK_TEST_DATABASE_URL"]
async fn pipelined_settlements_take_consecutive_nonces_and_confirm_independently() -> Result<()> {
    let mut harness = Harness::new("pipeline").await?;
    harness.config.admission.settlement.max_unmined = 3;
    let result = pipelined(&harness).await;
    harness.finish().await?;
    result
}

async fn pipelined(h: &Harness) -> Result<()> {
    let (service, client) = h.start().await?;
    h.provider.anvil_set_auto_mine(false).await?;
    let mut makers = Vec::new();
    for _ in 0..3 {
        let maker = h.sell(&h.carla, h.yes, 10, 600_000)?;
        assert_eq!(gtc(&client, maker.clone()).await?.entry.status, OrderStatus::Live);
        makers.push(h.hash(&maker));
    }
    let mut trades = Vec::new();
    for maker in &makers {
        let matched = gtc(&client, h.buy(&h.bob, h.yes, 10, 600_000)?).await?;
        assert_eq!(matched.entry.status, OrderStatus::Matched);
        assert_eq!(matched.trades.len(), 1);
        assert_eq!(matched.trades[0].status, TradeStatus::Matched);
        assert_eq!(matched.trades[0].makers[0].party.hash, *maker);
        assert_eq!(matched.trades[0].attempt, 0);
        trades.push(matched.trades[0].clone());
    }
    let mut nonces = Vec::new();
    for trade in &trades {
        assert!(h.provider.get_transaction_receipt(trade.transaction_hash).await?.is_none());
        nonces.push(envelope(h, trade.transaction_hash).await?.nonce);
    }
    assert_eq!(nonces, vec![nonces[0], nonces[0] + 1, nonces[0] + 2]);

    // The pipeline is full: a fourth crossing pair is refused and nothing is stored for it.
    let maker4 = gtc(&client, h.sell(&h.carla, h.yes, 10, 600_000)?).await?;
    let gated = gtc(&client, h.buy(&h.bob, h.yes, 10, 600_000)?).await.unwrap_err();
    assert_eq!(rejection(&gated), (-32002, Some(Rejection::Pending)));
    assert_eq!(order_status(&client, maker4.entry.hash).await?, OrderStatus::Live);
    assert_eq!(all_trades(&client).await?.len(), 3);

    // One block takes all three; each confirms independently under its own hash.
    h.provider.anvil_mine(Some(1), None).await?;
    let mut blocks = Vec::new();
    for trade in &trades {
        let receipt = h.finalize_transaction(trade.transaction_hash).await?;
        assert!(receipt.status());
        blocks.push(receipt.block_number);
    }
    assert!(blocks.iter().all(|block| *block == blocks[0]), "{blocks:?}");
    for (trade, maker) in trades.iter().zip(&makers) {
        let confirmed =
            await_trade(&client, trade.transaction_hash, TradeStatus::Confirmed).await?;
        assert_eq!(confirmed.sequence, trade.sequence);
        assert_eq!(confirmed.attempt, 0);
        assert!(confirmed.confirmed_at.is_some());
        assert_eq!(h.order_status(*maker).await?, (true, U256::ZERO));
        assert_eq!(h.order_status(trade.taker.hash).await?, (true, U256::ZERO));
    }
    let listed = all_trades(&client).await?;
    assert_eq!(
        listed.iter().map(|trade| (trade.transaction_hash, trade.status)).collect::<Vec<_>>(),
        trades
            .iter()
            .map(|trade| (trade.transaction_hash, TradeStatus::Confirmed))
            .collect::<Vec<_>>()
    );

    // A slot is free again: the fourth pair matches now.
    let fourth = gtc(&client, h.buy(&h.bob, h.yes, 10, 600_000)?).await?;
    assert_eq!(fourth.trades.len(), 1);
    assert_eq!(fourth.trades[0].makers[0].party.hash, maker4.entry.hash);
    assert_eq!(envelope(h, fourth.trades[0].transaction_hash).await?.nonce, nonces[2] + 1);
    service.stop().await?;
    Ok(())
}

/// Two pipelined settlements: the first reverts on chain because its maker revoked approval
/// after the match was committed, the second (a different maker) is unaffected. The first
/// is `failed`, releases its reservations, and its maker is blamed; the second confirms.
#[tokio::test]
#[ignore = "requires forge, anvil, pinned contract submodules, and ORDERBOOK_TEST_DATABASE_URL"]
async fn revert_of_one_pipelined_settlement_does_not_affect_the_next() -> Result<()> {
    let mut harness = Harness::new("pipeline_revert").await?;
    harness.config.admission.settlement.max_unmined = 3;
    let result = independent_revert(&harness).await;
    harness.finish().await?;
    result
}

async fn independent_revert(h: &Harness) -> Result<()> {
    let (service, client) = h.start().await?;
    h.provider.anvil_set_auto_mine(false).await?;
    let maker_a = h.sell(&h.carla, h.yes, 10, 600_000)?;
    let maker_b = h.as_account(h.sell(&h.carla, h.yes, 10, 600_000)?)?;
    let (hash_a, hash_b) = (h.hash(&maker_a), h.hash(&maker_b));
    gtc(&client, maker_a).await?;
    gtc(&client, maker_b).await?;
    let taker_a = h.buy(&h.bob, h.yes, 10, 600_000)?;
    let taker_b = h.buy(&h.bob, h.yes, 10, 600_000)?;
    let (taker_a_hash, taker_b_hash) = (h.hash(&taker_a), h.hash(&taker_b));
    let first = gtc(&client, taker_a).await?;
    let second = gtc(&client, taker_b).await?;
    assert_eq!(first.trades[0].makers[0].party.hash, hash_a);
    assert_eq!(second.trades[0].makers[0].party.hash, hash_b);
    let (settlement_a, settlement_b) =
        (first.trades[0].transaction_hash, second.trades[0].transaction_hash);
    let nonce_a = envelope(h, settlement_a).await?.nonce;
    assert_eq!(envelope(h, settlement_b).await?.nonce, nonce_a + 1);

    // Pull A from the pool, make it revert, and let recovery resend its exact bytes. B stays
    // queued behind A's nonce and becomes executable as soon as A is included.
    service.stop().await?;
    assert_eq!(h.provider.anvil_drop_transaction(settlement_a).await?, Some(settlement_a));
    h.provider.anvil_set_auto_mine(true).await?;
    set_position_approval(h, h.carla.address(), false).await?;
    let (service, client) = h.start().await?;
    let receipt_a = h.finalize_transaction(settlement_a).await?;
    assert!(!receipt_a.status());
    let receipt_b = h.finalize_transaction(settlement_b).await?;
    assert!(receipt_b.status());
    assert!(receipt_b.block_number >= receipt_a.block_number);

    let failed = await_trade(&client, settlement_a, TradeStatus::Failed).await?;
    let confirmed = await_trade(&client, settlement_b, TradeStatus::Confirmed).await?;
    assert!(failed.confirmed_at.is_some());
    assert!(confirmed.confirmed_at.is_some());
    // Recovery blames A's maker, whose revoked approval caused the revert; A's funded gtc
    // taker is reopened.
    await_order_status(&client, hash_a, OrderStatus::Invalid).await?;
    assert_eq!(order_status(&client, taker_a_hash).await?, OrderStatus::Live);
    assert_eq!(order_status(&client, hash_b).await?, OrderStatus::Matched);
    assert_eq!(order_status(&client, taker_b_hash).await?, OrderStatus::Matched);
    assert_eq!(h.order_status(hash_a).await?, (false, U256::ZERO));
    assert_eq!(h.order_status(hash_b).await?, (true, U256::ZERO));
    assert_eq!(h.order_status(taker_b_hash).await?, (true, U256::ZERO));
    let trades = all_trades(&client).await?;
    assert_eq!(
        trades.iter().map(|trade| (trade.transaction_hash, trade.status)).collect::<Vec<_>>(),
        vec![(settlement_a, TradeStatus::Failed), (settlement_b, TradeStatus::Confirmed)]
    );
    set_position_approval(h, h.carla.address(), true).await?;
    service.stop().await?;
    Ok(())
}

/// A settlement that is never included is replaced after `stuck_after` by a fee-bumped
/// envelope with the same nonce; the trade reports `retrying` under the new hash, and the
/// replacement is what confirms.
#[tokio::test]
#[ignore = "requires forge, anvil, pinned contract submodules, and ORDERBOOK_TEST_DATABASE_URL"]
async fn stuck_settlement_is_fee_bumped_and_the_replacement_confirms() -> Result<()> {
    let mut harness = Harness::new("pipeline_bump").await?;
    harness.config.admission.settlement.stuck_after = STUCK_AFTER;
    let result = fee_bump(&harness).await;
    harness.finish().await?;
    result
}

async fn fee_bump(h: &Harness) -> Result<()> {
    let (service, client) = h.start().await?;
    h.provider.anvil_set_auto_mine(false).await?;
    let maker = h.sell(&h.carla, h.yes, 10, 600_000)?;
    let maker_hash = h.hash(&maker);
    gtc(&client, maker).await?;
    let matched = gtc(&client, h.buy(&h.bob, h.yes, 10, 600_000)?).await?;
    let trade = matched.trades[0].clone();
    assert_eq!(trade.status, TradeStatus::Matched);
    assert_eq!(trade.attempt, 0);
    let original = envelope(h, trade.transaction_hash).await?;
    // Drop the committed bytes so only a replacement can ever be included.
    assert_eq!(
        h.provider.anvil_drop_transaction(trade.transaction_hash).await?,
        Some(trade.transaction_hash)
    );

    let retrying = await_sequence(&client, trade.sequence, "retrying", |current| {
        current.status == TradeStatus::Retrying
    })
    .await?;
    assert_eq!(retrying.attempt, 1);
    assert_ne!(retrying.transaction_hash, trade.transaction_hash);
    assert_eq!(retrying.timestamp, trade.timestamp);
    assert_eq!(retrying.taker, trade.taker);
    assert_eq!(retrying.makers, trade.makers);
    let replacement = envelope(h, retrying.transaction_hash).await?;
    assert_eq!(replacement.nonce, original.nonce);
    assert!(
        outbids(replacement.max_fee_per_gas, original.max_fee_per_gas),
        "{} vs {}",
        replacement.max_fee_per_gas,
        original.max_fee_per_gas
    );
    assert!(
        outbids(replacement.max_priority_fee_per_gas, original.max_priority_fee_per_gas),
        "{} vs {}",
        replacement.max_priority_fee_per_gas,
        original.max_priority_fee_per_gas
    );
    assert_ne!(replacement.raw, original.raw);
    assert_eq!(order_status(&client, maker_hash).await?, OrderStatus::Matched);

    // Mine whatever the pool holds for the nonce: the replacement (or a later bump).
    h.provider.anvil_set_auto_mine(true).await?;
    let receipt = h.finalize_transaction(retrying.transaction_hash).await?;
    assert!(receipt.status());
    let confirmed = await_sequence(&client, trade.sequence, "confirmed", |current| {
        current.status == TradeStatus::Confirmed
    })
    .await?;
    assert_eq!(confirmed.transaction_hash, receipt.transaction_hash);
    assert_ne!(confirmed.transaction_hash, trade.transaction_hash);
    assert!(confirmed.attempt >= 1);
    assert!(confirmed.confirmed_at.is_some());
    assert_eq!(h.provider.get_transaction_receipt(trade.transaction_hash).await?, None);
    assert_eq!(h.order_status(maker_hash).await?, (true, U256::ZERO));
    assert_eq!(h.order_status(trade.taker.hash).await?, (true, U256::ZERO));
    assert_eq!(order_status(&client, maker_hash).await?, OrderStatus::Matched);
    assert_eq!(all_trades(&client).await?.len(), 1);
    service.stop().await?;
    Ok(())
}

/// A bump that would exceed the fee ceiling is skipped: the settlement keeps its committed
/// envelope, stays `matched`, and keeps being rebroadcast unchanged.
#[tokio::test]
#[ignore = "requires forge, anvil, pinned contract submodules, and ORDERBOOK_TEST_DATABASE_URL"]
async fn fee_bump_respects_the_cap() -> Result<()> {
    let mut harness = Harness::new("pipeline_cap").await?;
    harness.config.admission.settlement.stuck_after = Duration::from_secs(1);
    // Below anything a +12.5% replacement could need.
    harness.config.admission.settlement.max_fee_per_gas = 1;
    let result = capped(&harness).await;
    harness.finish().await?;
    result
}

async fn capped(h: &Harness) -> Result<()> {
    let (service, client) = h.start().await?;
    h.provider.anvil_set_auto_mine(false).await?;
    gtc(&client, h.sell(&h.carla, h.yes, 10, 600_000)?).await?;
    let matched = gtc(&client, h.buy(&h.bob, h.yes, 10, 600_000)?).await?;
    let trade = matched.trades[0].clone();
    let original = envelope(h, trade.transaction_hash).await?;
    assert_eq!(
        h.provider.anvil_drop_transaction(trade.transaction_hash).await?,
        Some(trade.transaction_hash)
    );

    // Three stuck intervals pass; every pass would bump were it not for the cap.
    tokio::time::sleep(Duration::from_secs(3) + Duration::from_millis(500)).await;
    let trades = all_trades(&client).await?;
    assert_eq!(trades.len(), 1);
    assert_eq!(trades[0].sequence, trade.sequence);
    assert_eq!(trades[0].status, TradeStatus::Matched);
    assert_eq!(trades[0].attempt, 0);
    assert_eq!(trades[0].transaction_hash, trade.transaction_hash);
    // The committed bytes were rebroadcast unchanged after the drop.
    let resent = envelope(h, trade.transaction_hash).await?;
    assert_eq!(resent.raw, original.raw);
    assert_eq!(resent.nonce, original.nonce);

    let receipt = h.finalize_transaction(trade.transaction_hash).await?;
    assert!(receipt.status());
    let confirmed = await_trade(&client, trade.transaction_hash, TradeStatus::Confirmed).await?;
    assert_eq!(confirmed.attempt, 0);
    service.stop().await?;
    Ok(())
}

/// After a bump, the original bytes get included anyway (a node that still held them, or a
/// third party resending them). Recovery notices the older envelope's receipt and the trade
/// confirms under the original hash.
#[tokio::test]
#[ignore = "requires forge, anvil, pinned contract submodules, and ORDERBOOK_TEST_DATABASE_URL"]
async fn older_envelope_included_after_bump_is_finalized_correctly() -> Result<()> {
    let mut harness = Harness::new("pipeline_older").await?;
    harness.config.admission.settlement.stuck_after = STUCK_AFTER;
    let result = older_envelope(&harness).await;
    harness.finish().await?;
    result
}

async fn older_envelope(h: &Harness) -> Result<()> {
    let (service, client) = h.start().await?;
    h.provider.anvil_set_auto_mine(false).await?;
    let maker = h.sell(&h.carla, h.yes, 10, 600_000)?;
    let maker_hash = h.hash(&maker);
    gtc(&client, maker).await?;
    let matched = gtc(&client, h.buy(&h.bob, h.yes, 10, 600_000)?).await?;
    let trade = matched.trades[0].clone();
    let original_hash = trade.transaction_hash;
    let original = envelope(h, original_hash).await?;
    assert_eq!(h.provider.anvil_drop_transaction(original_hash).await?, Some(original_hash));
    let retrying = await_sequence(&client, trade.sequence, "retrying", |current| {
        current.status == TradeStatus::Retrying
    })
    .await?;
    let replacement_hash = retrying.transaction_hash;
    assert_ne!(replacement_hash, original_hash);
    assert_eq!(envelope(h, replacement_hash).await?.nonce, original.nonce);

    // With the worker stopped, remove the replacement from the pool and include the original
    // bytes instead.
    service.stop().await?;
    drop(client);
    if h.provider.get_transaction_by_hash(replacement_hash).await?.is_some() {
        assert_eq!(
            h.provider.anvil_drop_transaction(replacement_hash).await?,
            Some(replacement_hash)
        );
    }
    let resent = h.provider.send_raw_transaction(&original.raw).await?;
    assert_eq!(*resent.tx_hash(), original_hash);
    h.provider.anvil_mine(Some(1), None).await?;
    let receipt = h.provider.get_transaction_receipt(original_hash).await?.context("not mined")?;
    assert!(receipt.status());
    assert!(h.provider.get_transaction_receipt(replacement_hash).await?.is_none());

    let (service, client) = h.start().await?;
    let mined = await_sequence(&client, trade.sequence, "mined", |current| {
        current.status == TradeStatus::Mined
    })
    .await?;
    assert_eq!(mined.transaction_hash, original_hash);
    assert_eq!(mined.attempt, 0);
    let finalized = h.finalize_transaction(original_hash).await?;
    assert_eq!(finalized.transaction_hash, original_hash);
    let confirmed = await_trade(&client, original_hash, TradeStatus::Confirmed).await?;
    assert_eq!(confirmed.sequence, trade.sequence);
    assert_eq!(confirmed.attempt, 0);
    assert!(confirmed.confirmed_at.is_some());
    assert!(h.provider.get_transaction_receipt(replacement_hash).await?.is_none());
    assert_eq!(h.order_status(maker_hash).await?, (true, U256::ZERO));
    assert_eq!(h.order_status(trade.taker.hash).await?, (true, U256::ZERO));
    assert_eq!(order_status(&client, maker_hash).await?, OrderStatus::Matched);
    assert_eq!(all_trades(&client).await?.len(), 1);
    service.stop().await?;
    Ok(())
}
