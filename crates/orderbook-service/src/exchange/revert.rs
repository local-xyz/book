//! Custom-error decoding for Exchange reverts.
//!
//! Revert data is matched against the Exchange, the order's market module, the position
//! manager, the collateral token, and then the remaining modules. Identical signatures share a
//! selector across those ABIs and decode to the same name from any of them, so the order only
//! decides which ABI claims a shared error; the [`RevertClass`] is the same either way.

use crate::contracts::market::{
    BinaryModule, CollateralToken, CombinatorialModule, Exchange, NegRiskModule, PositionManager,
};
use alloy::sol_types::SolInterface;
use book_types::Module;

use super::ExchangeError;

/// A custom error decoded from revert data against the market ABIs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Revert {
    /// An `Exchange` error.
    Exchange(Exchange::ExchangeErrors),
    /// A `BinaryModule` error.
    Binary(BinaryModule::BinaryModuleErrors),
    /// A `NegRiskModule` error.
    NegRisk(NegRiskModule::NegRiskModuleErrors),
    /// A `CombinatorialModule` error.
    Combinatorial(CombinatorialModule::CombinatorialModuleErrors),
    /// A `PositionManager` error.
    Positions(PositionManager::PositionManagerErrors),
    /// A `CollateralToken` error.
    Collateral(CollateralToken::CollateralTokenErrors),
    /// Data no market ABI decodes; carries the selector.
    Unknown([u8; 4]),
    /// Empty revert data (a call to an address without code) or data too short for a selector.
    Empty,
}

/// How the book treats a decoded revert. Classification is by error name, so an error with
/// one signature in several ABIs classifies the same whichever ABI decoded it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RevertClass {
    /// `ConditionNotPrepared`: the combinatorial condition has no legs on chain.
    Unprepared,
    /// The Exchange is paused.
    Paused,
    /// A party lacks balance, allowance, or operator approval.
    Unfunded,
    /// The module the positions name is not registered or cannot act; also empty data, which
    /// a call into an address without code produces.
    Unregistered,
    /// An error the engine, encoder, or operator setup must never produce.
    Invariant,
    /// Maker or order state the chain may legitimately disagree with, or an unknown selector.
    Other,
}

impl Revert {
    /// Decode `data`. `module` is tried right after the Exchange so a module error is
    /// attributed to the module the orders trade in.
    pub fn decode(data: &[u8], module: Option<Module>) -> Self {
        let Some(selector) = data.get(..4) else {
            return Self::Empty;
        };
        if let Ok(error) = Exchange::ExchangeErrors::abi_decode(data) {
            return Self::Exchange(error);
        }
        if let Some(module) = module
            && let Some(revert) = Self::decode_module(data, module)
        {
            return revert;
        }
        if let Ok(error) = PositionManager::PositionManagerErrors::abi_decode(data) {
            return Self::Positions(error);
        }
        if let Ok(error) = CollateralToken::CollateralTokenErrors::abi_decode(data) {
            return Self::Collateral(error);
        }
        for other in [Module::Binary, Module::NegRisk, Module::Combinatorial] {
            if Some(other) != module
                && let Some(revert) = Self::decode_module(data, other)
            {
                return revert;
            }
        }
        Self::Unknown(selector.try_into().expect("4 bytes"))
    }

    fn decode_module(data: &[u8], module: Module) -> Option<Self> {
        match module {
            Module::Binary => {
                BinaryModule::BinaryModuleErrors::abi_decode(data).ok().map(Self::Binary)
            }
            Module::NegRisk => {
                NegRiskModule::NegRiskModuleErrors::abi_decode(data).ok().map(Self::NegRisk)
            }
            Module::Combinatorial => {
                CombinatorialModule::CombinatorialModuleErrors::abi_decode(data)
                    .ok()
                    .map(Self::Combinatorial)
            }
        }
    }

    /// The error name without arguments, for example `ConditionNotPrepared`; the selector in
    /// hexadecimal for an unknown error, and `empty` for empty data.
    pub fn name(&self) -> String {
        // The generated enums derive `Debug` as `Variant(Payload)`; the variant is the name.
        let debug = match self {
            Self::Exchange(error) => format!("{error:?}"),
            Self::Binary(error) => format!("{error:?}"),
            Self::NegRisk(error) => format!("{error:?}"),
            Self::Combinatorial(error) => format!("{error:?}"),
            Self::Positions(error) => format!("{error:?}"),
            Self::Collateral(error) => format!("{error:?}"),
            Self::Unknown(selector) => return format!("0x{}", alloy::hex::encode(selector)),
            Self::Empty => return "empty".into(),
        };
        debug.split(['(', ' ', '{']).next().unwrap_or_default().to_owned()
    }

    /// Classify the error for admission and simulation handling.
    pub fn class(&self) -> RevertClass {
        if matches!(self, Self::Empty) {
            return RevertClass::Unregistered;
        }
        match self.name().as_str() {
            "ConditionNotPrepared" => RevertClass::Unprepared,
            "Paused" => RevertClass::Paused,
            "InsufficientBalance" | "InsufficientAllowance" | "NotOwnerNorApproved" => {
                RevertClass::Unfunded
            }
            "Unauthorized"
            | "ModuleNotRegistered"
            | "TransferToZeroAddress"
            | "InvalidConditionModule" => RevertClass::Unregistered,
            "NotCrossing"
            | "InvalidComplement"
            | "MismatchedTokenIds"
            | "AssetAccountingMismatch"
            | "TakerFillMismatch"
            | "ComplementaryFillExceedsTakerFill"
            | "MakingGtRemaining"
            | "FeeExceedsMaxRate"
            | "FeeExceedsProceeds"
            | "ZeroMakerAmount"
            | "ZeroTakerAmount"
            | "InvalidTokenId"
            | "NoMakerOrders"
            | "MismatchedArrayLengths"
            | "NotOperator" => RevertClass::Invariant,
            _ => RevertClass::Other,
        }
    }
}

impl ExchangeError {
    /// The decoded revert behind a contract failure; `None` when the failure carried no revert
    /// data (transport errors, local checks, or the adapter's own variants).
    pub fn revert(&self, module: Option<Module>) -> Option<Revert> {
        match self {
            Self::Contract(error) => {
                error.as_revert_data().map(|data| Revert::decode(&data, module))
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONDITION_NOT_PREPARED: [u8; 4] = [0xaf, 0x84, 0xe6, 0xb8];
    const NOT_CROSSING: [u8; 4] = [0x7f, 0x9a, 0x6f, 0x46];
    const PAUSED: [u8; 4] = [0x9e, 0x87, 0xfa, 0xc8];
    const INSUFFICIENT_BALANCE: [u8; 4] = [0xf4, 0xd6, 0x78, 0xb8];
    const UNAUTHORIZED: [u8; 4] = [0x82, 0xb4, 0x29, 0x00];

    #[test]
    fn module_errors_decode_against_their_module_or_any_other() {
        let combinatorial = Revert::decode(&CONDITION_NOT_PREPARED, Some(Module::Combinatorial));
        assert!(matches!(
            combinatorial,
            Revert::Combinatorial(
                CombinatorialModule::CombinatorialModuleErrors::ConditionNotPrepared(_)
            )
        ));
        assert_eq!(combinatorial.name(), "ConditionNotPrepared");
        assert_eq!(combinatorial.class(), RevertClass::Unprepared);
        // Unknown or wrong module hints still find the error in the remaining ABIs.
        for module in [None, Some(Module::Binary), Some(Module::NegRisk)] {
            let decoded = Revert::decode(&CONDITION_NOT_PREPARED, module);
            assert_eq!(decoded, combinatorial, "{module:?}");
        }
    }

    #[test]
    fn exchange_errors_decode_first_and_classify_by_name() {
        let crossing = Revert::decode(&NOT_CROSSING, Some(Module::Binary));
        assert!(matches!(crossing, Revert::Exchange(Exchange::ExchangeErrors::NotCrossing(_))));
        assert_eq!(crossing.name(), "NotCrossing");
        assert_eq!(crossing.class(), RevertClass::Invariant);
        let paused = Revert::decode(&PAUSED, None);
        assert_eq!(paused.name(), "Paused");
        assert_eq!(paused.class(), RevertClass::Paused);
        // `Unauthorized()` exists in every ABI; the Exchange claims it and the class is fixed.
        let unauthorized = Revert::decode(&UNAUTHORIZED, Some(Module::NegRisk));
        assert!(matches!(unauthorized, Revert::Exchange(_)));
        assert_eq!(unauthorized.name(), "Unauthorized");
        assert_eq!(unauthorized.class(), RevertClass::Unregistered);
    }

    #[test]
    fn asset_errors_decode_from_the_position_manager_or_collateral_token() {
        let balance = Revert::decode(&INSUFFICIENT_BALANCE, Some(Module::Binary));
        // Shared with the collateral token; the position manager is tried first.
        assert!(matches!(
            balance,
            Revert::Positions(PositionManager::PositionManagerErrors::InsufficientBalance(_))
        ));
        assert_eq!(balance.name(), "InsufficientBalance");
        assert_eq!(balance.class(), RevertClass::Unfunded);
        let allowance_selector =
            <CollateralToken::InsufficientAllowance as alloy::sol_types::SolError>::SELECTOR;
        assert_eq!(allowance_selector, [0x13, 0xbe, 0x25, 0x2b]);
        let allowance = Revert::decode(&allowance_selector, None);
        assert!(matches!(allowance, Revert::Collateral(_)));
        assert_eq!(allowance.name(), "InsufficientAllowance");
        assert_eq!(allowance.class(), RevertClass::Unfunded);
    }

    #[test]
    fn empty_short_and_unknown_data_are_tolerated() {
        assert_eq!(Revert::decode(&[], Some(Module::Combinatorial)), Revert::Empty);
        assert_eq!(Revert::decode(&[0xaf, 0x84], None), Revert::Empty);
        assert_eq!(Revert::Empty.name(), "empty");
        assert_eq!(Revert::Empty.class(), RevertClass::Unregistered);
        let unknown = Revert::decode(&[0xde, 0xad, 0xbe, 0xef, 0x01], Some(Module::Binary));
        assert_eq!(unknown, Revert::Unknown([0xde, 0xad, 0xbe, 0xef]));
        assert_eq!(unknown.name(), "0xdeadbeef");
        assert_eq!(unknown.class(), RevertClass::Other);
        // Solidity `Error(string)` is not a market error either.
        let message = alloy::sol_types::Revert::from("boom");
        let encoded = alloy::sol_types::SolError::abi_encode(&message);
        assert!(matches!(Revert::decode(&encoded, None), Revert::Unknown(_)));
    }

    #[test]
    fn only_contract_failures_carry_a_revert() {
        assert_eq!(ExchangeError::Unavailable.revert(None), None);
        assert_eq!(ExchangeError::HashMismatch.revert(Some(Module::Binary)), None);
        assert_eq!(ExchangeError::InvalidPlan.revert(None), None);
    }
}
