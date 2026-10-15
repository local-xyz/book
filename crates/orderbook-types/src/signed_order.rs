use alloy::sol_types::{SolStruct, eip712_domain};
use alloy_primitives::{Address, B256, Bytes, U256};
use serde::{Deserialize, Serialize};

use crate::{Order, Side};

/// Signature verification method supported by the Exchange.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignatureType {
    /// An EIP-712 ECDSA signature from the maker.
    Eoa,
    /// An ERC-1271 signature checked through Exchange in the maker account.
    Erc1271,
}

/// Full signed Exchange order. Deserialization does not authenticate it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SignedOrder {
    /// Unique salt.
    pub salt: U256,
    /// Account supplying the maker asset.
    pub maker: Address,
    /// Signer; Exchange requires this to equal the maker.
    pub signer: Address,
    /// ERC1155 position identifier.
    pub token_id: U256,
    /// Maximum maker asset spend.
    pub maker_amount: U256,
    /// Target taker asset amount at the limit price.
    pub taker_amount: U256,
    /// Asset direction.
    pub side: Side,
    /// Signature verification method.
    pub signature_type: SignatureType,
    /// Signed creation timestamp; this is not an expiry.
    pub timestamp: U256,
    /// Signed metadata hash.
    pub metadata: B256,
    /// Signed builder code.
    pub builder: B256,
    /// Signature bytes. May be empty for an on-chain preapproved order.
    pub signature: Bytes,
}

// Like Relay's Intent, the signing schema differs from the ABI struct. The literal
// name and uint8 enum fields are part of the signing protocol; signature is excluded.
mod eip712 {
    alloy::sol! {
        struct Order {
            uint256 salt;
            address maker;
            address signer;
            uint256 tokenId;
            uint256 makerAmount;
            uint256 takerAmount;
            uint8 side;
            uint8 signatureType;
            uint256 timestamp;
            bytes32 metadata;
            bytes32 builder;
        }
    }
}

impl SignedOrder {
    /// Compute the Exchange signing digest for this chain and proxy address.
    /// This computes identity only; it does not verify the signature.
    pub fn signing_hash(&self, chain_id: u64, exchange: Address) -> B256 {
        let order = eip712::Order {
            salt: self.salt,
            maker: self.maker,
            signer: self.signer,
            tokenId: self.token_id,
            makerAmount: self.maker_amount,
            takerAmount: self.taker_amount,
            side: match self.side {
                Side::Buy => 0,
                Side::Sell => 1,
            },
            // The pinned Exchange encodes EOA as 0 and ERC-1271 as 1.
            signatureType: match self.signature_type {
                SignatureType::Eoa => 0,
                SignatureType::Erc1271 => 1,
            },
            timestamp: self.timestamp,
            metadata: self.metadata,
            builder: self.builder,
        };
        order.eip712_signing_hash(&eip712_domain! {
            name: "Polymarket CTF Exchange",
            version: "3",
            chain_id: chain_id,
            verifying_contract: exchange,
        })
    }

    /// Produce matching fields with a computed identity, without authenticating the order.
    pub fn projection(&self, chain_id: u64, exchange: Address) -> Order {
        Order {
            id: self.signing_hash(chain_id, exchange),
            maker: self.maker,
            token_id: self.token_id,
            side: self.side,
            maker_amount: self.maker_amount,
            taker_amount: self.taker_amount,
        }
    }
}
