//! `orderbook_*` protocol scenarios over HTTP against the real Exchange on Anvil.
//!
//! Every test here is `#[ignore]`d: it needs `forge` and `anvil` on `PATH`, initialized
//! contract submodules under `tests/`, and `ORDERBOOK_TEST_DATABASE_URL`. Each test owns its own Anvil
//! node and database, so the tests may run in parallel.

use std::time::Duration;

use alloy::{
    consensus::Transaction,
    primitives::{Address, B256, Bytes, FixedBytes, U256},
    providers::{Provider, ext::AnvilApi},
    rpc::types::{TransactionRequest, anvil::ReorgOptions},
    signers::{SignerSync, local::PrivateKeySigner},
    sol,
    sol_types::{Eip712Domain, SolStruct, eip712_domain},
};
use anyhow::{Context, Result};
use book_service::{
    QuoteService,
    exchange::Exchange,
    rpc::{ABANDONED, OrderBookApiClient, REVERTED},
    storage::SettlementStatus,
    types::rpc::{
        Authorization, CancelAll, CancelAllParameters, CancelMarket, CancelMarketParameters,
        CancelOrders, CancelOrdersParameters, Candle, GetBookParameters, GetCandlesParameters,
        GetOrderParameters, GetOrdersParameters, GetSummariesParameters, GetTradesParameters,
        HealthAccount, Interval, NotCancelledReason, OrderStatus, OrderType, PageParameters,
        PriceLevel, Rejection, SortDirection, SubmitOrderParameters, SubmitOrderResponse, Summary,
        Trade, TradeSettlement, TradeStatus,
    },
};
use book_types::{ConditionId, MatchKind, SHARE, SignatureType, SignedOrder};
use jsonrpsee::{http_client::HttpClient, types::error::INVALID_PARAMS_CODE};

use crate::exchange::{
    CHAIN_ID, Chain, Harness, WAIT, all_trades, await_order_status, erc1271_signature, gtc,
    next_second, rejection, submit,
};

const NOT_FOUND: i32 = book_service::types::rpc::NOT_FOUND_CODE;

// Cancellation typed data, reproduced independently of the service's private module.
mod typed {
    alloy::sol! {
        struct CancelAll { uint256 timestamp; }
        struct CancelMarket { bytes32 conditionId; uint256 timestamp; }
        struct CancelOrders { bytes32[] orderHashes; }
        struct Authorize { uint256 timestamp; }
    }
}

sol! {
    #[sol(rpc)]
    interface Approvals {
        function setApprovalForAll(address operator, bool approved) external;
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

fn cancel_orders_hash(chain: &Chain, hashes: &[B256]) -> B256 {
    typed::CancelOrders { orderHashes: hashes.to_vec() }.eip712_signing_hash(&cancel_domain(chain))
}

fn cancel_market_hash(chain: &Chain, condition: ConditionId, timestamp: u64) -> B256 {
    typed::CancelMarket {
        conditionId: B256::left_padding_from(condition.0.as_slice()),
        timestamp: U256::from(timestamp),
    }
    .eip712_signing_hash(&cancel_domain(chain))
}

fn cancel_all_hash(chain: &Chain, timestamp: u64) -> B256 {
    typed::CancelAll { timestamp: U256::from(timestamp) }.eip712_signing_hash(&cancel_domain(chain))
}

fn eoa_cancel_orders(
    chain: &Chain,
    signer: &PrivateKeySigner,
    hashes: Vec<B256>,
) -> Result<CancelOrders> {
    let signature = signer.sign_hash_sync(&cancel_orders_hash(chain, &hashes))?.as_bytes();
    Ok(CancelOrders {
        hashes,
        maker: signer.address(),
        signature: signature.into(),
        signature_type: SignatureType::Eoa,
    })
}

fn eoa_cancel_all(chain: &Chain, signer: &PrivateKeySigner, timestamp: u64) -> Result<CancelAll> {
    let signature = signer.sign_hash_sync(&cancel_all_hash(chain, timestamp))?.as_bytes();
    Ok(CancelAll {
        maker: signer.address(),
        signature: signature.into(),
        signature_type: SignatureType::Eoa,
        timestamp,
    })
}

fn eoa_cancel_market(
    chain: &Chain,
    signer: &PrivateKeySigner,
    condition: ConditionId,
    timestamp: u64,
) -> Result<CancelMarket> {
    let signature =
        signer.sign_hash_sync(&cancel_market_hash(chain, condition, timestamp))?.as_bytes();
    Ok(CancelMarket {
        condition_id: condition,
        cancel: CancelAll {
            maker: signer.address(),
            signature: signature.into(),
            signature_type: SignatureType::Eoa,
            timestamp,
        },
    })
}

/// `signer`'s maker authorization at `timestamp`, claiming `maker`.
fn eoa_authorization(
    chain: &Chain,
    signer: &PrivateKeySigner,
    maker: alloy::primitives::Address,
    timestamp: u64,
) -> Result<Authorization> {
    let digest = typed::Authorize { timestamp: U256::from(timestamp) }
        .eip712_signing_hash(&cancel_domain(chain));
    Ok(Authorization {
        maker,
        signature: signer.sign_hash_sync(&digest)?.as_bytes().into(),
        signature_type: SignatureType::Eoa,
        timestamp,
    })
}

/// Resubmit an order the book closed as `invalid` as a GTC: refused without its maker's
/// authorization, so a reader of the signed order cannot revive it, then accepted with it.
async fn resubmit_invalid(
    chain: &Chain,
    client: &HttpClient,
    signer: &PrivateKeySigner,
    order: SignedOrder,
) -> Result<SubmitOrderResponse> {
    let submission = |authorization: Option<Authorization>| SubmitOrderParameters {
        authorization,
        expiration: None,
        order: order.clone(),
        order_type: OrderType::Gtc,
        post_only: None,
        routing: None,
        backstop: None,
    };
    let refused = client.submit_order(submission(None)).await.unwrap_err();
    assert_eq!(rejection(&refused), (INVALID_PARAMS_CODE, Some(Rejection::Invalid)));
    assert!(refused.to_string().contains("resubmit with the maker's authorization"), "{refused}");
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs();
    let authorization = eoa_authorization(chain, signer, order.maker, now)?;
    Ok(client.submit_order(submission(Some(authorization))).await?)
}

fn page(index: Option<u64>, limit: u64, sort: SortDirection) -> PageParameters {
    PageParameters { index, limit, sort }
}

fn orders_query(page: PageParameters) -> GetOrdersParameters {
    GetOrdersParameters { authorization: None, condition_id: None, maker: None, status: None, page }
}

fn trades_query(page: PageParameters) -> GetTradesParameters {
    GetTradesParameters {
        account: None,
        condition_id: None,
        hash: None,
        id: None,
        status: None,
        page,
    }
}

async fn get_order(
    client: &HttpClient,
    hash: B256,
) -> Result<book_service::types::rpc::OrderEntry> {
    Ok(client.get_order(GetOrderParameters { authorization: None, hash }).await?)
}

async fn assert_not_found(client: &HttpClient, hash: B256) {
    let error =
        client.get_order(GetOrderParameters { authorization: None, hash }).await.unwrap_err();
    assert_eq!(rejection(&error), (NOT_FOUND, None));
}

fn level(price: u64, shares: u64) -> PriceLevel {
    PriceLevel { price: U256::from(price), size: U256::from(shares * SHARE) }
}

fn shares(count: u64) -> U256 {
    U256::from(count * SHARE)
}

/// Settle `taker` against `maker` directly through the fixture admin, bypassing the service.
async fn fill_on_chain(chain: &Chain, taker: &SignedOrder, maker: &SignedOrder) -> Result<()> {
    let exchange = Exchange::new(chain.fixture.exchange, chain.provider.clone());
    let quotes = QuoteService::new(&chain.config("postgres://unused/unused")?)?;
    let block = chain
        .provider
        .get_block_by_number(Default::default())
        .await?
        .context("missing latest block")?
        .header
        .hash;
    let prepared = exchange
        .prepare_match(
            &quotes,
            chain.condition,
            taker.clone(),
            vec![maker.clone()],
            chain.fixture.operator,
            block,
        )
        .await?
        .context("direct match did not cross")?;
    let receipt = chain
        .provider
        .send_transaction(
            TransactionRequest::default()
                .from(prepared.operator())
                .to(prepared.exchange())
                .input(prepared.calldata().into()),
        )
        .await?
        .get_receipt()
        .await?;
    anyhow::ensure!(receipt.status(), "direct settlement reverted");
    Ok(())
}

/// Move `owner`'s whole balance of position `id` to `to`, through the impersonated owner.
async fn move_positions(chain: &Chain, owner: Address, to: Address, id: U256) -> Result<U256> {
    let positions = Positions::new(chain.fixture.positions, chain.provider.clone());
    let balance = positions.balanceOf(owner, id).call().await?;
    chain.impersonate(owner).await?;
    let receipt = positions
        .safeTransferFrom(owner, to, id, balance, Bytes::new())
        .from(owner)
        .send()
        .await?
        .get_receipt()
        .await?;
    anyhow::ensure!(receipt.status(), "position transfer reverted");
    anyhow::ensure!(positions.balanceOf(owner, id).call().await?.is_zero(), "balance remains");
    Ok(balance)
}

/// Rewrite the stored expiration of an accepted order, standing in for the clock: the
/// service has no injectable time source, and `gtd` needs its expiration at least a minute
/// ahead at admission. The `expiration` column is generated from the record, so the sweep
/// and every lookup see the new value.
async fn backdate_expiration(harness: &Harness, hash: B256, expiration: u64) -> Result<()> {
    let pool = sqlx::PgPool::connect(&harness.config.admission.database_url).await?;
    let updated = sqlx::query(
        "UPDATE orderbook.orders SET record = jsonb_set(record, '{expiration}', to_jsonb($1::bigint)) \
         WHERE order_hash = $2",
    )
    .bind(i64::try_from(expiration)?)
    .bind(hash.as_slice())
    .execute(&pool)
    .await?;
    pool.close().await;
    anyhow::ensure!(updated.rows_affected() == 1, "order {hash} is not stored");
    Ok(())
}

async fn set_position_approval(chain: &Chain, owner: Address, approved: bool) -> Result<()> {
    chain.impersonate(owner).await?;
    let receipt = Approvals::new(chain.fixture.positions, chain.provider.clone())
        .setApprovalForAll(chain.fixture.exchange, approved)
        .from(owner)
        .send()
        .await?
        .get_receipt()
        .await?;
    anyhow::ensure!(receipt.status(), "approval change reverted");
    Ok(())
}

/// Scenario (a): a resting maker, an asynchronous match, the pending gate, and the
/// `matched → mined → confirmed` progression driven by the recovery worker.
#[tokio::test]
#[ignore = "requires forge, anvil, pinned contract submodules, and ORDERBOOK_TEST_DATABASE_URL"]
async fn resting_order_matches_asynchronously_and_confirms() -> Result<()> {
    let mut harness = Harness::new("match").await?;
    // A single pipeline slot: the second crossing pair must wait for the first to be mined.
    harness.config.admission.settlement.max_unmined = 1;
    let result = resting_match(&harness).await;
    harness.finish().await?;
    result
}

async fn resting_match(h: &Harness) -> Result<()> {
    let (service, client) = h.start().await?;
    h.provider.anvil_set_auto_mine(false).await?;
    let maker = h.sell(&h.carla, h.yes, 10, 600_000)?;
    let maker_hash = h.hash(&maker);
    let rested = gtc(&client, maker.clone()).await?;
    assert_eq!(rested.entry.status, OrderStatus::Live);
    assert_eq!(rested.entry.hash, maker_hash);
    assert_eq!(rested.entry.remaining, shares(10));
    assert_eq!(rested.entry.order_type, OrderType::Gtc);
    assert_eq!(rested.entry.expiration, None);
    assert!(rested.trades.is_empty());

    let taker = h.buy(&h.bob, h.yes, 10, 600_000)?;
    let taker_hash = h.hash(&taker);
    let matched = gtc(&client, taker).await?;
    assert_eq!(matched.entry.status, OrderStatus::Matched);
    assert_eq!(matched.entry.remaining, U256::ZERO);
    assert_eq!(matched.trades.len(), 1);
    let trade = &matched.trades[0];
    assert_eq!(trade.settlement, TradeSettlement::Pending {});
    assert_eq!(trade.condition_id, h.condition);
    assert_eq!(trade.settler, h.signer.address());
    assert_eq!(trade.backstop, None);
    assert!(trade.sequence > matched.entry.sequence);
    assert_eq!(trade.taker.address, h.bob.address());
    assert_eq!(trade.taker.hash, taker_hash);
    assert_eq!(trade.taker.amount, U256::from(6_000_000));
    assert_eq!(trade.makers.len(), 1);
    assert_eq!(trade.makers[0].party.address, h.carla.address());
    assert_eq!(trade.makers[0].party.hash, maker_hash);
    assert_eq!(trade.makers[0].party.amount, shares(10));
    assert_eq!(trade.makers[0].kind, MatchKind::Complementary);
    let trade = h.settled(trade).await?;
    assert_eq!(trade.status, SettlementStatus::Pending);
    assert_eq!(trade.confirmed_at, None);
    let transaction_hash = trade.transaction_hash;

    assert_eq!(get_order(&client, maker_hash).await?.status, OrderStatus::Matched);
    assert_eq!(get_order(&client, maker_hash).await?.remaining, U256::ZERO);
    assert_eq!(get_order(&client, taker_hash).await?.status, OrderStatus::Matched);
    for hash in [maker_hash, taker_hash] {
        let trades = client
            .get_trades(GetTradesParameters {
                hash: Some(hash),
                ..trades_query(page(None, 10, SortDirection::Asc))
            })
            .await?;
        assert_eq!(trades, std::slice::from_ref(&trade.trade));
    }

    // The signed bytes were broadcast but not mined; a second crossing pair must wait.
    assert!(h.provider.get_transaction_by_hash(transaction_hash).await?.is_some());
    assert!(h.provider.get_transaction_receipt(transaction_hash).await?.is_none());
    let pending = client.health().await?;
    assert_eq!(pending.diagnostics.unwrap().settlements.pending, 1);
    assert_eq!(pending.diagnostics.unwrap().settlements.retrying, 0);
    assert_eq!(pending.diagnostics.unwrap().settlements.mined, 0);
    assert!(pending.diagnostics.unwrap().settlements.oldest_pending_age.is_some());
    assert!(!pending.halted);
    assert_eq!(pending.pending, 1);
    let maker2 = gtc(&client, h.sell(&h.carla, h.yes, 10, 600_000)?).await?;
    assert_eq!(maker2.entry.status, OrderStatus::Live);
    let taker2 = h.buy(&h.bob, h.yes, 10, 600_000)?;
    let taker2_hash = h.hash(&taker2);
    let blocked = gtc(&client, taker2.clone()).await.unwrap_err();
    assert_eq!(rejection(&blocked), (-32002, Some(Rejection::Pending)));
    assert_not_found(&client, taker2_hash).await;
    assert_eq!(get_order(&client, maker2.entry.hash).await?.status, OrderStatus::Live);

    let candles = |limit| {
        client.get_candles(GetCandlesParameters {
            before: None,
            condition_id: h.condition,
            interval: Interval::OneMinute,
            limit,
        })
    };
    assert_eq!(candles(10).await?, [], "an unconfirmed trade makes no candle");

    h.provider.anvil_mine(Some(1), None).await?;
    let mined = h.await_trade(&client, transaction_hash, SettlementStatus::Mined).await?;
    assert_eq!(
        mined.settlement,
        TradeSettlement::Submitted { bundle_id: format!("{transaction_hash:#x}") }
    );
    assert_eq!(mined.confirmed_at, None);
    assert_eq!(get_order(&client, maker_hash).await?.status, OrderStatus::Matched);

    let receipt = h.finalize_transaction(transaction_hash).await?;
    assert!(receipt.status());
    let confirmed = h.await_trade(&client, transaction_hash, SettlementStatus::Confirmed).await?;
    let confirmed_at = confirmed.confirmed_at.context("confirmed trades record their time")?;
    assert_eq!(
        confirmed.settlement,
        TradeSettlement::Confirmed {
            bundle_id: Some(format!("{transaction_hash:#x}")),
            timestamp: confirmed_at,
            transaction_hash: Some(transaction_hash),
        }
    );
    assert_eq!(confirmed.id, trade.id);
    assert_eq!(confirmed.timestamp, trade.timestamp);
    assert_eq!(confirmed.sequence, trade.sequence);

    // The confirmed fill is one candle: bob paid 6 collateral for 10 YES.
    let price = U256::from(600_000);
    assert_eq!(
        candles(10).await?,
        [Candle {
            close: price,
            collateral: U256::from(6_000_000),
            high: price,
            low: price,
            open: price,
            shares: shares(10),
            timestamp: confirmed_at - confirmed_at % 60,
        }]
    );
    assert_eq!(h.order_status(maker_hash).await?, (true, U256::ZERO));
    assert_eq!(h.order_status(taker_hash).await?, (true, U256::ZERO));
    assert_eq!(get_order(&client, maker_hash).await?.status, OrderStatus::Matched);
    assert_eq!(get_order(&client, taker_hash).await?.status, OrderStatus::Matched);
    let settled = client.health().await?;
    assert_eq!(settled.diagnostics.unwrap().settlements.pending, 0);
    assert_eq!(settled.diagnostics.unwrap().settlements.retrying, 0);
    assert_eq!(settled.diagnostics.unwrap().settlements.mined, 0);
    assert_eq!(settled.diagnostics.unwrap().settlements.oldest_pending_age, None);
    assert!(settled.diagnostics.unwrap().recovery.last_pass_at.is_some());
    assert!(settled.diagnostics.unwrap().recovery.last_pass_duration_ms.is_some());
    assert!(!settled.halted);
    assert_eq!(settled.pending, 0);

    // The gate is released once the settlement is mined.
    let second = gtc(&client, taker2).await?;
    assert_eq!(second.trades.len(), 1);
    assert_eq!(second.entry.status, OrderStatus::Matched);
    assert_eq!(second.trades[0].makers[0].party.hash, maker2.entry.hash);
    assert_ne!(h.settled(&second.trades[0]).await?.transaction_hash, transaction_hash);
    assert_ne!(second.trades[0].id, trade.id);
    assert!(second.trades[0].sequence > confirmed.sequence);
    assert_eq!(all_trades(&client).await?.len(), 2);
    service.stop().await?;
    Ok(())
}

/// `getSummaries` answers a catalogue view in one request: YES-axis quotes folding the NO
/// book at the complement, the last confirmed price, the window's taker volume, and the
/// hourly trend. Named conditions answer in order, a quiet summary for one the book never
/// saw; unnamed discovery covers conditions with a live order or a trade in the window.
#[tokio::test]
#[ignore = "requires forge, anvil, pinned contract submodules, and ORDERBOOK_TEST_DATABASE_URL"]
async fn summaries_report_quotes_and_the_trailing_day() -> Result<()> {
    let harness = Harness::new("summaries").await?;
    let result = summaries(&harness).await;
    harness.finish().await?;
    result
}

async fn summaries(h: &Harness) -> Result<()> {
    let (service, client) = h.start().await?;
    let all = |condition_ids| client.get_summaries(GetSummariesParameters { condition_ids });
    assert_eq!(all(None).await?.summaries, [], "nothing live and nothing traded");

    // Resting depth: a YES bid at 0.49, and a NO bid at 0.35 whose complement is the best
    // YES ask (0.65). A YES ask at 0.60 rests until a taker crosses it.
    let yes_bid = gtc(&client, h.buy(&h.carla, h.yes, 10, 490_000)?).await?;
    assert_eq!(yes_bid.entry.status, OrderStatus::Live);
    let no_bid = gtc(&client, h.buy(&h.bob, h.no, 10, 350_000)?).await?;
    assert_eq!(no_bid.entry.status, OrderStatus::Live);
    let quoted = all(None).await?;
    assert_eq!(quoted.summaries.len(), 1);
    assert_eq!(
        quoted.summaries[0],
        Summary {
            ask: Some(U256::from(650_000)),
            bid: Some(U256::from(490_000)),
            condition_id: h.condition,
            last: None,
            previous: None,
            trend: Vec::new(),
            volume24h: U256::ZERO,
        },
        "quotes fold the NO bid to the YES axis before any trade"
    );

    // Bob takes a fresh YES ask at 0.60 and the settlement confirms: 6 collateral moved.
    let ask = gtc(&client, h.sell(&h.carla, h.yes, 10, 600_000)?).await?;
    assert_eq!(ask.entry.status, OrderStatus::Live);
    let taken = gtc(&client, h.buy(&h.bob, h.yes, 10, 600_000)?).await?;
    assert_eq!(taken.trades.len(), 1);
    let transaction_hash = h.settled(&taken.trades[0]).await?.transaction_hash;
    h.finalize_transaction(transaction_hash).await?;
    let confirmed = h.await_trade(&client, transaction_hash, SettlementStatus::Confirmed).await?;
    let confirmed_at = confirmed.confirmed_at.context("confirmed trades record their time")?;

    let traded = all(None).await?;
    assert!(traded.timestamp >= confirmed_at);
    assert_eq!(
        traded.summaries,
        [Summary {
            ask: Some(U256::from(650_000)),
            bid: Some(U256::from(490_000)),
            condition_id: h.condition,
            last: Some(U256::from(600_000)),
            previous: None,
            trend: vec![U256::from(600_000)],
            volume24h: U256::from(6_000_000),
        }],
        "the confirmed trade sets last, the volume, and one hourly close"
    );

    // Named conditions answer in their order; one the book never saw is quiet.
    let unknown = ConditionId(FixedBytes::repeat_byte(0x77));
    let named = all(Some(vec![unknown, h.condition])).await?;
    assert_eq!(named.summaries.len(), 2);
    assert_eq!(
        named.summaries[0],
        Summary {
            ask: None,
            bid: None,
            condition_id: unknown,
            last: None,
            previous: None,
            trend: Vec::new(),
            volume24h: U256::ZERO,
        }
    );
    assert_eq!(named.summaries[1], traded.summaries[0]);
    service.stop().await?;
    Ok(())
}

/// Scenario (b): a committed settlement that reverts on chain is `failed` and its
/// reservations are released: the FOK taker is `cancelled`, and the GTC maker, whose
/// revoked approval caused the revert, is blamed and closed as `invalid` instead of resting
/// unfunded. Once funded again it may be resubmitted and matches.
#[tokio::test]
#[ignore = "requires forge, anvil, pinned contract submodules, and ORDERBOOK_TEST_DATABASE_URL"]
async fn reverted_settlement_fails_and_blames_the_unfunded_maker() -> Result<()> {
    let harness = Harness::new("revert").await?;
    let result = reverted_settlement(&harness).await;
    harness.finish().await?;
    result
}

async fn reverted_settlement(h: &Harness) -> Result<()> {
    let (service, client) = h.start().await?;
    h.provider.anvil_set_auto_mine(false).await?;
    let maker = h.sell(&h.carla, h.yes, 10, 600_000)?;
    let maker_hash = h.hash(&maker);
    gtc(&client, maker.clone()).await?;
    let taker = h.buy(&h.bob, h.yes, 10, 600_000)?;
    let taker_hash = h.hash(&taker);
    let matched = submit(&client, taker, OrderType::Fok, None, None).await?;
    assert_eq!(matched.entry.status, OrderStatus::Matched);
    assert_eq!(matched.trades.len(), 1);
    let transaction_hash = h.settled(&matched.trades[0]).await?.transaction_hash;

    // Remove the broadcast from the pool, invalidate the maker's approval, and let the
    // recovery worker resend the exact bytes against the changed chain.
    service.stop().await?;
    assert_eq!(h.provider.anvil_drop_transaction(transaction_hash).await?, Some(transaction_hash));
    h.provider.anvil_set_auto_mine(true).await?;
    set_position_approval(h, h.carla.address(), false).await?;
    let (service, client) = h.start().await?;
    let receipt = h.finalize_transaction(transaction_hash).await?;
    assert!(!receipt.status());
    let failed = h.await_trade(&client, transaction_hash, SettlementStatus::Reverted).await?;
    assert!(failed.confirmed_at.is_some());
    assert_eq!(failed.makers[0].party.hash, maker_hash);
    // Finality reopens the maker; the blame that follows closes it, since the chain still
    // refuses it. Its size is intact for a later resubmission.
    let maker_entry = await_order_status(&client, maker_hash, OrderStatus::Invalid).await?;
    assert_eq!(maker_entry.remaining, shares(10));
    assert_eq!(maker_entry.reserved, U256::ZERO);
    let taker_entry = get_order(&client, taker_hash).await?;
    assert_eq!(taker_entry.status, OrderStatus::Cancelled);
    assert_eq!(taker_entry.remaining, U256::from(6_000_000));
    assert_eq!(taker_entry.reserved, U256::ZERO);
    assert_eq!(h.order_status(maker_hash).await?, (false, U256::ZERO));
    assert_eq!(h.order_status(taker_hash).await?, (false, U256::ZERO));
    let book = client.get_book(GetBookParameters { condition_id: h.condition }).await?;
    assert!(book.yes.asks.is_empty() && book.yes.bids.is_empty());

    // An invalid order may be resubmitted by its maker once funded; released reservations
    // then let it match again.
    set_position_approval(h, h.carla.address(), true).await?;
    let resubmitted = resubmit_invalid(h, &client, &h.carla, maker).await?;
    assert_eq!(resubmitted.entry.status, OrderStatus::Live);
    assert_eq!(resubmitted.entry.hash, maker_hash);
    assert!(resubmitted.entry.sequence > maker_entry.sequence);
    let retry = gtc(&client, h.buy(&h.bob, h.yes, 10, 600_000)?).await?;
    assert_eq!(retry.trades.len(), 1);
    assert_eq!(retry.trades[0].makers[0].party.hash, maker_hash);
    assert_ne!(h.settled(&retry.trades[0]).await?.transaction_hash, transaction_hash);
    assert_eq!(get_order(&client, maker_hash).await?.status, OrderStatus::Matched);
    let retry_hash = h.settled(&retry.trades[0]).await?.transaction_hash;
    let receipt = h.finalize_transaction(retry_hash).await?;
    assert!(receipt.status());
    let confirmed = h.await_trade(&client, retry_hash, SettlementStatus::Confirmed).await?;
    assert_eq!(confirmed.status(), TradeStatus::Confirmed);
    assert_eq!(h.order_status(maker_hash).await?, (true, U256::ZERO));
    let trades = all_trades(&client).await?;
    assert_eq!(
        trades.iter().map(Trade::status).collect::<Vec<_>>(),
        vec![TradeStatus::Failed, TradeStatus::Confirmed]
    );
    service.stop().await?;
    Ok(())
}

/// Scenario (c): after a restart the recovery worker rebroadcasts the committed envelope
/// byte for byte, so the same transaction hash is mined and confirmed.
#[tokio::test]
#[ignore = "requires forge, anvil, pinned contract submodules, and ORDERBOOK_TEST_DATABASE_URL"]
async fn restart_rebroadcasts_the_exact_committed_transaction() -> Result<()> {
    let harness = Harness::new("restart").await?;
    let result = restart_rebroadcast(&harness).await;
    harness.finish().await?;
    result
}

async fn restart_rebroadcast(h: &Harness) -> Result<()> {
    let (service, client) = h.start().await?;
    h.provider.anvil_set_auto_mine(false).await?;
    let maker = h.sell(&h.carla, h.yes, 10, 600_000)?;
    let maker_hash = h.hash(&maker);
    gtc(&client, maker).await?;
    let taker = h.buy(&h.bob, h.yes, 10, 600_000)?;
    let taker_hash = h.hash(&taker);
    let matched = gtc(&client, taker).await?;
    let transaction_hash = h.settled(&matched.trades[0]).await?.transaction_hash;
    let original =
        h.provider.get_transaction_by_hash(transaction_hash).await?.context("not broadcast")?;
    service.stop().await?;
    drop(client);
    assert_eq!(h.provider.anvil_drop_transaction(transaction_hash).await?, Some(transaction_hash));
    assert!(h.provider.get_transaction_by_hash(transaction_hash).await?.is_none());

    let (service, client) = h.start().await?;
    let pending = h.all_settled(&client).await?;
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].transaction_hash, transaction_hash);
    assert_eq!(pending[0].status, SettlementStatus::Pending);
    let receipt = h.finalize_transaction(transaction_hash).await?;
    assert!(receipt.status());
    assert_eq!(receipt.transaction_hash, transaction_hash);
    let rebroadcast =
        h.provider.get_transaction_by_hash(transaction_hash).await?.context("not resent")?;
    assert_eq!(rebroadcast.inner.nonce(), original.inner.nonce());
    let confirmed = h.await_trade(&client, transaction_hash, SettlementStatus::Confirmed).await?;
    assert!(confirmed.confirmed_at.is_some());
    assert_eq!(all_trades(&client).await?.len(), 1);
    assert_eq!(h.order_status(maker_hash).await?, (true, U256::ZERO));
    assert_eq!(h.order_status(taker_hash).await?, (true, U256::ZERO));
    assert_eq!(get_order(&client, maker_hash).await?.status, OrderStatus::Matched);
    service.stop().await?;
    Ok(())
}

/// Scenario (h): a settlement whose nonce is consumed by a different, finalized transaction
/// can never be included. Recovery abandons it: the trade is `failed`, reservations are
/// released, the GTC maker and taker return to `live`, and the next match takes nonce N+1.
#[tokio::test]
#[ignore = "requires forge, anvil, pinned contract submodules, and ORDERBOOK_TEST_DATABASE_URL"]
async fn consumed_nonce_abandons_the_settlement_and_releases_reservations() -> Result<()> {
    let harness = Harness::new("nonce").await?;
    let result = consumed_nonce(&harness).await;
    harness.finish().await?;
    result
}

async fn consumed_nonce(h: &Harness) -> Result<()> {
    let (service, client) = h.start().await?;
    h.provider.anvil_set_auto_mine(false).await?;
    let maker = h.sell(&h.carla, h.yes, 10, 600_000)?;
    let maker_hash = h.hash(&maker);
    gtc(&client, maker).await?;
    let taker = h.buy(&h.bob, h.yes, 10, 600_000)?;
    let taker_hash = h.hash(&taker);
    let matched = gtc(&client, taker).await?;
    assert_eq!(matched.entry.status, OrderStatus::Matched);
    let abandoned_hash = h.settled(&matched.trades[0]).await?.transaction_hash;
    let settlement =
        h.provider.get_transaction_by_hash(abandoned_hash).await?.context("not broadcast")?;
    let nonce = settlement.inner.nonce();

    // Replace the settlement in the pool with an unrelated operator transaction at the same
    // nonce and finalize it, so the committed bytes can never be included.
    service.stop().await?;
    drop(client);
    assert_eq!(h.provider.anvil_drop_transaction(abandoned_hash).await?, Some(abandoned_hash));
    h.provider.anvil_set_auto_mine(true).await?;
    let operator = h.signer.address();
    let consumer = h
        .provider
        .send_transaction(
            TransactionRequest::default()
                .from(operator)
                .to(operator)
                .value(U256::ZERO)
                .nonce(nonce),
        )
        .await?
        .watch()
        .await?;
    let receipt = h.finalize_transaction(consumer).await?;
    assert!(receipt.status());
    assert_eq!(h.provider.get_transaction_count(operator).await?, nonce + 1);

    let (service, client) = h.start().await?;
    let failed = h.await_trade(&client, abandoned_hash, SettlementStatus::Reverted).await?;
    assert!(failed.confirmed_at.is_some());
    assert_eq!(failed.makers[0].party.hash, maker_hash);
    assert_eq!(failed.taker.hash, taker_hash);
    let maker_entry = get_order(&client, maker_hash).await?;
    assert_eq!(maker_entry.status, OrderStatus::Live);
    assert_eq!(maker_entry.remaining, shares(10));
    let taker_entry = get_order(&client, taker_hash).await?;
    assert_eq!(taker_entry.status, OrderStatus::Live);
    assert_eq!(taker_entry.remaining, U256::from(6_000_000));
    assert_eq!(h.order_status(maker_hash).await?, (false, U256::ZERO));
    assert_eq!(h.order_status(taker_hash).await?, (false, U256::ZERO));
    assert!(h.provider.get_transaction_by_hash(abandoned_hash).await?.is_none());
    assert!(h.provider.get_transaction_receipt(abandoned_hash).await?.is_none());

    // The released maker matches again; the new settlement takes the next nonce and confirms.
    let retry = gtc(&client, h.buy(&h.bob, h.yes, 10, 600_000)?).await?;
    assert_eq!(retry.entry.status, OrderStatus::Matched);
    assert_eq!(retry.trades.len(), 1);
    assert_eq!(retry.trades[0].makers[0].party.hash, maker_hash);
    let retry_hash = h.settled(&retry.trades[0]).await?.transaction_hash;
    assert_ne!(retry_hash, abandoned_hash);
    let resent = h.provider.get_transaction_by_hash(retry_hash).await?.context("not broadcast")?;
    assert_eq!(resent.inner.nonce(), nonce + 1);
    let receipt = h.finalize_transaction(retry_hash).await?;
    assert!(receipt.status());
    let confirmed = h.await_trade(&client, retry_hash, SettlementStatus::Confirmed).await?;
    assert!(confirmed.confirmed_at.is_some());
    assert_eq!(h.order_status(maker_hash).await?, (true, U256::ZERO));
    assert_eq!(get_order(&client, maker_hash).await?.status, OrderStatus::Matched);
    assert_eq!(get_order(&client, taker_hash).await?.status, OrderStatus::Live);
    assert_eq!(h.order_status(taker_hash).await?, (false, U256::ZERO));
    let trades = h.all_settled(&client).await?;
    assert_eq!(
        trades.iter().map(|trade| (trade.transaction_hash, trade.status)).collect::<Vec<_>>(),
        vec![
            (abandoned_hash, SettlementStatus::Reverted),
            (retry_hash, SettlementStatus::Confirmed)
        ]
    );
    // Abandoned (no receipt): failed with no transaction to name.
    assert_eq!(
        trades[0].settlement,
        TradeSettlement::Failed { bundle_id: None, reason: ABANDONED.into() }
    );
    assert!(h.provider.get_transaction_receipt(abandoned_hash).await?.is_none());
    service.stop().await?;
    Ok(())
}

/// Scenario (i): a mined settlement does not block a later match, so two settlements can be
/// unresolved at once. When a reorg drops the mined one, recovery records it `matched` again
/// (even though a later settlement is `pending`) and rebroadcasts its exact bytes; both then
/// confirm under their original hashes in sequence order.
#[tokio::test]
#[ignore = "requires forge, anvil, pinned contract submodules, and ORDERBOOK_TEST_DATABASE_URL"]
async fn reorged_mined_settlement_is_rebroadcast_while_a_later_one_is_pending() -> Result<()> {
    let mut harness = Harness::new("reorg").await?;
    // Two pipeline slots: the reorg leaves both settlements unmined and fills the pipeline.
    harness.config.admission.settlement.max_unmined = 2;
    let result = reorged_settlement(&harness).await;
    harness.finish().await?;
    result
}

async fn reorged_settlement(h: &Harness) -> Result<()> {
    let (service, client) = h.start().await?;
    h.provider.anvil_set_auto_mine(false).await?;
    let maker_a = h.sell(&h.carla, h.yes, 10, 600_000)?;
    let maker_b = h.sell(&h.carla, h.yes, 5, 650_000)?;
    for maker in [&maker_a, &maker_b] {
        assert_eq!(gtc(&client, maker.clone()).await?.entry.status, OrderStatus::Live);
    }
    let taker_a = h.buy(&h.bob, h.yes, 10, 600_000)?;
    let settlement_a = gtc(&client, taker_a.clone()).await?;
    assert_eq!(settlement_a.trades.len(), 1);
    assert_eq!(settlement_a.trades[0].makers[0].party.hash, h.hash(&maker_a));
    let hash_a = h.settled(&settlement_a.trades[0]).await?.transaction_hash;
    let nonce_a =
        h.provider.get_transaction_by_hash(hash_a).await?.context("A not broadcast")?.inner.nonce();
    h.provider.anvil_mine(Some(1), None).await?;
    let mined = h.await_trade(&client, hash_a, SettlementStatus::Mined).await?;
    assert_eq!(mined.confirmed_at, None);
    let mined_block =
        h.provider.get_transaction_receipt(hash_a).await?.context("A not mined")?.block_number;

    // A mined settlement does not gate admission: B commits while A is unresolved.
    let taker_b = h.buy(&h.bob, h.yes, 5, 650_000)?;
    let settlement_b = gtc(&client, taker_b.clone()).await?;
    assert_eq!(settlement_b.trades.len(), 1);
    assert_eq!(settlement_b.trades[0].makers[0].party.hash, h.hash(&maker_b));
    assert_eq!(settlement_b.trades[0].status(), TradeStatus::Pending);
    let hash_b = h.settled(&settlement_b.trades[0]).await?.transaction_hash;
    let nonce_b =
        h.provider.get_transaction_by_hash(hash_b).await?.context("B not broadcast")?.inner.nonce();
    assert_eq!(nonce_b, nonce_a + 1);
    assert!(h.provider.get_transaction_receipt(hash_b).await?.is_none());

    // Reorg A's block away with the worker stopped, so the only way A can return to the pool
    // is the service's own rebroadcast of the committed bytes.
    service.stop().await?;
    drop(client);
    h.provider.anvil_reorg(ReorgOptions { depth: 1, tx_block_pairs: Vec::new() }).await?;
    assert_eq!(h.provider.get_block_number().await?, mined_block.context("no height")?);
    assert!(h.provider.get_transaction_receipt(hash_a).await?.is_none());
    assert_eq!(h.order_status(h.hash(&maker_a)).await?, (false, U256::ZERO));
    if h.provider.get_transaction_by_hash(hash_a).await?.is_some() {
        assert_eq!(h.provider.anvil_drop_transaction(hash_a).await?, Some(hash_a));
    }
    assert!(h.provider.get_transaction_by_hash(hash_a).await?.is_none());

    let (service, client) = h.start().await?;
    let reopened = h.await_trade(&client, hash_a, SettlementStatus::Pending).await?;
    assert_eq!(reopened.confirmed_at, None);
    assert_eq!(
        h.await_trade(&client, hash_b, SettlementStatus::Pending).await?.status(),
        TradeStatus::Pending
    );
    let rebroadcast = tokio::time::timeout(WAIT, async {
        loop {
            if let Some(transaction) = h.provider.get_transaction_by_hash(hash_a).await? {
                return Ok::<_, anyhow::Error>(transaction);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .context("A was never rebroadcast")??;
    assert_eq!(rebroadcast.inner.nonce(), nonce_a);
    // With two unmined settlements outstanding, the pipeline is full: a third crossing pair
    // is gated.
    let maker_c = gtc(&client, h.sell(&h.carla, h.yes, 5, 700_000)?).await?;
    let gated = gtc(&client, h.buy(&h.bob, h.yes, 5, 700_000)?).await.unwrap_err();
    assert_eq!(rejection(&gated), (-32002, Some(Rejection::Pending)));
    assert_eq!(get_order(&client, maker_c.entry.hash).await?.status, OrderStatus::Live);

    // Everything in the pool is mined together and finalized under the original hashes.
    let receipt_a = h.finalize_transaction(hash_a).await?;
    assert!(receipt_a.status());
    assert_eq!(receipt_a.transaction_hash, hash_a);
    let receipt_b = h.finalize_transaction(hash_b).await?;
    assert!(receipt_b.status());
    assert_eq!(receipt_b.transaction_hash, hash_b);
    assert!(receipt_b.block_number >= receipt_a.block_number);
    let confirmed_a = h.await_trade(&client, hash_a, SettlementStatus::Confirmed).await?;
    let confirmed_b = h.await_trade(&client, hash_b, SettlementStatus::Confirmed).await?;
    assert!(confirmed_a.confirmed_at.is_some());
    assert!(confirmed_b.confirmed_at.is_some());
    assert!(confirmed_a.sequence < confirmed_b.sequence);
    let trades = h.all_settled(&client).await?;
    assert_eq!(
        trades.iter().map(|trade| (trade.transaction_hash, trade.status)).collect::<Vec<_>>(),
        vec![(hash_a, SettlementStatus::Confirmed), (hash_b, SettlementStatus::Confirmed)]
    );
    for order in [&maker_a, &maker_b, &taker_a, &taker_b] {
        let hash = h.hash(order);
        assert_eq!(get_order(&client, hash).await?.status, OrderStatus::Matched);
        assert_eq!(h.order_status(hash).await?, (true, U256::ZERO));
    }
    service.stop().await?;
    Ok(())
}

/// Scenario (d): order-type policy on expiration, post-only, FOK, and FAK.
#[tokio::test]
#[ignore = "requires forge, anvil, pinned contract submodules, and ORDERBOOK_TEST_DATABASE_URL"]
async fn order_type_policy_is_enforced() -> Result<()> {
    let harness = Harness::new("policy").await?;
    let result = order_type_policy(&harness).await;
    harness.finish().await?;
    result
}

async fn order_type_policy(h: &Harness) -> Result<()> {
    let (service, client) = h.start().await?;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs();
    let invalid = (INVALID_PARAMS_CODE, Some(Rejection::Invalid));
    let order = h.buy(&h.bob, h.yes, 10, 500_000)?;
    for (order_type, expiration, post_only) in [
        (OrderType::Gtd, None, None),
        (OrderType::Gtd, Some(now + 30), None),
        (OrderType::Gtc, Some(now + 3_600), None),
        (OrderType::Fok, None, Some(true)),
        (OrderType::Fak, None, Some(true)),
    ] {
        let error =
            submit(&client, order.clone(), order_type, expiration, post_only).await.unwrap_err();
        assert_eq!(rejection(&error), invalid, "{order_type:?} {expiration:?} {post_only:?}");
    }
    assert_not_found(&client, h.hash(&order)).await;

    let maker = h.sell(&h.carla, h.yes, 10, 600_000)?;
    let maker_hash = h.hash(&maker);
    gtc(&client, maker).await?;
    let fok = h.buy(&h.bob, h.yes, 20, 600_000)?;
    let error = submit(&client, fok.clone(), OrderType::Fok, None, None).await.unwrap_err();
    assert_eq!(rejection(&error), (-32003, Some(Rejection::Unmatched)));
    assert_not_found(&client, h.hash(&fok)).await;
    assert_eq!(get_order(&client, maker_hash).await?.status, OrderStatus::Live);

    let fak = h.buy(&h.bob, h.yes, 20, 600_000)?;
    let fak_hash = h.hash(&fak);
    let partial = submit(&client, fak, OrderType::Fak, None, None).await?;
    assert_eq!(partial.entry.status, OrderStatus::Cancelled);
    assert_eq!(partial.entry.order_type, OrderType::Fak);
    assert_eq!(partial.entry.remaining, U256::from(6_000_000));
    assert_eq!(partial.trades.len(), 1);
    assert_eq!(partial.trades[0].status(), TradeStatus::Pending);
    assert_eq!(partial.trades[0].taker.amount, U256::from(6_000_000));
    assert_eq!(partial.trades[0].makers[0].party.amount, shares(10));
    assert_eq!(get_order(&client, fak_hash).await?.status, OrderStatus::Cancelled);
    assert_eq!(get_order(&client, maker_hash).await?.status, OrderStatus::Matched);
    let book = client.get_book(GetBookParameters { condition_id: h.condition }).await?;
    assert!(book.yes.asks.is_empty() && book.yes.bids.is_empty());
    let live = client
        .get_orders(GetOrdersParameters {
            status: Some(OrderStatus::Live),
            ..orders_query(page(None, 10, SortDirection::Asc))
        })
        .await?;
    assert!(live.is_empty());
    h.await_trade(
        &client,
        h.settled(&partial.trades[0]).await?.transaction_hash,
        SettlementStatus::Mined,
    )
    .await?;

    let maker2 = h.sell(&h.carla, h.yes, 10, 600_000)?;
    let maker2_hash = h.hash(&maker2);
    gtc(&client, maker2).await?;
    let crossing = h.buy(&h.bob, h.yes, 10, 600_000)?;
    let error =
        submit(&client, crossing.clone(), OrderType::Gtc, None, Some(true)).await.unwrap_err();
    assert_eq!(rejection(&error), invalid);
    assert_not_found(&client, h.hash(&crossing)).await;
    assert_eq!(get_order(&client, maker2_hash).await?.status, OrderStatus::Live);
    assert_eq!(get_order(&client, maker2_hash).await?.remaining, shares(10));
    let passive = h.buy(&h.bob, h.yes, 10, 500_000)?;
    let rested = submit(&client, passive, OrderType::Gtc, None, Some(true)).await?;
    assert_eq!(rested.entry.status, OrderStatus::Live);
    assert!(rested.trades.is_empty());

    let timed = h.buy(&h.bob, h.yes, 10, 450_000)?;
    let dated = submit(&client, timed, OrderType::Gtd, Some(now + 3_600), None).await?;
    assert_eq!(dated.entry.status, OrderStatus::Live);
    assert_eq!(dated.entry.order_type, OrderType::Gtd);
    assert_eq!(dated.entry.expiration, Some(now + 3_600));
    let book = client.get_book(GetBookParameters { condition_id: h.condition }).await?;
    assert_eq!(book.yes.asks, vec![level(600_000, 10)]);
    assert_eq!(book.yes.bids, vec![level(500_000, 10), level(450_000, 10)]);
    service.stop().await?;
    Ok(())
}

/// Scenario (e): duplicate submissions and admission rejections by current status.
#[tokio::test]
#[ignore = "requires forge, anvil, pinned contract submodules, and ORDERBOOK_TEST_DATABASE_URL"]
async fn duplicate_and_status_rejections() -> Result<()> {
    let harness = Harness::new("status").await?;
    let result = status_rejections(&harness).await;
    harness.finish().await?;
    result
}

async fn status_rejections(h: &Harness) -> Result<()> {
    let (service, client) = h.start().await?;
    let maker = h.sell(&h.carla, h.yes, 10, 600_000)?;
    let maker_hash = h.hash(&maker);
    let rested = gtc(&client, maker.clone()).await?;
    let error = gtc(&client, maker.clone()).await.unwrap_err();
    assert_eq!(rejection(&error), (-32002, Some(Rejection::Duplicate)));
    // Signature bytes are not part of identity; the same hash is still a duplicate.
    let mut resigned = maker.clone();
    resigned.signature = Bytes::new();
    let error = gtc(&client, resigned).await.unwrap_err();
    assert_eq!(rejection(&error), (-32002, Some(Rejection::Duplicate)));
    assert_eq!(get_order(&client, maker_hash).await?.sequence, rested.entry.sequence);

    let taker = h.buy(&h.bob, h.yes, 10, 600_000)?;
    let matched = gtc(&client, taker.clone()).await?;
    assert_eq!(matched.trades.len(), 1);
    for order in [&maker, &taker] {
        let error = gtc(&client, order.clone()).await.unwrap_err();
        assert_eq!(rejection(&error), (-32002, Some(Rejection::Matched)));
    }

    let cancelled = h.sell(&h.carla, h.yes, 10, 700_000)?;
    let cancelled_hash = h.hash(&cancelled);
    gtc(&client, cancelled.clone()).await?;
    let response = client
        .cancel_orders(CancelOrdersParameters {
            cancel: eoa_cancel_orders(h, &h.carla, vec![cancelled_hash])?,
        })
        .await?;
    assert_eq!(response.cancelled.len(), 1);
    assert_eq!(response.cancelled[0].status, OrderStatus::Cancelled);
    let error = gtc(&client, cancelled).await.unwrap_err();
    assert_eq!(rejection(&error), (-32002, Some(Rejection::Cancelled)));

    // Filled on chain through another path: the service has never seen either order.
    let direct_maker = h.sell(&h.carla, h.yes, 10, 600_000)?;
    let direct_taker = h.buy(&h.bob, h.yes, 10, 600_000)?;
    fill_on_chain(h, &direct_taker, &direct_maker).await?;
    assert!(h.order_status(h.hash(&direct_maker)).await?.0);
    for order in [direct_maker, direct_taker] {
        let error = gtc(&client, order.clone()).await.unwrap_err();
        assert_eq!(rejection(&error), (-32002, Some(Rejection::Matched)));
        assert_not_found(&client, h.hash(&order)).await;
    }
    // A resting maker filled elsewhere is closed as matched, not invalid, when it is next
    // considered for a crossing taker.
    let stale = h.sell(&h.carla, h.yes, 10, 600_000)?;
    let stale_hash = h.hash(&stale);
    gtc(&client, stale.clone()).await?;
    fill_on_chain(h, &h.buy(&h.bob, h.yes, 10, 600_000)?, &stale).await?;
    let after = gtc(&client, h.buy(&h.bob, h.yes, 10, 600_000)?).await?;
    assert!(after.trades.is_empty());
    assert_eq!(after.entry.status, OrderStatus::Live);
    assert_eq!(get_order(&client, stale_hash).await?.status, OrderStatus::Matched);

    // A maker without positions or approval cannot fund a sell.
    let dave = PrivateKeySigner::from_bytes(&B256::from(U256::from(0xDA7Eu64)))?;
    let unfunded = h.sell(&dave, h.yes, 10, 600_000)?;
    let error = gtc(&client, unfunded.clone()).await.unwrap_err();
    assert_eq!(rejection(&error), (-32003, Some(Rejection::Unfunded)));
    assert_not_found(&client, h.hash(&unfunded)).await;
    // Revoked approval is as unfunded as an empty balance.
    set_position_approval(h, h.carla.address(), false).await?;
    let revoked = h.sell(&h.carla, h.yes, 10, 600_000)?;
    let error = gtc(&client, revoked).await.unwrap_err();
    assert_eq!(rejection(&error), (-32003, Some(Rejection::Unfunded)));
    set_position_approval(h, h.carla.address(), true).await?;

    // Signed by someone else, or not a signature at all.
    let mut forged = h.buy(&h.bob, h.yes, 10, 500_000)?;
    forged.signature = h.carla.sign_hash_sync(&h.hash(&forged))?.as_bytes().into();
    let error = gtc(&client, forged.clone()).await.unwrap_err();
    assert_eq!(rejection(&error), (INVALID_PARAMS_CODE, Some(Rejection::Invalid)));
    let mut garbage = h.buy(&h.bob, h.yes, 10, 500_000)?;
    garbage.signature = Bytes::from_static(&[0xde, 0xad, 0xbe, 0xef]);
    let error = gtc(&client, garbage.clone()).await.unwrap_err();
    assert_eq!(rejection(&error), (INVALID_PARAMS_CODE, Some(Rejection::Invalid)));
    assert_not_found(&client, h.hash(&garbage)).await;
    // The signer field names an account other than the maker: the Exchange hash differs.
    let mut mismatched = h.buy(&h.bob, h.yes, 10, 500_000)?;
    mismatched.signer = h.carla.address();
    let error = gtc(&client, mismatched).await.unwrap_err();
    assert_eq!(rejection(&error), (INVALID_PARAMS_CODE, Some(Rejection::Invalid)));
    service.stop().await?;
    Ok(())
}

/// Scenario (f): maker-signed cancellation by hash, by condition, and account-wide, with
/// EOA and ERC-1271 signatures.
#[tokio::test]
#[ignore = "requires forge, anvil, pinned contract submodules, and ORDERBOOK_TEST_DATABASE_URL"]
async fn cancels_require_maker_signatures_and_honour_cutoffs() -> Result<()> {
    let harness = Harness::new("cancel").await?;
    let result = cancels(&harness).await;
    harness.finish().await?;
    result
}

async fn cancels(h: &Harness) -> Result<()> {
    let (service, client) = h.start().await?;
    let invalid = (INVALID_PARAMS_CODE, Some(Rejection::Invalid));
    let o1 = gtc(&client, h.sell(&h.carla, h.yes, 10, 700_000)?).await?.entry;
    let o2 = gtc(&client, h.sell(&h.carla, h.yes, 10, 650_000)?).await?.entry;
    let o3 = gtc(&client, h.sell(&h.carla, h.yes, 10, 600_000)?).await?.entry;
    let b1 = gtc(&client, h.buy(&h.bob, h.yes, 10, 400_000)?).await?.entry;
    let crossing = gtc(&client, h.buy(&h.bob, h.yes, 10, 600_000)?).await?;
    assert_eq!(crossing.trades[0].makers[0].party.hash, o3.hash);
    let unknown = B256::repeat_byte(0xFF);

    // Wrong signer for the claimed maker.
    let mut forged = eoa_cancel_orders(h, &h.bob, vec![o1.hash])?;
    forged.maker = h.carla.address();
    let error = client.cancel_orders(CancelOrdersParameters { cancel: forged }).await.unwrap_err();
    assert_eq!(rejection(&error), invalid);
    assert_eq!(get_order(&client, o1.hash).await?.status, OrderStatus::Live);
    // Signed over a different hash list.
    let mut altered = eoa_cancel_orders(h, &h.carla, vec![o1.hash])?;
    altered.hashes.push(o2.hash);
    let error = client.cancel_orders(CancelOrdersParameters { cancel: altered }).await.unwrap_err();
    assert_eq!(rejection(&error), invalid);

    let response = client
        .cancel_orders(CancelOrdersParameters {
            cancel: eoa_cancel_orders(h, &h.carla, vec![o1.hash, o3.hash, b1.hash, unknown])?,
        })
        .await?;
    assert_eq!(response.cancelled.len(), 1);
    assert_eq!(response.cancelled[0].hash, o1.hash);
    assert_eq!(response.cancelled[0].status, OrderStatus::Cancelled);
    assert_eq!(
        response.not_cancelled.iter().map(|entry| (entry.hash, entry.reason)).collect::<Vec<_>>(),
        vec![
            (o3.hash, NotCancelledReason::Matched),
            (b1.hash, NotCancelledReason::NotMaker),
            (unknown, NotCancelledReason::Unknown),
        ]
    );
    assert_eq!(get_order(&client, o1.hash).await?.status, OrderStatus::Cancelled);
    let response = client
        .cancel_orders(CancelOrdersParameters {
            cancel: eoa_cancel_orders(h, &h.carla, vec![o1.hash])?,
        })
        .await?;
    assert!(response.cancelled.is_empty());
    assert_eq!(response.not_cancelled[0].reason, NotCancelledReason::Cancelled);

    // Cutoffs compare against receivedAt. o4 arrives in a later second than o2.
    next_second(o2.received_at).await;
    let o4 = gtc(&client, h.sell(&h.carla, h.yes, 10, 680_000)?).await?.entry;
    assert!(o4.received_at > o2.received_at);
    let far = o4.received_at + 61;
    let error = client
        .cancel_all(CancelAllParameters { cancel: eoa_cancel_all(h, &h.carla, far)? })
        .await
        .unwrap_err();
    assert_eq!(rejection(&error), invalid);
    let error = client
        .cancel_market(CancelMarketParameters {
            cancel: eoa_cancel_market(h, &h.carla, h.condition, far)?,
        })
        .await
        .unwrap_err();
    assert_eq!(rejection(&error), invalid);
    let other_condition = ConditionId(alloy::primitives::FixedBytes::repeat_byte(0x42));
    let response = client
        .cancel_market(CancelMarketParameters {
            cancel: eoa_cancel_market(h, &h.carla, other_condition, o4.received_at)?,
        })
        .await?;
    assert!(response.cancelled.is_empty());
    let response = client
        .cancel_market(CancelMarketParameters {
            cancel: eoa_cancel_market(h, &h.carla, h.condition, o2.received_at)?,
        })
        .await?;
    assert_eq!(
        response.cancelled.iter().map(|entry| entry.hash).collect::<Vec<_>>(),
        vec![o2.hash]
    );
    assert!(response.not_cancelled.is_empty());
    assert_eq!(get_order(&client, o4.hash).await?.status, OrderStatus::Live);
    assert_eq!(get_order(&client, b1.hash).await?.status, OrderStatus::Live);
    let response = client
        .cancel_all(CancelAllParameters { cancel: eoa_cancel_all(h, &h.carla, o4.received_at)? })
        .await?;
    assert_eq!(
        response.cancelled.iter().map(|entry| entry.hash).collect::<Vec<_>>(),
        vec![o4.hash]
    );
    assert_eq!(get_order(&client, b1.hash).await?.status, OrderStatus::Live);
    assert_eq!(get_order(&client, o3.hash).await?.status, OrderStatus::Matched);

    // The Grid account signs cancels through the Exchange checker like it signs orders.
    let account_order = h.as_account(h.sell(&h.carla, h.yes, 10, 900_000)?)?;
    let a1 = gtc(&client, account_order).await?.entry;
    assert_eq!(a1.status, OrderStatus::Live);
    assert_eq!(a1.order.maker, h.fixture.account);
    let digest = cancel_orders_hash(h, &[a1.hash]);
    let mut wrong_key = CancelOrders {
        hashes: vec![a1.hash],
        maker: h.fixture.account,
        signature: erc1271_signature(&h.bob, &h.fixture, digest)?,
        signature_type: SignatureType::Erc1271,
    };
    let error = client
        .cancel_orders(CancelOrdersParameters { cancel: wrong_key.clone() })
        .await
        .unwrap_err();
    assert_eq!(rejection(&error), invalid);
    wrong_key.signature = erc1271_signature(&h.carla, &h.fixture, digest)?;
    let response = client.cancel_orders(CancelOrdersParameters { cancel: wrong_key }).await?;
    assert_eq!(
        response.cancelled.iter().map(|entry| entry.hash).collect::<Vec<_>>(),
        vec![a1.hash]
    );
    let a2 = gtc(&client, h.as_account(h.sell(&h.carla, h.yes, 10, 900_000)?)?).await?.entry;
    let response = client
        .cancel_all(CancelAllParameters {
            cancel: CancelAll {
                maker: h.fixture.account,
                signature: erc1271_signature(
                    &h.carla,
                    &h.fixture,
                    cancel_all_hash(h, a2.received_at),
                )?,
                signature_type: SignatureType::Erc1271,
                timestamp: a2.received_at,
            },
        })
        .await?;
    assert_eq!(
        response.cancelled.iter().map(|entry| entry.hash).collect::<Vec<_>>(),
        vec![a2.hash]
    );
    service.stop().await?;
    Ok(())
}

/// Scenario (g): book aggregation, pagination, filters, lookups, and health.
#[tokio::test]
#[ignore = "requires forge, anvil, pinned contract submodules, and ORDERBOOK_TEST_DATABASE_URL"]
async fn reads_aggregate_paginate_and_filter() -> Result<()> {
    let harness = Harness::new("reads").await?;
    let result = reads(&harness).await;
    harness.finish().await?;
    result
}

async fn reads(h: &Harness) -> Result<()> {
    let (service, client) = h.start().await?;
    // Capabilities: the configured contracts, the engine's limits, the one operator, and no
    // pools without a backstop; a filter excluding this chain answers nothing.
    let capabilities = client.get_capabilities(None).await?;
    let chain = &capabilities[&format!("{CHAIN_ID:#x}")];
    assert_eq!(capabilities.len(), 1);
    assert_eq!(chain.contracts, h.contracts());
    assert_eq!(chain.operators, [h.signer.address()]);
    assert!(chain.pools.is_empty());
    assert_eq!(chain.limits.min_shares, shares(1));
    assert_eq!(client.get_capabilities(Some(vec![CHAIN_ID])).await?, capabilities);
    assert!(client.get_capabilities(Some(vec![1])).await?.is_empty());

    let initial = client.health().await?;
    let float = h.collateral_balance(h.signer.address()).await?;
    assert_eq!(initial.operator, h.signer.address());
    assert_eq!(initial.accounts, [HealthAccount { address: h.signer.address(), float }]);
    assert_eq!(initial.float, float);
    assert_eq!(initial.pending, 0);
    assert!(initial.pools.is_empty());
    assert_eq!(initial.orders, 0);
    assert_eq!(initial.sequence, 0);
    assert!(!initial.halted);
    assert_eq!(initial.diagnostics.unwrap().settlements, Default::default());
    assert_eq!(initial.diagnostics.unwrap().recovery.broadcast_failures, 0);
    assert_eq!(initial.diagnostics.unwrap().recovery.last_error_at, None);
    // No backstop configured: disabled, with no pool depth on any book.
    assert_eq!(initial.diagnostics.unwrap().backstop, Default::default());
    assert_not_found(&client, B256::repeat_byte(0x11)).await;
    let empty = client.get_book(GetBookParameters { condition_id: h.condition }).await?;
    assert_eq!(empty.condition_id, h.condition);
    assert!(empty.yes.bids.is_empty() && empty.no.asks.is_empty());
    assert!(empty.backstop.is_none());

    // Nothing here crosses: YES 0.40/0.35 bid vs 0.60/0.65 ask; NO 0.50 bid vs 0.70 ask;
    // mint needs YES bid + NO bid >= 1 and merge needs YES ask + NO ask <= 1.
    let yes_bid_40 = gtc(&client, h.buy(&h.bob, h.yes, 10, 400_000)?).await?.entry;
    let yes_bid_35 = gtc(&client, h.buy(&h.bob, h.yes, 20, 350_000)?).await?.entry;
    let yes_ask_60a = gtc(&client, h.sell(&h.carla, h.yes, 10, 600_000)?).await?.entry;
    let yes_ask_65 = gtc(&client, h.sell(&h.carla, h.yes, 5, 650_000)?).await?.entry;
    let yes_ask_60b = gtc(&client, h.sell(&h.carla, h.yes, 15, 600_000)?).await?.entry;
    let no_bid_50 = gtc(&client, h.buy(&h.bob, h.no, 10, 500_000)?).await?.entry;
    let no_ask_70 = gtc(&client, h.sell(&h.carla, h.no, 10, 700_000)?).await?.entry;
    let resting =
        [&yes_bid_40, &yes_bid_35, &yes_ask_60a, &yes_ask_65, &yes_ask_60b, &no_bid_50, &no_ask_70];
    assert!(resting.iter().all(|entry| entry.status == OrderStatus::Live));
    assert!(resting.windows(2).all(|pair| pair[0].sequence < pair[1].sequence));
    let capabilities = client.health().await?;
    assert_eq!(capabilities.orders, 7);
    assert_eq!(capabilities.sequence, no_ask_70.sequence);

    let book = client.get_book(GetBookParameters { condition_id: h.condition }).await?;
    assert_eq!(book.yes.bids, vec![level(400_000, 10), level(350_000, 20)]);
    assert_eq!(book.yes.asks, vec![level(600_000, 25), level(650_000, 5)]);
    assert_eq!(book.no.bids, vec![level(500_000, 10)]);
    assert_eq!(book.no.asks, vec![level(700_000, 10)]);
    assert_eq!(book.sequence, capabilities.sequence);

    // A match removes the fully committed maker and taker from the book; a cancel removes
    // the cancelled bid.
    let taker = gtc(&client, h.buy(&h.bob, h.yes, 10, 600_000)?).await?;
    assert_eq!(taker.trades.len(), 1);
    assert_eq!(taker.trades[0].makers[0].party.hash, yes_ask_60a.hash);
    let cancel = client
        .cancel_orders(CancelOrdersParameters {
            cancel: eoa_cancel_orders(h, &h.bob, vec![yes_bid_35.hash])?,
        })
        .await?;
    assert_eq!(cancel.cancelled.len(), 1);
    let book = client.get_book(GetBookParameters { condition_id: h.condition }).await?;
    assert_eq!(book.yes.bids, vec![level(400_000, 10)]);
    assert_eq!(book.yes.asks, vec![level(600_000, 15), level(650_000, 5)]);
    assert_eq!(book.no.bids, vec![level(500_000, 10)]);
    assert_eq!(book.no.asks, vec![level(700_000, 10)]);
    assert_eq!(book.sequence, taker.trades[0].sequence);
    let capabilities = client.health().await?;
    assert_eq!(capabilities.orders, 5);
    assert_eq!(capabilities.sequence, taker.trades[0].sequence);
    assert!(capabilities.sequence > initial.sequence);

    // Pagination by exclusive sequence cursor.
    let all_hashes: Vec<B256> =
        resting.iter().map(|entry| entry.hash).chain(std::iter::once(taker.entry.hash)).collect();
    let hashes = |entries: &[book_service::types::rpc::OrderEntry]| {
        entries.iter().map(|entry| entry.hash).collect::<Vec<_>>()
    };
    let first = client.get_orders(orders_query(page(None, 3, SortDirection::Asc))).await?;
    assert_eq!(hashes(&first), all_hashes[..3]);
    let second = client
        .get_orders(orders_query(page(Some(first[2].sequence), 3, SortDirection::Asc)))
        .await?;
    assert_eq!(hashes(&second), all_hashes[3..6]);
    let third = client
        .get_orders(orders_query(page(Some(second[2].sequence), 3, SortDirection::Asc)))
        .await?;
    assert_eq!(hashes(&third), all_hashes[6..]);
    let newest = client.get_orders(orders_query(page(None, 2, SortDirection::Desc))).await?;
    assert_eq!(hashes(&newest), vec![taker.entry.hash, no_ask_70.hash]);
    let older = client
        .get_orders(orders_query(page(Some(newest[1].sequence), 100, SortDirection::Desc)))
        .await?;
    assert_eq!(hashes(&older), all_hashes[..6].iter().rev().copied().collect::<Vec<_>>());
    for limit in [0, 1_001] {
        let error = client
            .get_orders(orders_query(page(None, limit, SortDirection::Asc)))
            .await
            .unwrap_err();
        assert_eq!(rejection(&error), (INVALID_PARAMS_CODE, Some(Rejection::Invalid)));
        let error = client
            .get_trades(trades_query(page(None, limit, SortDirection::Asc)))
            .await
            .unwrap_err();
        assert_eq!(rejection(&error), (INVALID_PARAMS_CODE, Some(Rejection::Invalid)));
    }

    // Filters.
    let everything = page(None, 100, SortDirection::Asc);
    let bobs = client
        .get_orders(GetOrdersParameters {
            maker: Some(h.bob.address()),
            ..orders_query(everything.clone())
        })
        .await?;
    assert_eq!(
        hashes(&bobs),
        vec![yes_bid_40.hash, yes_bid_35.hash, no_bid_50.hash, taker.entry.hash]
    );
    let matched = client
        .get_orders(GetOrdersParameters {
            status: Some(OrderStatus::Matched),
            ..orders_query(everything.clone())
        })
        .await?;
    assert_eq!(hashes(&matched), vec![yes_ask_60a.hash, taker.entry.hash]);
    let cancelled = client
        .get_orders(GetOrdersParameters {
            status: Some(OrderStatus::Cancelled),
            ..orders_query(everything.clone())
        })
        .await?;
    assert_eq!(hashes(&cancelled), vec![yes_bid_35.hash]);
    let live_carla = client
        .get_orders(GetOrdersParameters {
            maker: Some(h.carla.address()),
            status: Some(OrderStatus::Live),
            condition_id: Some(h.condition),
            ..orders_query(everything.clone())
        })
        .await?;
    assert_eq!(hashes(&live_carla), vec![yes_ask_65.hash, yes_ask_60b.hash, no_ask_70.hash]);
    let other_condition = ConditionId(alloy::primitives::FixedBytes::repeat_byte(0x42));
    let elsewhere = client
        .get_orders(GetOrdersParameters {
            condition_id: Some(other_condition),
            ..orders_query(everything.clone())
        })
        .await?;
    assert!(elsewhere.is_empty());

    let id = taker.trades[0].id;
    for (filter, expected) in [
        (
            GetTradesParameters {
                account: Some(h.bob.address()),
                ..trades_query(everything.clone())
            },
            1,
        ),
        (
            GetTradesParameters {
                account: Some(h.carla.address()),
                ..trades_query(everything.clone())
            },
            1,
        ),
        (
            GetTradesParameters {
                account: Some(h.fixture.account),
                ..trades_query(everything.clone())
            },
            0,
        ),
        (
            GetTradesParameters {
                hash: Some(yes_ask_60a.hash),
                ..trades_query(everything.clone())
            },
            1,
        ),
        (
            GetTradesParameters {
                hash: Some(taker.entry.hash),
                ..trades_query(everything.clone())
            },
            1,
        ),
        (
            GetTradesParameters {
                hash: Some(yes_ask_60b.hash),
                ..trades_query(everything.clone())
            },
            0,
        ),
        (
            GetTradesParameters {
                condition_id: Some(h.condition),
                ..trades_query(everything.clone())
            },
            1,
        ),
        (
            GetTradesParameters {
                condition_id: Some(other_condition),
                ..trades_query(everything.clone())
            },
            0,
        ),
        (GetTradesParameters { id: Some(id), ..trades_query(everything.clone()) }, 1),
        (
            GetTradesParameters {
                id: Some(B256::repeat_byte(0x77)),
                ..trades_query(everything.clone())
            },
            0,
        ),
        (
            GetTradesParameters {
                status: Some(TradeStatus::Failed),
                ..trades_query(everything.clone())
            },
            0,
        ),
    ] {
        let trades = client.get_trades(filter).await?;
        assert_eq!(trades.len(), expected);
        assert!(trades.iter().all(|trade| trade.id == id));
    }
    let latest = client.get_trades(trades_query(page(None, 1, SortDirection::Desc))).await?;
    assert_eq!(latest[0].sequence, taker.trades[0].sequence);
    let before = client
        .get_trades(trades_query(page(Some(latest[0].sequence), 10, SortDirection::Desc)))
        .await?;
    assert!(before.is_empty());

    // Lookups report the lifecycle state the book and the filters agree on.
    assert_eq!(get_order(&client, yes_bid_35.hash).await?.status, OrderStatus::Cancelled);
    assert_eq!(get_order(&client, yes_ask_60a.hash).await?.remaining, U256::ZERO);
    assert_eq!(get_order(&client, yes_ask_60b.hash).await?.remaining, shares(15));
    service.stop().await?;
    Ok(())
}

/// Scenario (j): strict funding counts a maker's other live orders in the asset it gives
/// and `--allow-overcommitment` relaxes it; a cancel naming a hash the book never stored
/// tombstones it for that maker only; a settlement includes at most
/// `max_makers_per_match` makers, so a FAK takes the best prefix and a FOK that needs more
/// is refused whole.
#[tokio::test]
#[ignore = "requires forge, anvil, pinned contract submodules, and ORDERBOOK_TEST_DATABASE_URL"]
async fn admission_enforces_commitment_tombstones_and_the_maker_cap() -> Result<()> {
    let mut harness = Harness::new("admission").await?;
    let result = admission_rules(&mut harness).await;
    harness.finish().await?;
    result
}

async fn admission_rules(h: &mut Harness) -> Result<()> {
    // The fixture gives carla 1000 YES shares. Strict funding: the first ask commits 990 of
    // them, so a second ask of 20 exceeds the balance and a second ask of 10 fits exactly.
    let (service, client) = h.start().await?;
    let first = gtc(&client, h.sell(&h.carla, h.yes, 990, 900_000)?).await?.entry;
    let over = h.sell(&h.carla, h.yes, 20, 950_000)?;
    let error = gtc(&client, over.clone()).await.unwrap_err();
    assert_eq!(rejection(&error), (-32003, Some(Rejection::Unfunded)));
    assert!(
        error.to_string().contains("committed to resting orders or unresolved trades"),
        "{error}"
    );
    assert_not_found(&client, h.hash(&over)).await;
    let fits = gtc(&client, h.sell(&h.carla, h.yes, 10, 950_000)?).await?.entry;
    assert_eq!(fits.status, OrderStatus::Live);
    // Releasing the first ask frees its commitment for the order that did not fit.
    let response = client
        .cancel_orders(CancelOrdersParameters {
            cancel: eoa_cancel_orders(h, &h.carla, vec![first.hash])?,
        })
        .await?;
    assert_eq!(response.cancelled.len(), 1);
    let over = gtc(&client, over).await?.entry;
    assert_eq!(over.status, OrderStatus::Live);

    // A cancel naming a hash this book never stored is `unknown` and tombstones it for the
    // signing maker: carla's own order is then refused as cancelled, while a hash bob
    // tombstoned does not block carla.
    let ghost = h.sell(&h.carla, h.yes, 10, 800_000)?;
    let ghost_hash = h.hash(&ghost);
    let response = client
        .cancel_orders(CancelOrdersParameters {
            cancel: eoa_cancel_orders(h, &h.carla, vec![ghost_hash])?,
        })
        .await?;
    assert!(response.cancelled.is_empty());
    assert_eq!(response.not_cancelled[0].reason, NotCancelledReason::Unknown);
    let error = gtc(&client, ghost).await.unwrap_err();
    assert_eq!(rejection(&error), (-32002, Some(Rejection::Cancelled)));
    assert!(error.to_string().contains("order was cancelled"), "{error}");
    assert_not_found(&client, ghost_hash).await;
    let other = h.sell(&h.carla, h.yes, 10, 810_000)?;
    let response = client
        .cancel_orders(CancelOrdersParameters {
            cancel: eoa_cancel_orders(h, &h.bob, vec![h.hash(&other)])?,
        })
        .await?;
    assert_eq!(response.not_cancelled[0].reason, NotCancelledReason::Unknown);
    assert_eq!(gtc(&client, other).await?.entry.status, OrderStatus::Live);
    // Clear carla's asks (fits, over, other) before the maker-cap scenario.
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs();
    let response = client
        .cancel_all(CancelAllParameters { cancel: eoa_cancel_all(h, &h.carla, now)? })
        .await?;
    assert_eq!(response.cancelled.len(), 3);
    service.stop().await?;

    // Relaxed funding admits both asks over the same balance.
    h.config.strict_funding = false;
    let (service, client) = h.start().await?;
    gtc(&client, h.sell(&h.carla, h.yes, 990, 900_000)?).await?;
    let second = gtc(&client, h.sell(&h.carla, h.yes, 20, 950_000)?).await?.entry;
    assert_eq!(second.status, OrderStatus::Live);
    let book = client.get_book(GetBookParameters { condition_id: h.condition }).await?;
    assert_eq!(book.yes.asks, vec![level(900_000, 990), level(950_000, 20)]);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs();
    client.cancel_all(CancelAllParameters { cancel: eoa_cancel_all(h, &h.carla, now)? }).await?;
    service.stop().await?;

    // At most two makers per settlement, in price-time order.
    h.config.strict_funding = true;
    h.config.max_makers_per_match = 2;
    let (service, client) = h.start().await?;
    let m1 = gtc(&client, h.sell(&h.carla, h.yes, 10, 600_000)?).await?.entry;
    let m2 = gtc(&client, h.sell(&h.carla, h.yes, 10, 610_000)?).await?.entry;
    let m3 = gtc(&client, h.sell(&h.carla, h.yes, 10, 620_000)?).await?.entry;
    let fak = h.buy(&h.bob, h.yes, 30, 700_000)?;
    let partial = submit(&client, fak, OrderType::Fak, None, None).await?;
    assert_eq!(partial.entry.status, OrderStatus::Cancelled);
    // Twenty of thirty shares for 12.10: the ten still missing are worth 7.00 at the limit,
    // and that is the remainder the cancel kills; the 1.90 the cheaper asks left over is
    // slack the chain holds, not a remainder.
    assert_eq!(partial.entry.remaining, U256::from(7_000_000));
    assert_eq!(partial.entry.reserved, U256::from(12_100_000));
    assert_eq!(partial.trades.len(), 1);
    assert_eq!(
        partial.trades[0].makers.iter().map(|maker| maker.party.hash).collect::<Vec<_>>(),
        vec![m1.hash, m2.hash]
    );
    assert_eq!(get_order(&client, m1.hash).await?.status, OrderStatus::Matched);
    assert_eq!(get_order(&client, m2.hash).await?.status, OrderStatus::Matched);
    assert_eq!(get_order(&client, m3.hash).await?.status, OrderStatus::Live);
    h.await_trade(
        &client,
        h.settled(&partial.trades[0]).await?.transaction_hash,
        SettlementStatus::Mined,
    )
    .await?;

    // A FOK must get every share it is for; here it names the makers' price exactly.
    let fok = h.buy(&h.bob, h.yes, 10, 620_000)?;
    let filled = submit(&client, fok, OrderType::Fok, None, None).await?;
    assert_eq!(filled.entry.status, OrderStatus::Matched);
    assert_eq!(filled.trades[0].makers.len(), 1);
    assert_eq!(get_order(&client, m3.hash).await?.status, OrderStatus::Matched);
    h.await_trade(
        &client,
        h.settled(&filled.trades[0]).await?.transaction_hash,
        SettlementStatus::Mined,
    )
    .await?;
    let m4 = gtc(&client, h.sell(&h.carla, h.yes, 10, 630_000)?).await?.entry;
    let m5 = gtc(&client, h.sell(&h.carla, h.yes, 10, 630_000)?).await?.entry;
    let m6 = gtc(&client, h.sell(&h.carla, h.yes, 10, 630_000)?).await?.entry;
    // Three makers would fill it, but a settlement takes two: refused whole.
    let fok = h.buy(&h.bob, h.yes, 30, 630_000)?;
    let error = submit(&client, fok.clone(), OrderType::Fok, None, None).await.unwrap_err();
    assert_eq!(rejection(&error), (-32003, Some(Rejection::Unmatched)));
    assert_not_found(&client, h.hash(&fok)).await;
    for maker in [&m4, &m5, &m6] {
        assert_eq!(get_order(&client, maker.hash).await?.status, OrderStatus::Live);
    }
    let fok = h.buy(&h.bob, h.yes, 20, 630_000)?;
    let filled = submit(&client, fok, OrderType::Fok, None, None).await?;
    assert_eq!(filled.entry.status, OrderStatus::Matched);
    assert_eq!(
        filled.trades[0].makers.iter().map(|maker| maker.party.hash).collect::<Vec<_>>(),
        vec![m4.hash, m5.hash]
    );
    assert_eq!(get_order(&client, m6.hash).await?.status, OrderStatus::Live);
    h.await_trade(
        &client,
        h.settled(&filled.trades[0]).await?.transaction_hash,
        SettlementStatus::Mined,
    )
    .await?;
    // A FOK buy above the ask gets every share it is for, for less than it offered: whole.
    // The ten shares cost 6.30 of the 7.00 offered; the 0.70 left is slack, not a
    // remainder, so the entry is matched with nothing remaining while the chain still
    // holds the 6.30 the trade spends.
    let fok = h.buy(&h.bob, h.yes, 10, 700_000)?;
    let improved = submit(&client, fok, OrderType::Fok, None, None).await?;
    assert_eq!(improved.entry.status, OrderStatus::Matched);
    assert_eq!(improved.entry.remaining, U256::ZERO);
    assert_eq!(improved.entry.reserved, U256::from(6_300_000));
    assert_eq!(improved.trades.len(), 1);
    assert_eq!(improved.trades[0].makers[0].party.hash, m6.hash);
    assert_eq!(get_order(&client, m6.hash).await?.status, OrderStatus::Matched);
    h.await_trade(
        &client,
        h.settled(&improved.trades[0]).await?.transaction_hash,
        SettlementStatus::Mined,
    )
    .await?;
    // Short of its shares it is still refused whole: one ask of ten against a buy of twenty.
    let m7 = gtc(&client, h.sell(&h.carla, h.yes, 10, 630_000)?).await?.entry;
    let fok = h.buy(&h.bob, h.yes, 20, 700_000)?;
    let error = submit(&client, fok.clone(), OrderType::Fok, None, None).await.unwrap_err();
    assert_eq!(rejection(&error), (-32003, Some(Rejection::Unmatched)));
    assert_not_found(&client, h.hash(&fok)).await;
    assert_eq!(get_order(&client, m7.hash).await?.status, OrderStatus::Live);
    // The same buy as `gtc` takes the ten and rests for the ten it is still owed: 7.00 at
    // its limit, not the 7.70 it has left. Another ten at 0.70 complete it.
    let bid = h.buy(&h.bob, h.yes, 20, 700_000)?;
    let bid_hash = h.hash(&bid);
    let below = gtc(&client, bid).await?;
    assert_eq!(below.entry.status, OrderStatus::Live);
    assert_eq!(below.entry.remaining, U256::from(7_000_000));
    assert_eq!(below.entry.reserved, U256::from(6_300_000));
    assert_eq!(below.trades[0].makers[0].party.hash, m7.hash);
    assert_eq!(get_order(&client, m7.hash).await?.status, OrderStatus::Matched);
    let book = client.get_book(GetBookParameters { condition_id: h.condition }).await?;
    assert_eq!(book.yes.bids, vec![level(700_000, 10)]);
    // Confirmed, the fill is settled and the slack given up for good: still 7.00 resting.
    let receipt =
        h.finalize_transaction(h.settled(&below.trades[0]).await?.transaction_hash).await?;
    assert!(receipt.status());
    h.await_trade(
        &client,
        h.settled(&below.trades[0]).await?.transaction_hash,
        SettlementStatus::Confirmed,
    )
    .await?;
    let resting = get_order(&client, bid_hash).await?;
    assert_eq!(
        (resting.status, resting.remaining, resting.reserved),
        (OrderStatus::Live, U256::from(7_000_000), U256::ZERO)
    );
    assert_eq!(h.order_status(bid_hash).await?, (false, U256::from(7_700_000)));
    let rest = gtc(&client, h.sell(&h.carla, h.yes, 10, 700_000)?).await?;
    assert_eq!(rest.entry.status, OrderStatus::Matched);
    assert_eq!(rest.trades[0].makers[0].party.hash, bid_hash);
    let whole = get_order(&client, bid_hash).await?;
    assert_eq!(whole.status, OrderStatus::Matched);
    assert_eq!(whole.remaining, U256::ZERO);
    assert_eq!(whole.reserved, U256::from(7_000_000));
    h.await_trade(
        &client,
        h.settled(&rest.trades[0]).await?.transaction_hash,
        SettlementStatus::Mined,
    )
    .await?;
    service.stop().await?;
    Ok(())
}

/// Scenario (k): an expired `gtd` order is refused for good. Resubmitting it under a new
/// lifetime, as `gtc`, or with other signature bytes (the same hash) is `cancelled` with the
/// expiry message, and its maker may still cancel it.
#[tokio::test]
#[ignore = "requires forge, anvil, pinned contract submodules, and ORDERBOOK_TEST_DATABASE_URL"]
async fn expired_orders_are_never_accepted_again() -> Result<()> {
    let harness = Harness::new("expired").await?;
    let result = expired_order(&harness).await;
    harness.finish().await?;
    result
}

async fn expired_order(h: &Harness) -> Result<()> {
    let (service, client) = h.start().await?;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs();
    let order = h.buy(&h.bob, h.yes, 10, 500_000)?;
    let hash = h.hash(&order);
    let dated = submit(&client, order.clone(), OrderType::Gtd, Some(now + 120), None).await?;
    assert_eq!(dated.entry.status, OrderStatus::Live);
    assert_eq!(dated.entry.expiration, Some(now + 120));
    let book = client.get_book(GetBookParameters { condition_id: h.condition }).await?;
    assert_eq!(book.yes.bids, vec![level(500_000, 10)]);

    // Let its lifetime lapse: lookups report it expired at once and the sweep persists it.
    backdate_expiration(h, hash, dated.entry.received_at).await?;
    let expired = await_order_status(&client, hash, OrderStatus::Expired).await?;
    assert_eq!(expired.remaining, U256::from(5_000_000));
    assert_eq!(expired.reserved, U256::ZERO);
    let book = client.get_book(GetBookParameters { condition_id: h.condition }).await?;
    assert!(book.yes.bids.is_empty());
    let listed = client
        .get_orders(GetOrdersParameters {
            status: Some(OrderStatus::Expired),
            ..orders_query(page(None, 10, SortDirection::Asc))
        })
        .await?;
    assert_eq!(listed.iter().map(|entry| entry.hash).collect::<Vec<_>>(), vec![hash]);

    let mut resigned = order.clone();
    resigned.signature = Bytes::new();
    for (candidate, order_type, expiration) in [
        (order.clone(), OrderType::Gtd, Some(now + 3_600)),
        (order.clone(), OrderType::Gtc, None),
        (order.clone(), OrderType::Fak, None),
        (resigned, OrderType::Gtc, None),
    ] {
        let error = submit(&client, candidate, order_type, expiration, None).await.unwrap_err();
        assert_eq!(rejection(&error), (-32002, Some(Rejection::Cancelled)), "{order_type:?}");
        assert!(
            error.to_string().contains("order expired and is never accepted again"),
            "{order_type:?}: {error}"
        );
    }
    let unchanged = get_order(&client, hash).await?;
    assert_eq!(unchanged.status, OrderStatus::Expired);
    assert_eq!(unchanged.sequence, dated.entry.sequence);
    assert_eq!(unchanged.order_type, OrderType::Gtd);

    // The maker can still withdraw it explicitly.
    let response = client
        .cancel_orders(CancelOrdersParameters { cancel: eoa_cancel_orders(h, &h.bob, vec![hash])? })
        .await?;
    assert_eq!(response.cancelled.len(), 1);
    assert_eq!(response.cancelled[0].status, OrderStatus::Cancelled);
    let error = gtc(&client, order).await.unwrap_err();
    assert_eq!(rejection(&error), (-32002, Some(Rejection::Cancelled)));
    assert!(error.to_string().contains("order was cancelled"), "{error}");
    service.stop().await?;
    Ok(())
}

/// Scenario (l): a settlement that reverts because the maker moved its positions away
/// after the commit is blamed on that maker. Recovery closes it as `invalid`, while the
/// funded GTC taker, a bid filled below its limit, is reopened `live` with nothing reserved
/// and the slack of the failed trade back in its remaining. Once the maker is funded again
/// its resubmission crosses the reopened taker and settles.
#[tokio::test]
#[ignore = "requires forge, anvil, pinned contract submodules, and ORDERBOOK_TEST_DATABASE_URL"]
async fn reverted_settlement_blames_the_drained_maker() -> Result<()> {
    let harness = Harness::new("blame").await?;
    let result = blamed_maker(&harness).await;
    harness.finish().await?;
    result
}

async fn blamed_maker(h: &Harness) -> Result<()> {
    let (service, client) = h.start().await?;
    let carla = h.carla.address();
    let sink = PrivateKeySigner::from_bytes(&B256::from(U256::from(0x51_4Eu64)))?.address();
    h.provider.anvil_set_auto_mine(false).await?;
    let maker = h.sell(&h.carla, h.yes, 10, 600_000)?;
    let maker_hash = h.hash(&maker);
    assert_eq!(gtc(&client, maker.clone()).await?.entry.status, OrderStatus::Live);
    // The bid pays 0.70 for an ask at 0.60: ten shares for 6.00, and the 1.00 it did not
    // need is slack held with the trade.
    let taker = h.buy(&h.bob, h.yes, 10, 700_000)?;
    let taker_hash = h.hash(&taker);
    let matched = gtc(&client, taker).await?;
    assert_eq!(matched.entry.status, OrderStatus::Matched);
    assert_eq!(matched.entry.remaining, U256::ZERO);
    assert_eq!(matched.entry.reserved, U256::from(6_000_000));
    assert_eq!(matched.trades.len(), 1);
    let transaction_hash = h.settled(&matched.trades[0]).await?.transaction_hash;

    // Drop the broadcast, move the maker's whole position balance away, and let recovery
    // resend the exact bytes against the drained maker. The balance stays away through
    // finality and the blame that follows it.
    service.stop().await?;
    assert_eq!(h.provider.anvil_drop_transaction(transaction_hash).await?, Some(transaction_hash));
    h.provider.anvil_set_auto_mine(true).await?;
    let drained = move_positions(h, carla, sink, h.yes).await?;
    assert!(drained >= shares(10));
    let (service, client) = h.start().await?;
    let receipt = h.finalize_transaction(transaction_hash).await?;
    assert!(!receipt.status());
    let failed = h.await_trade(&client, transaction_hash, SettlementStatus::Reverted).await?;
    assert!(failed.confirmed_at.is_some());
    assert_eq!(failed.makers[0].party.hash, maker_hash);
    assert_eq!(failed.taker.hash, taker_hash);
    let maker_entry = await_order_status(&client, maker_hash, OrderStatus::Invalid).await?;
    assert_eq!(maker_entry.remaining, shares(10));
    assert_eq!(maker_entry.reserved, U256::ZERO);
    // The failed trade gives the bid back its fill and its slack: whole again at 7.00.
    let taker_entry = get_order(&client, taker_hash).await?;
    assert_eq!(taker_entry.status, OrderStatus::Live);
    assert_eq!(taker_entry.remaining, U256::from(7_000_000));
    assert_eq!(taker_entry.reserved, U256::ZERO);
    assert_eq!(h.order_status(maker_hash).await?, (false, U256::ZERO));
    assert_eq!(h.order_status(taker_hash).await?, (false, U256::ZERO));
    let book = client.get_book(GetBookParameters { condition_id: h.condition }).await?;
    assert_eq!(book.yes.bids, vec![level(700_000, 10)]);
    assert!(book.yes.asks.is_empty());
    let capabilities = client.health().await?;
    assert_eq!(capabilities.orders, 1);
    assert_eq!(capabilities.diagnostics.unwrap().settlements, Default::default());

    // Funded again, the resubmitted maker takes the reopened bid at the bid's price and the
    // trade confirms.
    move_positions(h, sink, carla, h.yes).await?;
    let resubmitted = resubmit_invalid(h, &client, &h.carla, maker).await?;
    assert_eq!(resubmitted.entry.hash, maker_hash);
    assert_eq!(resubmitted.entry.status, OrderStatus::Matched);
    assert_eq!(resubmitted.entry.reserved, shares(10));
    assert_eq!(resubmitted.trades.len(), 1);
    assert_eq!(resubmitted.trades[0].taker.hash, maker_hash);
    assert_eq!(resubmitted.trades[0].makers[0].party.hash, taker_hash);
    let retry_hash = h.settled(&resubmitted.trades[0]).await?.transaction_hash;
    assert_ne!(retry_hash, transaction_hash);
    assert_eq!(get_order(&client, taker_hash).await?.reserved, U256::from(7_000_000));
    let receipt = h.finalize_transaction(retry_hash).await?;
    assert!(receipt.status());
    h.await_trade(&client, retry_hash, SettlementStatus::Confirmed).await?;
    for hash in [maker_hash, taker_hash] {
        let entry = get_order(&client, hash).await?;
        assert_eq!(
            (entry.status, entry.remaining, entry.reserved),
            (OrderStatus::Matched, U256::ZERO, U256::ZERO)
        );
        assert_eq!(h.order_status(hash).await?, (true, U256::ZERO));
    }
    let trades = h.all_settled(&client).await?;
    assert_eq!(
        trades.iter().map(|trade| (trade.transaction_hash, trade.status)).collect::<Vec<_>>(),
        vec![
            (transaction_hash, SettlementStatus::Reverted),
            (retry_hash, SettlementStatus::Confirmed)
        ]
    );
    // Reverted on chain: failed, naming the transaction.
    assert_eq!(
        trades[0].settlement,
        TradeSettlement::Failed {
            bundle_id: Some(format!("{transaction_hash:#x}")),
            reason: REVERTED.into(),
        }
    );
    service.stop().await?;
    Ok(())
}

/// Scenario (m): `reserved` on every entry projection is the size held by unresolved
/// trades and is excluded from `remaining`; it stands while the trade is unmined or mined
/// and is released at finality. A resting maker the chain no longer accepts is closed as
/// `invalid` even when the taker that discovered it is refused.
#[tokio::test]
#[ignore = "requires forge, anvil, pinned contract submodules, and ORDERBOOK_TEST_DATABASE_URL"]
async fn entries_report_reservations_and_refused_takers_close_stale_makers() -> Result<()> {
    let harness = Harness::new("reserved").await?;
    let result = reserved_and_stale(&harness).await;
    harness.finish().await?;
    result
}

async fn reserved_and_stale(h: &Harness) -> Result<()> {
    let (service, client) = h.start().await?;
    h.provider.anvil_set_auto_mine(false).await?;
    let maker = h.sell(&h.carla, h.yes, 10, 600_000)?;
    let maker_hash = h.hash(&maker);
    let rested = gtc(&client, maker).await?;
    assert_eq!(rested.entry.remaining, shares(10));
    assert_eq!(rested.entry.reserved, U256::ZERO);

    // A taker for half the ask: the maker keeps five shares on the book and five reserved;
    // the taker is fully committed with all of its collateral reserved.
    let taker = h.buy(&h.bob, h.yes, 5, 600_000)?;
    let taker_hash = h.hash(&taker);
    let matched = gtc(&client, taker).await?;
    assert_eq!(matched.entry.status, OrderStatus::Matched);
    assert_eq!(matched.entry.remaining, U256::ZERO);
    assert_eq!(matched.entry.reserved, U256::from(3_000_000));
    assert_eq!(matched.trades.len(), 1);
    let transaction_hash = h.settled(&matched.trades[0]).await?.transaction_hash;
    let maker_entry = get_order(&client, maker_hash).await?;
    assert_eq!(maker_entry.status, OrderStatus::Live);
    assert_eq!(maker_entry.remaining, shares(5));
    assert_eq!(maker_entry.reserved, shares(5));
    let listed = client
        .get_orders(GetOrdersParameters {
            maker: Some(h.carla.address()),
            ..orders_query(page(None, 10, SortDirection::Asc))
        })
        .await?;
    assert_eq!(listed.len(), 1);
    assert_eq!(
        (listed[0].hash, listed[0].remaining, listed[0].reserved),
        (maker_hash, shares(5), shares(5))
    );
    let book = client.get_book(GetBookParameters { condition_id: h.condition }).await?;
    assert_eq!(book.yes.asks, vec![level(600_000, 5)]);

    // Mined but not finalized, the receipt may still reorg away: the reservation stands.
    h.provider.anvil_mine(Some(1), None).await?;
    h.await_trade(&client, transaction_hash, SettlementStatus::Mined).await?;
    assert_eq!(get_order(&client, maker_hash).await?.reserved, shares(5));
    assert_eq!(get_order(&client, taker_hash).await?.reserved, U256::from(3_000_000));
    let receipt = h.finalize_transaction(transaction_hash).await?;
    assert!(receipt.status());
    h.await_trade(&client, transaction_hash, SettlementStatus::Confirmed).await?;
    let maker_entry = get_order(&client, maker_hash).await?;
    assert_eq!(
        (maker_entry.status, maker_entry.remaining, maker_entry.reserved),
        (OrderStatus::Live, shares(5), U256::ZERO)
    );
    let taker_entry = get_order(&client, taker_hash).await?;
    assert_eq!(
        (taker_entry.status, taker_entry.remaining, taker_entry.reserved),
        (OrderStatus::Matched, U256::ZERO, U256::ZERO)
    );
    assert_eq!(h.order_status(maker_hash).await?, (false, shares(5)));
    assert_eq!(h.order_status(taker_hash).await?, (true, U256::ZERO));

    // The maker loses its approval. A FOK that would take the rest validates it, finds it
    // rejected, re-plans to nothing, and is refused; the maker is closed all the same.
    h.provider.anvil_set_auto_mine(true).await?;
    set_position_approval(h, h.carla.address(), false).await?;
    let fok = h.buy(&h.bob, h.yes, 5, 600_000)?;
    let error = submit(&client, fok.clone(), OrderType::Fok, None, None).await.unwrap_err();
    assert_eq!(rejection(&error), (-32003, Some(Rejection::Unmatched)));
    assert_not_found(&client, h.hash(&fok)).await;
    let closed = get_order(&client, maker_hash).await?;
    assert_eq!(closed.status, OrderStatus::Invalid);
    assert_eq!(closed.remaining, shares(5));
    assert_eq!(closed.reserved, U256::ZERO);
    let book = client.get_book(GetBookParameters { condition_id: h.condition }).await?;
    assert!(book.yes.asks.is_empty());
    assert_eq!(client.health().await?.orders, 0);
    set_position_approval(h, h.carla.address(), true).await?;
    service.stop().await?;
    Ok(())
}

/// An order's signature is served only to its maker: on the maker's own submission and
/// cancel, and on reads carrying the maker's fresh `Authorize` signature. A stale, forged,
/// or mismatched authorization is refused rather than ignored.
#[tokio::test]
#[ignore = "requires forge, anvil, pinned contract submodules, and ORDERBOOK_TEST_DATABASE_URL"]
async fn signatures_are_served_only_to_the_authorized_maker() -> Result<()> {
    let harness = Harness::new("authorization").await?;
    let result = authorization(&harness).await;
    harness.finish().await?;
    result
}

async fn authorization(h: &Harness) -> Result<()> {
    let (service, client) = h.start().await?;
    let order = h.buy(&h.bob, h.yes, 10, 400_000)?;
    let hash = h.hash(&order);
    let submitted = gtc(&client, order.clone()).await?;
    assert_eq!(submitted.entry.order.signature.as_ref(), Some(&order.signature));

    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs();
    let bob = eoa_authorization(h, &h.bob, h.bob.address(), now)?;
    let carla = eoa_authorization(h, &h.carla, h.carla.address(), now)?;
    let read = |authorization: Option<Authorization>| {
        client.get_order(GetOrderParameters { authorization, hash })
    };
    assert_eq!(read(None).await?.order.signature, None);
    assert_eq!(read(Some(carla.clone())).await?.order.signature, None);
    let revealed = read(Some(bob.clone())).await?;
    assert_eq!(revealed.order.signature, Some(order.signature.clone()));
    let listed = client
        .get_orders(GetOrdersParameters {
            authorization: Some(bob.clone()),
            maker: Some(h.bob.address()),
            ..orders_query(page(None, 10, SortDirection::Asc))
        })
        .await?;
    assert_eq!(listed, [revealed]);

    let stale = eoa_authorization(h, &h.bob, h.bob.address(), now - 120)?;
    let forged = eoa_authorization(h, &h.carla, h.bob.address(), now)?;
    for refused in [stale, forged] {
        let error = read(Some(refused)).await.unwrap_err();
        assert_eq!(rejection(&error), (INVALID_PARAMS_CODE, Some(Rejection::Invalid)));
    }

    // A submission's authorization must be its maker's.
    let other = h.buy(&h.bob, h.yes, 10, 350_000)?;
    let mismatched = client
        .submit_order(SubmitOrderParameters {
            authorization: Some(carla),
            expiration: None,
            order: other.clone(),
            order_type: OrderType::Gtc,
            post_only: None,
            routing: None,
            backstop: None,
        })
        .await
        .unwrap_err();
    assert_eq!(rejection(&mismatched), (INVALID_PARAMS_CODE, Some(Rejection::Invalid)));
    assert_not_found(&client, h.hash(&other)).await;

    // The maker's own cancel carries the signature back.
    let cancelled = client
        .cancel_orders(CancelOrdersParameters { cancel: eoa_cancel_orders(h, &h.bob, vec![hash])? })
        .await?;
    assert_eq!(cancelled.cancelled[0].order.signature, Some(order.signature));
    service.stop().await?;
    Ok(())
}
