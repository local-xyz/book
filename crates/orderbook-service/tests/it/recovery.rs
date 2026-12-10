//! Recovery worker tests against real storage and a scripted chain.
//!
//! The chain port lets every transition of the worker run without Anvil: receipts, nonce
//! ownership, and send outcomes are scripted per pass, and the durable result is read back
//! from PostgreSQL. Tests share the `orderbook` schema of the database named by
//! `ORDERBOOK_TEST_DATABASE_URL` and serialize on a process-wide lock, like `storage.rs`.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use alloy::{
    consensus::{SignableTransaction, TxEip1559, TxEnvelope},
    eips::Encodable2718,
    network::TxSignerSync,
    providers::{Provider as _, ProviderBuilder},
    signers::local::PrivateKeySigner,
    transports::TransportError,
};
use alloy_primitives::{Address, B256, Bytes, FixedBytes, U256, keccak256};
use anyhow::Result;
use async_trait::async_trait;
use book_service::{
    AdmissionConfig, BackstopError, BookService, CancelError, CancelRequest, Config, Dependencies,
    QuoteService, SettlementConfig,
    backstop::Permit,
    chain::{
        Chain, FinalizedBlock, PermitDigests, PermitEvidence, PoolQuote, PoolReads, PoolState,
        PoolStatus, PoolTrade,
    },
    exchange::{Exchange, PreparedMatch},
    operator::{
        Estimate, FinalizedOutcome, MinedOutcome, NonceOwner, Operator, OperatorError,
        ReceiptStatus, SignedSubmission,
    },
    storage::{
        AssetReservation, NewEnvelope, NewSettlement, OrderBookStorage, OrderRecord,
        OrderReservation, PermitRecord, SettlementConflict, SettlementFees, SettlementRecord,
        SettlementStatus, StorageError, StoredOrder,
    },
    types::rpc::{Contracts, OrderStatus, OrderType},
};
use book_types::{
    ConditionId, MakerFill, MatchKind, Plan, RestingOrder, Side, SignatureType, SignedOrder,
};

use crate::storage::LOCK;

const CHAIN: u64 = 31337;
const EXCHANGE: Address = Address::repeat_byte(0xEE);
const COLLATERAL: Address = Address::repeat_byte(0xC0);
const POSITIONS: Address = Address::repeat_byte(0x90);
const SHARE: u64 = 1_000_000;
/// Fee cap wide enough for every bump in these tests.
const FEE_CAP: u128 = 1_000_000_000_000;

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).expect("clock").as_secs()
}

fn database_url() -> String {
    std::env::var("ORDERBOOK_TEST_DATABASE_URL")
        .expect("ORDERBOOK_TEST_DATABASE_URL names a disposable PostgreSQL database")
}

fn operator_signer() -> PrivateKeySigner {
    PrivateKeySigner::from_bytes(&B256::from(U256::from(0x0A0Au64))).expect("operator key")
}

/// Settlement recovery settings under test: a short stuck threshold, three receipt misses,
/// and a two second pass deadline so a per-settlement timeout is half a second.
fn settlement_config() -> SettlementConfig {
    SettlementConfig {
        poll_interval: Duration::from_millis(100),
        max_unmined: 4,
        stuck_after: Duration::from_secs(30),
        max_fee_bumps: 8,
        max_fee_per_gas: FEE_CAP,
        max_receipt_misses: 3,
        ..SettlementConfig::new("/dev/null".into())
    }
}

/// A market stack around [`EXCHANGE`]; never checked on chain here.
fn contracts() -> Contracts {
    Contracts {
        binary_module: Address::repeat_byte(0xB1),
        collateral_offramp: Address::repeat_byte(0x0F),
        collateral_onramp: Address::repeat_byte(0x0E),
        collateral_token: Address::repeat_byte(0xC0),
        combinatorial_module: Address::repeat_byte(0xC1),
        exchange: EXCHANGE,
        neg_risk_module: Address::repeat_byte(0xB2),
        position_manager: Address::repeat_byte(0xA1),
        router: Address::repeat_byte(0x0D),
    }
}

fn config() -> Config {
    Config {
        max_concurrent_reads: 2,
        ..Config::new(AdmissionConfig {
            settlement: settlement_config(),
            database_url: database_url(),
            // Never contacted: the Exchange adapter is only consulted by admission and blame.
            rpc_url: "http://127.0.0.1:9/".parse().expect("url"),
            chain_id: CHAIN,
            exchange: EXCHANGE,
            contracts: contracts(),
            max_concurrent_requests: 2,
            request_timeout: Duration::from_secs(2),
            pool_size: None,
        })
    }
}

/// A chain whose answers are scripted. Receipts are keyed by envelope hash; a hash with
/// no entry is `Unknown`. Hashes in `hanging` never answer, to exercise the per-settlement
/// deadline. Every broadcast is recorded.
#[derive(Debug)]
struct FakeChain {
    receipts: Mutex<HashMap<B256, ReceiptStatus>>,
    hanging: Mutex<Vec<B256>>,
    nonce_owner: Mutex<NonceOwner>,
    broadcasts: Mutex<Vec<B256>>,
}

impl FakeChain {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            receipts: Mutex::default(),
            hanging: Mutex::default(),
            nonce_owner: Mutex::new(NonceOwner::Free),
            broadcasts: Mutex::default(),
        })
    }

    fn set_receipt(&self, hash: B256, status: ReceiptStatus) {
        self.receipts.lock().expect("receipts").insert(hash, status);
    }

    fn clear_receipts(&self) {
        self.receipts.lock().expect("receipts").clear();
    }

    fn set_nonce_owner(&self, owner: NonceOwner) {
        *self.nonce_owner.lock().expect("nonce owner") = owner;
    }

    fn hang(&self, hash: B256) {
        self.hanging.lock().expect("hanging").push(hash);
    }

    fn broadcasts(&self) -> Vec<B256> {
        self.broadcasts.lock().expect("broadcasts").clone()
    }
}

#[async_trait]
impl Chain for FakeChain {
    async fn latest_block_hash(&self) -> Result<B256, TransportError> {
        Ok(B256::repeat_byte(0x11))
    }

    async fn finalized_block(&self) -> Result<Option<FinalizedBlock>, TransportError> {
        Ok(None)
    }

    async fn pending_nonce(&self, _account: Address) -> Result<u64, TransportError> {
        Ok(0)
    }

    async fn estimate(&self, _prepared: &PreparedMatch) -> Result<Estimate, OperatorError> {
        Ok(estimate())
    }

    async fn estimate_bump(&self, _record: &SettlementRecord) -> Result<Estimate, OperatorError> {
        Ok(estimate())
    }

    async fn broadcast(&self, submission: &SignedSubmission) -> Result<(), OperatorError> {
        self.broadcasts.lock().expect("broadcasts").push(submission.hash);
        Ok(())
    }

    async fn receipt_status(&self, hash: B256) -> Result<ReceiptStatus, OperatorError> {
        if self.hanging.lock().expect("hanging").contains(&hash) {
            std::future::pending::<()>().await;
        }
        Ok(self
            .receipts
            .lock()
            .expect("receipts")
            .get(&hash)
            .copied()
            .unwrap_or(ReceiptStatus::Unknown))
    }

    async fn nonce_owner(
        &self,
        _nonce: u64,
        _hashes: &[B256],
    ) -> Result<NonceOwner, OperatorError> {
        Ok(*self.nonce_owner.lock().expect("nonce owner"))
    }

    async fn verify_cancel(
        &self,
        _request: &CancelRequest<'_>,
        _block: B256,
    ) -> Result<(), CancelError> {
        Ok(())
    }

    async fn permit_evidence(
        &self,
        _policy: Address,
        _permit: &PermitRecord,
        _block: B256,
    ) -> Result<PermitEvidence, BackstopError> {
        Ok(PermitEvidence { nonce: U256::ZERO, generation: U256::ZERO, policy_epoch: U256::ZERO })
    }

    // The pool reads are not scripted here: these rigs run without a backstop.

    async fn has_code(&self, _address: Address, _block: B256) -> Result<bool, TransportError> {
        Err(TransportError::local_usage_str("no backstop in the recovery rig"))
    }

    async fn pool_reads(
        &self,
        _policy: Address,
        _pool: Address,
        _block: B256,
    ) -> Result<Option<PoolReads>, BackstopError> {
        Err(TransportError::local_usage_str("no backstop in the recovery rig").into())
    }

    async fn pool_quote(
        &self,
        _policy: Address,
        _pool: Address,
        _trade: &PoolTrade,
        _block: B256,
    ) -> Result<PoolQuote, BackstopError> {
        Err(TransportError::local_usage_str("no backstop in the recovery rig").into())
    }

    async fn permit_digests(
        &self,
        _policy: Address,
        _pool: Address,
        _permit: &Permit,
        _block: B256,
    ) -> Result<PermitDigests, BackstopError> {
        Err(TransportError::local_usage_str("no backstop in the recovery rig").into())
    }

    async fn pool_state(&self, _pool: Address, _block: B256) -> Result<PoolState, BackstopError> {
        Err(TransportError::local_usage_str("no backstop in the recovery rig").into())
    }

    async fn collateral_balance(
        &self,
        _token: Address,
        _account: Address,
        _block: B256,
    ) -> Result<U256, alloy::contract::Error> {
        Err(TransportError::local_usage_str("no collateral in the recovery rig").into())
    }

    async fn pool_status(
        &self,
        _pool: Address,
        _block: B256,
    ) -> Result<PoolStatus, alloy::contract::Error> {
        Err(TransportError::local_usage_str("no backstop in the recovery rig").into())
    }
}

fn estimate() -> Estimate {
    Estimate {
        gas_limit: 300_000,
        max_fee_per_gas: 20_000_000_000,
        max_priority_fee_per_gas: 1_000_000_000,
    }
}

/// A test rig: fresh storage, a fake chain, and a service assembled over them.
struct Rig {
    _lock: tokio::sync::MutexGuard<'static, ()>,
    storage: OrderBookStorage,
    chain: Arc<FakeChain>,
    book: BookService,
    operator: Address,
}

impl Rig {
    /// Drop the schema, migrate from scratch, and assemble a service over a fake chain.
    async fn new() -> Result<Self> {
        let lock = LOCK.lock().await;
        let url = database_url();
        let admin = sqlx::PgPool::connect(&url).await?;
        sqlx::query("DROP SCHEMA IF EXISTS orderbook CASCADE").execute(&admin).await?;
        admin.close().await;
        let config = config();
        let storage = OrderBookStorage::connect(&url, CHAIN, EXCHANGE, config.pool_size())
            .await?
            .with_max_unmined(config.admission.settlement.max_unmined);
        let chain = FakeChain::new();
        let signer = operator_signer();
        let operator = Operator::new(signer.clone(), CHAIN, EXCHANGE);
        let provider =
            ProviderBuilder::new().connect_http(config.admission.rpc_url.clone()).erased();
        let quotes = QuoteService::new(&config)?;
        let book = BookService::new(
            &config,
            Dependencies {
                storage: storage.clone(),
                exchange: Exchange::new(EXCHANGE, provider),
                chain: chain.clone(),
                operator,
                backstop: None,
                quotes,
            },
        );
        Ok(Self { _lock: lock, storage, chain, book, operator: signer.address() })
    }

    /// Insert a live taker and maker in `condition` and commit a settlement between them at
    /// `nonce`, signed by the operator and committed `age` seconds ago.
    async fn settle(&self, condition: u8, nonce: u64, age: u64) -> Result<SettlementRecord> {
        let condition = ConditionId(FixedBytes::repeat_byte(condition));
        let taker = self
            .insert(signed(Address::repeat_byte(0xA1), condition, Side::Buy, 1, nonce * 2 + 1))
            .await?;
        let maker = self
            .insert(signed(Address::repeat_byte(0xB0), condition, Side::Sell, 1, nonce * 2 + 2))
            .await?;
        let plan = Plan {
            taker: projection(&taker),
            makers: vec![MakerFill {
                order_id: maker.record.id,
                maker: maker.record.order.maker,
                kind: MatchKind::Complementary,
                maker_fill_amount: shares(1),
                maker_fee_amount: U256::ZERO,
            }],
            taker_fill_amount: shares(1),
            taker_receive_amount: shares(1),
            taker_fee_amount: U256::ZERO,
        };
        let raw_transaction = sign_envelope(nonce, SettlementFees::default());
        let input = NewSettlement {
            plan,
            transaction_hash: keccak256(&raw_transaction),
            raw_transaction,
            nonce,
            committed_at: now() - age,
            orders: [&taker, &maker]
                .iter()
                .map(|order| OrderReservation {
                    order_id: order.record.id,
                    amount: shares(1),
                    slack: U256::ZERO,
                    available: order.record.order.maker_amount,
                })
                .collect(),
            assets: [&taker, &maker]
                .iter()
                .map(|order| AssetReservation {
                    owner: order.record.order.maker,
                    token: match order.record.order.side {
                        Side::Buy => COLLATERAL,
                        Side::Sell => POSITIONS,
                    },
                    token_id: match order.record.order.side {
                        Side::Buy => None,
                        Side::Sell => Some(order.record.order.token_id),
                    },
                    amount: shares(1),
                    available: U256::from(u64::MAX),
                })
                .collect(),
        };
        let mut guard = self.storage.begin(self.operator).await?;
        let record = guard.persist_settlement(input).await?;
        guard.commit().await?;
        Ok(record)
    }

    async fn insert(&self, order: SignedOrder) -> Result<StoredOrder> {
        let record = OrderRecord {
            id: order.signing_hash(CHAIN, EXCHANGE),
            condition: ConditionId::from_position(order.token_id),
            remaining_at_validation: order.maker_amount,
            order,
            validation_block: B256::repeat_byte(0xB1),
            order_type: OrderType::Gtc,
            received_at: now() - 60,
            expiration: None,
        };
        let mut guard = self.storage.begin(self.operator).await?;
        let stored = guard.insert_order(record, OrderStatus::Live, 100).await?;
        guard.commit().await?;
        Ok(stored)
    }

    async fn current(&self, hash: B256) -> Result<SettlementRecord> {
        Ok(self.storage.settlement(hash).await?.expect("settlement exists"))
    }
}

/// Sign the operator's EIP-1559 call to the Exchange at `nonce` with `fees`; zero fees sign
/// as zero, which is what a bump must outbid.
fn sign_envelope(nonce: u64, fees: SettlementFees) -> Bytes {
    let mut transaction = TxEip1559 {
        chain_id: CHAIN,
        nonce,
        gas_limit: fees.gas_limit.max(21_000),
        max_fee_per_gas: fees.max_fee_per_gas,
        max_priority_fee_per_gas: fees.max_priority_fee_per_gas,
        to: EXCHANGE.into(),
        value: U256::ZERO,
        input: Bytes::from_static(&[0xAB; 4]),
        ..Default::default()
    };
    let signature = operator_signer().sign_transaction_sync(&mut transaction).expect("sign");
    TxEnvelope::Eip1559(transaction.into_signed(signature)).encoded_2718().into()
}

fn signed(
    maker: Address,
    condition: ConditionId,
    side: Side,
    shares_: u64,
    salt: u64,
) -> SignedOrder {
    SignedOrder {
        salt: U256::from(salt),
        maker,
        signer: maker,
        token_id: condition.position_id(1),
        maker_amount: shares(shares_),
        taker_amount: shares(shares_),
        side,
        signature_type: SignatureType::Eoa,
        timestamp: U256::from(now()),
        metadata: B256::ZERO,
        builder: B256::ZERO,
        signature: Bytes::from_static(&[1; 65]),
    }
}

fn projection(order: &StoredOrder) -> RestingOrder {
    RestingOrder {
        order: order.record.order.projection(CHAIN, EXCHANGE),
        remaining: order.remaining(),
    }
}

fn shares(count: u64) -> U256 {
    U256::from(count * SHARE)
}

fn mined(block_number: u64) -> ReceiptStatus {
    ReceiptStatus::Mined(MinedOutcome {
        success: true,
        block_number,
        block_hash: B256::repeat_byte(0xB2),
    })
}

/// A `mined` settlement whose receipt stops being visible is counted for
/// `max_receipt_misses` passes before it returns to unmined and is resent once.
#[tokio::test]
#[ignore = "requires ORDERBOOK_TEST_DATABASE_URL"]
async fn missing_receipt_is_counted_before_a_mined_settlement_is_resent() -> Result<()> {
    let rig = Rig::new().await?;
    let record = rig.settle(0x01, 0, 5).await?;
    let hash = record.transaction_hash;

    rig.chain.set_receipt(hash, mined(10));
    rig.book.recover_once().await;
    let after = rig.current(hash).await?;
    assert_eq!((after.status, after.receipt_misses), (SettlementStatus::Mined, 0));
    assert!(rig.chain.broadcasts().is_empty(), "a mined settlement is not resent");

    rig.chain.clear_receipts();
    for expected in 1..3 {
        rig.book.recover_once().await;
        let after = rig.current(hash).await?;
        assert_eq!((after.status, after.receipt_misses), (SettlementStatus::Mined, expected));
        assert!(rig.chain.broadcasts().is_empty(), "miss {expected} must not resend");
    }

    // The receipt coming back resets the count through a fresh mined observation.
    rig.chain.set_receipt(hash, mined(10));
    rig.book.recover_once().await;
    assert_eq!(rig.current(hash).await?.receipt_misses, 0);

    rig.chain.clear_receipts();
    rig.book.recover_once().await;
    rig.book.recover_once().await;
    rig.book.recover_once().await;
    let after = rig.current(hash).await?;
    assert_eq!((after.status, after.receipt_misses), (SettlementStatus::Pending, 0));
    assert_eq!(rig.chain.broadcasts(), vec![hash], "unmining resends the exact bytes once");
    Ok(())
}

/// A stuck settlement is replaced by one fee-bumped envelope per pass, the replacement is
/// what gets sent, and a write naming the replaced envelope is refused.
#[tokio::test]
#[ignore = "requires ORDERBOOK_TEST_DATABASE_URL"]
async fn stuck_settlement_is_bumped_and_stale_writes_are_refused() -> Result<()> {
    let rig = Rig::new().await?;
    let record = rig.settle(0x02, 0, 60).await?;
    let original = record.transaction_hash;

    rig.book.recover_once().await;
    let bumped = rig.storage.settlement(original).await?.expect("settlement resolves by any hash");
    assert_eq!((bumped.status, bumped.attempt), (SettlementStatus::Retrying, 1));
    assert_ne!(bumped.transaction_hash, original);
    assert!(bumped.fees.max_fee_per_gas >= estimate().max_fee_per_gas);
    assert_eq!(rig.chain.broadcasts(), vec![bumped.transaction_hash]);
    assert_eq!(rig.storage.envelopes(original).await?.len(), 2);

    // Another writer deciding from the original bytes loses.
    let stale = sign_envelope(
        0,
        SettlementFees { max_fee_per_gas: 1, max_priority_fee_per_gas: 1, gas_limit: 21_000 },
    );
    let refused = rig
        .storage
        .replace_envelope(
            original,
            NewEnvelope {
                transaction_hash: keccak256(&stale),
                raw_transaction: stale,
                fees: SettlementFees::default(),
                created_at: now(),
            },
        )
        .await;
    assert!(matches!(
        refused,
        Err(StorageError::SettlementConflict(SettlementConflict::Superseded(_)))
    ));

    // The replacement was just signed and sent: the next pass neither bumps again (the
    // stuck clock restarted with the new envelope) nor resends within its backoff.
    rig.book.recover_once().await;
    let after = rig.current(bumped.transaction_hash).await?;
    assert_eq!((after.status, after.attempt), (SettlementStatus::Retrying, 1));
    assert_eq!(rig.chain.broadcasts(), vec![bumped.transaction_hash]);
    Ok(())
}

/// A finalized receipt for an older envelope confirms the settlement and makes that
/// envelope current; a foreign finalized nonce owner abandons it.
#[tokio::test]
#[ignore = "requires ORDERBOOK_TEST_DATABASE_URL"]
async fn finality_follows_the_included_envelope_and_foreign_nonces_abandon() -> Result<()> {
    let rig = Rig::new().await?;
    let first = rig.settle(0x03, 0, 60).await?;
    let second = rig.settle(0x04, 1, 5).await?;

    // Pass 1 bumps the stuck first settlement and resends the second.
    rig.book.recover_once().await;
    let bumped = rig.current(first.transaction_hash).await?;
    assert_eq!(bumped.attempt, 1);

    // The chain included the original bytes after all.
    rig.chain.set_receipt(
        first.transaction_hash,
        ReceiptStatus::Finalized(FinalizedOutcome {
            success: true,
            block_number: 12,
            block_hash: B256::repeat_byte(0xF1),
        }),
    );
    rig.chain
        .set_nonce_owner(NonceOwner::Other { hash: B256::repeat_byte(0xDE), block_number: 13 });
    rig.book.recover_once().await;

    let confirmed = rig.current(first.transaction_hash).await?;
    assert_eq!(confirmed.status, SettlementStatus::Confirmed);
    assert_eq!(
        confirmed.transaction_hash, first.transaction_hash,
        "the included envelope becomes current"
    );
    assert_eq!(confirmed.receipt.as_ref().map(|receipt| receipt.block_number), Some(12));

    let abandoned = rig.current(second.transaction_hash).await?;
    assert_eq!(abandoned.status, SettlementStatus::Reverted);
    assert!(abandoned.receipt.is_none(), "abandonment records no receipt");
    Ok(())
}

/// One settlement whose chain lookup never answers costs only its own share of the pass:
/// later settlements are still reconciled in the same pass.
#[tokio::test]
#[ignore = "requires ORDERBOOK_TEST_DATABASE_URL"]
async fn a_hanging_settlement_does_not_stall_the_pass() -> Result<()> {
    let rig = Rig::new().await?;
    let stuck = rig.settle(0x05, 0, 5).await?;
    let healthy = rig.settle(0x06, 1, 5).await?;
    rig.chain.hang(stuck.transaction_hash);
    rig.chain.set_receipt(healthy.transaction_hash, mined(20));

    let started = std::time::Instant::now();
    rig.book.recover_once().await;
    let elapsed = started.elapsed();
    // Deadline is request_timeout / 4 = 500 ms; the pass must not wait for the whole
    // request timeout or forever.
    assert!(elapsed < Duration::from_millis(1_500), "pass took {elapsed:?}");

    assert_eq!(rig.current(stuck.transaction_hash).await?.status, SettlementStatus::Pending);
    assert_eq!(rig.current(healthy.transaction_hash).await?.status, SettlementStatus::Mined);
    assert!(rig.chain.broadcasts().is_empty());
    Ok(())
}

/// One session owns recovery per chain and Exchange; release or connection loss hands it on.
#[tokio::test]
#[ignore = "requires ORDERBOOK_TEST_DATABASE_URL"]
async fn recovery_lease_is_exclusive_until_released_or_dropped() -> Result<()> {
    let rig = Rig::new().await?;
    let storage = &rig.storage;

    let mut first = storage.try_lock_recovery().await?.expect("first lease");
    first.check().await?;
    assert!(storage.try_lock_recovery().await?.is_none(), "second session must wait");
    // A different Exchange on the same chain has its own lease.
    let other =
        OrderBookStorage::connect(&database_url(), CHAIN, Address::repeat_byte(0xEF), 2).await?;
    assert!(other.try_lock_recovery().await?.is_some());

    first.release().await?;
    let second = storage.try_lock_recovery().await?.expect("released lease is free");

    // Dropping without release closes the connection, which releases the server-side lock.
    drop(second);
    let mut acquired = None;
    for _ in 0..50 {
        acquired = storage.try_lock_recovery().await?;
        if acquired.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(acquired.is_some(), "dropped lease must release its lock");
    Ok(())
}
