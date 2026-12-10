//! LMSR backstop: policy-permitted quotes for the part of an immediate order the book cannot
//! fill.
//!
//! The book is matched first; the residual (collateral for a buy, shares for a sell, in
//! six-decimal atoms) is offered to the `BinaryLmsr` pool registered for the order's
//! condition. When the pool's average price is no worse than the order's limit, the service
//! signs a `TradingPolicy` permit over the exact terms and returns it; the trader executes
//! `pool.buy`/`pool.sell` with it. The two legs are not atomic: the book leg is committed by
//! the operator, the backstop leg is best effort. A permit reserves nothing on the pool, can
//! expire or be invalidated before the trader submits, and the pool re-quotes at execution
//! enforcing the permit's minimum. The service's durable state is the permit (a nonce
//! reservation), never a pool fill.
//!
//! Every chain read of one quote happens at one canonical block hash, the same block the
//! integrator pinned for admission, so `issuedAt`, `nonce`, `generation`, the quote, and the
//! digests are consistent with each other. The reads themselves go through the
//! [`Chain`] port ([`Chain::pool_reads`], [`Chain::pool_quote`], [`Chain::permit_digests`],
//! [`Chain::pool_state`]); this module holds no provider, only the signer, the verified
//! registry, and the decisions: which revert closes the market, the limit test, the
//! minimum output, the EIP-712 digest, and the refusal to sign when the deployed policy
//! computes a different one.

use std::{fmt, sync::Arc};

use alloy::{
    primitives::{Address, B256, Bytes, U256},
    signers::{SignerSync, local::PrivateKeySigner},
    sol_types::Eip712Domain,
    transports::TransportError,
};
use book_types::{Amount, ConditionId, Price, Side, TakerFill};

use crate::{
    chain::{Chain, OpenQuote, PermitEvidence, PoolQuote, PoolTrade, RevertName},
    config::BackstopConfig,
    metrics::BackstopQuoteResult,
    types::rpc::{BackstopDepth, BackstopMarginal, BackstopQuote, HealthBackstop},
};

pub mod permit;
pub mod quote;
mod registry;
#[cfg(test)]
mod scripted;
pub use permit::Permit;
pub use registry::{PoolInfo, PoolRejection};

/// Failure to connect the backstop or to produce a quote. Declines are not errors; see
/// [`QuoteOutcome::Declined`].
#[derive(Debug, thiserror::Error)]
pub enum BackstopError {
    /// A provider request failed, or a view that never reverts did.
    #[error("backstop provider request failed: {0}")]
    Provider(#[from] alloy::contract::Error),
    /// The signer key file could not be read or parsed.
    #[error("backstop signer key: {0}")]
    Key(&'static str),
    /// The policy signer key is the operator key; the two roles must be separate.
    #[error("backstop signer {0} is the operator address; use a dedicated policy signer key")]
    SignerIsOperator(Address),
    /// The policy address has no deployed code.
    #[error("backstop policy {0} has no deployed code")]
    PolicyWithoutCode(Address),
    /// The policy does not vouch for a configured pool.
    #[error("backstop pool {pool}: {reason}")]
    Pool {
        /// The refused pool.
        pool: Address,
        /// What the policy or the pool reported.
        reason: PoolRejection,
    },
    /// Two configured pools price the same condition.
    #[error("backstop pools {first} and {second} both price condition {}", condition.0)]
    DuplicateCondition {
        /// Shared condition.
        condition: ConditionId,
        /// Pool registered first.
        first: Address,
        /// Pool that collided with it.
        second: Address,
    },
    /// The provider no longer serves the pinned block.
    #[error("pinned block {0} is not available from the provider")]
    UnknownBlock(B256),
    /// The requested slippage exceeds the pool's policy `maxSlippageBps`. A client error:
    /// the integrator reports it as invalid parameters.
    #[error("backstop slippage {requested} bps exceeds the policy maximum of {max} bps")]
    Slippage {
        /// Basis points the request asked for.
        requested: u16,
        /// Policy `maxSlippageBps` for the pool.
        max: u16,
    },
    /// The locally computed policy digest differs from `authorizationDigest` on chain: the
    /// deployed policy and this module disagree on the signing schema. Never sign.
    #[error("backstop policy digest for pool {pool} differs from the deployed schema")]
    DigestMismatch {
        /// Pool the permit was for.
        pool: Address,
        /// Digest computed here.
        local: B256,
        /// Digest the policy returned.
        on_chain: B256,
    },
    /// Local signing failed.
    #[error(transparent)]
    Signing(#[from] alloy::signers::Error),
}

impl From<TransportError> for BackstopError {
    fn from(error: TransportError) -> Self {
        Self::Provider(error.into())
    }
}

/// Why the pool was not offered the residual. Never an RPC error: the order gets its
/// book-only outcome and the response carries no `backstop` field.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeclineReason {
    /// No pool is registered for the condition.
    NoPool,
    /// The residual capped at the policy `maxAmount` is zero.
    Cap,
    /// `checkMarket` reverted, the pool reported itself closed or paused, or no permit could
    /// expire before the pool's cutoff.
    Closed,
    /// The pool's average price for the whole residual was worse than the order's limit.
    Price,
    /// The quote reverted with the named pool error (`NumericalLimits`, `NotFunded`,
    /// `InvalidInput`, ...), or `unknown` for a selector no LMSR ABI decodes.
    Revert(String),
}

impl DeclineReason {
    /// Label for [`crate::metrics::backstop_quote`].
    pub fn metric(&self) -> BackstopQuoteResult {
        match self {
            Self::NoPool => BackstopQuoteResult::DeclinedNoPool,
            Self::Cap => BackstopQuoteResult::DeclinedCap,
            Self::Closed => BackstopQuoteResult::DeclinedClosed,
            Self::Price => BackstopQuoteResult::DeclinedPrice,
            Self::Revert(_) => BackstopQuoteResult::DeclinedRevert,
        }
    }
}

/// Result of offering a residual to the pool.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QuoteOutcome {
    /// A permit was signed for the whole (capped) residual.
    Accepted(Box<IssuedPermit>),
    /// The pool was not offered the residual, or refused it.
    Declined(DeclineReason),
}

/// What the integrator asks the backstop to quote: the book's residual at its limit, for
/// one trader, at the admission block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QuoteRequest {
    /// Canonical block hash every read is pinned to; the admission snapshot.
    pub block: B256,
    /// Condition the order trades; selects the pool.
    pub condition: ConditionId,
    /// Account that will execute the permit: the order's maker.
    pub trader: Address,
    /// Native outcome index: `0` YES, `1` NO (the position identifier's last byte).
    pub outcome: u8,
    /// What the book left unfilled, in the taker's asset, which also selects the direction:
    /// collateral is spent for shares (`pool.buy`), shares for collateral (`pool.sell`).
    /// Zero declines with [`DeclineReason::Cap`].
    pub residual: Amount,
    /// Order limit in collateral per share (`admission::limit_price`).
    pub limit: Price,
    /// Output discount the trader accepts below the quote, in basis points; at most the
    /// pool's `maxSlippageBps`.
    pub slippage_bps: u16,
}

impl QuoteRequest {
    /// `Buy` for a collateral residual, `Sell` for a shares residual.
    pub fn side(&self) -> Side {
        match self.residual {
            Amount::Collateral(_) => Side::Buy,
            Amount::Shares(_) => Side::Sell,
        }
    }
}

/// A signed permit and everything the integrator persists and returns. Field semantics are
/// those of [`BackstopQuote`]; `trader`, `policy_epoch`, and the digests are for storage
/// and recovery (a permit is expired once `generation` or `policy_epoch` moves on chain).
#[derive(Clone, PartialEq, Eq)]
pub struct IssuedPermit {
    /// Pool to call.
    pub pool: Address,
    /// Policy that signed.
    pub policy: Address,
    /// Account bound to the permit.
    pub trader: Address,
    /// `Buy` → `pool.buy`, `Sell` → `pool.sell`.
    pub side: Side,
    /// Native outcome index.
    pub outcome: u8,
    /// Exact input, already capped: collateral for a buy, shares for a sell.
    pub amount: Amount,
    /// Output quoted at `block_hash`, in the counter-asset of `amount`: shares for a buy,
    /// collateral for a sell.
    pub quoted_output: Amount,
    /// Permit output floor, in the asset of `quoted_output`.
    pub minimum_output: Amount,
    /// Inclusive last execution timestamp, Unix seconds.
    pub deadline: u64,
    /// `pool.nonces(trader)` at `block_hash`.
    pub nonce: U256,
    /// Timestamp of `block_hash`, Unix seconds.
    pub issued_at: u64,
    /// `TradingPolicy.generation(pool)` at `block_hash`.
    pub generation: U256,
    /// `pool.policyEpoch()` at `block_hash`.
    pub policy_epoch: U256,
    /// Block every field was read at.
    pub block_hash: B256,
    /// `pool.tradeDigest(...)` at `block_hash`.
    pub trade_digest: B256,
    /// Signed policy digest, equal to `authorizationDigest(pool, permit)` at `block_hash`.
    pub policy_digest: B256,
    /// `abi.encode(Permit, signature)`.
    pub authorization: Bytes,
}

impl fmt::Debug for IssuedPermit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IssuedPermit")
            .field("pool", &self.pool)
            .field("trader", &self.trader)
            .field("side", &self.side)
            .field("outcome", &self.outcome)
            .field("amount", &self.amount)
            .field("quoted_output", &self.quoted_output)
            .field("minimum_output", &self.minimum_output)
            .field("deadline", &self.deadline)
            .field("nonce", &self.nonce)
            .field("generation", &self.generation)
            .field("policy_epoch", &self.policy_epoch)
            .field("block_hash", &self.block_hash)
            .finish_non_exhaustive()
    }
}

impl IssuedPermit {
    /// The response field for `orderbook_submitOrder`; the amounts drop their asset tags,
    /// which `side` carries on the wire.
    pub fn wire(&self) -> BackstopQuote {
        BackstopQuote {
            amount: self.amount.raw(),
            authorization: self.authorization.clone(),
            block_hash: self.block_hash,
            deadline: self.deadline,
            generation: self.generation,
            issued_at: self.issued_at,
            minimum_output: self.minimum_output.raw(),
            nonce: self.nonce,
            outcome: self.outcome,
            policy: self.policy,
            pool: self.pool,
            quoted_output: self.quoted_output.raw(),
            side: self.side,
        }
    }
}

/// A connected backstop: the policy signer, the verified pool registry, and the chain port
/// its reads go through. Shared between requests behind an `Arc`; every method takes `&self`.
pub struct Backstop {
    chain: Arc<dyn Chain>,
    policy: Address,
    signer: PrivateKeySigner,
    domain: Eip712Domain,
    registry: registry::Registry,
}

impl fmt::Debug for Backstop {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Backstop")
            .field("policy", &self.policy)
            .field("signer", &self.signer.address())
            .field("pools", &self.registry.len())
            .finish_non_exhaustive()
    }
}

/// Pool errors that mean the market is not open rather than that this quote failed.
const CLOSED_REVERTS: [&str; 3] = ["MarketClosed", "Paused", "PolicyNotReady"];

impl Backstop {
    /// Load the signer key, verify it is not the operator, and verify every configured pool
    /// against the policy at the chain's latest block. Fails with an error naming the first
    /// pool the policy does not vouch for. `config` must have passed `Config::validate`.
    /// `chain` is kept for quotes and depth reads.
    #[tracing::instrument(skip_all, fields(policy = %config.policy, pools = config.pools.len()))]
    pub async fn connect(
        chain: Arc<dyn Chain>,
        chain_id: u64,
        config: &BackstopConfig,
        operator: Address,
    ) -> Result<Self, BackstopError> {
        let key = std::fs::read_to_string(&config.signer_key_file)
            .map_err(|_| BackstopError::Key("cannot read the signer key file"))?;
        let signer: PrivateKeySigner =
            key.trim().parse().map_err(|_| BackstopError::Key("invalid signer key file"))?;
        if signer.address() == operator {
            return Err(BackstopError::SignerIsOperator(operator));
        }
        let block = chain.latest_block_hash().await?;
        if !chain.has_code(config.policy, block).await? {
            return Err(BackstopError::PolicyWithoutCode(config.policy));
        }
        let registry = registry::Registry::load(
            chain.as_ref(),
            config.policy,
            &config.pools,
            signer.address(),
            config.lifetime,
            block,
        )
        .await?;
        Ok(Self {
            domain: permit::domain(chain_id, config.policy),
            chain,
            policy: config.policy,
            signer,
            registry,
        })
    }

    /// Registered pool for `condition`, if any.
    pub fn pool(&self, condition: ConditionId) -> Option<&PoolInfo> {
        self.registry.get(condition)
    }

    /// Address the permits are signed with; equals `settings(pool).signer` for every pool.
    pub fn signer(&self) -> Address {
        self.signer.address()
    }

    /// `TradingPolicy` address.
    pub fn policy(&self) -> Address {
        self.policy
    }

    /// Number of registered pools.
    pub fn pools(&self) -> usize {
        self.registry.len()
    }

    /// Every registered pool, by ascending pool address.
    pub fn registered(&self) -> Vec<&PoolInfo> {
        let mut pools: Vec<_> = self.registry.iter().collect();
        pools.sort_unstable_by_key(|info| info.pool);
        pools
    }

    /// `diagnostics.backstop` of `orderbook_health` for a connected backstop, without permit
    /// counts (storage owns those; the integrator fills `permits`).
    pub fn diagnostics(&self) -> HealthBackstop {
        HealthBackstop {
            enabled: true,
            permits: Default::default(),
            policy: Some(self.policy),
            pools: self.registry.len() as u64,
            signer: Some(self.signer.address()),
        }
    }

    /// Offer the residual to the pool and, if its average price honours the limit, sign a
    /// permit for the whole capped amount.
    ///
    /// All reads are pinned to `request.block` through [`Chain::pool_quote`]: `checkMarket
    /// (pool)` (revert ⇒ `Closed`), the block timestamp, `nonces(trader)`, `generation(pool)`,
    /// `policyEpoch()`, and `quoteBuy`/`quoteSell` (revert ⇒ `Revert(name)`, or `Closed` for
    /// a closed or paused market). The limit test and the minimum follow [`quote::accepts`]
    /// and [`quote::minimum`]. Before signing, the local EIP-712 digest must equal
    /// `authorizationDigest(pool, permit)` at the block ([`Chain::permit_digests`];
    /// [`BackstopError::DigestMismatch`] otherwise). Transport failures are errors; every
    /// pool refusal is a decline.
    ///
    /// The integrator enforces "one outstanding permit per trader and pool" from storage;
    /// this method does not know about earlier permits.
    #[tracing::instrument(skip_all, fields(trader = %request.trader, side = ?request.side(), residual = %request.residual))]
    pub async fn quote(&self, request: &QuoteRequest) -> Result<QuoteOutcome, BackstopError> {
        let Some(info) = self.registry.get(request.condition) else {
            return Ok(QuoteOutcome::Declined(DeclineReason::NoPool));
        };
        if request.slippage_bps > info.max_slippage_bps {
            return Err(BackstopError::Slippage {
                requested: request.slippage_bps,
                max: info.max_slippage_bps,
            });
        }
        let Some(amount) = quote::cap(request.residual, info.max_amount) else {
            return Ok(QuoteOutcome::Declined(DeclineReason::Cap));
        };
        let side = request.side();
        let trade = PoolTrade { trader: request.trader, outcome: request.outcome, amount };
        let observed =
            match self.chain.pool_quote(self.policy, info.pool, &trade, request.block).await? {
                PoolQuote::Closed(revert) => {
                    tracing::debug!(%revert, "Backstop checkMarket reverts");
                    return Ok(QuoteOutcome::Declined(DeclineReason::Closed));
                }
                PoolQuote::Open(observed) => observed,
            };
        let OpenQuote {
            timestamp: issued_at,
            evidence: PermitEvidence { nonce, generation, policy_epoch },
            output,
        } = observed;
        // The pool's output is in the counter-asset of the input it was asked for.
        let trade = match output {
            Ok(output) => TakerFill::quoted(amount, output),
            Err(RevertName(name)) if CLOSED_REVERTS.contains(&name.as_str()) => {
                return Ok(QuoteOutcome::Declined(DeclineReason::Closed));
            }
            Err(RevertName(name)) => {
                tracing::debug!(revert = %name, "Backstop quote reverts");
                return Ok(QuoteOutcome::Declined(DeclineReason::Revert(name)));
            }
        };
        let output = trade.received();
        let deadline = issued_at.saturating_add(info.lifetime);
        if deadline >= info.cutoff || generation.is_zero() {
            return Ok(QuoteOutcome::Declined(DeclineReason::Closed));
        }
        if !quote::accepts(trade, request.limit) {
            return Ok(QuoteOutcome::Declined(DeclineReason::Price));
        }
        let Some(minimum) = quote::minimum(trade, request.limit, request.slippage_bps) else {
            return Ok(QuoteOutcome::Declined(DeclineReason::Price));
        };
        let permit = Permit {
            trader: request.trader,
            isBuy: side == Side::Buy,
            outcome: request.outcome,
            amount: amount.raw(),
            minimum: minimum.raw(),
            deadline: U256::from(deadline),
            nonce,
            issuedAt: U256::from(issued_at),
            quotedOutput: output.raw(),
        };
        let digests =
            self.chain.permit_digests(self.policy, info.pool, &permit, request.block).await?;
        let local =
            permit::policy_digest(&self.domain, digests.trade, issued_at, output.raw(), generation);
        if local != digests.policy {
            return Err(BackstopError::DigestMismatch {
                pool: info.pool,
                local,
                on_chain: digests.policy,
            });
        }
        let signature = self.signer.sign_hash_sync(&local)?;
        let authorization = permit::encode_authorization(&permit, &signature);
        Ok(QuoteOutcome::Accepted(Box::new(IssuedPermit {
            pool: info.pool,
            policy: self.policy,
            trader: request.trader,
            side,
            outcome: request.outcome,
            amount,
            quoted_output: output,
            minimum_output: minimum,
            deadline,
            nonce,
            issued_at,
            generation,
            policy_epoch,
            block_hash: request.block,
            trade_digest: digests.trade,
            policy_digest: local,
            authorization,
        })))
    }

    /// Pool state for `orderbook_getBook` at `block` ([`Chain::pool_state`]): one-share
    /// marginals per outcome, the reserves, and `bWad`. `None` when no pool is registered
    /// for `condition`. A side whose quote reverts is reported as `None`; reserve and `bWad`
    /// failures are errors.
    pub async fn depth(
        &self,
        block: B256,
        condition: ConditionId,
    ) -> Result<Option<BackstopDepth>, BackstopError> {
        let Some(info) = self.registry.get(condition) else {
            return Ok(None);
        };
        let state = self.chain.pool_state(info.pool, block).await?;
        let marginal = |outcome: usize| BackstopMarginal {
            ask: state.buy_one[outcome].and_then(quote::marginal_ask).map(Price::raw),
            bid: state.sell_one[outcome].map(|collateral| collateral.raw()),
        };
        Ok(Some(BackstopDepth {
            b_wad: state.b_wad,
            block_hash: block,
            no: marginal(1),
            pool: info.pool,
            reserves: state.reserves.map(|reserve| reserve.raw()),
            yes: marginal(0),
        }))
    }
}

#[cfg(test)]
mod tests {
    use book_types::{Collateral, Shares};

    use super::*;

    #[test]
    fn closed_reverts_name_the_pool_and_policy_errors_that_stop_a_market() {
        assert_eq!(CLOSED_REVERTS, ["MarketClosed", "Paused", "PolicyNotReady"]);
    }

    #[test]
    fn decline_reasons_map_to_metric_labels() {
        assert_eq!(DeclineReason::NoPool.metric(), BackstopQuoteResult::DeclinedNoPool);
        assert_eq!(DeclineReason::Cap.metric(), BackstopQuoteResult::DeclinedCap);
        assert_eq!(DeclineReason::Closed.metric(), BackstopQuoteResult::DeclinedClosed);
        assert_eq!(DeclineReason::Price.metric(), BackstopQuoteResult::DeclinedPrice);
        assert_eq!(
            DeclineReason::Revert("NumericalLimits".into()).metric(),
            BackstopQuoteResult::DeclinedRevert
        );
    }

    #[test]
    fn issued_permit_projects_every_wire_field() {
        let permit = IssuedPermit {
            pool: Address::repeat_byte(1),
            policy: Address::repeat_byte(2),
            trader: Address::repeat_byte(3),
            side: Side::Sell,
            outcome: 1,
            amount: Amount::Shares(Shares(U256::from(7_000_000u64))),
            quoted_output: Amount::Collateral(Collateral(U256::from(3_000_000u64))),
            minimum_output: Amount::Collateral(Collateral(U256::from(2_985_000u64))),
            deadline: 1_700_000_030,
            nonce: U256::from(4u64),
            issued_at: 1_700_000_000,
            generation: U256::from(2u64),
            policy_epoch: U256::from(5u64),
            block_hash: B256::repeat_byte(9),
            trade_digest: B256::repeat_byte(0xA),
            policy_digest: B256::repeat_byte(0xB),
            authorization: Bytes::from_static(&[1, 2, 3]),
        };
        let wire = permit.wire();
        assert_eq!(wire.pool, permit.pool);
        assert_eq!(wire.policy, permit.policy);
        assert_eq!(wire.side, Side::Sell);
        assert_eq!(wire.outcome, 1);
        assert_eq!(wire.amount, permit.amount.raw());
        assert_eq!(wire.quoted_output, permit.quoted_output.raw());
        assert_eq!(wire.minimum_output, permit.minimum_output.raw());
        assert_eq!(wire.deadline, permit.deadline);
        assert_eq!(wire.nonce, permit.nonce);
        assert_eq!(wire.issued_at, permit.issued_at);
        assert_eq!(wire.generation, permit.generation);
        assert_eq!(wire.block_hash, permit.block_hash);
        assert_eq!(wire.authorization, permit.authorization);
        let json = serde_json::to_value(&wire).unwrap();
        assert_eq!(json["side"], "sell");
        assert_eq!(json["amount"], "0x6acfc0");
        assert_eq!(json["deadline"], 1_700_000_030u64);
        assert_eq!(json["authorization"], "0x010203");
        assert!(!format!("{permit:?}").contains("authorization"));
    }
}
