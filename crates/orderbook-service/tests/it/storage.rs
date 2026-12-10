//! Storage lifecycle tests against a disposable PostgreSQL database.
//!
//! Every test drops and recreates the `orderbook` schema in the database named by
//! `ORDERBOOK_TEST_DATABASE_URL`, so that database must be disposable. Tests serialize on a
//! process-wide lock because they share the schema.

use std::str::FromStr;

use alloy_primitives::{Address, B256, Bytes, FixedBytes, U256, keccak256};
use anyhow::{Context, Result};
use book_service::{
    storage::{
        AssetReservation, MinedReceipt, NewEnvelope, NewPermit, NewSettlement, OrderBookStorage,
        OrderFilter, OrderRecord, OrderReservation, Page, PermitCounts, PermitRecord, PermitStatus,
        SettlementConflict, SettlementFees, SettlementStatus, StorageError, StoredOrder,
        TradeFilter, UnresolvedSummary,
    },
    types::rpc::{NotCancelledReason, OrderStatus, OrderType},
};
use book_types::{
    ConditionId, MakerFill, MatchKind, Plan, RestingOrder, Side, SignatureType, SignedOrder,
};
use sqlx::{Row, postgres::PgConnectOptions};

/// Serializes every test that recreates the shared `orderbook` schema, here and in
/// `recovery.rs`.
pub(crate) static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const CHAIN: u64 = 31337;
const EXCHANGE: Address = Address::repeat_byte(0xEE);
const OPERATOR: Address = Address::repeat_byte(0x0A);
const ALICE: Address = Address::repeat_byte(0xA1);
const BOB: Address = Address::repeat_byte(0xB0);
const CAROL: Address = Address::repeat_byte(0xCA);
const COLLATERAL: Address = Address::repeat_byte(0xC0);
const POSITIONS: Address = Address::repeat_byte(0x90);
const POLICY: Address = Address::repeat_byte(0x70);
const POOL: Address = Address::repeat_byte(0x71);
const SHARE: u64 = 1_000_000;
const NOW: u64 = 1_700_000_000;

fn database_url() -> String {
    std::env::var("ORDERBOOK_TEST_DATABASE_URL")
        .expect("ORDERBOOK_TEST_DATABASE_URL names a disposable PostgreSQL database")
}

/// Drop the schema and migrate from scratch while holding the process-wide lock.
async fn fresh() -> Result<(tokio::sync::MutexGuard<'static, ()>, OrderBookStorage, sqlx::PgPool)> {
    let lock = LOCK.lock().await;
    let url = database_url();
    let inspect = sqlx::PgPool::connect(&url).await?;
    sqlx::query("DROP SCHEMA IF EXISTS orderbook CASCADE").execute(&inspect).await?;
    let storage = OrderBookStorage::connect(&url, CHAIN, EXCHANGE, 4).await?;
    Ok((lock, storage, inspect))
}

fn condition(byte: u8) -> ConditionId {
    ConditionId(FixedBytes::repeat_byte(byte))
}

fn signed(
    maker: Address,
    condition: ConditionId,
    side: Side,
    shares: u64,
    salt: u64,
) -> SignedOrder {
    SignedOrder {
        salt: U256::from(salt),
        maker,
        signer: maker,
        token_id: condition.position_id(1),
        maker_amount: U256::from(shares * SHARE),
        taker_amount: U256::from(shares * SHARE),
        side,
        signature_type: SignatureType::Eoa,
        timestamp: U256::from(NOW),
        metadata: B256::ZERO,
        builder: B256::ZERO,
        signature: Bytes::from_static(&[1; 65]),
    }
}

fn record(order: SignedOrder, received_at: u64, expiration: Option<u64>) -> OrderRecord {
    OrderRecord {
        id: order.signing_hash(CHAIN, EXCHANGE),
        condition: ConditionId::from_position(order.token_id),
        remaining_at_validation: order.maker_amount,
        order,
        validation_block: B256::repeat_byte(0xB1),
        order_type: if expiration.is_some() { OrderType::Gtd } else { OrderType::Gtc },
        received_at,
        expiration,
    }
}

async fn insert(
    storage: &OrderBookStorage,
    record: OrderRecord,
    status: OrderStatus,
) -> Result<StoredOrder> {
    let mut guard = storage.begin(OPERATOR).await?;
    let stored = guard.insert_order(record, status, 100).await?;
    guard.commit().await?;
    Ok(stored)
}

fn projection(order: &StoredOrder) -> RestingOrder {
    RestingOrder {
        order: order.record.order.projection(CHAIN, EXCHANGE),
        remaining: order.remaining(),
    }
}

fn plan(taker: &StoredOrder, taker_fill: U256, makers: &[(&StoredOrder, U256)]) -> Plan {
    Plan {
        taker: projection(taker),
        makers: makers
            .iter()
            .map(|(maker, amount)| MakerFill {
                order_id: maker.record.id,
                maker: maker.record.order.maker,
                kind: MatchKind::Complementary,
                maker_fill_amount: *amount,
                maker_fee_amount: U256::ZERO,
            })
            .collect(),
        taker_fill_amount: taker_fill,
        taker_receive_amount: makers.iter().map(|(_, amount)| *amount).sum(),
        taker_fee_amount: U256::ZERO,
    }
}

/// Reservations for every plan party, with on-chain availability equal to the order's remaining.
fn settlement(plan: Plan, seed: u8, nonce: u64, parties: &[(&StoredOrder, U256)]) -> NewSettlement {
    let raw_transaction = Bytes::from(vec![seed; 40]);
    let orders = parties
        .iter()
        .map(|(order, amount)| OrderReservation {
            order_id: order.record.id,
            amount: *amount,
            slack: U256::ZERO,
            available: order.record.order.maker_amount - order.settled_amount,
        })
        .collect();
    let assets = parties
        .iter()
        .map(|(order, amount)| AssetReservation {
            owner: order.record.order.maker,
            token: match order.record.order.side {
                Side::Buy => COLLATERAL,
                Side::Sell => POSITIONS,
            },
            token_id: match order.record.order.side {
                Side::Buy => None,
                Side::Sell => Some(order.record.order.token_id),
            },
            amount: *amount,
            available: U256::from(u64::MAX),
        })
        .collect();
    NewSettlement {
        plan,
        transaction_hash: keccak256(&raw_transaction),
        raw_transaction,
        nonce,
        committed_at: NOW + nonce,
        orders,
        assets,
    }
}

async fn persist(
    storage: &OrderBookStorage,
    input: NewSettlement,
) -> Result<book_service::storage::SettlementRecord, StorageError> {
    let mut guard = storage.begin(OPERATOR).await?;
    let record = guard.persist_settlement(input).await?;
    guard.commit().await?;
    Ok(record)
}

async fn get(storage: &OrderBookStorage, order: &StoredOrder) -> Result<StoredOrder> {
    storage.get(order.record.id).await?.context("order disappeared")
}

async fn count(inspect: &sqlx::PgPool, table: &str, settlement: i64) -> Result<i64> {
    Ok(sqlx::query_scalar(&format!(
        "SELECT count(*) FROM orderbook.{table} WHERE settlement_id = $1"
    ))
    .bind(settlement)
    .fetch_one(inspect)
    .await?)
}

fn shares(count: u64) -> U256 {
    U256::from(count * SHARE)
}

fn sequences(orders: &[StoredOrder]) -> Vec<i64> {
    orders.iter().map(|order| order.sequence).collect()
}

/// The `status` inside the JSON record, bypassing the authoritative column.
async fn json_status(inspect: &sqlx::PgPool, sequence: i64) -> Result<String> {
    Ok(sqlx::query_scalar(
        "SELECT record->>'status' FROM orderbook.settlements WHERE sequence = $1",
    )
    .bind(sequence)
    .fetch_one(inspect)
    .await?)
}

/// Reserved asset read from the pool and from inside the chain lock; both must agree.
async fn both(
    storage: &OrderBookStorage,
    owner: Address,
    token: Address,
    token_id: Option<U256>,
) -> Result<U256> {
    let pooled = storage.reserved_asset(owner, token, token_id).await?;
    let mut guard = storage.begin(OPERATOR).await?;
    let guarded = guard.reserved_asset(owner, token, token_id).await?;
    assert_eq!(pooled, guarded, "{owner} {token} {token_id:?}");
    Ok(pooled)
}

/// Committed asset read from the pool and from inside the chain lock; both must agree.
async fn committed(
    storage: &OrderBookStorage,
    owner: Address,
    token: Address,
    token_id: Option<U256>,
    now: u64,
    strict: bool,
) -> Result<U256> {
    let pooled = storage.committed_asset(owner, token, token_id, now, strict).await?;
    let mut guard = storage.begin(OPERATOR).await?;
    let guarded = guard.committed_asset(owner, token, token_id, now, strict).await?;
    assert_eq!(pooled, guarded, "{owner} {token} {token_id:?} strict={strict}");
    Ok(pooled)
}

/// Tombstone presence read from the pool and from inside the chain lock; both must agree.
async fn tombstoned(storage: &OrderBookStorage, hash: B256, maker: Address) -> Result<bool> {
    let pooled = storage.tombstoned(hash, maker).await?;
    let mut guard = storage.begin(OPERATOR).await?;
    let guarded = guard.tombstoned(hash, maker).await?;
    assert_eq!(pooled, guarded, "{hash} {maker}");
    Ok(pooled)
}

/// Every tombstone row as `(order_hash, maker, recorded_at)`, in insertion-independent order.
async fn tombstones(inspect: &sqlx::PgPool) -> Result<Vec<(Vec<u8>, Vec<u8>, i64)>> {
    Ok(sqlx::query_as(
        "SELECT order_hash, maker, recorded_at FROM orderbook.order_tombstones ORDER BY order_hash, maker",
    )
    .fetch_all(inspect)
    .await?)
}

/// `(max_nonce, max_unresolved_nonce)` as the operator's guard sees them.
async fn nonces(storage: &OrderBookStorage) -> Result<(Option<u64>, Option<u64>)> {
    let mut guard = storage.begin(OPERATOR).await?;
    Ok((guard.max_nonce().await?, guard.max_unresolved_nonce().await?))
}

/// The conflict variant of a failed storage call, panicking on anything else.
fn conflict<T: std::fmt::Debug>(result: Result<T, StorageError>) -> SettlementConflict {
    match result {
        Err(StorageError::SettlementConflict(conflict)) => conflict,
        other => panic!("expected a settlement conflict, got {other:?}"),
    }
}

/// A one-share YES buy permit for `trader` at `nonce` on the fixture pool, covering `order`.
/// `seed` varies the pinned block and the signed bytes.
fn permit(trader: Address, nonce: u64, order: B256, seed: u8) -> NewPermit {
    NewPermit {
        policy: POLICY,
        pool: POOL,
        trader,
        nonce: U256::from(nonce),
        order_hash: order,
        is_buy: true,
        outcome: 0,
        amount: shares(1),
        minimum: U256::from(1_900_000),
        quoted_output: U256::from(1_950_000),
        deadline: NOW + 30,
        issued_at: NOW,
        generation: U256::from(1),
        policy_epoch: U256::from(4),
        block_hash: B256::repeat_byte(seed),
        authorization: Bytes::from(vec![seed; 97]),
    }
}

/// The record `permit` is expected to read back as while still `issued`.
fn issued(permit: &NewPermit, recorded_at: u64) -> PermitRecord {
    PermitRecord {
        policy: permit.policy,
        pool: permit.pool,
        trader: permit.trader,
        nonce: permit.nonce,
        order_hash: permit.order_hash,
        is_buy: permit.is_buy,
        outcome: permit.outcome,
        amount: permit.amount,
        minimum: permit.minimum,
        quoted_output: permit.quoted_output,
        deadline: permit.deadline,
        issued_at: permit.issued_at,
        generation: permit.generation,
        policy_epoch: permit.policy_epoch,
        block_hash: permit.block_hash,
        authorization: permit.authorization.clone(),
        status: PermitStatus::Issued,
        recorded_at,
        resolved_at: None,
    }
}

/// Record `permit` under the chain lock at clock `now` and commit.
async fn issue(
    storage: &OrderBookStorage,
    permit: &NewPermit,
    now: u64,
) -> Result<(), StorageError> {
    let mut guard = storage.begin(OPERATOR).await?;
    guard.insert_permit(permit, now).await?;
    guard.commit().await
}

/// Outstanding permit read from the pool and from inside the chain lock; both must agree.
async fn outstanding(
    storage: &OrderBookStorage,
    pool: Address,
    trader: Address,
) -> Result<Option<PermitRecord>> {
    let pooled = storage.outstanding_permit(pool, trader).await?;
    let mut guard = storage.begin(OPERATOR).await?;
    let guarded = guard.outstanding_permit(pool, trader).await?;
    assert_eq!(pooled, guarded, "{pool} {trader}");
    Ok(pooled)
}

/// `(trader, nonce, status)` of every permit in `records`.
fn permits(records: &[PermitRecord]) -> Vec<(Address, u64, PermitStatus)> {
    records.iter().map(|record| (record.trader, record.nonce.to::<u64>(), record.status)).collect()
}

#[tokio::test]
#[ignore = "requires ORDERBOOK_TEST_DATABASE_URL"]
async fn settlement_lifecycle_commits_fills_once() -> Result<()> {
    let (_lock, storage, inspect) = fresh().await?;
    let market = condition(0x11);
    assert_eq!(storage.last_sequence().await?, 0);
    let alice = insert(
        &storage,
        record(signed(ALICE, market, Side::Buy, 1, 1), NOW, None),
        OrderStatus::Live,
    )
    .await?;
    let bob = insert(
        &storage,
        record(signed(BOB, market, Side::Sell, 2, 2), NOW, None),
        OrderStatus::Live,
    )
    .await?;
    assert!(alice.sequence < bob.sequence);
    assert_eq!(storage.last_sequence().await?, bob.sequence as u64);
    assert_eq!(storage.live_count().await?, 2);
    assert_eq!(alice.remaining(), shares(1));
    assert_eq!(alice.status_at(NOW), OrderStatus::Live);

    let fills = [(&alice, shares(1))];
    let first = persist(
        &storage,
        settlement(plan(&bob, shares(1), &fills), 1, 7, &[(&bob, shares(1)), (&alice, shares(1))]),
    )
    .await?;
    assert_eq!(first.status, SettlementStatus::Pending);
    assert_eq!(first.nonce, 7);
    assert_eq!(first.committed_at, NOW + 7);
    assert_eq!(first.condition(), market);
    assert!(first.sequence > bob.sequence);
    assert_eq!(storage.last_sequence().await?, first.sequence as u64);
    assert_eq!(count(&inspect, "settlement_parties", first.sequence).await?, 2);
    assert_eq!(count(&inspect, "settlement_order_reservations", first.sequence).await?, 2);
    assert_eq!(count(&inspect, "settlement_asset_reservations", first.sequence).await?, 2);

    let alice_now = get(&storage, &alice).await?;
    assert_eq!(alice_now.pending_amount, shares(1));
    assert_eq!(alice_now.remaining(), U256::ZERO);
    assert_eq!(alice_now.status, OrderStatus::Matched);
    let bob_now = get(&storage, &bob).await?;
    assert_eq!(bob_now.pending_amount, shares(1));
    assert_eq!(bob_now.remaining(), shares(1));
    assert_eq!(bob_now.status, OrderStatus::Live);
    assert_eq!(storage.live_count().await?, 1);

    // One unmined settlement per operator; a mined one no longer blocks.
    let carol = insert(
        &storage,
        record(signed(CAROL, market, Side::Buy, 1, 3), NOW, None),
        OrderStatus::Live,
    )
    .await?;
    let blocked = persist(
        &storage,
        settlement(
            plan(&bob_now, shares(1), &[(&carol, shares(1))]),
            2,
            8,
            &[(&bob_now, shares(1)), (&carol, shares(1))],
        ),
    )
    .await;
    assert!(matches!(conflict(blocked), SettlementConflict::OperatorBusy(_)));
    {
        let mut guard = storage.begin(OPERATOR).await?;
        assert_eq!(
            guard.pending_unmined().await?.map(|record| record.transaction_hash),
            Some(first.transaction_hash)
        );
        assert_eq!(guard.max_unresolved_nonce().await?, Some(7));
        assert_eq!(
            guard
                .makers(market, carol.sequence, 10, NOW)
                .await?
                .iter()
                .map(|order| order.record.id)
                .collect::<Vec<_>>(),
            vec![bob.record.id]
        );
    }

    let receipt =
        MinedReceipt { success: true, block_number: 10, block_hash: B256::repeat_byte(0x10) };
    let mined = storage.mark_mined(first.transaction_hash, receipt).await?;
    assert_eq!(mined.status, SettlementStatus::Mined);
    assert_eq!(mined.mined, Some(receipt));
    assert_eq!(storage.unresolved_settlements().await?.len(), 1);
    let unmined = storage.mark_unmined(first.transaction_hash).await?;
    assert_eq!(unmined.status, SettlementStatus::Pending);
    assert_eq!(unmined.mined, None);
    storage.mark_mined(first.transaction_hash, receipt).await?;
    assert_eq!(get(&storage, &alice).await?.pending_amount, shares(1));

    let confirmed =
        storage.finalize(first.transaction_hash, true, 10, receipt.block_hash, NOW + 100).await?;
    assert_eq!(confirmed.status, SettlementStatus::Confirmed);
    assert_eq!(confirmed.confirmed_at, Some(NOW + 100));
    assert_eq!(confirmed.mined, None);
    assert_eq!(confirmed.receipt.as_ref().map(|receipt| receipt.block_number), Some(10));
    let alice_done = get(&storage, &alice).await?;
    assert_eq!(alice_done.settled_amount, shares(1));
    assert_eq!(alice_done.pending_amount, U256::ZERO);
    assert_eq!(alice_done.remaining(), U256::ZERO);
    assert_eq!(alice_done.status, OrderStatus::Matched);
    let bob_done = get(&storage, &bob).await?;
    assert_eq!(bob_done.settled_amount, shares(1));
    assert_eq!(bob_done.remaining(), shares(1));
    assert_eq!(bob_done.status, OrderStatus::Live);
    assert_eq!(count(&inspect, "settlement_order_reservations", first.sequence).await?, 0);
    assert_eq!(count(&inspect, "settlement_asset_reservations", first.sequence).await?, 0);
    assert_eq!(count(&inspect, "settlement_parties", first.sequence).await?, 2);

    // Idempotent for the same receipt; conflicting for a different one; terminal for marks.
    let again =
        storage.finalize(first.transaction_hash, true, 10, receipt.block_hash, NOW + 200).await?;
    assert_eq!(again.confirmed_at, Some(NOW + 100));
    assert_eq!(get(&storage, &alice).await?.settled_amount, shares(1));
    let differs =
        storage.finalize(first.transaction_hash, false, 10, receipt.block_hash, NOW + 200).await;
    assert!(matches!(conflict(differs), SettlementConflict::Internal(_)));
    assert_eq!(
        storage.mark_mined(first.transaction_hash, receipt).await?.status,
        SettlementStatus::Confirmed
    );
    assert_eq!(
        storage.mark_unmined(first.transaction_hash).await?.status,
        SettlementStatus::Confirmed
    );
    assert!(storage.unresolved_settlements().await?.is_empty());
    assert!(matches!(
        storage.finalize(B256::ZERO, true, 1, B256::ZERO, NOW).await,
        Err(StorageError::SettlementNotFound)
    ));

    // Party filters survive finalization.
    let page = Page { index: None, limit: 10, ascending: true };
    assert_eq!(
        storage.settlement(first.transaction_hash).await?.map(|record| record.sequence),
        Some(first.sequence)
    );
    assert_eq!(
        storage
            .list_settlements(&TradeFilter { account: Some(ALICE), ..Default::default() }, &page)
            .await?
            .len(),
        1
    );
    assert_eq!(
        storage
            .list_settlements(
                &TradeFilter { hash: Some(bob.record.id), ..Default::default() },
                &page
            )
            .await?
            .len(),
        1
    );
    assert_eq!(
        storage
            .list_settlements(&TradeFilter { account: Some(CAROL), ..Default::default() }, &page)
            .await?
            .len(),
        0
    );
    assert_eq!(
        storage
            .list_settlements(
                &TradeFilter { condition: Some(condition(0x22)), ..Default::default() },
                &page
            )
            .await?
            .len(),
        0
    );

    // Overcommitting the signed total or the available amount is rejected.
    let too_much = persist(
        &storage,
        settlement(
            plan(&bob_done, shares(2), &[(&carol, shares(2))]),
            3,
            8,
            &[(&bob_done, shares(2)), (&carol, shares(2))],
        ),
    )
    .await;
    assert!(matches!(conflict(too_much), SettlementConflict::OrderUnavailable(_)));
    Ok(())
}

#[tokio::test]
#[ignore = "requires ORDERBOOK_TEST_DATABASE_URL"]
async fn reverted_settlement_returns_orders_to_live() -> Result<()> {
    let (_lock, storage, inspect) = fresh().await?;
    let market = condition(0x33);
    let alice = insert(
        &storage,
        record(signed(ALICE, market, Side::Buy, 1, 1), NOW, None),
        OrderStatus::Live,
    )
    .await?;
    let bob = insert(
        &storage,
        record(signed(BOB, market, Side::Sell, 1, 2), NOW, None),
        OrderStatus::Live,
    )
    .await?;
    let doomed = persist(
        &storage,
        settlement(
            plan(&bob, shares(1), &[(&alice, shares(1))]),
            4,
            1,
            &[(&bob, shares(1)), (&alice, shares(1))],
        ),
    )
    .await?;
    assert_eq!(get(&storage, &alice).await?.status, OrderStatus::Matched);
    assert_eq!(get(&storage, &bob).await?.status, OrderStatus::Matched);
    assert_eq!(storage.live_count().await?, 0);
    storage
        .mark_mined(
            doomed.transaction_hash,
            MinedReceipt { success: false, block_number: 5, block_hash: B256::repeat_byte(5) },
        )
        .await?;

    let reverted =
        storage.finalize(doomed.transaction_hash, false, 5, B256::repeat_byte(5), NOW + 1).await?;
    assert_eq!(reverted.status, SettlementStatus::Reverted);
    assert_eq!(reverted.confirmed_at, Some(NOW + 1));
    for order in [&alice, &bob] {
        let now = get(&storage, order).await?;
        assert_eq!(now.status, OrderStatus::Live);
        assert_eq!(now.settled_amount, U256::ZERO);
        assert_eq!(now.pending_amount, U256::ZERO);
        assert_eq!(now.remaining(), shares(1));
    }
    assert_eq!(count(&inspect, "settlement_order_reservations", doomed.sequence).await?, 0);
    assert_eq!(count(&inspect, "settlement_parties", doomed.sequence).await?, 2);
    assert_eq!(storage.live_count().await?, 2);

    // A second settlement for the same orders is possible again; its sequence advances.
    let retry = persist(
        &storage,
        settlement(
            plan(&bob, shares(1), &[(&alice, shares(1))]),
            5,
            2,
            &[(&bob, shares(1)), (&alice, shares(1))],
        ),
    )
    .await?;
    assert!(retry.sequence > doomed.sequence);
    let page = Page { index: None, limit: 10, ascending: true };
    let listed = storage
        .list_settlements(&TradeFilter { hash: Some(alice.record.id), ..Default::default() }, &page)
        .await?;
    assert_eq!(
        listed.iter().map(|record| record.sequence).collect::<Vec<_>>(),
        vec![doomed.sequence, retry.sequence]
    );
    Ok(())
}

/// A buy of `shares` at `price` micro-collateral per share, or a sell of `shares` asking
/// `price` each.
fn priced(
    maker: Address,
    market: ConditionId,
    side: Side,
    shares: u64,
    price: u64,
    salt: u64,
) -> SignedOrder {
    let mut order = signed(maker, market, side, shares, salt);
    match side {
        Side::Buy => order.maker_amount = U256::from(shares * price),
        Side::Sell => order.taker_amount = U256::from(shares * price),
    }
    order
}

#[tokio::test]
#[ignore = "requires ORDERBOOK_TEST_DATABASE_URL"]
async fn slack_is_held_with_the_fill_and_counts_towards_a_whole_order() -> Result<()> {
    let (_lock, storage, inspect) = fresh().await?;
    let market = condition(0x44);
    // Alice buys 10 at 0.70 (7.00). Bob asks 10 at 0.63: every share for 6.30, and the
    // 0.70 Alice did not need is slack the chain still counts against her order.
    let alice = insert(
        &storage,
        record(priced(ALICE, market, Side::Buy, 10, 700_000, 1), NOW, None),
        OrderStatus::Live,
    )
    .await?;
    let bob = insert(
        &storage,
        record(priced(BOB, market, Side::Sell, 10, 630_000, 2), NOW, None),
        OrderStatus::Live,
    )
    .await?;
    let paid = U256::from(6_300_000);
    let slack = U256::from(700_000);
    let whole = |seed: u8, nonce: u64| {
        let mut input = settlement(
            plan(&alice, paid, &[(&bob, shares(10))]),
            seed,
            nonce,
            &[(&alice, paid), (&bob, shares(10))],
        );
        input.orders[0].slack = slack;
        input
    };
    // Fill and slack reach the signed total: matched on persist, with the slack pending.
    let doomed = persist(&storage, whole(1, 1)).await?;
    let held = get(&storage, &alice).await?;
    assert_eq!(held.status, OrderStatus::Matched);
    assert_eq!((held.pending_amount, held.pending_slack), (paid, slack));
    assert_eq!((held.settled_amount, held.slack_amount), (U256::ZERO, U256::ZERO));
    assert_eq!(held.remaining(), U256::ZERO);
    assert_eq!(get(&storage, &bob).await?.status, OrderStatus::Matched);
    // The wire's `reserved` is the pending amount only; strict commitment counts the slack.
    assert_eq!(both(&storage, ALICE, COLLATERAL, None).await?, paid);
    assert_eq!(committed(&storage, ALICE, COLLATERAL, None, NOW, true).await?, paid);
    let stored_slack: String = sqlx::query_scalar(
        "SELECT slack::text FROM orderbook.settlement_order_reservations \
         WHERE settlement_id = $1 AND order_hash = $2",
    )
    .bind(doomed.sequence)
    .bind(alice.record.id.as_slice())
    .fetch_one(&inspect)
    .await?;
    assert_eq!(stored_slack, slack.to_string());

    // The settlement fails: the slack comes back with the fill and the order is whole again.
    storage.finalize(doomed.transaction_hash, false, 5, B256::repeat_byte(5), NOW + 1).await?;
    let back = get(&storage, &alice).await?;
    assert_eq!(back.status, OrderStatus::Live);
    assert_eq!((back.pending_amount, back.pending_slack), (U256::ZERO, U256::ZERO));
    assert_eq!((back.settled_amount, back.slack_amount), (U256::ZERO, U256::ZERO));
    assert_eq!(back.remaining(), shares(7));
    assert_eq!(committed(&storage, ALICE, COLLATERAL, None, NOW, true).await?, shares(7));

    // It confirms: the fill is settled and the slack given up for good.
    let kept = persist(&storage, whole(2, 2)).await?;
    storage.finalize(kept.transaction_hash, true, 6, B256::repeat_byte(6), NOW + 2).await?;
    let done = get(&storage, &alice).await?;
    assert_eq!(done.status, OrderStatus::Matched);
    assert_eq!((done.settled_amount, done.slack_amount), (paid, slack));
    assert_eq!((done.pending_amount, done.pending_slack), (U256::ZERO, U256::ZERO));
    assert_eq!(done.remaining(), U256::ZERO);
    assert_eq!(committed(&storage, ALICE, COLLATERAL, None, NOW, true).await?, U256::ZERO);
    assert_eq!(get(&storage, &bob).await?.settled_amount, shares(10));

    // Carol buys 20 at 0.70 (14.00) and gets 10 from an ask at 0.63: the 7.00 that funds the
    // ten shares she is still owed rests, not the 7.70 she has left.
    let carol = insert(
        &storage,
        record(priced(CAROL, market, Side::Buy, 20, 700_000, 3), NOW, None),
        OrderStatus::Live,
    )
    .await?;
    let dave = insert(
        &storage,
        record(priced(Address::repeat_byte(0xDA), market, Side::Sell, 10, 630_000, 4), NOW, None),
        OrderStatus::Live,
    )
    .await?;
    let mut half = settlement(
        plan(&carol, paid, &[(&dave, shares(10))]),
        3,
        3,
        &[(&carol, paid), (&dave, shares(10))],
    );
    half.orders[0].slack = slack;
    let half = persist(&storage, half).await?;
    let resting = get(&storage, &carol).await?;
    assert_eq!(resting.status, OrderStatus::Live);
    assert_eq!(resting.remaining(), shares(7));
    assert_eq!(both(&storage, CAROL, COLLATERAL, None).await?, paid);
    assert_eq!(committed(&storage, CAROL, COLLATERAL, None, NOW, true).await?, shares(7) + paid);
    storage.finalize(half.transaction_hash, true, 7, B256::repeat_byte(7), NOW + 3).await?;
    let resting = get(&storage, &carol).await?;
    assert_eq!(resting.status, OrderStatus::Live);
    assert_eq!((resting.settled_amount, resting.slack_amount), (paid, slack));
    assert_eq!(resting.remaining(), shares(7));
    assert_eq!(committed(&storage, CAROL, COLLATERAL, None, NOW, true).await?, shares(7));
    // The other ten at her limit commit the rest: 6.30 + 0.70 + 7.00 is her 14.00.
    let erin = insert(
        &storage,
        record(priced(Address::repeat_byte(0xE1), market, Side::Sell, 10, 700_000, 5), NOW, None),
        OrderStatus::Live,
    )
    .await?;
    let rest = persist(
        &storage,
        settlement(
            plan(&resting, shares(7), &[(&erin, shares(10))]),
            4,
            4,
            &[(&resting, shares(7)), (&erin, shares(10))],
        ),
    )
    .await?;
    let full = get(&storage, &carol).await?;
    assert_eq!(full.status, OrderStatus::Matched);
    assert_eq!(full.remaining(), U256::ZERO);
    // One more atom than that is over the signed total.
    storage.finalize(rest.transaction_hash, false, 8, B256::repeat_byte(8), NOW + 4).await?;
    assert_eq!(get(&storage, &carol).await?.status, OrderStatus::Live);
    let reopened = get(&storage, &carol).await?;
    let over = settlement(
        plan(&reopened, shares(7) + U256::from(1), &[(&erin, shares(10))]),
        5,
        5,
        &[(&reopened, shares(7) + U256::from(1)), (&erin, shares(10))],
    );
    assert!(matches!(
        conflict(persist(&storage, over).await),
        SettlementConflict::OrderUnavailable(
            "settlement exceeds the signed order's total maker amount"
        )
    ));
    Ok(())
}

#[tokio::test]
#[ignore = "requires ORDERBOOK_TEST_DATABASE_URL"]
async fn listings_paginate_and_filter() -> Result<()> {
    let (_lock, storage, _inspect) = fresh().await?;
    let a = condition(0x0A);
    let b = condition(0x0B);
    let mut orders = Vec::new();
    for salt in 0..5u64 {
        let (maker, market) = if salt % 2 == 0 { (ALICE, a) } else { (BOB, b) };
        let expiration = (salt == 4).then_some(NOW + 50);
        orders.push(
            insert(
                &storage,
                record(signed(maker, market, Side::Buy, 1, salt), NOW + salt, expiration),
                OrderStatus::Live,
            )
            .await?,
        );
    }
    let all = OrderFilter::default();
    let asc = |index| Page { index, limit: 2, ascending: true };
    let desc = |index| Page { index, limit: 2, ascending: false };

    let first = storage.list_orders(&all, &asc(None), NOW).await?;
    assert_eq!(sequences(&first), sequences(&orders[..2]));
    let second = storage.list_orders(&all, &asc(Some(first[1].sequence)), NOW).await?;
    assert_eq!(sequences(&second), sequences(&orders[2..4]));
    let third = storage.list_orders(&all, &asc(Some(second[1].sequence)), NOW).await?;
    assert_eq!(sequences(&third), sequences(&orders[4..]));
    let newest = storage.list_orders(&all, &desc(None), NOW).await?;
    assert_eq!(sequences(&newest), vec![orders[4].sequence, orders[3].sequence]);
    let older = storage.list_orders(&all, &desc(Some(newest[1].sequence)), NOW).await?;
    assert_eq!(sequences(&older), vec![orders[2].sequence, orders[1].sequence]);

    let page = Page { index: None, limit: 10, ascending: true };
    let bobs = storage
        .list_orders(&OrderFilter { maker: Some(BOB), ..Default::default() }, &page, NOW)
        .await?;
    assert_eq!(sequences(&bobs), vec![orders[1].sequence, orders[3].sequence]);
    let in_a = storage
        .list_orders(&OrderFilter { condition: Some(a), ..Default::default() }, &page, NOW)
        .await?;
    assert_eq!(in_a.len(), 3);

    // Expiration is resolved by the caller's clock before the sweeper persists it.
    let live = OrderFilter { status: Some(OrderStatus::Live), ..Default::default() };
    let expired = OrderFilter { status: Some(OrderStatus::Expired), ..Default::default() };
    assert_eq!(storage.list_orders(&live, &page, NOW).await?.len(), 5);
    assert_eq!(storage.list_orders(&live, &page, NOW + 50).await?.len(), 4);
    let past = storage.list_orders(&expired, &page, NOW + 50).await?;
    assert_eq!(sequences(&past), vec![orders[4].sequence]);
    assert_eq!(past[0].status, OrderStatus::Live);
    assert_eq!(past[0].status_at(NOW + 50), OrderStatus::Expired);
    assert_eq!(storage.live_orders(a, NOW + 50, 10).await?.len(), 2);
    assert_eq!(storage.live_orders(a, NOW, 1).await?.len(), 1);

    // Settlements page on the same shared sequence.
    let bob_sell =
        insert(&storage, record(signed(BOB, a, Side::Sell, 3, 9), NOW, None), OrderStatus::Live)
            .await?;
    let mut trades = Vec::new();
    for (index, maker) in [&orders[0], &orders[2]].into_iter().enumerate() {
        let trade = persist(
            &storage,
            settlement(
                plan(&bob_sell, shares(1), &[(maker, shares(1))]),
                10 + index as u8,
                index as u64,
                &[(&bob_sell, shares(1)), (maker, shares(1))],
            ),
        )
        .await?;
        storage
            .mark_mined(
                trade.transaction_hash,
                MinedReceipt { success: true, block_number: 1, block_hash: B256::ZERO },
            )
            .await?;
        trades.push(trade);
    }
    assert!(trades[0].sequence > bob_sell.sequence && trades[1].sequence > trades[0].sequence);
    assert_eq!(storage.last_sequence().await?, trades[1].sequence as u64);
    let none = TradeFilter::default();
    let first =
        storage.list_settlements(&none, &Page { index: None, limit: 1, ascending: true }).await?;
    assert_eq!(first[0].sequence, trades[0].sequence);
    let next = storage
        .list_settlements(
            &none,
            &Page { index: Some(first[0].sequence), limit: 1, ascending: true },
        )
        .await?;
    assert_eq!(next[0].sequence, trades[1].sequence);
    let latest =
        storage.list_settlements(&none, &Page { index: None, limit: 1, ascending: false }).await?;
    assert_eq!(latest[0].sequence, trades[1].sequence);
    let before = storage
        .list_settlements(
            &none,
            &Page { index: Some(latest[0].sequence), limit: 5, ascending: false },
        )
        .await?;
    assert_eq!(
        before.iter().map(|record| record.sequence).collect::<Vec<_>>(),
        vec![trades[0].sequence]
    );
    assert_eq!(
        storage
            .list_settlements(&TradeFilter { condition: Some(a), ..Default::default() }, &page)
            .await?
            .len(),
        2
    );
    assert_eq!(
        storage
            .list_settlements(&TradeFilter { condition: Some(b), ..Default::default() }, &page)
            .await?
            .len(),
        0
    );
    assert_eq!(
        storage
            .list_settlements(&TradeFilter { account: Some(BOB), ..Default::default() }, &page)
            .await?
            .len(),
        2
    );
    assert_eq!(
        storage
            .list_settlements(
                &TradeFilter { hash: Some(orders[2].record.id), ..Default::default() },
                &page
            )
            .await?
            .len(),
        1
    );
    assert_eq!(storage.unresolved_settlements().await?.len(), 2);
    // Trade ids are written with the row and select exactly that settlement, alone or
    // with other predicates.
    for trade in &trades {
        assert_eq!(by_trade_id(&storage, trade.trade_id()).await?, vec![trade.sequence]);
    }
    assert!(by_trade_id(&storage, B256::repeat_byte(0x77)).await?.is_empty());
    let other_condition =
        TradeFilter { id: Some(trades[0].trade_id()), condition: Some(b), ..Default::default() };
    assert!(storage.list_settlements(&other_condition, &page).await?.is_empty());
    assert_eq!(get(&storage, &bob_sell).await?.pending_amount, shares(2));
    Ok(())
}

/// Sequences of the settlements whose public trade id is `id`.
async fn by_trade_id(storage: &OrderBookStorage, id: B256) -> Result<Vec<i64>> {
    let page = Page { index: None, limit: 10, ascending: true };
    let found = storage
        .list_settlements(&TradeFilter { id: Some(id), ..Default::default() }, &page)
        .await?;
    Ok(found.iter().map(|record| record.sequence).collect())
}

async fn trade_id_column(inspect: &sqlx::PgPool, sequence: i64) -> Result<Option<Vec<u8>>> {
    Ok(sqlx::query_scalar("SELECT trade_id FROM orderbook.settlements WHERE sequence = $1")
        .bind(sequence)
        .fetch_one(inspect)
        .await?)
}

/// A database at migration 7 holding settlements upgrades through 0008: the column and its
/// unique index are added, connect fills every existing row's id, and lookups use it.
#[tokio::test]
#[ignore = "requires ORDERBOOK_TEST_DATABASE_URL"]
async fn migration_backfills_trade_ids() -> Result<()> {
    let (_lock, storage, inspect) = fresh().await?;
    let market = condition(0x7B);
    let seller = insert(
        &storage,
        record(signed(BOB, market, Side::Sell, 3, 1), NOW, None),
        OrderStatus::Live,
    )
    .await?;
    let mut trades = Vec::new();
    for salt in 0..3u64 {
        let buyer = insert(
            &storage,
            record(signed(ALICE, market, Side::Buy, 1, 10 + salt), NOW, None),
            OrderStatus::Live,
        )
        .await?;
        let trade = persist(
            &storage,
            settlement(
                plan(&seller, shares(1), &[(&buyer, shares(1))]),
                0x40 + salt as u8,
                salt,
                &[(&seller, shares(1)), (&buyer, shares(1))],
            ),
        )
        .await?;
        storage
            .mark_mined(
                trade.transaction_hash,
                MinedReceipt { success: true, block_number: 1, block_hash: B256::ZERO },
            )
            .await?;
        trades.push(trade);
    }
    drop(storage);
    // Return the schema to migration 7 with its rows intact.
    for statement in [
        "DROP INDEX orderbook.settlements_trade_id",
        "ALTER TABLE orderbook.settlements DROP COLUMN trade_id",
        "DELETE FROM orderbook._sqlx_migrations WHERE version = 8",
    ] {
        sqlx::query(statement).execute(&inspect).await?;
    }

    let storage = OrderBookStorage::connect(&database_url(), CHAIN, EXCHANGE, 2).await?;
    let unique: bool = sqlx::query_scalar(
        "SELECT indisunique FROM pg_index WHERE indexrelid = 'orderbook.settlements_trade_id'::regclass",
    )
    .fetch_one(&inspect)
    .await?;
    assert!(unique);
    for trade in &trades {
        assert_eq!(
            trade_id_column(&inspect, trade.sequence).await?,
            Some(trade.trade_id().to_vec())
        );
        assert_eq!(by_trade_id(&storage, trade.trade_id()).await?, vec![trade.sequence]);
    }
    let missing: i64 =
        sqlx::query_scalar("SELECT count(*) FROM orderbook.settlements WHERE trade_id IS NULL")
            .fetch_one(&inspect)
            .await?;
    assert_eq!(missing, 0);
    Ok(())
}

#[tokio::test]
#[ignore = "requires ORDERBOOK_TEST_DATABASE_URL"]
async fn cancellation_expiry_and_reopen() -> Result<()> {
    let (_lock, storage, _inspect) = fresh().await?;
    let market = condition(0x44);
    let a1 = insert(
        &storage,
        record(signed(ALICE, market, Side::Buy, 1, 1), NOW + 100, None),
        OrderStatus::Live,
    )
    .await?;
    let a2 = insert(
        &storage,
        record(signed(ALICE, market, Side::Buy, 1, 2), NOW + 200, None),
        OrderStatus::Live,
    )
    .await?;
    let a3 = insert(
        &storage,
        record(signed(ALICE, market, Side::Buy, 1, 3), NOW + 300, None),
        OrderStatus::Live,
    )
    .await?;
    let b1 = insert(
        &storage,
        record(signed(BOB, market, Side::Sell, 1, 4), NOW, None),
        OrderStatus::Live,
    )
    .await?;
    persist(
        &storage,
        settlement(
            plan(&b1, shares(1), &[(&a3, shares(1))]),
            1,
            1,
            &[(&b1, shares(1)), (&a3, shares(1))],
        ),
    )
    .await?;
    assert_eq!(get(&storage, &a3).await?.status, OrderStatus::Matched);

    let unknown = B256::repeat_byte(0xFF);
    let (cancelled, unchanged) = storage
        .cancel_orders(ALICE, &[a1.record.id, a3.record.id, b1.record.id, unknown, a1.record.id])
        .await?;
    assert_eq!(sequences(&cancelled), vec![a1.sequence]);
    assert_eq!(cancelled[0].status, OrderStatus::Cancelled);
    assert_eq!(
        unchanged,
        vec![
            (a3.record.id, NotCancelledReason::Matched),
            (b1.record.id, NotCancelledReason::NotMaker),
            (unknown, NotCancelledReason::Unknown),
        ]
    );
    let (none, repeated) = storage.cancel_orders(ALICE, &[a1.record.id]).await?;
    assert!(none.is_empty());
    assert_eq!(repeated, vec![(a1.record.id, NotCancelledReason::Cancelled)]);

    // Account-wide cancellation honours the acceptance cutoff and the condition filter.
    assert!(storage.cancel_all(ALICE, None, NOW + 150).await?.is_empty());
    assert!(storage.cancel_all(ALICE, Some(condition(0x45)), NOW + 500).await?.is_empty());
    let swept = storage.cancel_all(ALICE, Some(market), NOW + 200).await?;
    assert_eq!(sequences(&swept), vec![a2.sequence]);
    assert_eq!(get(&storage, &a2).await?.status, OrderStatus::Cancelled);
    assert_eq!(get(&storage, &a3).await?.status, OrderStatus::Matched);

    // Expiry sweep, then expired orders remain cancellable.
    let timed = insert(
        &storage,
        record(signed(CAROL, market, Side::Buy, 1, 5), NOW, Some(NOW + 500)),
        OrderStatus::Live,
    )
    .await?;
    assert_eq!(storage.expire_orders(NOW + 499).await?, 0);
    assert_eq!(storage.expire_orders(NOW + 500).await?, 1);
    assert_eq!(get(&storage, &timed).await?.status, OrderStatus::Expired);
    let (cancelled, unchanged) = storage.cancel_orders(CAROL, &[timed.record.id]).await?;
    assert_eq!(sequences(&cancelled), vec![timed.sequence]);
    assert!(unchanged.is_empty());

    // Reopen: an invalid or expired row takes a new sequence and keeps settled_amount; live,
    // matched, and cancelled rows conflict. The live cap counts live orders only.
    let invalid = insert(
        &storage,
        record(signed(CAROL, market, Side::Buy, 1, 6), NOW, None),
        OrderStatus::Invalid,
    )
    .await?;
    assert_eq!(invalid.status, OrderStatus::Invalid);
    let reopened = insert(
        &storage,
        record(signed(CAROL, market, Side::Buy, 1, 6), NOW + 1, None),
        OrderStatus::Live,
    )
    .await?;
    assert_eq!(reopened.record.id, invalid.record.id);
    assert!(reopened.sequence > invalid.sequence);
    assert_eq!(reopened.status, OrderStatus::Live);
    assert_eq!(reopened.record.received_at, NOW + 1);
    assert_eq!(
        storage.get(invalid.record.id).await?.map(|order| order.sequence),
        Some(reopened.sequence)
    );
    let duplicate = insert(
        &storage,
        record(signed(CAROL, market, Side::Buy, 1, 6), NOW + 2, None),
        OrderStatus::Live,
    )
    .await;
    assert!(matches!(
        duplicate.unwrap_err().downcast_ref::<StorageError>(),
        Some(StorageError::SettlementConflict(SettlementConflict::Internal(_)))
    ));
    let cancelled_again = insert(
        &storage,
        record(signed(ALICE, market, Side::Buy, 1, 1), NOW, None),
        OrderStatus::Live,
    )
    .await;
    assert!(matches!(
        cancelled_again.unwrap_err().downcast_ref::<StorageError>(),
        Some(StorageError::SettlementConflict(SettlementConflict::Internal(_)))
    ));
    let mut guard = storage.begin(OPERATOR).await?;
    let full = guard
        .insert_order(
            record(signed(CAROL, market, Side::Buy, 1, 7), NOW, None),
            OrderStatus::Live,
            1,
        )
        .await;
    assert!(matches!(full, Err(StorageError::BookFull)));
    drop(guard);

    // Guard-level closing touches live rows only.
    let mut guard = storage.begin(OPERATOR).await?;
    guard.close_orders(&[reopened.record.id, a2.record.id], OrderStatus::Invalid).await?;
    guard.commit().await?;
    assert_eq!(get(&storage, &reopened).await?.status, OrderStatus::Invalid);
    assert_eq!(get(&storage, &a2).await?.status, OrderStatus::Cancelled);
    Ok(())
}

/// Every order state other than live-and-unexpired is refused at commit, including a live
/// row whose expiration has passed but which the sweeper has not yet marked.
#[tokio::test]
#[ignore = "requires ORDERBOOK_TEST_DATABASE_URL"]
async fn persist_rejects_orders_that_cannot_be_reserved() -> Result<()> {
    let (_lock, storage, _inspect) = fresh().await?;
    let market = condition(0x66);
    let taker = insert(
        &storage,
        record(signed(BOB, market, Side::Sell, 10, 1), NOW, None),
        OrderStatus::Live,
    )
    .await?;
    let not_reservable = |result| match conflict(result) {
        SettlementConflict::OrderNotReservable(detail) => detail,
        other => panic!("expected an unreservable order, got {other:?}"),
    };

    // Live but past its expiration at the settlement clock; the sweeper has not run.
    let timed = insert(
        &storage,
        record(signed(ALICE, market, Side::Buy, 1, 2), NOW, Some(NOW + 10)),
        OrderStatus::Live,
    )
    .await?;
    let fills = [(&timed, shares(1))];
    let mut late = settlement(
        plan(&taker, shares(1), &fills),
        1,
        1,
        &[(&taker, shares(1)), (&timed, shares(1))],
    );
    late.committed_at = NOW + 10;
    assert_eq!(
        not_reservable(persist(&storage, late).await),
        "settlement references an expired order"
    );
    assert_eq!(get(&storage, &timed).await?.status, OrderStatus::Live);
    // One second earlier it is still reservable; nothing from the rejected attempt leaked.
    let mut in_time = settlement(
        plan(&taker, shares(1), &fills),
        2,
        1,
        &[(&taker, shares(1)), (&timed, shares(1))],
    );
    in_time.committed_at = NOW + 9;
    let first = persist(&storage, in_time).await?;
    assert_eq!(get(&storage, &timed).await?.status, OrderStatus::Matched);
    storage
        .mark_mined(
            first.transaction_hash,
            MinedReceipt { success: true, block_number: 1, block_hash: B256::repeat_byte(1) },
        )
        .await?;

    // Already matched (fully committed by the settlement above).
    let again = settlement(
        plan(&taker, shares(1), &fills),
        3,
        2,
        &[(&taker, shares(1)), (&timed, shares(1))],
    );
    assert_eq!(
        not_reservable(persist(&storage, again).await),
        "settlement references an order already fully matched"
    );

    // Expired by the sweeper, cancelled, and invalid rows.
    let swept = insert(
        &storage,
        record(signed(ALICE, market, Side::Buy, 1, 3), NOW, Some(NOW + 20)),
        OrderStatus::Live,
    )
    .await?;
    assert_eq!(storage.expire_orders(NOW + 20).await?, 1);
    let cancelled = insert(
        &storage,
        record(signed(ALICE, market, Side::Buy, 1, 4), NOW, None),
        OrderStatus::Live,
    )
    .await?;
    storage.cancel_orders(ALICE, &[cancelled.record.id]).await?;
    let invalid = insert(
        &storage,
        record(signed(ALICE, market, Side::Buy, 1, 5), NOW, None),
        OrderStatus::Invalid,
    )
    .await?;
    for (order, seed, detail) in [
        (&swept, 4, "settlement references an expired order"),
        (&cancelled, 5, "settlement references a cancelled order"),
        (&invalid, 6, "settlement references an invalid order"),
    ] {
        let fills = [(order, shares(1))];
        let attempt = settlement(
            plan(&taker, shares(1), &fills),
            seed,
            2,
            &[(&taker, shares(1)), (order, shares(1))],
        );
        assert_eq!(not_reservable(persist(&storage, attempt).await), detail, "{detail}");
    }

    // An order that was never accepted, and a plan whose reservations disagree with it.
    let stranger = record(signed(CAROL, market, Side::Buy, 1, 6), NOW, None);
    let ghost = StoredOrder {
        sequence: 0,
        settled_amount: U256::ZERO,
        pending_amount: U256::ZERO,
        slack_amount: U256::ZERO,
        pending_slack: U256::ZERO,
        status: OrderStatus::Live,
        record: stranger,
    };
    let fills = [(&ghost, shares(1))];
    let unknown = settlement(
        plan(&taker, shares(1), &fills),
        7,
        2,
        &[(&taker, shares(1)), (&ghost, shares(1))],
    );
    assert!(matches!(
        conflict(persist(&storage, unknown).await),
        SettlementConflict::OrderUnavailable("settlement references an unaccepted order")
    ));
    let live = insert(
        &storage,
        record(signed(CAROL, market, Side::Buy, 1, 7), NOW, None),
        OrderStatus::Live,
    )
    .await?;
    let fills = [(&live, shares(1))];
    let mismatch = settlement(plan(&taker, shares(1), &fills), 8, 2, &[(&taker, shares(1))]);
    assert!(matches!(
        conflict(persist(&storage, mismatch).await),
        SettlementConflict::PlanMismatch(_)
    ));
    let mut forged = settlement(
        plan(&taker, shares(1), &fills),
        9,
        2,
        &[(&taker, shares(1)), (&live, shares(1))],
    );
    forged.transaction_hash = B256::repeat_byte(0xBA);
    assert!(matches!(conflict(persist(&storage, forged).await), SettlementConflict::Internal(_)));

    // Asset reservations: more than the verified balance, counting the mined settlement.
    let mut overdrawn = settlement(
        plan(&taker, shares(1), &fills),
        10,
        2,
        &[(&taker, shares(1)), (&live, shares(1))],
    );
    for asset in &mut overdrawn.assets {
        if asset.owner == BOB {
            // Bob already has one share of positions reserved by the mined settlement.
            asset.available = shares(1);
        }
    }
    assert!(matches!(
        conflict(persist(&storage, overdrawn).await),
        SettlementConflict::AssetReserved("asset is reserved by another unresolved settlement")
    ));
    let mut short = settlement(
        plan(&taker, shares(1), &fills),
        11,
        2,
        &[(&taker, shares(1)), (&live, shares(1))],
    );
    short.assets[1].available = shares(1) - U256::from(1);
    assert!(matches!(
        conflict(persist(&storage, short).await),
        SettlementConflict::AssetReserved(_)
    ));

    // The same plan with honest availability commits.
    let ok = settlement(
        plan(&taker, shares(1), &fills),
        12,
        2,
        &[(&taker, shares(1)), (&live, shares(1))],
    );
    persist(&storage, ok).await?;
    assert_eq!(get(&storage, &taker).await?.pending_amount, shares(2));
    Ok(())
}

/// The `settlements.status` column wins over the copy inside the JSON record.
#[tokio::test]
#[ignore = "requires ORDERBOOK_TEST_DATABASE_URL"]
async fn settlement_status_column_is_authoritative() -> Result<()> {
    let (_lock, storage, inspect) = fresh().await?;
    let market = condition(0x77);
    let alice = insert(
        &storage,
        record(signed(ALICE, market, Side::Buy, 1, 1), NOW, None),
        OrderStatus::Live,
    )
    .await?;
    let bob = insert(
        &storage,
        record(signed(BOB, market, Side::Sell, 1, 2), NOW, None),
        OrderStatus::Live,
    )
    .await?;
    let committed = persist(
        &storage,
        settlement(
            plan(&bob, shares(1), &[(&alice, shares(1))]),
            1,
            1,
            &[(&bob, shares(1)), (&alice, shares(1))],
        ),
    )
    .await?;
    assert_eq!(json_status(&inspect, committed.sequence).await?, "pending");

    // Writes keep both in step.
    let receipt = MinedReceipt { success: true, block_number: 2, block_hash: B256::repeat_byte(2) };
    storage.mark_mined(committed.transaction_hash, receipt).await?;
    assert_eq!(json_status(&inspect, committed.sequence).await?, "mined");

    // A record whose JSON disagrees with the column decodes to the column's state.
    sqlx::query("UPDATE orderbook.settlements SET status = 'pending' WHERE sequence = $1")
        .bind(committed.sequence)
        .execute(&inspect)
        .await?;
    assert_eq!(json_status(&inspect, committed.sequence).await?, "mined");
    let read = storage.settlement(committed.transaction_hash).await?.context("missing")?;
    assert_eq!(read.status, SettlementStatus::Pending);
    assert_eq!(storage.unresolved_settlements().await?[0].status, SettlementStatus::Pending);
    let page = Page { index: None, limit: 10, ascending: true };
    assert_eq!(
        storage.list_settlements(&TradeFilter::default(), &page).await?[0].status,
        SettlementStatus::Pending
    );
    {
        let mut guard = storage.begin(OPERATOR).await?;
        assert_eq!(
            guard.pending_unmined().await?.map(|record| record.status),
            Some(SettlementStatus::Pending)
        );
    }
    sqlx::query("UPDATE orderbook.settlements SET status = 'confirmed' WHERE sequence = $1")
        .bind(committed.sequence)
        .execute(&inspect)
        .await?;
    let read = storage.settlement(committed.transaction_hash).await?.context("missing")?;
    assert_eq!(read.status, SettlementStatus::Confirmed);
    assert!(storage.unresolved_settlements().await?.is_empty());
    // Lifecycle writes consult the column too: a confirmed row is terminal for marks.
    assert_eq!(
        storage.mark_mined(committed.transaction_hash, receipt).await?.status,
        SettlementStatus::Confirmed
    );
    assert_eq!(json_status(&inspect, committed.sequence).await?, "mined");
    Ok(())
}

/// Pool-level and guard-level reservation sums agree, and health counters follow the
/// lifecycle.
#[tokio::test]
#[ignore = "requires ORDERBOOK_TEST_DATABASE_URL"]
async fn reservations_and_unresolved_summary_follow_lifecycle() -> Result<()> {
    let (_lock, storage, _inspect) = fresh().await?;
    let market = condition(0x88);
    assert_eq!(storage.unresolved_summary().await?, UnresolvedSummary::default());
    let alice = insert(
        &storage,
        record(signed(ALICE, market, Side::Buy, 1, 1), NOW, None),
        OrderStatus::Live,
    )
    .await?;
    let carol = insert(
        &storage,
        record(signed(CAROL, market, Side::Buy, 1, 2), NOW, None),
        OrderStatus::Live,
    )
    .await?;
    let bob = insert(
        &storage,
        record(signed(BOB, market, Side::Sell, 2, 3), NOW, None),
        OrderStatus::Live,
    )
    .await?;
    let position = bob.record.order.token_id;
    assert_eq!(both(&storage, ALICE, COLLATERAL, None).await?, U256::ZERO);

    let first = persist(
        &storage,
        settlement(
            plan(&bob, shares(1), &[(&alice, shares(1))]),
            1,
            1,
            &[(&bob, shares(1)), (&alice, shares(1))],
        ),
    )
    .await?;
    assert_eq!(both(&storage, ALICE, COLLATERAL, None).await?, shares(1));
    assert_eq!(both(&storage, BOB, POSITIONS, Some(position)).await?, shares(1));
    assert_eq!(both(&storage, BOB, COLLATERAL, None).await?, U256::ZERO);
    assert_eq!(both(&storage, BOB, POSITIONS, None).await?, U256::ZERO);
    assert_eq!(
        storage.unresolved_summary().await?,
        UnresolvedSummary {
            pending: 1,
            retrying: 0,
            mined: 0,
            oldest_pending_committed_at: Some(first.committed_at)
        }
    );

    let receipt = MinedReceipt { success: true, block_number: 1, block_hash: B256::repeat_byte(1) };
    storage.mark_mined(first.transaction_hash, receipt).await?;
    assert_eq!(
        storage.unresolved_summary().await?,
        UnresolvedSummary { pending: 0, retrying: 0, mined: 1, oldest_pending_committed_at: None }
    );
    // Mined reservations still count against the owner.
    assert_eq!(both(&storage, BOB, POSITIONS, Some(position)).await?, shares(1));

    let second = persist(
        &storage,
        settlement(
            plan(&bob, shares(1), &[(&carol, shares(1))]),
            2,
            2,
            &[(&bob, shares(1)), (&carol, shares(1))],
        ),
    )
    .await?;
    assert!(second.committed_at > first.committed_at);
    assert_eq!(both(&storage, BOB, POSITIONS, Some(position)).await?, shares(2));
    assert_eq!(
        storage.unresolved_summary().await?,
        UnresolvedSummary {
            pending: 1,
            retrying: 0,
            mined: 1,
            oldest_pending_committed_at: Some(second.committed_at)
        }
    );

    // A fee-bumped replacement moves the second settlement from `pending` to `retrying`
    // while it still counts as unmined for the oldest-pending clock.
    let bumped_raw = Bytes::from(vec![0x2B; 40]);
    let bumped = storage
        .replace_envelope(
            second.transaction_hash,
            NewEnvelope {
                transaction_hash: keccak256(&bumped_raw),
                raw_transaction: bumped_raw,
                fees: SettlementFees::default(),
                created_at: NOW + 10,
            },
        )
        .await?;
    assert_eq!(bumped.status, SettlementStatus::Retrying);
    assert_eq!(
        storage.unresolved_summary().await?,
        UnresolvedSummary {
            pending: 0,
            retrying: 1,
            mined: 1,
            oldest_pending_committed_at: Some(second.committed_at)
        }
    );

    // Worker writes name the envelope they decided on: the replaced hash is refused, and
    // a replacement that is still unmined cannot take another replacement from stale bytes.
    assert!(matches!(
        storage.note_receipt_miss(second.transaction_hash).await,
        Err(StorageError::SettlementConflict(SettlementConflict::Superseded(_)))
    ));
    assert!(matches!(
        storage.mark_unmined(second.transaction_hash).await,
        Err(StorageError::SettlementConflict(SettlementConflict::Superseded(_)))
    ));
    let stale_raw = Bytes::from(vec![0x2C; 40]);
    assert!(matches!(
        storage
            .replace_envelope(
                second.transaction_hash,
                NewEnvelope {
                    transaction_hash: keccak256(&stale_raw),
                    raw_transaction: stale_raw,
                    fees: SettlementFees::default(),
                    created_at: NOW + 20,
                },
            )
            .await,
        Err(StorageError::SettlementConflict(SettlementConflict::Superseded(_)))
    ));
    // Receipt-miss hysteresis counts only while mined and resets on every transition.
    assert_eq!(storage.note_receipt_miss(bumped.transaction_hash).await?.receipt_misses, 0);
    assert_eq!(storage.note_receipt_miss(first.transaction_hash).await?.receipt_misses, 1);
    assert_eq!(storage.note_receipt_miss(first.transaction_hash).await?.receipt_misses, 2);
    assert_eq!(
        storage.settlement(first.transaction_hash).await?.map(|record| record.receipt_misses),
        Some(2)
    );
    assert_eq!(storage.mark_mined(first.transaction_hash, receipt).await?.receipt_misses, 0);
    assert_eq!(storage.note_receipt_miss(first.transaction_hash).await?.receipt_misses, 1);
    let unmined = storage.mark_unmined(first.transaction_hash).await?;
    assert_eq!((unmined.status, unmined.receipt_misses), (SettlementStatus::Pending, 0));
    assert_eq!(
        storage.unresolved_summary().await?,
        UnresolvedSummary {
            pending: 1,
            retrying: 1,
            mined: 0,
            oldest_pending_committed_at: Some(first.committed_at)
        }
    );

    storage.finalize(first.transaction_hash, true, 1, receipt.block_hash, NOW).await?;
    // Any envelope hash of the bumped settlement resolves it.
    storage.finalize(second.transaction_hash, false, 2, B256::repeat_byte(2), NOW).await?;
    assert_eq!(storage.note_receipt_miss(first.transaction_hash).await?.receipt_misses, 0);
    assert_eq!(storage.unresolved_summary().await?, UnresolvedSummary::default());
    assert_eq!(both(&storage, ALICE, COLLATERAL, None).await?, U256::ZERO);
    assert_eq!(both(&storage, BOB, POSITIONS, Some(position)).await?, U256::ZERO);
    assert!(matches!(
        storage.note_receipt_miss(B256::ZERO).await,
        Err(StorageError::SettlementNotFound)
    ));
    Ok(())
}

/// Strict commitment sums the maker's live, unexpired `remaining` in the asset plus the
/// asset reserved by unresolved settlements; non-strict is the reservations alone. Expired
/// (by clock or by the sweeper), cancelled, other-maker, other-asset, and other-side rows
/// are excluded, and a row whose settled amount exceeds its validation remaining counts
/// as zero.
#[tokio::test]
#[ignore = "requires ORDERBOOK_TEST_DATABASE_URL"]
async fn committed_asset_sums_live_remaining_and_reservations() -> Result<()> {
    let (_lock, storage, inspect) = fresh().await?;
    let market = condition(0x99);
    let position = market.position_id(1);
    // Alice: a 2-share buy (partly reserved below), a 1-share gtd buy expiring at NOW + 10,
    // and a 1-share sell, which gives the position rather than collateral.
    let a1 = insert(
        &storage,
        record(signed(ALICE, market, Side::Buy, 2, 1), NOW, None),
        OrderStatus::Live,
    )
    .await?;
    let a2 = insert(
        &storage,
        record(signed(ALICE, market, Side::Buy, 1, 2), NOW, Some(NOW + 10)),
        OrderStatus::Live,
    )
    .await?;
    insert(&storage, record(signed(ALICE, market, Side::Sell, 1, 3), NOW, None), OrderStatus::Live)
        .await?;
    // Carol: another maker in the same asset. Bob: a 2-share sell that takes from Alice.
    let carol = insert(
        &storage,
        record(signed(CAROL, market, Side::Buy, 5, 4), NOW, None),
        OrderStatus::Live,
    )
    .await?;
    let bob = insert(
        &storage,
        record(signed(BOB, market, Side::Sell, 2, 5), NOW, None),
        OrderStatus::Live,
    )
    .await?;

    // Nothing reserved yet: non-strict is zero, strict is the live remaining per asset.
    assert_eq!(committed(&storage, ALICE, COLLATERAL, None, NOW, false).await?, U256::ZERO);
    assert_eq!(committed(&storage, ALICE, COLLATERAL, None, NOW, true).await?, shares(3));
    assert_eq!(committed(&storage, ALICE, POSITIONS, Some(position), NOW, true).await?, shares(1));
    assert_eq!(
        committed(&storage, ALICE, POSITIONS, Some(market.position_id(0)), NOW, true).await?,
        U256::ZERO
    );
    assert_eq!(committed(&storage, CAROL, COLLATERAL, None, NOW, true).await?, shares(5));
    assert_eq!(committed(&storage, BOB, COLLATERAL, None, NOW, true).await?, U256::ZERO);
    assert_eq!(committed(&storage, BOB, POSITIONS, Some(position), NOW, true).await?, shares(2));

    // One share of a1 and of Bob's sell is reserved by an unresolved settlement.
    let first = persist(
        &storage,
        settlement(
            plan(&bob, shares(1), &[(&a1, shares(1))]),
            1,
            1,
            &[(&bob, shares(1)), (&a1, shares(1))],
        ),
    )
    .await?;
    assert_eq!(committed(&storage, ALICE, COLLATERAL, None, NOW, false).await?, shares(1));
    assert_eq!(
        committed(&storage, ALICE, COLLATERAL, None, NOW, false).await?,
        storage.reserved_asset(ALICE, COLLATERAL, None).await?
    );
    // Identity with the Rust definition: Σ live remaining() + reserved_asset.
    let live_remaining =
        get(&storage, &a1).await?.remaining() + get(&storage, &a2).await?.remaining();
    assert_eq!(live_remaining, shares(2));
    assert_eq!(
        committed(&storage, ALICE, COLLATERAL, None, NOW, true).await?,
        live_remaining + shares(1)
    );
    // Past a2's expiration by the caller's clock, before the sweeper runs.
    assert_eq!(committed(&storage, ALICE, COLLATERAL, None, NOW + 10, true).await?, shares(2));
    assert_eq!(committed(&storage, BOB, POSITIONS, Some(position), NOW, false).await?, shares(1));
    assert_eq!(committed(&storage, BOB, POSITIONS, Some(position), NOW, true).await?, shares(2));
    assert_eq!(committed(&storage, CAROL, COLLATERAL, None, NOW, true).await?, shares(5));

    // Expired by the sweeper: excluded even at a clock before its expiration.
    assert_eq!(storage.expire_orders(NOW + 10).await?, 1);
    assert_eq!(committed(&storage, ALICE, COLLATERAL, None, NOW, true).await?, shares(2));

    // Finalized: a1 settled one share, reservations released. Strict follows remaining().
    storage.finalize(first.transaction_hash, true, 1, B256::repeat_byte(1), NOW).await?;
    assert_eq!(get(&storage, &a1).await?.remaining(), shares(1));
    assert_eq!(committed(&storage, ALICE, COLLATERAL, None, NOW, false).await?, U256::ZERO);
    assert_eq!(committed(&storage, ALICE, COLLATERAL, None, NOW, true).await?, shares(1));
    assert_eq!(committed(&storage, BOB, POSITIONS, Some(position), NOW, false).await?, U256::ZERO);
    assert_eq!(committed(&storage, BOB, POSITIONS, Some(position), NOW, true).await?, shares(1));

    // Floor at zero: a settled amount beyond the validation remaining never goes negative.
    sqlx::query(
        "UPDATE orderbook.orders SET settled_amount = $2::text::numeric WHERE order_hash = $1",
    )
    .bind(a1.record.id.as_slice())
    .bind(shares(5).to_string())
    .execute(&inspect)
    .await?;
    assert_eq!(get(&storage, &a1).await?.remaining(), U256::ZERO);
    assert_eq!(committed(&storage, ALICE, COLLATERAL, None, NOW, true).await?, U256::ZERO);

    // Cancelled rows are not live.
    storage.cancel_orders_at(CAROL, &[carol.record.id], NOW).await?;
    assert_eq!(committed(&storage, CAROL, COLLATERAL, None, NOW, true).await?, U256::ZERO);
    Ok(())
}

/// A cancel naming a hash the book never accepted records a tombstone bound to the
/// cancelling maker; known hashes record nothing; repeats are idempotent and still
/// reported as unknown.
#[tokio::test]
#[ignore = "requires ORDERBOOK_TEST_DATABASE_URL"]
async fn tombstones_record_unknown_hashes_per_maker() -> Result<()> {
    let (_lock, storage, inspect) = fresh().await?;
    let market = condition(0xAA);
    let a1 = insert(
        &storage,
        record(signed(ALICE, market, Side::Buy, 1, 1), NOW, None),
        OrderStatus::Live,
    )
    .await?;
    let b1 = insert(
        &storage,
        record(signed(BOB, market, Side::Sell, 1, 2), NOW, None),
        OrderStatus::Live,
    )
    .await?;
    let unseen = signed(ALICE, market, Side::Buy, 1, 9).signing_hash(CHAIN, EXCHANGE);
    assert!(!tombstoned(&storage, unseen, ALICE).await?);
    assert!(tombstones(&inspect).await?.is_empty());

    let (cancelled, unchanged) =
        storage.cancel_orders_at(ALICE, &[a1.record.id, b1.record.id, unseen], NOW).await?;
    assert_eq!(sequences(&cancelled), vec![a1.sequence]);
    assert_eq!(
        unchanged,
        vec![(b1.record.id, NotCancelledReason::NotMaker), (unseen, NotCancelledReason::Unknown)]
    );
    // Only the unknown hash is recorded, bound to the maker who signed the cancel.
    assert_eq!(
        tombstones(&inspect).await?,
        vec![(unseen.to_vec(), ALICE.to_vec(), i64::try_from(NOW)?)]
    );
    assert!(tombstoned(&storage, unseen, ALICE).await?);
    assert!(!tombstoned(&storage, unseen, BOB).await?);
    assert!(!tombstoned(&storage, a1.record.id, ALICE).await?);
    assert!(!tombstoned(&storage, b1.record.id, ALICE).await?);

    // Repeating the cancel still reports unknown and keeps the first record.
    let (none, repeated) = storage.cancel_orders_at(ALICE, &[unseen, unseen], NOW + 5).await?;
    assert!(none.is_empty());
    assert_eq!(repeated, vec![(unseen, NotCancelledReason::Unknown)]);
    assert_eq!(
        tombstones(&inspect).await?,
        vec![(unseen.to_vec(), ALICE.to_vec(), i64::try_from(NOW)?)]
    );

    // Another maker naming the same hash gets a tombstone of its own.
    let (_, other) = storage.cancel_orders_at(BOB, &[unseen], NOW + 6).await?;
    assert_eq!(other, vec![(unseen, NotCancelledReason::Unknown)]);
    assert!(tombstoned(&storage, unseen, BOB).await?);
    assert_eq!(tombstones(&inspect).await?.len(), 2);

    // The clock-less entry point records the system time.
    let stranger = B256::repeat_byte(0x5E);
    let (_, unknown) = storage.cancel_orders(CAROL, &[stranger]).await?;
    assert_eq!(unknown, vec![(stranger, NotCancelledReason::Unknown)]);
    let recorded = tombstones(&inspect)
        .await?
        .into_iter()
        .find(|(hash, maker, _)| hash == stranger.as_slice() && maker == CAROL.as_slice())
        .context("carol's tombstone missing")?;
    assert!(recorded.2 > i64::try_from(NOW)?);
    assert!(tombstoned(&storage, stranger, CAROL).await?);
    Ok(())
}

/// `max_nonce` covers confirmed and reverted settlements, which `max_unresolved_nonce`
/// forgets, and is scoped to the guard's operator.
#[tokio::test]
#[ignore = "requires ORDERBOOK_TEST_DATABASE_URL"]
async fn max_nonce_spans_every_settlement_status() -> Result<()> {
    let (_lock, storage, _inspect) = fresh().await?;
    let market = condition(0xBB);
    let alice = insert(
        &storage,
        record(signed(ALICE, market, Side::Buy, 3, 1), NOW, None),
        OrderStatus::Live,
    )
    .await?;
    let bob = insert(
        &storage,
        record(signed(BOB, market, Side::Sell, 3, 2), NOW, None),
        OrderStatus::Live,
    )
    .await?;
    assert_eq!(nonces(&storage).await?, (None, None));

    // Confirmed at nonce 7.
    let first = persist(
        &storage,
        settlement(
            plan(&bob, shares(1), &[(&alice, shares(1))]),
            1,
            7,
            &[(&bob, shares(1)), (&alice, shares(1))],
        ),
    )
    .await?;
    assert_eq!(nonces(&storage).await?, (Some(7), Some(7)));
    storage.finalize(first.transaction_hash, true, 1, B256::repeat_byte(1), NOW).await?;
    assert_eq!(nonces(&storage).await?, (Some(7), None));

    // Reverted (abandoned) at nonce 9.
    let second = persist(
        &storage,
        settlement(
            plan(&bob, shares(1), &[(&alice, shares(1))]),
            2,
            9,
            &[(&bob, shares(1)), (&alice, shares(1))],
        ),
    )
    .await?;
    storage.abandon(second.transaction_hash, NOW).await?;
    assert_eq!(
        storage.settlement(second.transaction_hash).await?.map(|record| record.status),
        Some(SettlementStatus::Reverted)
    );
    assert_eq!(nonces(&storage).await?, (Some(9), None));

    // A lower unresolved nonce does not lower the answer.
    persist(
        &storage,
        settlement(
            plan(&bob, shares(1), &[(&alice, shares(1))]),
            3,
            8,
            &[(&bob, shares(1)), (&alice, shares(1))],
        ),
    )
    .await?;
    assert_eq!(nonces(&storage).await?, (Some(9), Some(8)));

    // Another operator's view is empty.
    let mut guard = storage.begin(CAROL).await?;
    assert_eq!(guard.max_nonce().await?, None);
    Ok(())
}

/// Migration 0005 on top of rows written by the 0004 schema: the generated commitment
/// columns are backfilled from each record, rows written afterwards (insert and reopen)
/// populate them, and the tombstone table starts empty.
#[tokio::test]
#[ignore = "requires ORDERBOOK_TEST_DATABASE_URL"]
async fn migration_backfills_commitment_columns() -> Result<()> {
    let _lock = LOCK.lock().await;
    let url = database_url();
    let inspect = sqlx::PgPool::connect(&url).await?;
    sqlx::query("DROP SCHEMA IF EXISTS orderbook CASCADE").execute(&inspect).await?;
    sqlx::query("CREATE SCHEMA orderbook").execute(&inspect).await?;
    let legacy = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect_with(PgConnectOptions::from_str(&url)?.options([("search_path", "orderbook")]))
        .await?;
    let mut migrator = sqlx::migrate!("./migrations");
    migrator.migrations = migrator.migrations.iter().filter(|m| m.version < 5).cloned().collect();
    assert_eq!(migrator.migrations.len(), 4);
    migrator.run(&legacy).await?;

    let market = condition(0x5A);
    let position = market.position_id(1);
    // One share is 0xf4240 (odd hex length), three shares 0x2dc6c0.
    let buy = record(signed(ALICE, market, Side::Buy, 1, 1), NOW, None);
    let sell = record(signed(ALICE, market, Side::Sell, 3, 2), NOW, None);
    let timed = record(signed(ALICE, market, Side::Buy, 2, 3), NOW, Some(NOW + 5));
    for order in [&buy, &sell, &timed] {
        sqlx::query("INSERT INTO orders (chain_id, exchange, order_hash, condition_id, status, record) VALUES ($1, $2, $3, $4, 'live', $5)")
            .bind(CHAIN.to_string()).bind(EXCHANGE.as_slice()).bind(order.id.as_slice()).bind(market.0.as_slice())
            .bind(sqlx::types::Json(order)).execute(&legacy).await?;
    }
    // A fill the 0004 service had already settled.
    let settled = U256::from(250_000);
    sqlx::query("UPDATE orders SET settled_amount = $2::text::numeric WHERE order_hash = $1")
        .bind(sell.id.as_slice())
        .bind(settled.to_string())
        .execute(&legacy)
        .await?;
    legacy.close().await;

    // Applies 0005 only; the four recorded migrations must validate unchanged.
    let storage = OrderBookStorage::connect(&url, CHAIN, EXCHANGE, 2).await?;
    let columns = |hash: B256| {
        let inspect = inspect.clone();
        async move {
            let row = sqlx::query(
                "SELECT side, token_id, remaining_at_validation::text AS remaining FROM orderbook.orders WHERE order_hash = $1",
            )
            .bind(hash.as_slice())
            .fetch_one(&inspect)
            .await?;
            anyhow::Ok((
                row.try_get::<String, _>("side")?,
                row.try_get::<Vec<u8>, _>("token_id")?,
                row.try_get::<String, _>("remaining")?,
            ))
        }
    };
    for (order, side) in [(&buy, "buy"), (&sell, "sell"), (&timed, "buy")] {
        assert_eq!(
            columns(order.id).await?,
            (
                side.to_string(),
                order.order.token_id.to_be_bytes::<32>().to_vec(),
                order.remaining_at_validation.to_string()
            ),
            "{side} {}",
            order.order.salt
        );
    }
    assert!(tombstones(&inspect).await?.is_empty());

    // Commitment over the backfilled rows matches the Rust definition.
    assert_eq!(committed(&storage, ALICE, COLLATERAL, None, NOW, true).await?, shares(3));
    assert_eq!(committed(&storage, ALICE, COLLATERAL, None, NOW + 5, true).await?, shares(1));
    assert_eq!(committed(&storage, ALICE, COLLATERAL, None, NOW, false).await?, U256::ZERO);
    assert_eq!(
        committed(&storage, ALICE, POSITIONS, Some(position), NOW, true).await?,
        shares(3) - settled
    );
    let stored = storage.get(sell.id).await?.context("legacy sell missing")?;
    assert_eq!(stored.settled_amount, settled);
    assert_eq!(stored.remaining(), shares(3) - settled);

    // Rows written after the upgrade populate the columns on insert and on reopen.
    let fresh_row = insert(
        &storage,
        record(signed(BOB, market, Side::Sell, 4, 4), NOW, None),
        OrderStatus::Live,
    )
    .await?;
    assert_eq!(
        columns(fresh_row.record.id).await?,
        ("sell".to_string(), position.to_be_bytes::<32>().to_vec(), shares(4).to_string())
    );
    assert_eq!(storage.expire_orders(NOW + 5).await?, 1);
    let mut again = record(signed(ALICE, market, Side::Buy, 2, 3), NOW + 6, Some(NOW + 100));
    again.remaining_at_validation = shares(1);
    let reopened = insert(&storage, again, OrderStatus::Live).await?;
    assert_eq!(reopened.record.id, timed.id);
    assert_eq!(columns(timed.id).await?.2, shares(1).to_string());
    assert_eq!(committed(&storage, ALICE, COLLATERAL, None, NOW + 6, true).await?, shares(2));
    Ok(())
}

/// Migration 0004 on top of rows written by the previous schema: `request_id`, no `nonce`
/// or `condition_id` columns, plans without maker addresses.
#[tokio::test]
#[ignore = "requires ORDERBOOK_TEST_DATABASE_URL"]
async fn migration_backfills_legacy_rows() -> Result<()> {
    let _lock = LOCK.lock().await;
    let url = database_url();
    let inspect = sqlx::PgPool::connect(&url).await?;
    sqlx::query("DROP SCHEMA IF EXISTS orderbook CASCADE").execute(&inspect).await?;
    sqlx::query("CREATE SCHEMA orderbook").execute(&inspect).await?;
    let legacy = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect_with(PgConnectOptions::from_str(&url)?.options([("search_path", "orderbook")]))
        .await?;
    let mut migrator = sqlx::migrate!("./migrations");
    migrator.migrations = migrator.migrations.iter().filter(|m| m.version < 4).cloned().collect();
    assert_eq!(migrator.migrations.len(), 3);
    migrator.run(&legacy).await?;

    let market = condition(0x55);
    let maker = signed(ALICE, market, Side::Buy, 1, 1);
    let taker = signed(BOB, market, Side::Sell, 1, 2);
    let maker_id = maker.signing_hash(CHAIN, EXCHANGE);
    let taker_order = taker.projection(CHAIN, EXCHANGE);
    let old_order = serde_json::json!({
        "id": maker_id,
        "condition": market,
        "order": maker,
        "validation_block": B256::repeat_byte(0xB1),
        "remaining_at_validation": maker.maker_amount,
    });
    sqlx::query("INSERT INTO orders (chain_id, exchange, order_hash, condition_id, record) VALUES ($1, $2, $3, $4, $5)")
        .bind(CHAIN.to_string()).bind(EXCHANGE.as_slice()).bind(maker_id.as_slice()).bind(market.0.as_slice())
        .bind(sqlx::types::Json(&old_order)).execute(&legacy).await?;
    let raw = Bytes::from(vec![0x77; 40]);
    let hash = keccak256(&raw);
    let old_settlement = serde_json::json!({
        "request_id": B256::repeat_byte(0x1D),
        "transaction_hash": hash,
        "operator": OPERATOR,
        "nonce": 7,
        "plan": {
            "taker": { "order": taker_order, "remaining": taker.maker_amount },
            "makers": [{
                "order_id": maker_id,
                "kind": "complementary",
                "maker_fill_amount": maker.maker_amount,
                "maker_fee_amount": U256::ZERO,
            }],
            "taker_fill_amount": taker.maker_amount,
            "taker_receive_amount": maker.maker_amount,
            "taker_fee_amount": U256::ZERO,
        },
        "status": "pending",
        "receipt": null,
    });
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO settlements (chain_id, exchange, operator, request_id, transaction_hash, taker_order_hash, status, record, raw_transaction) \
         VALUES ($1, $2, $3, $4, $5, $6, 'pending', $7, $8) RETURNING sequence",
    )
    .bind(CHAIN.to_string()).bind(EXCHANGE.as_slice()).bind(OPERATOR.as_slice()).bind(B256::repeat_byte(0x1D).as_slice())
    .bind(hash.as_slice()).bind(taker_order.id.as_slice()).bind(sqlx::types::Json(&old_settlement)).bind(raw.as_ref())
    .fetch_one(&legacy).await?;
    sqlx::query("INSERT INTO settlement_order_reservations (settlement_id, order_hash, amount) VALUES ($1, $2, $3::text::numeric)")
        .bind(id).bind(maker_id.as_slice()).bind(maker.maker_amount.to_string()).execute(&legacy).await?;
    legacy.close().await;

    // Applies 0004 only; the three recorded migrations must validate unchanged.
    let storage = OrderBookStorage::connect(&url, CHAIN, EXCHANGE, 2).await?;
    let row = sqlx::query(
        "SELECT nonce, condition_id, status FROM orderbook.settlements WHERE sequence = $1",
    )
    .bind(id)
    .fetch_one(&inspect)
    .await?;
    assert_eq!(row.try_get::<i64, _>("nonce")?, 7);
    assert_eq!(row.try_get::<Vec<u8>, _>("condition_id")?, market.0.to_vec());
    let parties: Vec<(Vec<u8>, Vec<u8>)> = sqlx::query_as(
        "SELECT order_hash, account FROM orderbook.settlement_parties WHERE settlement_id = $1",
    )
    .bind(id)
    .fetch_all(&inspect)
    .await?;
    assert_eq!(parties, vec![(taker_order.id.to_vec(), BOB.to_vec())]);
    let order_row =
        sqlx::query("SELECT status, maker, expiration FROM orderbook.orders WHERE order_hash = $1")
            .bind(maker_id.as_slice())
            .fetch_one(&inspect)
            .await?;
    assert_eq!(order_row.try_get::<String, _>("status")?, "live");
    assert_eq!(order_row.try_get::<Vec<u8>, _>("maker")?, ALICE.to_vec());
    assert_eq!(order_row.try_get::<Option<i64>, _>("expiration")?, None);
    let columns: Vec<String> = sqlx::query_scalar(
        "SELECT column_name::text FROM information_schema.columns WHERE table_schema = 'orderbook' AND table_name = 'settlements' AND column_name = 'request_id'",
    )
    .fetch_all(&inspect).await?;
    assert!(columns.is_empty());

    let stored = storage.get(maker_id).await?.context("legacy order missing")?;
    assert_eq!(stored.status, OrderStatus::Live);
    assert_eq!(stored.record.order_type, OrderType::Gtc);
    assert_eq!(stored.record.received_at, 0);
    assert_eq!(stored.record.expiration, None);
    assert_eq!(stored.pending_amount, maker.maker_amount);
    assert_eq!(stored.remaining(), U256::ZERO);
    // 0005's generated columns derive from the pre-lifecycle record too. The legacy
    // reservation pins the whole order, and legacy settlements hold no asset reservations.
    let commitment = sqlx::query(
        "SELECT side, remaining_at_validation::text AS remaining FROM orderbook.orders WHERE order_hash = $1",
    )
    .bind(maker_id.as_slice())
    .fetch_one(&inspect)
    .await?;
    assert_eq!(commitment.try_get::<String, _>("side")?, "buy");
    assert_eq!(commitment.try_get::<String, _>("remaining")?, maker.maker_amount.to_string());
    assert_eq!(committed(&storage, ALICE, COLLATERAL, None, NOW, true).await?, U256::ZERO);
    assert!(!tombstoned(&storage, maker_id, ALICE).await?);
    let record = storage.settlement(hash).await?.context("legacy settlement missing")?;
    assert_eq!(record.sequence, id);
    assert_eq!(record.status, SettlementStatus::Pending);
    assert_eq!(record.nonce, 7);
    assert_eq!(record.committed_at, 0);
    assert_eq!(record.mined, None);
    assert_eq!(record.plan.makers[0].maker, Address::ZERO);
    assert_eq!(record.raw_transaction, raw);
    assert_eq!(storage.unresolved_settlements().await?.len(), 1);
    // 0008: connect backfilled the legacy row's trade id from its record.
    assert_eq!(trade_id_column(&inspect, id).await?, Some(record.trade_id().to_vec()));
    assert_eq!(by_trade_id(&storage, record.trade_id()).await?, vec![id]);
    {
        let mut guard = storage.begin(OPERATOR).await?;
        assert_eq!(guard.max_unresolved_nonce().await?, Some(7));
    }

    // The new sequence continues after the legacy rows and legacy settlements finalize.
    let next = insert(&storage, record_for(&taker), OrderStatus::Live).await?;
    assert!(next.sequence > id);
    let confirmed = storage.finalize(hash, true, 3, B256::repeat_byte(3), NOW).await?;
    assert_eq!(confirmed.status, SettlementStatus::Confirmed);
    let settled = storage.get(maker_id).await?.context("legacy order missing")?;
    assert_eq!(settled.settled_amount, maker.maker_amount);
    assert_eq!(settled.pending_amount, U256::ZERO);
    assert_eq!(settled.status, OrderStatus::Matched);
    Ok(())
}

fn record_for(order: &SignedOrder) -> OrderRecord {
    record(order.clone(), NOW, None)
}

/// A backstop permit is recorded `issued` with every signed field intact, is the trader's
/// outstanding permit on its pool, is listed oldest first for recovery, and leaves `issued`
/// exactly once: a resolved permit ignores later transitions, and only `consumed` or
/// `expired` are valid targets.
#[tokio::test]
#[ignore = "requires ORDERBOOK_TEST_DATABASE_URL"]
async fn backstop_permits_follow_issued_consumed_expired_lifecycle() -> Result<()> {
    let (_lock, storage, _inspect) = fresh().await?;
    let order_a = B256::repeat_byte(0xA0);
    let order_b = B256::repeat_byte(0xB0);
    assert_eq!(storage.permit_counts().await?, PermitCounts::default());
    assert!(storage.issued_permits(10).await?.is_empty());
    assert_eq!(outstanding(&storage, POOL, ALICE).await?, None);

    // Recorded as issued, every field as signed; outstanding only for its pool and trader.
    let alice0 = permit(ALICE, 0, order_a, 1);
    issue(&storage, &alice0, NOW).await?;
    let expected = issued(&alice0, NOW);
    assert_eq!(outstanding(&storage, POOL, ALICE).await?.as_ref(), Some(&expected));
    assert_eq!(outstanding(&storage, POOL, BOB).await?, None);
    assert_eq!(outstanding(&storage, Address::repeat_byte(0x72), ALICE).await?, None);
    assert_eq!(storage.permits_for_order(order_a).await?, vec![expected.clone()]);
    assert_eq!(storage.permit_counts().await?, PermitCounts { issued: 1, consumed: 0, expired: 0 });

    // Oldest first for the recovery pass; a second issued permit for the same trader (the
    // book prevents this, storage does not) never hides the older one.
    let bob5 = permit(BOB, 5, order_b, 2);
    issue(&storage, &bob5, NOW + 1).await?;
    let alice1 = permit(ALICE, 1, order_a, 3);
    issue(&storage, &alice1, NOW + 2).await?;
    assert_eq!(
        permits(&storage.issued_permits(10).await?),
        vec![
            (ALICE, 0, PermitStatus::Issued),
            (BOB, 5, PermitStatus::Issued),
            (ALICE, 1, PermitStatus::Issued)
        ]
    );
    assert_eq!(storage.issued_permits(2).await?.len(), 2);
    assert_eq!(
        outstanding(&storage, POOL, ALICE).await?.map(|record| record.nonce),
        Some(U256::ZERO)
    );
    assert_eq!(storage.permit_counts().await?, PermitCounts { issued: 3, consumed: 0, expired: 0 });

    // Consumed: one row changes, once. Later transitions are no-ops.
    assert!(
        storage.resolve_permit(POOL, ALICE, U256::ZERO, PermitStatus::Consumed, NOW + 10).await?
    );
    let consumed = storage.permits_for_order(order_a).await?;
    assert_eq!(consumed[0].status, PermitStatus::Consumed);
    assert_eq!(consumed[0].resolved_at, Some(NOW + 10));
    assert_eq!(consumed[0].authorization, alice0.authorization);
    assert_eq!(
        outstanding(&storage, POOL, ALICE).await?.map(|record| record.nonce),
        Some(U256::ONE)
    );
    assert!(
        !storage.resolve_permit(POOL, ALICE, U256::ZERO, PermitStatus::Consumed, NOW + 11).await?
    );
    assert!(
        !storage.resolve_permit(POOL, ALICE, U256::ZERO, PermitStatus::Expired, NOW + 12).await?
    );
    assert_eq!(storage.permits_for_order(order_a).await?[0].resolved_at, Some(NOW + 10));

    // Expired; unknown permits and other pools change nothing; `issued` is not a target.
    assert!(
        storage.resolve_permit(POOL, BOB, U256::from(5), PermitStatus::Expired, NOW + 20).await?
    );
    assert!(
        !storage.resolve_permit(POOL, CAROL, U256::ZERO, PermitStatus::Expired, NOW + 20).await?
    );
    assert!(
        !storage
            .resolve_permit(
                Address::repeat_byte(0x72),
                ALICE,
                U256::ONE,
                PermitStatus::Expired,
                NOW + 20
            )
            .await?
    );
    assert!(matches!(
        conflict(
            storage.resolve_permit(POOL, ALICE, U256::ONE, PermitStatus::Issued, NOW + 20).await
        ),
        SettlementConflict::Internal(_)
    ));
    assert_eq!(storage.permit_counts().await?, PermitCounts { issued: 1, consumed: 1, expired: 1 });
    assert_eq!(permits(&storage.issued_permits(10).await?), vec![(ALICE, 1, PermitStatus::Issued)]);
    assert_eq!(
        permits(&storage.permits_for_order(order_a).await?),
        vec![(ALICE, 0, PermitStatus::Consumed), (ALICE, 1, PermitStatus::Issued)]
    );
    assert_eq!(
        permits(&storage.permits_for_order(order_b).await?),
        vec![(BOB, 5, PermitStatus::Expired)]
    );
    assert!(storage.permits_for_order(B256::ZERO).await?.is_empty());

    // An expired permit never consumed its nonce, so the trader's next permit is signed under
    // the same nonce and supersedes the row; consumed and issued rows still conflict.
    let order_c = B256::repeat_byte(0xC0);
    let bob5_again = permit(BOB, 5, order_c, 4);
    issue(&storage, &bob5_again, NOW + 30).await?;
    assert_eq!(
        outstanding(&storage, POOL, BOB).await?.as_ref(),
        Some(&issued(&bob5_again, NOW + 30))
    );
    assert!(storage.permits_for_order(order_b).await?.is_empty());
    assert_eq!(storage.permit_counts().await?, PermitCounts { issued: 2, consumed: 1, expired: 0 });
    assert!(matches!(
        issue(&storage, &permit(ALICE, 0, order_c, 5), NOW + 30).await,
        Err(StorageError::PermitConflict)
    ));
    assert!(matches!(
        issue(&storage, &permit(ALICE, 1, order_c, 6), NOW + 30).await,
        Err(StorageError::PermitConflict)
    ));
    assert_eq!(storage.permit_counts().await?, PermitCounts { issued: 2, consumed: 1, expired: 0 });
    Ok(())
}

/// The `(chain, pool, trader, nonce)` key is the nonce reservation: a second insert is a
/// conflict that leaves the first row and the guard's transaction intact, an uncommitted
/// guard records nothing, and another chain's storage sees none of it.
#[tokio::test]
#[ignore = "requires ORDERBOOK_TEST_DATABASE_URL"]
async fn backstop_permit_nonce_is_reserved_once_per_chain() -> Result<()> {
    let (_lock, storage, inspect) = fresh().await?;
    let market = condition(0xCC);
    let order_a = B256::repeat_byte(0xA0);
    let alice0 = permit(ALICE, 0, order_a, 1);
    issue(&storage, &alice0, NOW).await?;

    // Dropped without commit: nothing recorded.
    {
        let mut guard = storage.begin(OPERATOR).await?;
        guard.insert_permit(&permit(BOB, 0, order_a, 2), NOW).await?;
    }
    assert_eq!(outstanding(&storage, POOL, BOB).await?, None);

    // Conflict inside a guard, then unrelated writes in the same transaction still commit.
    let mut guard = storage.begin(OPERATOR).await?;
    let duplicate = permit(ALICE, 0, B256::repeat_byte(0xDD), 9);
    assert!(matches!(
        guard.insert_permit(&duplicate, NOW + 1).await,
        Err(StorageError::PermitConflict)
    ));
    let taker = guard
        .insert_order(
            record(signed(ALICE, market, Side::Buy, 1, 1), NOW, None),
            OrderStatus::Live,
            10,
        )
        .await?;
    guard.insert_permit(&permit(ALICE, 1, taker.record.id, 3), NOW + 1).await?;
    guard.commit().await?;
    assert_eq!(get(&storage, &taker).await?.status, OrderStatus::Live);
    assert_eq!(storage.permits_for_order(order_a).await?, vec![issued(&alice0, NOW)]);
    assert!(storage.permits_for_order(B256::repeat_byte(0xDD)).await?.is_empty());
    assert_eq!(
        permits(&storage.permits_for_order(taker.record.id).await?),
        vec![(ALICE, 1, PermitStatus::Issued)]
    );
    assert_eq!(storage.permit_counts().await?, PermitCounts { issued: 2, consumed: 0, expired: 0 });
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM orderbook.backstop_permits")
        .fetch_one(&inspect)
        .await?;
    assert_eq!(rows, 2);

    // Scoped by chain: the same pool, trader, and nonce is free on another chain.
    let elsewhere = OrderBookStorage::connect(&database_url(), CHAIN + 1, EXCHANGE, 2).await?;
    assert_eq!(elsewhere.permit_counts().await?, PermitCounts::default());
    assert_eq!(elsewhere.outstanding_permit(POOL, ALICE).await?, None);
    issue(&elsewhere, &alice0, NOW + 5).await?;
    assert_eq!(
        elsewhere.permit_counts().await?,
        PermitCounts { issued: 1, consumed: 0, expired: 0 }
    );
    assert_eq!(storage.permit_counts().await?, PermitCounts { issued: 2, consumed: 0, expired: 0 });
    assert!(!elsewhere.resolve_permit(POOL, ALICE, U256::ONE, PermitStatus::Expired, NOW).await?);
    assert!(storage.resolve_permit(POOL, ALICE, U256::ONE, PermitStatus::Expired, NOW).await?);
    assert_eq!(
        elsewhere.outstanding_permit(POOL, ALICE).await?.map(|record| record.recorded_at),
        Some(NOW + 5)
    );
    Ok(())
}

/// Migration 0006 on top of a 0005 database: the permit table arrives empty, the existing
/// order rows are untouched, and permits can be recorded for them afterwards.
#[tokio::test]
#[ignore = "requires ORDERBOOK_TEST_DATABASE_URL"]
async fn migration_adds_empty_permit_table() -> Result<()> {
    let _lock = LOCK.lock().await;
    let url = database_url();
    let inspect = sqlx::PgPool::connect(&url).await?;
    sqlx::query("DROP SCHEMA IF EXISTS orderbook CASCADE").execute(&inspect).await?;
    sqlx::query("CREATE SCHEMA orderbook").execute(&inspect).await?;
    let legacy = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect_with(PgConnectOptions::from_str(&url)?.options([("search_path", "orderbook")]))
        .await?;
    let mut migrator = sqlx::migrate!("./migrations");
    migrator.migrations = migrator.migrations.iter().filter(|m| m.version < 6).cloned().collect();
    assert_eq!(migrator.migrations.len(), 5);
    migrator.run(&legacy).await?;
    let market = condition(0x6A);
    let order = record(signed(ALICE, market, Side::Buy, 1, 1), NOW, None);
    sqlx::query("INSERT INTO orders (chain_id, exchange, order_hash, condition_id, status, record) VALUES ($1, $2, $3, $4, 'live', $5)")
        .bind(CHAIN.to_string()).bind(EXCHANGE.as_slice()).bind(order.id.as_slice()).bind(market.0.as_slice())
        .bind(sqlx::types::Json(&order)).execute(&legacy).await?;
    legacy.close().await;

    // Applies 0006 only; the five recorded migrations must validate unchanged.
    let storage = OrderBookStorage::connect(&url, CHAIN, EXCHANGE, 2).await?;
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT table_name::text FROM information_schema.tables WHERE table_schema = 'orderbook' AND table_name = 'backstop_permits'",
    )
    .fetch_all(&inspect)
    .await?;
    assert_eq!(tables, vec!["backstop_permits".to_string()]);
    assert_eq!(storage.permit_counts().await?, PermitCounts::default());
    assert!(storage.issued_permits(10).await?.is_empty());
    let stored = storage.get(order.id).await?.context("legacy order missing")?;
    assert_eq!(stored.status, OrderStatus::Live);
    assert_eq!(stored.remaining(), shares(1));
    issue(&storage, &permit(ALICE, 0, order.id, 1), NOW + 1).await?;
    assert_eq!(
        permits(&storage.permits_for_order(order.id).await?),
        vec![(ALICE, 0, PermitStatus::Issued)]
    );
    Ok(())
}

/// Migration 0007 on top of a 0006 database: existing orders read as having no slack, so
/// their `remaining` is unchanged, and new settlements record slack beside their amount.
#[tokio::test]
#[ignore = "requires ORDERBOOK_TEST_DATABASE_URL"]
async fn migration_adds_zero_slack_to_existing_rows() -> Result<()> {
    let _lock = LOCK.lock().await;
    let url = database_url();
    let inspect = sqlx::PgPool::connect(&url).await?;
    sqlx::query("DROP SCHEMA IF EXISTS orderbook CASCADE").execute(&inspect).await?;
    sqlx::query("CREATE SCHEMA orderbook").execute(&inspect).await?;
    let legacy = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect_with(PgConnectOptions::from_str(&url)?.options([("search_path", "orderbook")]))
        .await?;
    let mut migrator = sqlx::migrate!("./migrations");
    migrator.migrations = migrator.migrations.iter().filter(|m| m.version < 7).cloned().collect();
    assert_eq!(migrator.migrations.len(), 6);
    migrator.run(&legacy).await?;
    let market = condition(0x7A);
    let order = record(signed(ALICE, market, Side::Buy, 2, 1), NOW, None);
    sqlx::query("INSERT INTO orders (chain_id, exchange, order_hash, condition_id, status, record, settled_amount) VALUES ($1, $2, $3, $4, 'live', $5, $6::text::numeric)")
        .bind(CHAIN.to_string()).bind(EXCHANGE.as_slice()).bind(order.id.as_slice()).bind(market.0.as_slice())
        .bind(sqlx::types::Json(&order)).bind(shares(1).to_string()).execute(&legacy).await?;
    legacy.close().await;

    // Applies 0007 only; the six recorded migrations must validate unchanged.
    let storage = OrderBookStorage::connect(&url, CHAIN, EXCHANGE, 2).await?;
    let columns: Vec<String> = sqlx::query_scalar(
        "SELECT table_name::text || '.' || column_name::text FROM information_schema.columns \
         WHERE table_schema = 'orderbook' AND column_name IN ('slack', 'slack_amount') \
         ORDER BY 1",
    )
    .fetch_all(&inspect)
    .await?;
    assert_eq!(
        columns,
        vec!["orders.slack_amount".to_string(), "settlement_order_reservations.slack".to_string()]
    );
    let stored = storage.get(order.id).await?.context("legacy order missing")?;
    assert_eq!((stored.settled_amount, stored.slack_amount), (shares(1), U256::ZERO));
    assert_eq!((stored.pending_amount, stored.pending_slack), (U256::ZERO, U256::ZERO));
    assert_eq!(stored.remaining(), shares(1));
    assert_eq!(committed(&storage, ALICE, COLLATERAL, None, NOW, true).await?, shares(1));
    Ok(())
}
