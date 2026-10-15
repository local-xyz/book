//! Local operator signing. Nothing here touches the network: fee estimates, broadcasts, and
//! receipt reads live behind [`crate::chain::Chain`], and durable nonce ownership belongs to
//! the service.

use std::fmt;

use alloy::{
    consensus::{SignableTransaction, TxEip1559, TxEnvelope},
    eips::{Decodable2718, Encodable2718},
    network::TxSigner,
    primitives::{Address, B256, Bytes, TxKind, U256, keccak256},
    signers::local::PrivateKeySigner,
};

use crate::{
    exchange::PreparedMatch,
    storage::{SettlementFees, SettlementRecord},
};

/// Minimum fee increase of a replacement envelope, in thousandths: 12.5%, above the 10%
/// most nodes require before they accept a same-nonce replacement.
const BUMP_NUMERATOR: u128 = 1_125;
const BUMP_DENOMINATOR: u128 = 1_000;

/// A fully signed transaction. Persist every field before broadcasting it.
#[derive(Clone)]
pub struct SignedSubmission {
    /// Hash of the exact signed EIP-2718 bytes.
    pub hash: B256,
    /// Signed wire bytes to retain and rebroadcast unchanged during recovery.
    pub raw_transaction: Bytes,
    /// Operator account nonce reserved for this transaction.
    pub nonce: u64,
}

impl fmt::Debug for SignedSubmission {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SignedSubmission")
            .field("hash", &self.hash)
            .field("nonce", &self.nonce)
            .finish_non_exhaustive()
    }
}

/// A receipt whose block is canonical and at or below the provider's finalized head.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FinalizedOutcome {
    /// Whether execution succeeded; false means a finalized on-chain revert.
    pub success: bool,
    /// Canonical inclusion height.
    pub block_number: u64,
    /// Canonical inclusion block hash.
    pub block_hash: B256,
}

/// A receipt observed at `latest` that is not yet finalized. It may change or vanish.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MinedOutcome {
    /// Whether execution succeeded in the observed block.
    pub success: bool,
    /// Observed inclusion height.
    pub block_number: u64,
    /// Observed inclusion block hash.
    pub block_hash: B256,
}

/// Who holds an operator nonce in finalized history.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NonceOwner {
    /// No finalized transaction holds the nonce, or the holder cannot be proven. Keep
    /// rebroadcasting.
    Free,
    /// The persisted transaction itself is finalized; its receipt will surface shortly.
    Ours,
    /// A different transaction is finalized at this nonce: the persisted bytes are dead.
    Other {
        /// Hash of the transaction that consumed the nonce.
        hash: B256,
        /// Finalized block that included it.
        block_number: u64,
    },
}

/// What the chain currently reports for a persisted transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReceiptStatus {
    /// No receipt, or a receipt without inclusion data: keep rebroadcasting the bytes.
    Unknown,
    /// A receipt above the finalized head or in a non-canonical block: wait for finality.
    Mined(MinedOutcome),
    /// A receipt in a finalized canonical block: apply the outcome exactly once.
    Finalized(FinalizedOutcome),
}

/// Failure to prepare, broadcast, or determine finality. Errors never prove a revert.
#[derive(Debug, thiserror::Error)]
pub enum OperatorError {
    /// The configured endpoint returned an RPC or transport failure.
    #[error(transparent)]
    Transport(#[from] alloy::transports::TransportError),
    /// Reading Exchange operator authorization failed.
    #[error(transparent)]
    Contract(#[from] alloy::contract::Error),
    /// Local transaction signing failed.
    #[error(transparent)]
    Signing(#[from] alloy::signers::Error),
    /// The endpoint is connected to a different chain.
    #[error("operator chain mismatch: expected {expected}, received {actual}")]
    ChainMismatch {
        /// Configured chain ID.
        expected: u64,
        /// Reported chain ID.
        actual: u64,
    },
    /// This signer is not authorized to match orders at the configured Exchange.
    #[error("operator is not authorized by Exchange")]
    Unauthorized,
    /// The simulated match belongs to a different operator or Exchange.
    #[error("prepared match does not belong to this operator and Exchange")]
    MatchMismatch,
    /// Persisted bytes or the RPC result disagree with the expected transaction hash.
    #[error("signed transaction hash mismatch")]
    HashMismatch,
    /// Gas estimation cannot be safely padded within the transaction gas range.
    #[error("gas estimate exceeds the supported range")]
    GasOverflow,
    /// Persisted envelope bytes do not decode as this operator's EIP-1559 call to the
    /// Exchange at the settlement's nonce; they cannot be re-signed.
    #[error("persisted envelope is not this settlement's Exchange transaction")]
    EnvelopeMismatch,
    /// The fee a replacement envelope needs exceeds the configured ceiling. Boxed so the
    /// 16-byte-aligned fees do not grow every error type that wraps this one.
    #[error("replacement fee {} wei/gas exceeds the cap of {} wei/gas", .0.required, .0.cap)]
    FeeCap(Box<FeeCap>),
}

/// Fees involved in a refused bump; see [`OperatorError::FeeCap`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FeeCap {
    /// `maxFeePerGas` the replacement would need.
    pub required: u128,
    /// Configured ceiling.
    pub cap: u128,
}

/// A fee-bumped replacement envelope and the parameters signed into it.
#[derive(Clone, Debug)]
pub struct Bumped {
    /// The signed replacement, ready to persist and then broadcast.
    pub submission: SignedSubmission,
    /// Fees and gas limit of the replacement.
    pub fees: SettlementFees,
}

/// The fields of a persisted envelope needed to re-sign it.
pub(crate) struct DecodedEnvelope {
    pub(crate) nonce: u64,
    pub(crate) input: Bytes,
    pub(crate) fees: SettlementFees,
}

/// Decode the record's current envelope and check it is an EIP-1559 call to `exchange` on
/// `chain_id` at the record's nonce. Only such bytes may be re-signed or re-estimated.
pub(crate) fn decode_envelope(
    record: &SettlementRecord,
    chain_id: u64,
    exchange: Address,
) -> Result<DecodedEnvelope, OperatorError> {
    let mut buffer = record.raw_transaction.as_ref();
    let envelope =
        TxEnvelope::decode_2718(&mut buffer).map_err(|_| OperatorError::EnvelopeMismatch)?;
    if !buffer.is_empty() {
        return Err(OperatorError::EnvelopeMismatch);
    }
    let Some(signed) = envelope.as_eip1559() else {
        return Err(OperatorError::EnvelopeMismatch);
    };
    // The bytes were produced by this signer at admission and persisted with their hash;
    // the recoverable fields are checked here, not the signature.
    let transaction = signed.tx();
    if transaction.chain_id != chain_id
        || transaction.to != TxKind::Call(exchange)
        || transaction.nonce != record.nonce
        || !transaction.value.is_zero()
    {
        return Err(OperatorError::EnvelopeMismatch);
    }
    Ok(DecodedEnvelope {
        nonce: transaction.nonce,
        input: transaction.input.clone(),
        fees: SettlementFees {
            max_fee_per_gas: transaction.max_fee_per_gas,
            max_priority_fee_per_gas: transaction.max_priority_fee_per_gas,
            gas_limit: transaction.gas_limit,
        },
    })
}

/// Signs locally; durable nonce ownership belongs to the service.
pub struct Operator {
    signer: PrivateKeySigner,
    chain_id: u64,
    exchange: Address,
}

impl fmt::Debug for Operator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Operator")
            .field("address", &self.address())
            .field("chain_id", &self.chain_id)
            .field("exchange", &self.exchange)
            .finish_non_exhaustive()
    }
}

/// Fee and gas parameters estimated for a prepared match before it is signed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Estimate {
    /// Estimated gas plus execution headroom.
    pub gas_limit: u64,
    /// Maximum total fee per gas.
    pub max_fee_per_gas: u128,
    /// Maximum priority fee per gas.
    pub max_priority_fee_per_gas: u128,
}

impl Operator {
    /// Construct an operator for one chain and Exchange. No network effects.
    pub fn new(signer: PrivateKeySigner, chain_id: u64, exchange: Address) -> Self {
        Self { signer, chain_id, exchange }
    }

    /// Public account address; signer credentials are never exposed.
    pub fn address(&self) -> Address {
        self.signer.address()
    }

    /// Re-sign the calldata and nonce of `record`'s current envelope with higher fees, so a
    /// node replaces the stuck bytes in its pool. Each fee is the larger of the current
    /// `estimate` and `previous` raised by 12.5% plus one wei (`previous` should be the
    /// per-field maximum over every envelope of the settlement, so a replacement always
    /// outbids all of them); the gas limit is the larger of the two. Fails with
    /// [`OperatorError::FeeCap`] when the required `maxFeePerGas` exceeds `cap`. The plan is
    /// never recomputed: the calldata is taken verbatim from the stored bytes. This never
    /// broadcasts; persist the result first.
    pub async fn bump(
        &self,
        record: &SettlementRecord,
        previous: &SettlementFees,
        estimate: &Estimate,
        cap: u128,
    ) -> Result<Bumped, OperatorError> {
        let envelope = decode_envelope(record, self.chain_id, self.exchange)?;
        let previous = previous.max(envelope.fees);
        let max_priority_fee_per_gas =
            estimate.max_priority_fee_per_gas.max(bumped(previous.max_priority_fee_per_gas));
        let max_fee_per_gas = estimate
            .max_fee_per_gas
            .max(bumped(previous.max_fee_per_gas))
            .max(max_priority_fee_per_gas);
        if max_fee_per_gas > cap {
            return Err(OperatorError::FeeCap(Box::new(FeeCap { required: max_fee_per_gas, cap })));
        }
        let fees = SettlementFees {
            max_fee_per_gas,
            max_priority_fee_per_gas,
            gas_limit: previous.gas_limit.max(estimate.gas_limit),
        };
        let mut transaction = TxEip1559 {
            chain_id: self.chain_id,
            nonce: envelope.nonce,
            gas_limit: fees.gas_limit,
            max_fee_per_gas: fees.max_fee_per_gas,
            max_priority_fee_per_gas: fees.max_priority_fee_per_gas,
            to: self.exchange.into(),
            value: U256::ZERO,
            input: envelope.input,
            ..Default::default()
        };
        let signature = self.signer.sign_transaction(&mut transaction).await?;
        let signed = TxEnvelope::Eip1559(transaction.into_signed(signature));
        let raw_transaction: Bytes = signed.encoded_2718().into();
        Ok(Bumped {
            submission: SignedSubmission {
                hash: keccak256(&raw_transaction),
                raw_transaction,
                nonce: envelope.nonce,
            },
            fees,
        })
    }

    /// Sign `prepared` locally with the caller's `nonce` and a prior fee `estimate`. No
    /// network access: the caller derives the nonce from the provider's pending count and
    /// its own unresolved settlements while holding the chain lock, and owns it durably
    /// only once the settlement commits. This never broadcasts.
    pub async fn sign(
        &self,
        prepared: &PreparedMatch,
        estimate: &Estimate,
        nonce: u64,
    ) -> Result<SignedSubmission, OperatorError> {
        if prepared.operator() != self.address() || prepared.exchange() != self.exchange {
            return Err(OperatorError::MatchMismatch);
        }
        let mut transaction = TxEip1559 {
            chain_id: self.chain_id,
            nonce,
            gas_limit: estimate.gas_limit,
            max_fee_per_gas: estimate.max_fee_per_gas,
            max_priority_fee_per_gas: estimate.max_priority_fee_per_gas,
            to: self.exchange.into(),
            value: U256::ZERO,
            input: prepared.calldata(),
            ..Default::default()
        };
        let signature = self.signer.sign_transaction(&mut transaction).await?;
        let envelope = TxEnvelope::Eip1559(transaction.into_signed(signature));
        let raw_transaction: Bytes = envelope.encoded_2718().into();
        Ok(SignedSubmission { hash: keccak256(&raw_transaction), raw_transaction, nonce })
    }
}

/// `fee` raised by the replacement minimum (12.5%) plus one wei, saturating.
fn bumped(fee: u128) -> u128 {
    fee.checked_mul(BUMP_NUMERATOR)
        .map_or(u128::MAX, |scaled| scaled / BUMP_DENOMINATOR)
        .saturating_add(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bumped_fees_exceed_the_replacement_minimum() {
        assert_eq!(bumped(0), 1);
        assert_eq!(bumped(1_000), 1_126);
        assert_eq!(bumped(8), 10);
        assert_eq!(bumped(u128::MAX), u128::MAX);
        for fee in [1u128, 7, 1_000_000_007, 30_000_000_000] {
            let raised = bumped(fee);
            assert!(raised * 1_000 > fee * 1_125, "{fee}");
            assert!(raised * 10 >= fee * 11, "{fee}");
        }
    }
}
