//! Maker-signed cancellations and authorizations: EIP-712 hashing and signature
//! verification.
//!
//! Mirrors Better Infra's `OrderbookCancels.ts`. The Exchange never accepts these types, so a
//! cancel signature cannot be replayed on-chain. The Exchange is still the `verifyingContract`
//! so that an ERC-1271 account whose checkers include the Exchange can sign orders and cancels
//! with the same key, and `isValidSignature` is called from the Exchange for the same reason.

use alloy::{
    eips::BlockId,
    primitives::{Address, B256, Bytes, FixedBytes, U256, fixed_bytes},
    providers::Provider,
    sol_types::{Eip712Domain, SolStruct, eip712_domain},
    transports::TransportError,
};
use book_types::SignatureType;

use crate::types::rpc::{Authorization, CancelAll, CancelMarket, CancelOrders};

/// EIP-712 domain name shared with the TypeScript client.
pub(crate) const DOMAIN_NAME: &str = "localxyz Orderbook";
/// EIP-712 domain version shared with the TypeScript client.
pub(crate) const DOMAIN_VERSION: &str = "1";
/// `IERC1271.isValidSignature` return value for a valid signature.
const ERC1271_MAGIC: FixedBytes<4> = fixed_bytes!("1626ba7e");

// Signing schemas only; these structs never reach a contract ABI.
mod eip712 {
    alloy::sol! {
        struct Authorize {
            uint256 timestamp;
        }

        struct CancelAll {
            uint256 timestamp;
        }

        struct CancelMarket {
            bytes32 conditionId;
            uint256 timestamp;
        }

        struct CancelOrders {
            bytes32[] orderHashes;
        }
    }
}

alloy::sol! {
    #[sol(rpc)]
    interface IERC1271 {
        function isValidSignature(bytes32 hash, bytes signature) external view returns (bytes4);
    }
}

/// Any cancellation or authorization message a maker can sign.
#[derive(Clone, Copy, Debug)]
pub enum CancelRequest<'a> {
    /// Let the maker read its own orders' signatures.
    Authorize(&'a Authorization),
    /// Withdraw the named orders.
    Orders(&'a CancelOrders),
    /// Withdraw every live order in one condition accepted at or before a timestamp.
    Market(&'a CancelMarket),
    /// Withdraw every live order accepted at or before a timestamp.
    All(&'a CancelAll),
}

impl CancelRequest<'_> {
    /// Maker that signed the request and how the signature is verified.
    pub(crate) fn authorization(&self) -> (Address, &Bytes, SignatureType) {
        let cancel = match self {
            Self::Orders(cancel) => {
                return (cancel.maker, &cancel.signature, cancel.signature_type);
            }
            Self::Authorize(authorization) => {
                return (
                    authorization.maker,
                    &authorization.signature,
                    authorization.signature_type,
                );
            }
            Self::Market(cancel) => &cancel.cancel,
            Self::All(cancel) => cancel,
        };
        (cancel.maker, &cancel.signature, cancel.signature_type)
    }
}

/// Why a cancellation signature was not accepted.
#[derive(Debug, thiserror::Error)]
pub enum CancelError {
    /// The signature is malformed or was not produced by the maker.
    #[error("cancellation signature is not valid for the maker")]
    BadSignature,
    /// A provider request failed.
    #[error(transparent)]
    Transport(#[from] TransportError),
    /// The maker account's `isValidSignature` call failed.
    #[error(transparent)]
    Contract(#[from] alloy::contract::Error),
}

/// Operator domain bound to the chain and the Exchange the orders were signed for.
pub(crate) fn domain(chain_id: u64, exchange: Address) -> Eip712Domain {
    eip712_domain! {
        name: DOMAIN_NAME,
        version: DOMAIN_VERSION,
        chain_id: chain_id,
        verifying_contract: exchange,
    }
}

/// The 31-byte condition left-padded to `bytes32`, as `OrderbookCancels.cancelMarket` does.
fn market_message(cancel: &CancelMarket) -> eip712::CancelMarket {
    eip712::CancelMarket {
        conditionId: B256::left_padding_from(cancel.condition_id.0.as_slice()),
        timestamp: U256::from(cancel.cancel.timestamp),
    }
}

/// EIP-712 digest the maker signs for `request`.
pub(crate) fn signing_hash(request: &CancelRequest<'_>, chain_id: u64, exchange: Address) -> B256 {
    let domain = domain(chain_id, exchange);
    match request {
        CancelRequest::Authorize(authorization) => {
            eip712::Authorize { timestamp: U256::from(authorization.timestamp) }
                .eip712_signing_hash(&domain)
        }
        CancelRequest::Orders(cancel) => {
            eip712::CancelOrders { orderHashes: cancel.hashes.clone() }.eip712_signing_hash(&domain)
        }
        CancelRequest::Market(cancel) => market_message(cancel).eip712_signing_hash(&domain),
        CancelRequest::All(cancel) => eip712::CancelAll { timestamp: U256::from(cancel.timestamp) }
            .eip712_signing_hash(&domain),
    }
}

/// Verifies the request's signature for its maker with the maker's declared signature type.
///
/// EOA: ECDSA recovery over the prehash must yield the maker.
/// ERC-1271: `eth_call` `IERC1271(maker).isValidSignature(hash, signature)` from the Exchange
/// at the canonical block `block`; it must return the magic value.
pub(crate) async fn verify<P: Provider>(
    provider: &P,
    request: &CancelRequest<'_>,
    chain_id: u64,
    exchange: Address,
    block: B256,
) -> Result<(), CancelError> {
    let hash = signing_hash(request, chain_id, exchange);
    let (maker, signature, signature_type) = request.authorization();
    match signature_type {
        SignatureType::Eoa => {
            let recovered = alloy::primitives::Signature::try_from(signature.as_ref())
                .and_then(|signature| signature.recover_address_from_prehash(&hash))
                .map_err(|_| CancelError::BadSignature)?;
            if recovered != maker {
                return Err(CancelError::BadSignature);
            }
            Ok(())
        }
        SignatureType::Erc1271 => {
            let magic = IERC1271::new(maker, provider.root().clone())
                .isValidSignature(hash, signature.clone())
                .from(exchange)
                .block(BlockId::hash_canonical(block))
                .call()
                .await?;
            if magic != ERC1271_MAGIC {
                return Err(CancelError::BadSignature);
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use alloy::{
        primitives::keccak256,
        providers::RootProvider,
        rpc::client::RpcClient,
        signers::{Signer, local::PrivateKeySigner},
        sol_types::SolValue,
        transports::mock::Asserter,
    };
    use book_types::ConditionId;

    use super::*;

    const CHAIN_ID: u64 = 31337;
    const EXCHANGE: Address = Address::repeat_byte(0xee);

    fn cancel_all(maker: Address, signature_type: SignatureType) -> CancelAll {
        CancelAll { maker, signature: Bytes::new(), signature_type, timestamp: 1_700_000_000 }
    }

    fn mocked(asserter: Asserter) -> RootProvider {
        RootProvider::new(RpcClient::mocked(asserter))
    }

    #[test]
    fn type_hashes_match_canonical_type_strings() {
        assert_eq!(
            eip712::Authorize { timestamp: U256::ZERO }.eip712_type_hash(),
            keccak256("Authorize(uint256 timestamp)")
        );
        assert_eq!(
            eip712::CancelAll { timestamp: U256::ZERO }.eip712_type_hash(),
            keccak256("CancelAll(uint256 timestamp)")
        );
        assert_eq!(
            eip712::CancelMarket { conditionId: B256::ZERO, timestamp: U256::ZERO }
                .eip712_type_hash(),
            keccak256("CancelMarket(bytes32 conditionId,uint256 timestamp)")
        );
        assert_eq!(
            eip712::CancelOrders { orderHashes: Vec::new() }.eip712_type_hash(),
            keccak256("CancelOrders(bytes32[] orderHashes)")
        );
    }

    #[test]
    fn cancel_orders_hash_matches_independent_typed_data_encoding() {
        let hashes = vec![B256::repeat_byte(1), B256::repeat_byte(2)];
        let cancel = CancelOrders {
            hashes: hashes.clone(),
            maker: Address::ZERO,
            signature: Bytes::new(),
            signature_type: SignatureType::Eoa,
        };
        // EIP-712: hashStruct = keccak256(typeHash ‖ encodeData); arrays encode as the hash of
        // their concatenated elements; digest = keccak256(0x1901 ‖ domainSeparator ‖ hashStruct).
        let type_hash = keccak256("CancelOrders(bytes32[] orderHashes)");
        let array_hash = keccak256([hashes[0].as_slice(), hashes[1].as_slice()].concat());
        let struct_hash = keccak256([type_hash.as_slice(), array_hash.as_slice()].concat());
        let separator = domain(CHAIN_ID, EXCHANGE).separator();
        let expected =
            keccak256([&[0x19, 0x01][..], separator.as_slice(), struct_hash.as_slice()].concat());
        assert_eq!(signing_hash(&CancelRequest::Orders(&cancel), CHAIN_ID, EXCHANGE), expected);
        assert_ne!(signing_hash(&CancelRequest::Orders(&cancel), CHAIN_ID + 1, EXCHANGE), expected);
    }

    #[test]
    fn authorize_hash_matches_the_ts_typed_data() {
        // `TypedData.getSignPayload(OrderbookCancels.authorize(...))` in packages/market.
        let authorization = Authorization {
            maker: Address::ZERO,
            signature: Bytes::new(),
            signature_type: SignatureType::Eoa,
            timestamp: 1_700_000_000,
        };
        assert_eq!(
            signing_hash(&CancelRequest::Authorize(&authorization), CHAIN_ID, EXCHANGE),
            "0x0e51f25c38dfba3fe22508f318abe773dc4ccee416d50a1e7669356a6bf2794e"
                .parse::<B256>()
                .unwrap()
        );
    }

    #[test]
    fn cancel_market_left_pads_the_condition_id() {
        let id = FixedBytes::<31>::repeat_byte(0x12);
        let cancel = CancelMarket {
            condition_id: ConditionId(id),
            cancel: cancel_all(Address::ZERO, SignatureType::Eoa),
        };
        let encoded = market_message(&cancel).eip712_encode_data();
        assert_eq!(encoded.len(), 64);
        assert_eq!(encoded[0], 0);
        assert_eq!(&encoded[1..32], id.as_slice());
        assert_eq!(&encoded[32..], U256::from(1_700_000_000u64).to_be_bytes::<32>());
    }

    #[tokio::test]
    async fn eoa_signature_round_trips_and_rejects_other_signers() {
        let signer = PrivateKeySigner::random();
        let other = PrivateKeySigner::random();
        let provider = mocked(Asserter::new());
        let mut cancel = cancel_all(signer.address(), SignatureType::Eoa);
        let hash = signing_hash(&CancelRequest::All(&cancel), CHAIN_ID, EXCHANGE);

        cancel.signature = signer.sign_hash(&hash).await.unwrap().as_bytes().into();
        verify(&provider, &CancelRequest::All(&cancel), CHAIN_ID, EXCHANGE, B256::ZERO)
            .await
            .unwrap();
        // The domain binds the signature to one chain and Exchange.
        assert!(matches!(
            verify(&provider, &CancelRequest::All(&cancel), CHAIN_ID + 1, EXCHANGE, B256::ZERO)
                .await,
            Err(CancelError::BadSignature)
        ));

        cancel.signature = other.sign_hash(&hash).await.unwrap().as_bytes().into();
        assert!(matches!(
            verify(&provider, &CancelRequest::All(&cancel), CHAIN_ID, EXCHANGE, B256::ZERO).await,
            Err(CancelError::BadSignature)
        ));

        cancel.signature = Bytes::from_static(&[0xff; 3]);
        assert!(matches!(
            verify(&provider, &CancelRequest::All(&cancel), CHAIN_ID, EXCHANGE, B256::ZERO).await,
            Err(CancelError::BadSignature)
        ));
    }

    #[tokio::test]
    async fn erc1271_accepts_only_the_magic_value() {
        let asserter = Asserter::new();
        asserter.push_success(&Bytes::from(ERC1271_MAGIC.abi_encode()));
        asserter.push_success(&Bytes::from(FixedBytes::<4>::ZERO.abi_encode()));
        let provider = mocked(asserter);
        let cancel = cancel_all(Address::repeat_byte(0xaa), SignatureType::Erc1271);
        let request = CancelRequest::All(&cancel);
        verify(&provider, &request, CHAIN_ID, EXCHANGE, B256::ZERO).await.unwrap();
        assert!(matches!(
            verify(&provider, &request, CHAIN_ID, EXCHANGE, B256::ZERO).await,
            Err(CancelError::BadSignature)
        ));
    }
}
