//! Startup verification of the configured pools against the policy, keyed by condition. The
//! reads come from [`Chain::pool_reads`]; every decision here is pure.

use std::{collections::HashMap, fmt, time::Duration};

use alloy::primitives::{Address, B256, FixedBytes, U256};
use book_types::{ConditionId, Module};

use super::BackstopError;
use crate::chain::{Chain, PoolReads};

/// Market kind the policy stores for a `BinaryLmsr` pool (`MarketKinds.BINARY`).
const KIND_BINARY: u8 = 0;

/// A verified managed pool and the policy settings that bound its permits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PoolInfo {
    /// `BinaryLmsr` pool address.
    pub pool: Address,
    /// Binary condition the pool prices; the Exchange condition it backstops.
    pub condition: ConditionId,
    /// Exclusive trading cutoff in Unix seconds; no permit may have `deadline ≥ cutoff`.
    pub cutoff: u64,
    /// Policy `maxLifetime` in seconds.
    pub max_lifetime: u32,
    /// Policy `maxSlippageBps`; a request above it is invalid.
    pub max_slippage_bps: u16,
    /// Policy `maxAmount`: input cap in six-decimal atoms that applies to either asset
    /// (collateral for buys, shares for sells), hence untyped. A larger residual is capped
    /// and the rest stays unmatched.
    pub max_amount: U256,
    /// Permit lifetime used for this pool in seconds: the configured lifetime clamped to
    /// [`Self::max_lifetime`].
    pub lifetime: u64,
}

/// Why a configured pool was refused at startup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PoolRejection {
    /// No contract code at the address.
    NoCode,
    /// `conditionId()` is not a binary-module condition.
    NotBinary(FixedBytes<31>),
    /// `settings(pool).kind` is not binary.
    Kind(u8),
    /// `settings(pool).signer` is not the configured signer.
    Signer {
        /// Signer the policy expects.
        expected: Address,
        /// Signer this service holds.
        actual: Address,
    },
    /// `pool.policySigner()` is not the policy.
    PolicySigner(Address),
    /// `pool.admission()` is not the policy.
    Admission(Address),
    /// `generation(pool) == 0`: the policy never admitted the pool.
    NotAdmitted,
}

impl fmt::Display for PoolRejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoCode => write!(f, "no contract code at the pool address"),
            Self::NotBinary(condition) => {
                write!(f, "pool condition {condition} is not a binary condition")
            }
            Self::Kind(kind) => write!(f, "policy settings kind {kind} is not binary (0)"),
            Self::Signer { expected, actual } => {
                write!(f, "policy settings signer is {expected}, this service signs as {actual}")
            }
            Self::PolicySigner(actual) => {
                write!(f, "pool policySigner is {actual}, not the configured policy")
            }
            Self::Admission(actual) => {
                write!(f, "pool admission is {actual}, not the configured policy")
            }
            Self::NotAdmitted => {
                write!(f, "policy generation is zero; the pool was never admitted")
            }
        }
    }
}

impl PoolInfo {
    /// Decide whether the reads describe a pool this service may issue permits for.
    pub(super) fn verify(
        pool: Address,
        reads: &PoolReads,
        policy: Address,
        signer: Address,
        lifetime: Duration,
    ) -> Result<Self, PoolRejection> {
        let condition = ConditionId(reads.condition);
        if condition.module() != Some(Module::Binary) {
            return Err(PoolRejection::NotBinary(reads.condition));
        }
        if reads.settings.kind != KIND_BINARY {
            return Err(PoolRejection::Kind(reads.settings.kind));
        }
        if reads.settings.signer != signer {
            return Err(PoolRejection::Signer { expected: reads.settings.signer, actual: signer });
        }
        if reads.policy_signer != policy {
            return Err(PoolRejection::PolicySigner(reads.policy_signer));
        }
        if reads.admission != policy {
            return Err(PoolRejection::Admission(reads.admission));
        }
        if reads.generation.is_zero() {
            return Err(PoolRejection::NotAdmitted);
        }
        let max_lifetime = reads.settings.maxLifetime;
        Ok(Self {
            pool,
            condition,
            cutoff: reads.cutoff.saturating_to(),
            max_lifetime,
            max_slippage_bps: reads.settings.maxSlippageBps,
            max_amount: reads.settings.maxAmount,
            lifetime: lifetime.as_secs().min(u64::from(max_lifetime)),
        })
    }
}

/// Verified pools by condition.
#[derive(Debug, Default)]
pub(super) struct Registry {
    by_condition: HashMap<ConditionId, PoolInfo>,
}

impl Registry {
    /// Read and verify every configured pool at one block. Fails on the first pool the
    /// policy does not vouch for, naming it; two pools on one condition are refused too. A
    /// vouched pool whose `checkMarket` currently reverts is registered with a warning:
    /// quotes decline until it passes.
    pub(super) async fn load(
        chain: &dyn Chain,
        policy: Address,
        pools: &[Address],
        signer: Address,
        lifetime: Duration,
        block: B256,
    ) -> Result<Self, BackstopError> {
        let mut registry = Self::default();
        for &pool in pools {
            let Some(reads) = chain.pool_reads(policy, pool, block).await? else {
                return Err(BackstopError::Pool { pool, reason: PoolRejection::NoCode });
            };
            let info = PoolInfo::verify(pool, &reads, policy, signer, lifetime)
                .map_err(|reason| BackstopError::Pool { pool, reason })?;
            let (condition, cutoff, permit_lifetime) = (info.condition, info.cutoff, info.lifetime);
            registry.insert(info)?;
            match &reads.market {
                Ok(()) => {
                    tracing::info!(%pool, condition = %condition.0, cutoff, lifetime = permit_lifetime, "Backstop pool registered")
                }
                Err(revert) => {
                    tracing::warn!(%pool, condition = %condition.0, %revert, "Backstop pool registered but checkMarket currently reverts; quotes decline until it passes")
                }
            }
        }
        Ok(registry)
    }

    pub(super) fn insert(&mut self, info: PoolInfo) -> Result<(), BackstopError> {
        let condition = info.condition;
        if let Some(first) = self.by_condition.get(&condition) {
            return Err(BackstopError::DuplicateCondition {
                condition,
                first: first.pool,
                second: info.pool,
            });
        }
        self.by_condition.insert(condition, info);
        Ok(())
    }

    pub(super) fn get(&self, condition: ConditionId) -> Option<&PoolInfo> {
        self.by_condition.get(&condition)
    }

    pub(super) fn len(&self) -> usize {
        self.by_condition.len()
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = &PoolInfo> {
        self.by_condition.values()
    }
}

#[cfg(test)]
mod tests {
    use crate::contracts::lmsr::TradingPolicy;

    use super::*;

    const POOL: Address = Address::repeat_byte(0x01);
    const POLICY: Address = Address::repeat_byte(0x02);
    const SIGNER: Address = Address::repeat_byte(0x03);

    fn binary_condition() -> FixedBytes<31> {
        let mut raw = [0u8; 31];
        raw[0] = Module::Binary as u8;
        raw[1..17].copy_from_slice(&[0xAB; 16]);
        FixedBytes(raw)
    }

    fn reads() -> PoolReads {
        PoolReads {
            condition: binary_condition(),
            policy_signer: POLICY,
            admission: POLICY,
            cutoff: U256::from(1_700_000_000u64),
            settings: TradingPolicy::Settings {
                kind: 0,
                binaryResolver: Address::repeat_byte(0x09),
                negRiskResolver: Address::ZERO,
                signer: SIGNER,
                maxLifetime: 45,
                maxSlippageBps: 100,
                maxAmount: U256::from(1_000_000_000u64),
            },
            generation: U256::from(1u64),
            market: Ok(()),
        }
    }

    fn verify(reads: &PoolReads, lifetime: u64) -> Result<PoolInfo, PoolRejection> {
        PoolInfo::verify(POOL, reads, POLICY, SIGNER, Duration::from_secs(lifetime))
    }

    #[test]
    fn a_vouched_pool_is_registered_with_its_clamped_lifetime() {
        let info = verify(&reads(), 30).unwrap();
        assert_eq!(
            info,
            PoolInfo {
                pool: POOL,
                condition: ConditionId(binary_condition()),
                cutoff: 1_700_000_000,
                max_lifetime: 45,
                max_slippage_bps: 100,
                max_amount: U256::from(1_000_000_000u64),
                lifetime: 30,
            }
        );
        assert_eq!(verify(&reads(), 60).unwrap().lifetime, 45);
        assert_eq!(verify(&reads(), 45).unwrap().lifetime, 45);
    }

    #[test]
    fn every_policy_binding_is_checked_in_order() {
        let mut neg_risk = reads();
        neg_risk.condition.0[0] = Module::NegRisk as u8;
        assert_eq!(verify(&neg_risk, 30), Err(PoolRejection::NotBinary(neg_risk.condition)));
        let mut kind = reads();
        kind.settings.kind = 1;
        assert_eq!(verify(&kind, 30), Err(PoolRejection::Kind(1)));
        let mut signer = reads();
        signer.settings.signer = Address::repeat_byte(0x44);
        assert_eq!(
            verify(&signer, 30),
            Err(PoolRejection::Signer { expected: Address::repeat_byte(0x44), actual: SIGNER })
        );
        let mut policy_signer = reads();
        policy_signer.policy_signer = SIGNER;
        assert_eq!(verify(&policy_signer, 30), Err(PoolRejection::PolicySigner(SIGNER)));
        let mut admission = reads();
        admission.admission = Address::ZERO;
        assert_eq!(verify(&admission, 30), Err(PoolRejection::Admission(Address::ZERO)));
        let mut unadmitted = reads();
        unadmitted.generation = U256::ZERO;
        assert_eq!(verify(&unadmitted, 30), Err(PoolRejection::NotAdmitted));
        let message =
            PoolRejection::Signer { expected: Address::repeat_byte(0x44), actual: SIGNER }
                .to_string();
        assert!(message.contains("0x4444") && message.contains("0x0303"), "{message}");
    }

    #[test]
    fn two_pools_on_one_condition_are_refused() {
        let mut registry = Registry::default();
        let first = verify(&reads(), 30).unwrap();
        registry.insert(first.clone()).unwrap();
        let second = PoolInfo { pool: Address::repeat_byte(0x05), ..first.clone() };
        assert!(matches!(
            registry.insert(second),
            Err(BackstopError::DuplicateCondition { condition, first: a, second: b })
                if condition == first.condition && a == POOL && b == Address::repeat_byte(0x05)
        ));
        assert_eq!(registry.len(), 1);
        assert_eq!(registry.get(first.condition), Some(&first));
        let mut other = reads();
        other.condition.0[1] = 0xCD;
        registry
            .insert(PoolInfo { pool: Address::repeat_byte(0x06), ..verify(&other, 30).unwrap() })
            .unwrap();
        assert_eq!(registry.len(), 2);
        assert_eq!(registry.get(ConditionId(FixedBytes([0u8; 31]))), None);
    }
}
