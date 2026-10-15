//! The `TradingPolicy` envelope: EIP-712 digest, signing, and the `authorization` bytes.
//!
//! The policy signs `Policy(bytes32 tradeDigest, uint256 issuedAt, uint256 quotedOutput,
//! uint256 generation)` under the domain `("GridTradePolicy", "1", chainId, policy)`. The
//! `tradeDigest` is the pool's own EIP-712 hash of the trade terms (it folds the pool's
//! `policyEpoch` and `marketMetadata`), so it is read from the pool rather than recomputed.
//! The trader passes `abi.encode(Permit, signature)` to `buy`/`sell`; the pool forwards it
//! to `TradingPolicy.isValidSignature`, which decodes exactly that layout.

pub use crate::contracts::lmsr::TradingPolicy::Permit;
use alloy::{
    primitives::{Address, B256, Bytes, Signature, U256},
    sol_types::{Eip712Domain, SolStruct, SolValue, eip712_domain},
};

/// EIP-712 domain name of `TradingPolicy`.
pub const DOMAIN_NAME: &str = "GridTradePolicy";
/// EIP-712 domain version of `TradingPolicy`.
pub const DOMAIN_VERSION: &str = "1";

// Signing schema only; the struct never reaches a contract ABI.
alloy::sol! {
    /// `TradingPolicy.POLICY_TYPEHASH` struct.
    struct Policy {
        bytes32 tradeDigest;
        uint256 issuedAt;
        uint256 quotedOutput;
        uint256 generation;
    }
}

/// Policy domain bound to the chain and the `TradingPolicy` contract.
pub fn domain(chain_id: u64, policy: Address) -> Eip712Domain {
    eip712_domain! {
        name: DOMAIN_NAME,
        version: DOMAIN_VERSION,
        chain_id: chain_id,
        verifying_contract: policy,
    }
}

/// The digest `TradingPolicy.authorizationDigest(pool, permit)` returns: the EIP-712 hash of
/// the policy envelope over `trade_digest` (read from `pool.tradeDigest(...)`), the permit's
/// `issuedAt` and `quotedOutput`, and the policy's current `generation` for the pool.
pub fn policy_digest(
    domain: &Eip712Domain,
    trade_digest: B256,
    issued_at: u64,
    quoted_output: U256,
    generation: U256,
) -> B256 {
    Policy {
        tradeDigest: trade_digest,
        issuedAt: U256::from(issued_at),
        quotedOutput: quoted_output,
        generation,
    }
    .eip712_signing_hash(domain)
}

/// `abi.encode(Permit, signature)`: the `authorization` argument of `buy`/`sell`. The
/// signature is the 65-byte `r ‖ s ‖ v` form with `v ∈ {27, 28}`.
pub fn encode_authorization(permit: &Permit, signature: &Signature) -> Bytes {
    let signature = Bytes::copy_from_slice(&signature.as_bytes());
    (permit.clone(), signature).abi_encode_params().into()
}

#[cfg(test)]
mod tests {
    use alloy::{
        primitives::keccak256,
        signers::{SignerSync, local::PrivateKeySigner},
        sol_types::SolType,
    };

    use super::*;

    const CHAIN_ID: u64 = 31_337;
    const POLICY: Address = Address::repeat_byte(0x70);
    /// `policy_digest(domain(31337, 0x70…70), 0x42…42, 1_700_000_000, 8_333_333, 2)`.
    ///
    /// Derived independently of alloy with Foundry's `cast` (keccak and abi-encode only):
    /// `DS = keccak(abi.encode(keccak("EIP712Domain(string name,string version,uint256
    /// chainId,address verifyingContract)"), keccak("GridTradePolicy"), keccak("1"), 31337,
    /// 0x70…70))`, `SH = keccak(abi.encode(keccak("Policy(bytes32 tradeDigest,uint256
    /// issuedAt,uint256 quotedOutput,uint256 generation)"), 0x42…42, 1700000000, 8333333,
    /// 2))`, digest = `keccak(0x1901 ‖ DS ‖ SH)`.
    const PINNED_DIGEST: &str =
        "0x2f6713048346098c84f21cea454c2182c0cb5cc90f3cc5c8df4a1dac797b6ce2";

    fn word(value: U256) -> [u8; 32] {
        value.to_be_bytes()
    }

    /// EIP-712 from first principles, independent of alloy's `SolStruct` machinery:
    /// `keccak256("\x19\x01" ‖ domainSeparator ‖ structHash)` with the domain separator over
    /// `EIP712Domain(string name,string version,uint256 chainId,address verifyingContract)`
    /// (solady's `EIP712._domainSeparator` with the default field set) and the struct hash
    /// over `TradingPolicy.POLICY_TYPEHASH`, exactly as `_authorizationDigest` encodes it.
    fn manual_digest(trade_digest: B256, issued_at: u64, quoted: U256, generation: U256) -> B256 {
        let domain_typehash = keccak256(
            b"EIP712Domain(string name,string version,uint256 chainId,address verifyingContract)",
        );
        let mut domain = Vec::with_capacity(5 * 32);
        domain.extend_from_slice(domain_typehash.as_slice());
        domain.extend_from_slice(keccak256(DOMAIN_NAME.as_bytes()).as_slice());
        domain.extend_from_slice(keccak256(DOMAIN_VERSION.as_bytes()).as_slice());
        domain.extend_from_slice(&word(U256::from(CHAIN_ID)));
        domain.extend_from_slice(&word(U256::from_be_slice(POLICY.as_slice())));
        let separator = keccak256(&domain);
        let typehash = keccak256(
            b"Policy(bytes32 tradeDigest,uint256 issuedAt,uint256 quotedOutput,uint256 generation)",
        );
        let mut data = Vec::with_capacity(5 * 32);
        data.extend_from_slice(typehash.as_slice());
        data.extend_from_slice(trade_digest.as_slice());
        data.extend_from_slice(&word(U256::from(issued_at)));
        data.extend_from_slice(&word(quoted));
        data.extend_from_slice(&word(generation));
        let struct_hash = keccak256(&data);
        let mut message = Vec::with_capacity(2 + 64);
        message.extend_from_slice(&[0x19, 0x01]);
        message.extend_from_slice(separator.as_slice());
        message.extend_from_slice(struct_hash.as_slice());
        keccak256(&message)
    }

    fn permit() -> Permit {
        Permit {
            trader: Address::repeat_byte(0xAA),
            isBuy: true,
            outcome: 1,
            amount: U256::from(5_000_000u64),
            minimum: U256::from(8_250_000u64),
            deadline: U256::from(1_700_000_030u64),
            nonce: U256::from(3u64),
            issuedAt: U256::from(1_700_000_000u64),
            quotedOutput: U256::from(8_333_333u64),
        }
    }

    #[test]
    fn policy_digest_matches_a_hand_rolled_eip712_hash() {
        let trade_digest = B256::repeat_byte(0x42);
        let (issued_at, quoted, generation) =
            (1_700_000_000u64, U256::from(8_333_333u64), U256::from(2u64));
        let policy_domain = domain(CHAIN_ID, POLICY);
        let digest = policy_digest(&policy_domain, trade_digest, issued_at, quoted, generation);
        assert_eq!(digest, manual_digest(trade_digest, issued_at, quoted, generation));
        // Pinned output of the hand-rolled hash above for these inputs, so a change to the
        // domain constants or the struct schema is noticed even if both paths change together.
        assert_eq!(digest, PINNED_DIGEST.parse::<B256>().unwrap(), "{digest}");
        assert_ne!(
            digest,
            policy_digest(&policy_domain, trade_digest, issued_at + 1, quoted, generation)
        );
        assert_ne!(
            digest,
            policy_digest(
                &policy_domain,
                trade_digest,
                issued_at,
                quoted,
                generation + U256::from(1)
            )
        );
        assert_ne!(
            digest,
            policy_digest(
                &domain(CHAIN_ID + 1, POLICY),
                trade_digest,
                issued_at,
                quoted,
                generation
            )
        );
        let schema = Policy {
            tradeDigest: trade_digest,
            issuedAt: U256::ZERO,
            quotedOutput: U256::ZERO,
            generation: U256::ZERO,
        };
        assert_eq!(
            schema.eip712_type_hash(),
            keccak256(
                b"Policy(bytes32 tradeDigest,uint256 issuedAt,uint256 quotedOutput,uint256 generation)"
            )
        );
    }

    #[test]
    fn authorization_is_the_sequence_encoding_the_policy_decodes() {
        let signer = PrivateKeySigner::random();
        let digest = B256::repeat_byte(0x11);
        let signature = signer.sign_hash_sync(&digest).unwrap();
        let permit = permit();
        let authorization = encode_authorization(&permit, &signature);
        // Nine static permit words, the bytes offset, the bytes length, 65 bytes in 3 words.
        assert_eq!(authorization.len(), 32 * (9 + 1 + 1 + 3));
        assert_eq!(U256::from_be_slice(&authorization[9 * 32..10 * 32]), U256::from(10 * 32));
        assert_eq!(U256::from_be_slice(&authorization[10 * 32..11 * 32]), U256::from(65));
        let (decoded, bytes) =
            <(Permit, alloy::sol_types::sol_data::Bytes)>::abi_decode_params(&authorization)
                .unwrap();
        assert_eq!(decoded, permit);
        assert_eq!(bytes.as_ref(), signature.as_bytes());
        // The pool's checker recovers the signer from the 65-byte form.
        let recovered = Signature::try_from(bytes.as_ref())
            .unwrap()
            .recover_address_from_prehash(&digest)
            .unwrap();
        assert_eq!(recovered, signer.address());
        assert!(matches!(bytes[64], 27 | 28));
    }
}
