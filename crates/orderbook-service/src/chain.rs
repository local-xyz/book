//! The chain port: every RPC the book, the backstop, and the recovery worker make outside
//! the `Exchange` adapter, behind one trait so tests can script a lagging, failing, or
//! reorging endpoint without Anvil. [`AlloyChain`] is the production implementation over an
//! HTTP provider.
//!
//! Signing never happens here; [`crate::operator::Operator`] and
//! [`crate::backstop::Backstop`] sign locally. This module reads chain state (including the
//! `BinaryLmsr` pool and `TradingPolicy` views the backstop quotes from), estimates fees and
//! gas, and sends bytes that were already persisted. The pool reads report what the
//! contracts returned, revert names included; whether a revert closes the market or declines
//! one quote is decided in the backstop module.

use std::fmt;

use crate::contracts::{
    lmsr::{BinaryLmsr, TradingPolicy},
    market::CollateralToken,
};
use alloy::{
    consensus::Transaction as _,
    eips::{BlockId, BlockNumberOrTag},
    primitives::{Address, B256, Bytes, FixedBytes, U256, keccak256},
    providers::{DynProvider, Provider},
    rpc::types::TransactionRequest,
    sol_types::SolInterface,
    transports::TransportError,
};
use async_trait::async_trait;
use book_types::{Amount, Collateral, SHARE, Shares, Side};

use crate::{
    backstop::{BackstopError, Permit},
    cancel::{self, CancelError, CancelRequest},
    exchange::{ExchangeContract, PreparedMatch},
    operator::{
        Estimate, FinalizedOutcome, MinedOutcome, NonceOwner, OperatorError, ReceiptStatus,
        SignedSubmission, decode_envelope,
    },
    storage::{PermitRecord, SettlementRecord},
};

/// The provider's finalized head.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FinalizedBlock {
    /// Height of the finalized block.
    pub number: u64,
    /// Hash of the finalized block.
    pub hash: B256,
    /// Timestamp of the finalized block (unix seconds).
    pub timestamp: u64,
}

/// Pool and policy state a backstop permit is resolved from, read at one block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PermitEvidence {
    /// `BinaryLmsr.nonces(trader)`.
    pub nonce: U256,
    /// `TradingPolicy.generation(pool)`.
    pub generation: U256,
    /// `BinaryLmsr.policyEpoch()`.
    pub policy_epoch: U256,
}

/// Name of the custom error a pool or policy view reverted with, decoded against the
/// `BinaryLmsr` and `TradingPolicy` ABIs; `unknown` for a selector neither declares. A
/// revert is an answer, not a failure: transport and provider errors are reported as
/// [`BackstopError::Provider`] instead.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RevertName(pub String);

impl fmt::Display for RevertName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Everything one configured pool and the policy report about it at the startup block,
/// before any verification. [`crate::backstop::PoolInfo`] decides whether it is a pool this
/// service may issue permits for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PoolReads {
    /// `pool.conditionId()`.
    pub condition: FixedBytes<31>,
    /// `pool.policySigner()`.
    pub policy_signer: Address,
    /// `pool.admission()`.
    pub admission: Address,
    /// `pool.cutoff()`, Unix seconds.
    pub cutoff: U256,
    /// `policy.settings(pool)`.
    pub settings: TradingPolicy::Settings,
    /// `policy.generation(pool)`.
    pub generation: U256,
    /// `policy.checkMarket(pool)`: `Err` names the revert. A pool may be registered while
    /// it reverts; quotes decline until it passes.
    pub market: Result<(), RevertName>,
}

/// The trade a pool is asked to quote.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PoolTrade {
    /// Account that would execute the permit; selects the nonce.
    pub trader: Address,
    /// Native outcome index: `0` YES, `1` NO.
    pub outcome: u8,
    /// Exact input, which also selects the direction: collateral quotes `quoteBuy`, shares
    /// quote `quoteSell`.
    pub amount: Amount,
}

impl PoolTrade {
    /// `Buy` for a collateral input, `Sell` for a shares input.
    pub fn side(&self) -> Side {
        match self.amount {
            Amount::Collateral(_) => Side::Buy,
            Amount::Shares(_) => Side::Sell,
        }
    }
}

/// What the policy and the pool report for one tentative trade, read at one block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PoolQuote {
    /// `TradingPolicy.checkMarket(pool)` reverted with the named error: the policy does not
    /// currently admit trades on the pool, whatever the other reads returned.
    Closed(RevertName),
    /// `checkMarket` passed; the pool's answer for the trade.
    Open(OpenQuote),
}

/// The reads of a [`PoolQuote::Open`] quote.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenQuote {
    /// Timestamp of the pinned block, Unix seconds: the permit's `issuedAt`.
    pub timestamp: u64,
    /// `nonces(trader)`, `generation(pool)`, and `policyEpoch()` at the block.
    pub evidence: PermitEvidence,
    /// `quoteBuy`/`quoteSell` output for the trade, or the name of the pool error it
    /// reverted with. Raw as the contract returned it; its asset is the counter-asset of the
    /// trade's input ([`book_types::TakerFill::quoted`] pairs the two).
    pub output: Result<U256, RevertName>,
}

/// The two digests a permit is signed over, read at one block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PermitDigests {
    /// `pool.tradeDigest(trader, isBuy, outcome, amount, minimum, deadline, nonce)`.
    pub trade: B256,
    /// `policy.authorizationDigest(pool, permit)`: what the deployed policy expects the
    /// signature to cover.
    pub policy: B256,
}

/// Pool state for `orderbook_getBook`, read at one block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PoolState {
    /// `reserve(0)` and `reserve(1)`: accounted YES and NO inventory.
    pub reserves: [Shares; 2],
    /// `bWad()`: liquidity parameter in atomic collateral units scaled by 1e18.
    pub b_wad: U256,
    /// `quoteBuy(outcome, SHARE)` per outcome: shares received for one unit of collateral,
    /// or `None` when the view reverted.
    pub buy_one: [Option<Shares>; 2],
    /// `quoteSell(outcome, SHARE)` per outcome: collateral received for one share, or
    /// `None` when the view reverted.
    pub sell_one: [Option<Collateral>; 2],
}

/// What `orderbook_health` reports about a pool, read at one block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PoolStatus {
    /// `bWad() > 0`: the pool has liquidity to quote from.
    pub funded: bool,
    /// `paused()`.
    pub paused: bool,
}

/// Chain access the book, the backstop, and the recovery worker depend on. Every method is
/// a read or a resend of persisted bytes; none signs or decides. Errors never prove anything
/// about a transaction: a failed read is retried on the next tick, never treated as a
/// revert.
#[async_trait]
pub trait Chain: Send + Sync + fmt::Debug {
    /// Hash of the latest block, pinning every chain read of one request.
    async fn latest_block_hash(&self) -> Result<B256, TransportError>;

    /// The finalized head, or `None` when the endpoint reports no finalized block.
    async fn finalized_block(&self) -> Result<Option<FinalizedBlock>, TransportError>;

    /// `account`'s transaction count at the pending state.
    async fn pending_nonce(&self, account: Address) -> Result<u64, TransportError>;

    /// Estimate EIP-1559 fees and padded gas for `prepared` at its pinned block.
    async fn estimate(&self, prepared: &PreparedMatch) -> Result<Estimate, OperatorError>;

    /// Current fees and gas for replacing `record`'s envelope; see
    /// [`AlloyChain::estimate_bump`] for the fallback rules.
    async fn estimate_bump(&self, record: &SettlementRecord) -> Result<Estimate, OperatorError>;

    /// Send already-persisted bytes unchanged. Any error, including an already-known
    /// transaction, leaves the outcome uncertain.
    async fn broadcast(&self, submission: &SignedSubmission) -> Result<(), OperatorError>;

    /// What the chain currently reports for the transaction with `hash`.
    async fn receipt_status(&self, hash: B256) -> Result<ReceiptStatus, OperatorError>;

    /// Who holds the operator's `nonce` in finalized history, given the settlement's own
    /// envelope `hashes`.
    async fn nonce_owner(&self, nonce: u64, hashes: &[B256]) -> Result<NonceOwner, OperatorError>;

    /// Verify a maker's cancellation signature; ERC-1271 makers are asked at `block`.
    async fn verify_cancel(
        &self,
        request: &CancelRequest<'_>,
        block: B256,
    ) -> Result<(), CancelError>;

    /// Read the state `permit` is resolved from, pinned to `block`.
    async fn permit_evidence(
        &self,
        policy: Address,
        permit: &PermitRecord,
        block: B256,
    ) -> Result<PermitEvidence, BackstopError>;

    /// Whether `address` has deployed code at `block`.
    async fn has_code(&self, address: Address, block: B256) -> Result<bool, TransportError>;

    /// Everything the startup verification of `pool` against `policy` reads, pinned to
    /// `block`; `None` when the pool address has no code.
    async fn pool_reads(
        &self,
        policy: Address,
        pool: Address,
        block: B256,
    ) -> Result<Option<PoolReads>, BackstopError>;

    /// Ask `pool` for `trade`, pinned to `block`: `checkMarket`, the block timestamp, the
    /// permit evidence, and the quote. [`BackstopError::UnknownBlock`] when the endpoint no
    /// longer serves `block`.
    async fn pool_quote(
        &self,
        policy: Address,
        pool: Address,
        trade: &PoolTrade,
        block: B256,
    ) -> Result<PoolQuote, BackstopError>;

    /// The pool's trade digest and the policy's authorization digest for `permit`, pinned
    /// to `block`.
    async fn permit_digests(
        &self,
        policy: Address,
        pool: Address,
        permit: &Permit,
        block: B256,
    ) -> Result<PermitDigests, BackstopError>;

    /// Reserves, `bWad`, and one-share quotes of `pool`, pinned to `block`. A one-share
    /// quote that reverts is `None`; a reserve or `bWad` failure is an error.
    async fn pool_state(&self, pool: Address, block: B256) -> Result<PoolState, BackstopError>;

    /// `token.balanceOf(account)` pinned to `block`: the collateral an operator account
    /// holds.
    async fn collateral_balance(
        &self,
        token: Address,
        account: Address,
        block: B256,
    ) -> Result<U256, alloy::contract::Error>;

    /// Whether `pool` is funded and paused, pinned to `block`.
    async fn pool_status(
        &self,
        pool: Address,
        block: B256,
    ) -> Result<PoolStatus, alloy::contract::Error>;
}

/// [`Chain`] over an alloy HTTP provider for one operator, Exchange, and chain.
pub struct AlloyChain {
    provider: DynProvider,
    operator: Address,
    exchange: Address,
    chain_id: u64,
}

impl fmt::Debug for AlloyChain {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AlloyChain")
            .field("operator", &self.operator)
            .field("exchange", &self.exchange)
            .field("chain_id", &self.chain_id)
            .finish_non_exhaustive()
    }
}

impl AlloyChain {
    /// Bind a provider to the operator account that signs, the Exchange it calls, and the
    /// chain they live on. No network effects; call [`Self::preflight`] before serving.
    pub fn new(provider: DynProvider, operator: Address, exchange: Address, chain_id: u64) -> Self {
        Self { provider, operator, exchange, chain_id }
    }

    async fn verify_chain(&self) -> Result<(), OperatorError> {
        let actual = self.provider.get_chain_id().await?;
        if actual != self.chain_id {
            return Err(OperatorError::ChainMismatch { expected: self.chain_id, actual });
        }
        Ok(())
    }

    /// Verify the endpoint's chain and the operator's current Exchange authorization.
    pub async fn preflight(&self) -> Result<(), OperatorError> {
        self.verify_chain().await?;
        let exchange = ExchangeContract::new(self.exchange, &self.provider);
        if !exchange.isOperator(self.operator).call().await? {
            return Err(OperatorError::Unauthorized);
        }
        Ok(())
    }

    /// Padded gas estimate at `block`, or at the pending state when `None`.
    async fn estimate_gas(
        &self,
        calldata: Bytes,
        fees: &alloy::eips::eip1559::Eip1559Estimation,
        block: Option<BlockId>,
    ) -> Result<u64, OperatorError> {
        let request = TransactionRequest::default()
            .from(self.operator)
            .to(self.exchange)
            .input(calldata.into())
            .max_fee_per_gas(fees.max_fee_per_gas)
            .max_priority_fee_per_gas(fees.max_priority_fee_per_gas);
        let mut call = self.provider.estimate_gas(request);
        if let Some(block) = block {
            call = call.block(block);
        }
        // Retain modest execution headroom; estimation can race other account activity.
        let estimate = call.await?;
        estimate.checked_add(estimate / 5).ok_or(OperatorError::GasOverflow)
    }
}

#[async_trait]
impl Chain for AlloyChain {
    async fn latest_block_hash(&self) -> Result<B256, TransportError> {
        let block = self.provider.get_block_by_number(Default::default()).await?;
        block
            .map(|block| block.header.hash)
            .ok_or_else(|| TransportError::local_usage_str("chain has no latest block"))
    }

    async fn finalized_block(&self) -> Result<Option<FinalizedBlock>, TransportError> {
        let block = self.provider.get_block_by_number(BlockNumberOrTag::Finalized).await?;
        Ok(block.map(|block| FinalizedBlock {
            number: block.header.number,
            hash: block.header.hash,
            timestamp: block.header.timestamp,
        }))
    }

    async fn pending_nonce(&self, account: Address) -> Result<u64, TransportError> {
        self.provider.get_transaction_count(account).pending().await
    }

    /// Gas is estimated at the match's pinned block, the same state the simulation passed
    /// at, so a balance that moves after the snapshot cannot turn admission into an
    /// estimation error; such a match is committed and resolves at finality. Safe to run
    /// outside any lock and concurrently with simulation.
    async fn estimate(&self, prepared: &PreparedMatch) -> Result<Estimate, OperatorError> {
        let fees = self.provider.estimate_eip1559_fees().await?;
        let gas_limit =
            self.estimate_gas(prepared.calldata(), &fees, Some(prepared.block())).await?;
        Ok(Estimate {
            gas_limit,
            max_fee_per_gas: fees.max_fee_per_gas,
            max_priority_fee_per_gas: fees.max_priority_fee_per_gas,
        })
    }

    /// The fee estimate is required; gas estimation is best effort because the state may
    /// have moved since admission (a match that now reverts must still be included so its
    /// revert finalizes and releases the reservations), so a failed estimate keeps the
    /// persisted gas limit.
    async fn estimate_bump(&self, record: &SettlementRecord) -> Result<Estimate, OperatorError> {
        let envelope = decode_envelope(record, self.chain_id, self.exchange)?;
        let fees = self.provider.estimate_eip1559_fees().await?;
        let gas_limit = match self.estimate_gas(envelope.input, &fees, None).await {
            Ok(gas_limit) => gas_limit,
            Err(error) => {
                tracing::debug!(%error, hash = %record.transaction_hash, "Replacement gas estimate failed; keeping the persisted gas limit");
                envelope.fees.gas_limit
            }
        };
        Ok(Estimate {
            gas_limit,
            max_fee_per_gas: fees.max_fee_per_gas,
            max_priority_fee_per_gas: fees.max_priority_fee_per_gas,
        })
    }

    async fn broadcast(&self, submission: &SignedSubmission) -> Result<(), OperatorError> {
        if keccak256(&submission.raw_transaction) != submission.hash {
            return Err(OperatorError::HashMismatch);
        }
        self.verify_chain().await?;
        let pending = self.provider.send_raw_transaction(&submission.raw_transaction).await?;
        if *pending.tx_hash() != submission.hash {
            return Err(OperatorError::HashMismatch);
        }
        Ok(())
    }

    /// Only a receipt in a canonical block at or below the finalized head is `Finalized`; a
    /// receipt above it, or in a block the node no longer reports as canonical, is `Mined`
    /// with the receipt's data and is resolved on a later tick. Unsupported finality or
    /// other RPC errors remain errors, never failed settlements.
    async fn receipt_status(&self, hash: B256) -> Result<ReceiptStatus, OperatorError> {
        let Some(receipt) = self.provider.get_transaction_receipt(hash).await? else {
            return Ok(ReceiptStatus::Unknown);
        };
        if receipt.transaction_hash != hash {
            return Err(OperatorError::HashMismatch);
        }
        let (Some(block_number), Some(block_hash)) = (receipt.block_number, receipt.block_hash)
        else {
            return Ok(ReceiptStatus::Unknown);
        };
        let success = receipt.status();
        let mined = ReceiptStatus::Mined(MinedOutcome { success, block_number, block_hash });
        let Some(finalized) =
            self.provider.get_block_by_number(BlockNumberOrTag::Finalized).await?
        else {
            return Ok(mined);
        };
        if block_number > finalized.header.number {
            return Ok(mined);
        }
        let Some(canonical) = self.provider.get_block_by_number(block_number.into()).await? else {
            return Ok(mined);
        };
        if canonical.header.hash != block_hash {
            return Ok(mined);
        }
        Ok(ReceiptStatus::Finalized(FinalizedOutcome { success, block_number, block_hash }))
    }

    /// A missing receipt alone proves nothing: a load-balanced endpoint may lag, so the
    /// persisted bytes could still be included. Only a finalized transaction from this
    /// operator with the same nonce and a hash that is none of the settlement's envelope
    /// `hashes` proves none of its bytes can ever be included; a finalized envelope of its
    /// own is `Ours`. Every probe is pinned to a finalized height so a reorg between calls
    /// cannot forge evidence.
    async fn nonce_owner(&self, nonce: u64, hashes: &[B256]) -> Result<NonceOwner, OperatorError> {
        let Some(finalized) =
            self.provider.get_block_by_number(BlockNumberOrTag::Finalized).await?
        else {
            return Ok(NonceOwner::Free);
        };
        let head = finalized.header.number;
        let count_at = |height: u64| {
            self.provider.get_transaction_count(self.operator).block_id(height.into())
        };
        if count_at(head).await? <= nonce {
            return Ok(NonceOwner::Free);
        }
        // Gallop backwards from the finalized head: recent consumption is the common case and
        // keeps probes within the state window of non-archive nodes. `high` always has a
        // count above `nonce`; stop at the first probe at or below it.
        let mut high = head;
        let mut step = 1u64;
        let mut low = loop {
            if high == 0 {
                // Already consumed in the genesis state: no transaction to inspect.
                return Ok(NonceOwner::Free);
            }
            let probe = high.saturating_sub(step);
            if count_at(probe).await? <= nonce {
                break probe;
            }
            high = probe;
            step = step.saturating_mul(2);
        };
        // Binary-search the bracket for the first height whose count exceeds `nonce`.
        while high - low > 1 {
            let middle = low + (high - low) / 2;
            if count_at(middle).await? > nonce {
                high = middle;
            } else {
                low = middle;
            }
        }
        let Some(block) = self.provider.get_block_by_number(high.into()).full().await? else {
            return Ok(NonceOwner::Free);
        };
        for transaction in block.transactions.txns() {
            if transaction.inner.signer() == self.operator && transaction.inner.nonce() == nonce {
                let included = *transaction.inner.tx_hash();
                return Ok(if hashes.contains(&included) {
                    NonceOwner::Ours
                } else {
                    NonceOwner::Other { hash: included, block_number: high }
                });
            }
        }
        // The count moved without a matching transaction in the block: inconsistent endpoint
        // state. Treat as unproven; the next tick looks again.
        Ok(NonceOwner::Free)
    }

    async fn verify_cancel(
        &self,
        request: &CancelRequest<'_>,
        block: B256,
    ) -> Result<(), CancelError> {
        cancel::verify(&self.provider, request, self.chain_id, self.exchange, block).await
    }

    async fn permit_evidence(
        &self,
        policy: Address,
        permit: &PermitRecord,
        block: B256,
    ) -> Result<PermitEvidence, BackstopError> {
        let block = BlockId::hash_canonical(block);
        let pool = BinaryLmsr::new(permit.pool, &self.provider);
        let policy = TradingPolicy::new(policy, &self.provider);
        let (nonce, generation, policy_epoch) = futures::try_join!(
            async { pool.nonces(permit.trader).block(block).call().await },
            async { policy.generation(permit.pool).block(block).call().await },
            async { pool.policyEpoch().block(block).call().await },
        )?;
        Ok(PermitEvidence { nonce, generation, policy_epoch })
    }

    async fn has_code(&self, address: Address, block: B256) -> Result<bool, TransportError> {
        let code = self.provider.get_code_at(address).block_id(BlockId::hash_canonical(block));
        Ok(!code.await?.is_empty())
    }

    async fn pool_reads(
        &self,
        policy: Address,
        pool: Address,
        block: B256,
    ) -> Result<Option<PoolReads>, BackstopError> {
        let block = BlockId::hash_canonical(block);
        if self.provider.get_code_at(pool).block_id(block).await?.is_empty() {
            return Ok(None);
        }
        let policy = TradingPolicy::new(policy, &self.provider);
        let contract = BinaryLmsr::new(pool, &self.provider);
        // The market check may revert; that is an answer, not a failure of the other reads.
        let (reads, market) = futures::join!(
            async {
                futures::try_join!(
                    async { contract.conditionId().block(block).call().await },
                    async { contract.policySigner().block(block).call().await },
                    async { contract.admission().block(block).call().await },
                    async { contract.cutoff().block(block).call().await },
                    async { policy.settings(pool).block(block).call().await },
                    async { policy.generation(pool).block(block).call().await },
                )
            },
            async { policy.checkMarket(pool).block(block).call().await },
        );
        let (condition, policy_signer, admission, cutoff, settings, generation) = reads?;
        Ok(Some(PoolReads {
            condition,
            policy_signer,
            admission,
            cutoff,
            settings,
            generation,
            market: reverting(market)?.map(|_| ()),
        }))
    }

    /// A reverting `checkMarket` is reported as [`PoolQuote::Closed`] whatever the other
    /// reads returned; otherwise a failed timestamp or evidence read is an error and only
    /// the quote itself may carry a revert.
    async fn pool_quote(
        &self,
        policy: Address,
        pool: Address,
        trade: &PoolTrade,
        block: B256,
    ) -> Result<PoolQuote, BackstopError> {
        let pinned = BlockId::hash_canonical(block);
        let contract = BinaryLmsr::new(pool, &self.provider);
        let policy = TradingPolicy::new(policy, &self.provider);
        let (market, header, nonce, generation, epoch, output) = futures::join!(
            async { policy.checkMarket(pool).block(pinned).call().await },
            async { self.provider.get_block_by_hash(block).await },
            async { contract.nonces(trade.trader).block(pinned).call().await },
            async { policy.generation(pool).block(pinned).call().await },
            async { contract.policyEpoch().block(pinned).call().await },
            async {
                match trade.amount {
                    Amount::Collateral(collateral) => {
                        contract
                            .quoteBuy(trade.outcome, collateral.raw())
                            .block(pinned)
                            .call()
                            .await
                    }
                    Amount::Shares(shares) => {
                        contract.quoteSell(trade.outcome, shares.raw()).block(pinned).call().await
                    }
                }
            },
        );
        if let Err(revert) = reverting(market)? {
            return Ok(PoolQuote::Closed(revert));
        }
        let timestamp = header?.ok_or(BackstopError::UnknownBlock(block))?.header.timestamp;
        let evidence =
            PermitEvidence { nonce: nonce?, generation: generation?, policy_epoch: epoch? };
        Ok(PoolQuote::Open(OpenQuote { timestamp, evidence, output: reverting(output)? }))
    }

    async fn permit_digests(
        &self,
        policy: Address,
        pool: Address,
        permit: &Permit,
        block: B256,
    ) -> Result<PermitDigests, BackstopError> {
        let block = BlockId::hash_canonical(block);
        let contract = BinaryLmsr::new(pool, &self.provider);
        let policy = TradingPolicy::new(policy, &self.provider);
        let (trade, policy) = futures::try_join!(
            async {
                contract
                    .tradeDigest(
                        permit.trader,
                        permit.isBuy,
                        permit.outcome,
                        permit.amount,
                        permit.minimum,
                        permit.deadline,
                        permit.nonce,
                    )
                    .block(block)
                    .call()
                    .await
            },
            async { policy.authorizationDigest(pool, permit.clone()).block(block).call().await },
        )?;
        Ok(PermitDigests { trade, policy })
    }

    async fn pool_state(&self, pool: Address, block: B256) -> Result<PoolState, BackstopError> {
        let pinned = BlockId::hash_canonical(block);
        let pool = BinaryLmsr::new(pool, &self.provider);
        let share = U256::from(SHARE);
        let (yes_buy, no_buy, yes_sell, no_sell, yes_reserve, no_reserve, b_wad) = futures::join!(
            async { pool.quoteBuy(0, share).block(pinned).call().await },
            async { pool.quoteBuy(1, share).block(pinned).call().await },
            async { pool.quoteSell(0, share).block(pinned).call().await },
            async { pool.quoteSell(1, share).block(pinned).call().await },
            async { pool.reserve(U256::ZERO).block(pinned).call().await },
            async { pool.reserve(U256::from(1)).block(pinned).call().await },
            async { pool.bWad().block(pinned).call().await },
        );
        Ok(PoolState {
            b_wad: b_wad?,
            buy_one: [reverting(yes_buy)?.ok().map(Shares), reverting(no_buy)?.ok().map(Shares)],
            sell_one: [
                reverting(yes_sell)?.ok().map(Collateral),
                reverting(no_sell)?.ok().map(Collateral),
            ],
            reserves: [Shares(yes_reserve?), Shares(no_reserve?)],
        })
    }

    async fn collateral_balance(
        &self,
        token: Address,
        account: Address,
        block: B256,
    ) -> Result<U256, alloy::contract::Error> {
        CollateralToken::new(token, &self.provider)
            .balanceOf(account)
            .block(BlockId::hash_canonical(block))
            .call()
            .await
    }

    async fn pool_status(
        &self,
        pool: Address,
        block: B256,
    ) -> Result<PoolStatus, alloy::contract::Error> {
        let pinned = BlockId::hash_canonical(block);
        let pool = BinaryLmsr::new(pool, &self.provider);
        let (b_wad, paused) =
            futures::try_join!(async { pool.bWad().block(pinned).call().await }, async {
                pool.paused().block(pinned).call().await
            },)?;
        Ok(PoolStatus { funded: !b_wad.is_zero(), paused })
    }
}

/// Separate a contract failure that carried revert data (an answer, named) from a transport
/// or provider error (a failure).
fn reverting<T>(
    result: Result<T, alloy::contract::Error>,
) -> Result<Result<T, RevertName>, BackstopError> {
    match result {
        Ok(value) => Ok(Ok(value)),
        Err(error) => match error.as_revert_data() {
            Some(data) => Ok(Err(RevertName(decode_revert(&data)))),
            None => Err(error.into()),
        },
    }
}

/// Name of the custom error in `data`, decoded against the `BinaryLmsr` and `TradingPolicy`
/// ABIs; `unknown` for a selector neither declares.
fn decode_revert(data: &[u8]) -> String {
    let debug = if let Ok(error) = BinaryLmsr::BinaryLmsrErrors::abi_decode(data) {
        format!("{error:?}")
    } else if let Ok(error) = TradingPolicy::TradingPolicyErrors::abi_decode(data) {
        format!("{error:?}")
    } else {
        tracing::debug!(selector = %alloy::hex::encode_prefixed(data.get(..4).unwrap_or_default()), "Backstop revert with an unknown selector");
        return "unknown".into();
    };
    // The generated enums derive `Debug` as `Variant(Payload)`; the variant is the name.
    debug.split(['(', ' ', '{']).next().unwrap_or_default().to_owned()
}

#[cfg(test)]
mod tests {
    use alloy::sol_types::SolError;

    use super::*;

    #[test]
    fn reverts_decode_to_pool_or_policy_error_names() {
        let limits = BinaryLmsr::NumericalLimits.abi_encode();
        assert_eq!(decode_revert(&limits), "NumericalLimits");
        assert_eq!(decode_revert(&BinaryLmsr::NotFunded.abi_encode()), "NotFunded");
        assert_eq!(decode_revert(&BinaryLmsr::MarketClosed.abi_encode()), "MarketClosed");
        assert_eq!(decode_revert(&TradingPolicy::PolicyNotReady.abi_encode()), "PolicyNotReady");
        assert_eq!(decode_revert(&[0xde, 0xad, 0xbe, 0xef]), "unknown");
        assert_eq!(decode_revert(&[]), "unknown");
    }

    #[test]
    fn revert_data_is_an_answer_and_anything_else_a_failure() {
        // An `eth_call` revert arrives as an error response carrying the revert data.
        let response = serde_json::json!({
            "code": 3,
            "message": "execution reverted",
            "data": alloy::hex::encode_prefixed(BinaryLmsr::Paused.abi_encode()),
        });
        let paused = alloy::contract::Error::TransportError(TransportError::ErrorResp(
            serde_json::from_value(response).unwrap(),
        ));
        assert_eq!(reverting::<()>(Err(paused)).unwrap(), Err(RevertName("Paused".into())));
        let transport = alloy::contract::Error::TransportError(TransportError::local_usage_str(
            "connection refused",
        ));
        assert!(matches!(reverting::<()>(Err(transport)), Err(BackstopError::Provider(_))));
        assert_eq!(reverting(Ok(7u8)).unwrap(), Ok(7));
    }
}
