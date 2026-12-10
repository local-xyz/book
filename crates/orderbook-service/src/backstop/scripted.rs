//! `Backstop` over a scripted [`Chain`]: startup verification, every decline reason, the
//! digest guard, an accepted permit, and depth, without Anvil. The fake answers only the
//! pool reads; the policy digest it returns is computed from the same schema the module
//! signs, as the deployed `TradingPolicy` would, unless a test tampers with it.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use crate::contracts::lmsr::TradingPolicy;
use alloy::{
    primitives::{Address, B256, FixedBytes, Signature, U256, keccak256},
    signers::local::PrivateKeySigner,
    sol_types::{SolType, SolValue},
    transports::TransportError,
};
use async_trait::async_trait;
use book_types::{Collateral, ConditionId, Module, SHARE, Shares, Side};

use super::*;
use crate::{
    cancel::{CancelError, CancelRequest},
    chain::{FinalizedBlock, PermitDigests, PoolReads, PoolState, PoolStatus},
    exchange::PreparedMatch,
    operator::{Estimate, NonceOwner, OperatorError, ReceiptStatus, SignedSubmission},
    storage::{PermitRecord, SettlementRecord},
};

const CHAIN_ID: u64 = 31_337;
const POLICY: Address = Address::repeat_byte(0x70);
const POOL: Address = Address::repeat_byte(0x71);
const OTHER_POOL: Address = Address::repeat_byte(0x72);
const OPERATOR: Address = Address::repeat_byte(0x0A);
const TRADER: Address = Address::repeat_byte(0xAA);
const BLOCK: B256 = B256::repeat_byte(0xB1);
const ISSUED_AT: u64 = 1_700_000_000;
const CUTOFF: u64 = 1_700_000_600;
const MAX_LIFETIME: u32 = 45;
const MAX_SLIPPAGE_BPS: u16 = 100;
/// Policy `maxAmount`: five collateral, below the six the requests leave unfilled.
const MAX_AMOUNT: u64 = 5_000_000;
/// Residual of the requests: six collateral for a buy.
const RESIDUAL: u64 = 6_000_000;
/// Limit of the requests: 0.60 collateral per share.
const LIMIT: u64 = 600_000;
/// Shares the pool quotes for the capped five collateral: 0.50 per share.
const QUOTED: u64 = 10_000_000;

fn u(value: u64) -> U256 {
    U256::from(value)
}

fn collateral(value: u64) -> Amount {
    Amount::Collateral(Collateral(u(value)))
}

fn shares(value: u64) -> Amount {
    Amount::Shares(Shares(u(value)))
}

fn signer() -> PrivateKeySigner {
    PrivateKeySigner::from_bytes(&B256::from(u(0x5151))).expect("signer key")
}

fn condition() -> ConditionId {
    let mut raw = [0u8; 31];
    raw[0] = Module::Binary as u8;
    raw[1..17].copy_from_slice(&[0xAB; 16]);
    ConditionId(FixedBytes(raw))
}

/// Reads of a pool the policy vouches for, signed for by `signer`.
fn vouched(signer: Address) -> PoolReads {
    PoolReads {
        condition: condition().0,
        policy_signer: POLICY,
        admission: POLICY,
        cutoff: u(CUTOFF),
        settings: TradingPolicy::Settings {
            kind: 0,
            binaryResolver: Address::repeat_byte(0x09),
            negRiskResolver: Address::ZERO,
            signer,
            maxLifetime: MAX_LIFETIME,
            maxSlippageBps: MAX_SLIPPAGE_BPS,
            maxAmount: u(MAX_AMOUNT),
        },
        generation: u(1),
        market: Ok(()),
    }
}

/// An open market's reads, quoting `output` for the trade: nonce 3, generation 1, epoch 5.
fn observed(output: Result<u64, &str>) -> OpenQuote {
    OpenQuote {
        timestamp: ISSUED_AT,
        evidence: PermitEvidence { nonce: u(3), generation: u(1), policy_epoch: u(5) },
        output: output.map(u).map_err(|name| RevertName(name.into())),
    }
}

fn open(output: Result<u64, &str>) -> PoolQuote {
    PoolQuote::Open(observed(output))
}

/// A request leaving `residual` of the asset `side` gives unfilled at `limit`.
fn request(side: Side, residual: u64, limit: u64, slippage_bps: u16) -> QuoteRequest {
    QuoteRequest {
        block: BLOCK,
        condition: condition(),
        trader: TRADER,
        outcome: 0,
        residual: Amount::given(side, u(residual)),
        limit: Price(u(limit)),
        slippage_bps,
    }
}

/// A chain whose pool answers are scripted. Methods the backstop never calls panic.
#[derive(Debug)]
struct FakeChain {
    /// Addresses with deployed code.
    code: Vec<Address>,
    /// Startup reads per pool; a pool not listed has no code.
    pools: HashMap<Address, PoolReads>,
    /// Answer to `pool_quote`; `None` is a transport failure.
    quote: Mutex<Option<PoolQuote>>,
    /// Policy digest to return instead of the schema's own, to exercise the guard.
    tampered_digest: Option<B256>,
    /// Answer to `pool_state`; `None` is a transport failure.
    state: Option<PoolState>,
    /// Trades `pool_quote` was asked for.
    trades: Mutex<Vec<PoolTrade>>,
    /// Permits `permit_digests` was asked for.
    digested: Mutex<Vec<Permit>>,
}

impl FakeChain {
    /// A policy with code vouching for `POOL`, quoting `QUOTED` shares.
    fn new() -> Self {
        Self {
            code: vec![POLICY, POOL],
            pools: HashMap::from([(POOL, vouched(signer().address()))]),
            quote: Mutex::new(Some(open(Ok(QUOTED)))),
            tampered_digest: None,
            state: None,
            trades: Mutex::default(),
            digested: Mutex::default(),
        }
    }

    fn with_quote(self, quote: Option<PoolQuote>) -> Self {
        *self.quote.lock().expect("quote") = quote;
        self
    }

    fn set_quote(&self, quote: Option<PoolQuote>) {
        *self.quote.lock().expect("quote") = quote;
    }

    fn generation(&self) -> U256 {
        match &*self.quote.lock().expect("quote") {
            Some(PoolQuote::Open(open)) => open.evidence.generation,
            _ => U256::ZERO,
        }
    }

    fn trades(&self) -> Vec<PoolTrade> {
        self.trades.lock().expect("trades").clone()
    }

    fn digested(&self) -> Vec<Permit> {
        self.digested.lock().expect("digested").clone()
    }
}

#[async_trait]
impl Chain for FakeChain {
    async fn latest_block_hash(&self) -> Result<B256, TransportError> {
        Ok(BLOCK)
    }

    async fn finalized_block(&self) -> Result<Option<FinalizedBlock>, TransportError> {
        unimplemented!("not read by the backstop")
    }

    async fn pending_nonce(&self, _account: Address) -> Result<u64, TransportError> {
        unimplemented!("not read by the backstop")
    }

    async fn estimate(&self, _prepared: &PreparedMatch) -> Result<Estimate, OperatorError> {
        unimplemented!("not read by the backstop")
    }

    async fn estimate_bump(&self, _record: &SettlementRecord) -> Result<Estimate, OperatorError> {
        unimplemented!("not read by the backstop")
    }

    async fn broadcast(&self, _submission: &SignedSubmission) -> Result<(), OperatorError> {
        unimplemented!("not read by the backstop")
    }

    async fn receipt_status(&self, _hash: B256) -> Result<ReceiptStatus, OperatorError> {
        unimplemented!("not read by the backstop")
    }

    async fn nonce_owner(
        &self,
        _nonce: u64,
        _hashes: &[B256],
    ) -> Result<NonceOwner, OperatorError> {
        unimplemented!("not read by the backstop")
    }

    async fn verify_cancel(
        &self,
        _request: &CancelRequest<'_>,
        _block: B256,
    ) -> Result<(), CancelError> {
        unimplemented!("not read by the backstop")
    }

    async fn permit_evidence(
        &self,
        _policy: Address,
        _permit: &PermitRecord,
        _block: B256,
    ) -> Result<PermitEvidence, BackstopError> {
        unimplemented!("not read by the backstop")
    }

    async fn has_code(&self, address: Address, block: B256) -> Result<bool, TransportError> {
        assert_eq!(block, BLOCK, "code is checked at the startup block");
        Ok(self.code.contains(&address))
    }

    async fn pool_reads(
        &self,
        policy: Address,
        pool: Address,
        block: B256,
    ) -> Result<Option<PoolReads>, BackstopError> {
        assert_eq!((policy, block), (POLICY, BLOCK));
        Ok(self.pools.get(&pool).cloned())
    }

    async fn pool_quote(
        &self,
        policy: Address,
        pool: Address,
        trade: &PoolTrade,
        block: B256,
    ) -> Result<PoolQuote, BackstopError> {
        assert_eq!((policy, pool, block), (POLICY, POOL, BLOCK));
        self.trades.lock().expect("trades").push(*trade);
        self.quote
            .lock()
            .expect("quote")
            .clone()
            .ok_or_else(|| TransportError::local_usage_str("pool unreachable").into())
    }

    /// The trade digest is any deterministic function of the permit; the policy digest is
    /// the module's own schema over it, as the deployed policy computes it.
    async fn permit_digests(
        &self,
        policy: Address,
        pool: Address,
        permit: &Permit,
        block: B256,
    ) -> Result<PermitDigests, BackstopError> {
        assert_eq!((policy, pool, block), (POLICY, POOL, BLOCK));
        self.digested.lock().expect("digested").push(permit.clone());
        let trade = keccak256(permit.abi_encode());
        let policy = self.tampered_digest.unwrap_or_else(|| {
            permit::policy_digest(
                &permit::domain(CHAIN_ID, POLICY),
                trade,
                permit.issuedAt.to(),
                permit.quotedOutput,
                self.generation(),
            )
        });
        Ok(PermitDigests { trade, policy })
    }

    async fn pool_state(&self, pool: Address, block: B256) -> Result<PoolState, BackstopError> {
        assert_eq!((pool, block), (POOL, BLOCK));
        self.state.clone().ok_or_else(|| TransportError::local_usage_str("pool unreachable").into())
    }

    async fn collateral_balance(
        &self,
        _token: Address,
        _account: Address,
        _block: B256,
    ) -> Result<U256, alloy::contract::Error> {
        Err(TransportError::local_usage_str("no collateral in the backstop script").into())
    }

    async fn pool_status(
        &self,
        _pool: Address,
        _block: B256,
    ) -> Result<PoolStatus, alloy::contract::Error> {
        Err(TransportError::local_usage_str("no pool status in the backstop script").into())
    }
}

/// Connect a backstop over `chain` for `pools` with a `lifetime` second permit lifetime,
/// signing with [`signer`] from a key file.
async fn connect(
    chain: Arc<FakeChain>,
    pools: Vec<Address>,
    lifetime: u64,
    operator: Address,
) -> Result<Backstop, BackstopError> {
    let directory = tempfile::tempdir().expect("temporary directory");
    let key_file = directory.path().join("policy.key");
    std::fs::write(&key_file, alloy::hex::encode_prefixed(signer().to_bytes())).expect("key file");
    let config = BackstopConfig {
        lifetime: Duration::from_secs(lifetime),
        ..BackstopConfig::new(POLICY, pools, key_file)
    };
    Backstop::connect(chain, CHAIN_ID, &config, operator).await
}

/// The default rig: one vouched pool, a 60 second configured lifetime clamped to 45.
async fn rig(chain: Arc<FakeChain>) -> Backstop {
    connect(chain, vec![POOL], 60, OPERATOR).await.expect("backstop connects")
}

#[tokio::test]
async fn connect_registers_vouched_pools_through_the_port() {
    let chain = Arc::new(FakeChain::new());
    let backstop = rig(chain.clone()).await;
    assert_eq!(backstop.pools(), 1);
    assert_eq!(backstop.policy(), POLICY);
    assert_eq!(backstop.signer(), signer().address());
    let info = backstop.pool(condition()).expect("pool registered");
    assert_eq!(
        *info,
        PoolInfo {
            pool: POOL,
            condition: condition(),
            cutoff: CUTOFF,
            max_lifetime: MAX_LIFETIME,
            max_slippage_bps: MAX_SLIPPAGE_BPS,
            max_amount: u(MAX_AMOUNT),
            lifetime: u64::from(MAX_LIFETIME),
        }
    );
    assert!(backstop.pool(ConditionId(FixedBytes([0u8; 31]))).is_none());
    let capabilities = backstop.diagnostics();
    assert!(capabilities.enabled);
    assert_eq!(
        (capabilities.policy, capabilities.signer, capabilities.pools),
        (Some(POLICY), Some(signer().address()), 1)
    );
    assert!(chain.trades().is_empty(), "startup quotes nothing");

    // A vouched pool whose market check currently reverts is registered all the same.
    let mut chain = FakeChain::new();
    chain.pools.get_mut(&POOL).expect("pool").market = Err(RevertName("PolicyNotReady".into()));
    let backstop = connect(Arc::new(chain), vec![POOL], 30, OPERATOR).await.expect("connects");
    assert_eq!(backstop.pool(condition()).map(|info| info.lifetime), Some(30));
}

#[tokio::test]
async fn connect_refuses_what_the_port_reports() {
    let mut no_policy = FakeChain::new();
    no_policy.code = vec![POOL];
    let error = connect(Arc::new(no_policy), vec![POOL], 30, OPERATOR).await.unwrap_err();
    assert!(matches!(error, BackstopError::PolicyWithoutCode(policy) if policy == POLICY));

    let error =
        connect(Arc::new(FakeChain::new()), vec![OTHER_POOL], 30, OPERATOR).await.unwrap_err();
    assert!(matches!(
        error,
        BackstopError::Pool { pool, reason: PoolRejection::NoCode } if pool == OTHER_POOL
    ));

    let mut wrong_signer = FakeChain::new();
    wrong_signer.pools.insert(POOL, vouched(Address::repeat_byte(0x44)));
    let error = connect(Arc::new(wrong_signer), vec![POOL], 30, OPERATOR).await.unwrap_err();
    assert!(matches!(
        error,
        BackstopError::Pool { pool, reason: PoolRejection::Signer { expected, actual } }
            if pool == POOL && expected == Address::repeat_byte(0x44) && actual == signer().address()
    ));

    let mut duplicate = FakeChain::new();
    duplicate.pools.insert(OTHER_POOL, vouched(signer().address()));
    let error =
        connect(Arc::new(duplicate), vec![POOL, OTHER_POOL], 30, OPERATOR).await.unwrap_err();
    assert!(matches!(
        error,
        BackstopError::DuplicateCondition { condition: shared, first, second }
            if shared == condition() && first == POOL && second == OTHER_POOL
    ));

    let error =
        connect(Arc::new(FakeChain::new()), vec![POOL], 30, signer().address()).await.unwrap_err();
    assert!(
        matches!(error, BackstopError::SignerIsOperator(address) if address == signer().address())
    );
}

#[tokio::test]
async fn quote_declines_before_any_read_without_a_pool_or_an_amount() {
    let chain = Arc::new(FakeChain::new());
    let backstop = rig(chain.clone()).await;

    let mut unknown = request(Side::Buy, RESIDUAL, LIMIT, 50);
    unknown.condition = ConditionId(FixedBytes([0u8; 31]));
    assert_eq!(
        backstop.quote(&unknown).await.unwrap(),
        QuoteOutcome::Declined(DeclineReason::NoPool)
    );
    assert_eq!(
        backstop.quote(&request(Side::Buy, 0, LIMIT, 50)).await.unwrap(),
        QuoteOutcome::Declined(DeclineReason::Cap)
    );
    let error = backstop
        .quote(&request(Side::Buy, RESIDUAL, LIMIT, MAX_SLIPPAGE_BPS + 1))
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        BackstopError::Slippage { requested, max } if requested == MAX_SLIPPAGE_BPS + 1 && max == MAX_SLIPPAGE_BPS
    ));
    assert!(chain.trades().is_empty(), "no pool read before the local checks pass");
}

#[tokio::test]
async fn quote_declines_closed_when_the_policy_or_the_pool_stops_the_market() {
    let chain = Arc::new(FakeChain::new());
    let backstop = rig(chain.clone()).await;
    let buy = request(Side::Buy, RESIDUAL, LIMIT, 50);
    let closed = QuoteOutcome::Declined(DeclineReason::Closed);

    chain.set_quote(Some(PoolQuote::Closed(RevertName("MarketClosed".into()))));
    assert_eq!(backstop.quote(&buy).await.unwrap(), closed);
    for revert in CLOSED_REVERTS {
        chain.set_quote(Some(open(Err(revert))));
        assert_eq!(backstop.quote(&buy).await.unwrap(), closed, "{revert}");
    }
    // No permit can expire before the cutoff: a deadline at the cutoff is already too late.
    let mut late = observed(Ok(QUOTED));
    late.timestamp = CUTOFF - u64::from(MAX_LIFETIME);
    chain.set_quote(Some(PoolQuote::Open(late.clone())));
    assert_eq!(backstop.quote(&buy).await.unwrap(), closed);
    late.timestamp -= 1;
    chain.set_quote(Some(PoolQuote::Open(late)));
    assert!(matches!(backstop.quote(&buy).await.unwrap(), QuoteOutcome::Accepted(_)));
    // A zero generation means the policy never admitted the pool at this block.
    let mut unadmitted = observed(Ok(QUOTED));
    unadmitted.evidence.generation = U256::ZERO;
    chain.set_quote(Some(PoolQuote::Open(unadmitted)));
    assert_eq!(backstop.quote(&buy).await.unwrap(), closed);
    assert_eq!(chain.digested().len(), 1, "only the accepted quote read a digest");
}

#[tokio::test]
async fn quote_declines_revert_with_the_pool_error_name() {
    let chain = Arc::new(FakeChain::new().with_quote(Some(open(Err("NumericalLimits")))));
    let backstop = rig(chain.clone()).await;
    assert_eq!(
        backstop.quote(&request(Side::Buy, RESIDUAL, LIMIT, 50)).await.unwrap(),
        QuoteOutcome::Declined(DeclineReason::Revert("NumericalLimits".into()))
    );
    chain.set_quote(Some(open(Err("unknown"))));
    assert_eq!(
        backstop.quote(&request(Side::Sell, RESIDUAL, LIMIT, 50)).await.unwrap(),
        QuoteOutcome::Declined(DeclineReason::Revert("unknown".into()))
    );
    assert!(chain.digested().is_empty());
}

#[tokio::test]
async fn quote_declines_price_when_the_average_is_worse_than_the_limit() {
    let chain = Arc::new(FakeChain::new());
    let backstop = rig(chain.clone()).await;
    // Five collateral at 0.60 need 8_333_334 shares; one short declines.
    chain.set_quote(Some(open(Ok(8_333_333))));
    assert_eq!(
        backstop.quote(&request(Side::Buy, RESIDUAL, LIMIT, 50)).await.unwrap(),
        QuoteOutcome::Declined(DeclineReason::Price)
    );
    // Five shares sold at a 0.40 limit need two collateral back.
    chain.set_quote(Some(open(Ok(1_999_999))));
    assert_eq!(
        backstop.quote(&request(Side::Sell, RESIDUAL, 400_000, 50)).await.unwrap(),
        QuoteOutcome::Declined(DeclineReason::Price)
    );
    assert_eq!(chain.trades().len(), 2);
    assert!(chain.digested().is_empty());
}

#[tokio::test]
async fn quote_fails_when_the_pool_read_fails() {
    let chain = Arc::new(FakeChain::new().with_quote(None));
    let backstop = rig(chain.clone()).await;
    let error = backstop.quote(&request(Side::Buy, RESIDUAL, LIMIT, 50)).await.unwrap_err();
    assert!(matches!(error, BackstopError::Provider(_)), "{error}");
    assert!(error.to_string().contains("pool unreachable"));
    assert!(chain.digested().is_empty());
}

#[tokio::test]
async fn quote_refuses_to_sign_when_the_deployed_policy_digest_differs() {
    let mut tampered = FakeChain::new();
    tampered.tampered_digest = Some(B256::repeat_byte(0xDD));
    let chain = Arc::new(tampered);
    let backstop = rig(chain.clone()).await;
    let error = backstop.quote(&request(Side::Buy, RESIDUAL, LIMIT, 50)).await.unwrap_err();
    let BackstopError::DigestMismatch { pool, local, on_chain } = error else {
        panic!("{error}");
    };
    assert_eq!((pool, on_chain), (POOL, B256::repeat_byte(0xDD)));
    let digested = chain.digested();
    assert_eq!(digested.len(), 1);
    let expected = permit::policy_digest(
        &permit::domain(CHAIN_ID, POLICY),
        keccak256(digested[0].abi_encode()),
        ISSUED_AT,
        u(QUOTED),
        u(1),
    );
    assert_eq!(local, expected, "the local digest follows the module's schema");
}

#[tokio::test]
async fn quote_signs_a_permit_over_the_observed_terms() {
    let chain = Arc::new(FakeChain::new());
    let backstop = rig(chain.clone()).await;
    let outcome = backstop.quote(&request(Side::Buy, RESIDUAL, LIMIT, 50)).await.unwrap();
    let QuoteOutcome::Accepted(issued) = outcome else {
        panic!("{outcome:?}");
    };
    // The residual is capped at `maxAmount`; the pool was asked for exactly that.
    assert_eq!(
        chain.trades(),
        vec![PoolTrade { trader: TRADER, outcome: 0, amount: collateral(MAX_AMOUNT) }]
    );
    assert_eq!(chain.trades()[0].side(), Side::Buy);
    assert_eq!(issued.pool, POOL);
    assert_eq!(issued.policy, POLICY);
    assert_eq!(issued.trader, TRADER);
    assert_eq!(issued.side, Side::Buy);
    assert_eq!(issued.outcome, 0);
    assert_eq!(issued.amount, collateral(MAX_AMOUNT));
    assert_eq!(issued.quoted_output, shares(QUOTED));
    // 50 bps below the quote (9.95 shares) is stricter than the limit floor (8.333334).
    assert_eq!(issued.minimum_output, shares(QUOTED * 9_950 / 10_000));
    // Configured 60 seconds, clamped to the policy's 45.
    assert_eq!(issued.deadline, ISSUED_AT + u64::from(MAX_LIFETIME));
    assert_eq!(issued.issued_at, ISSUED_AT);
    assert_eq!(issued.nonce, u(3));
    assert_eq!(issued.generation, u(1));
    assert_eq!(issued.policy_epoch, u(5));
    assert_eq!(issued.block_hash, BLOCK);

    // The signed permit is the one the digests were read for, and the signature over the
    // policy digest recovers the policy signer.
    let digested = chain.digested();
    assert_eq!(digested.len(), 1);
    let permit = &digested[0];
    assert_eq!(
        *permit,
        Permit {
            trader: TRADER,
            isBuy: true,
            outcome: 0,
            amount: u(MAX_AMOUNT),
            minimum: issued.minimum_output.raw(),
            deadline: u(issued.deadline),
            nonce: u(3),
            issuedAt: u(ISSUED_AT),
            quotedOutput: u(QUOTED),
        }
    );
    assert_eq!(issued.trade_digest, keccak256(permit.abi_encode()));
    assert_eq!(
        issued.policy_digest,
        permit::policy_digest(
            &permit::domain(CHAIN_ID, POLICY),
            issued.trade_digest,
            ISSUED_AT,
            u(QUOTED),
            u(1)
        )
    );
    let (decoded, bytes) =
        <(Permit, alloy::sol_types::sol_data::Bytes)>::abi_decode_params(&issued.authorization)
            .expect("authorization decodes");
    assert_eq!(decoded, *permit);
    let recovered = Signature::try_from(bytes.as_ref())
        .expect("65-byte signature")
        .recover_address_from_prehash(&issued.policy_digest)
        .expect("recovers");
    assert_eq!(recovered, signer().address());

    // A sell of six shares at 0.40 is capped to five and paid 2.6 collateral: the limit
    // floor (2.0) loses to the slippage floor.
    chain.set_quote(Some(open(Ok(2_600_000))));
    let outcome = backstop.quote(&request(Side::Sell, RESIDUAL, 400_000, 100)).await.unwrap();
    let QuoteOutcome::Accepted(sold) = outcome else {
        panic!("{outcome:?}");
    };
    assert_eq!(
        (sold.side, sold.amount, sold.quoted_output),
        (Side::Sell, shares(MAX_AMOUNT), collateral(2_600_000))
    );
    assert_eq!(sold.minimum_output, collateral(2_574_000));
    assert_eq!(chain.trades()[1].side(), Side::Sell);
    assert!(!chain.digested()[1].isBuy);
}

#[tokio::test]
async fn depth_reports_the_pool_state_with_one_share_marginals() {
    let mut chain = FakeChain::new();
    chain.state = Some(PoolState {
        reserves: [Shares(u(1_000_000_000)), Shares(u(999_000_000))],
        b_wad: u(7),
        // One collateral buys two YES shares (0.50 each); the NO buy quote reverts.
        buy_one: [Some(Shares(u(2 * SHARE))), None],
        sell_one: [Some(Collateral(u(480_000))), Some(Collateral(u(510_000)))],
    });
    let chain = Arc::new(chain);
    let backstop = rig(chain.clone()).await;
    let depth = backstop.depth(BLOCK, condition()).await.unwrap().expect("pool registered");
    assert_eq!(
        depth,
        BackstopDepth {
            b_wad: u(7),
            block_hash: BLOCK,
            no: BackstopMarginal { ask: None, bid: Some(u(510_000)) },
            pool: POOL,
            reserves: [u(1_000_000_000), u(999_000_000)],
            yes: BackstopMarginal { ask: Some(u(500_000)), bid: Some(u(480_000)) },
        }
    );
    assert!(backstop.depth(BLOCK, ConditionId(FixedBytes([0u8; 31]))).await.unwrap().is_none());

    let unreachable = Arc::new(FakeChain::new());
    let backstop = rig(unreachable).await;
    assert!(matches!(backstop.depth(BLOCK, condition()).await, Err(BackstopError::Provider(_))));
}
