use core::fmt;

use alloy_primitives::{B256, FixedBytes, U256};
use serde::{Deserialize, Serialize};

/// Market module that owns a condition, encoded in the top byte of every identifier.
///
/// Values mirror the contracts' `ModuleIds` library: any other byte is not a market module.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Module {
    /// One independent yes/no condition.
    Binary = 1,
    /// One of several mutually exclusive candidates in an event, or the event's synthetic
    /// "Other" condition at index `arity`.
    NegRisk = 2,
    /// A condition prepared on chain from legs on binary or negative-risk positions.
    Combinatorial = 3,
}

impl Module {
    /// Decode a module byte; `None` for a byte that names no market module.
    pub const fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            1 => Some(Self::Binary),
            2 => Some(Self::NegRisk),
            3 => Some(Self::Combinatorial),
            _ => None,
        }
    }

    /// The module byte.
    pub const fn id(self) -> u8 {
        self as u8
    }
}

/// A 32-byte value whose outcome byte is not zero, so it is a position rather than a condition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NonCanonical(pub B256);

impl fmt::Display for NonCanonical {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "condition identifier {} has a non-zero outcome byte", self.0)
    }
}

impl std::error::Error for NonCanonical {}

/// Solidity's `bytes31` condition identifier, without the outcome byte.
///
/// Layout (byte offsets into the 31 bytes, matching the contracts' `Ids` library): module
/// `[0]`, base hash `[1..17)`, arity `[17..19)`, reserved `[19..27)`, resolution chain
/// `[27..29)`, condition index `[29..31)`. The accessors read those fields; none of them
/// validates the identifier, which stays the caller's job at admission.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ConditionId(pub FixedBytes<31>);

impl ConditionId {
    /// Extract the condition from an ERC1155 position identifier, dropping the outcome byte.
    pub fn from_position(token_id: U256) -> Self {
        Self(FixedBytes::from_slice(&token_id.to_be_bytes::<32>()[..31]))
    }

    /// Read a condition from its left-aligned `bytes32` form, as the contracts'
    /// `ConditionIdLib.from` does: the trailing outcome byte must be zero.
    pub fn from_bytes32(raw: B256) -> Result<Self, NonCanonical> {
        if raw[31] != 0 {
            return Err(NonCanonical(raw));
        }
        Ok(Self(FixedBytes::from_slice(&raw[..31])))
    }

    /// Convert to the matching engine's right-aligned 31-byte integer.
    pub fn as_engine_id(self) -> U256 {
        U256::from_be_slice(self.0.as_slice())
    }

    /// Derive a position identifier by appending the outcome byte.
    pub fn position_id(self, outcome: u8) -> U256 {
        (self.as_engine_id() << 8) | U256::from(outcome)
    }

    /// The raw module byte.
    pub fn module_byte(self) -> u8 {
        self.0[0]
    }

    /// The market module, if the module byte names one.
    pub fn module(self) -> Option<Module> {
        Module::from_byte(self.module_byte())
    }

    /// Low 128 bits of the module's data hash.
    pub fn base_hash(self) -> [u8; 16] {
        self.0[1..17].try_into().expect("16 bytes")
    }

    /// Condition count of the event (negative risk), zero for binary and combinatorial.
    pub fn arity(self) -> u16 {
        be16(&self.0[17..19])
    }

    /// Reserved bits; every on-chain encoder leaves them zero.
    pub fn reserved(self) -> u64 {
        u64::from_be_bytes(self.0[19..27].try_into().expect("8 bytes"))
    }

    /// Chain the condition resolves on.
    pub fn resolution_chain(self) -> u16 {
        be16(&self.0[27..29])
    }

    /// Condition index within the event; zero for binary and combinatorial.
    pub fn index(self) -> u16 {
        be16(&self.0[29..31])
    }

    /// The event this condition belongs to (the identifier without its index).
    pub fn event_id(self) -> EventId {
        EventId(FixedBytes::from_slice(&self.0[..29]))
    }

    /// Whether this is a negative-risk event's synthetic "Other" condition, which sits at
    /// index `arity`. Requires a plausible arity: for arity zero `index == arity` would hold
    /// for every binary and combinatorial condition.
    pub fn is_other(self) -> bool {
        self.module() == Some(Module::NegRisk) && self.arity() >= 2 && self.index() == self.arity()
    }
}

/// Solidity's `bytes29` event identifier: a condition identifier without its index.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct EventId(pub FixedBytes<29>);

impl EventId {
    /// The market module, if the module byte names one.
    pub fn module(self) -> Option<Module> {
        Module::from_byte(self.0[0])
    }

    /// Condition count encoded in the event.
    pub fn arity(self) -> u16 {
        be16(&self.0[17..19])
    }

    /// The condition at `index`, as the contracts' `EventIdLib.computeConditionId` derives it.
    pub fn condition(self, index: u16) -> ConditionId {
        let mut bytes = [0u8; 31];
        bytes[..29].copy_from_slice(self.0.as_slice());
        bytes[29..].copy_from_slice(&index.to_be_bytes());
        ConditionId(FixedBytes(bytes))
    }

    /// The negative-risk "Other" condition at index `arity`.
    pub fn other(self) -> ConditionId {
        self.condition(self.arity())
    }

    /// Every condition of the event in index order, "Other" last.
    pub fn conditions(self) -> impl Iterator<Item = ConditionId> {
        (0..=self.arity()).map(move |index| self.condition(index))
    }

    /// The event addressed as a condition (index zero), as `EventIdLib.asCondition` does.
    pub fn as_condition(self) -> ConditionId {
        self.condition(0)
    }
}

fn be16(bytes: &[u8]) -> u16 {
    u16::from_be_bytes(bytes.try_into().expect("2 bytes"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build an identifier field by field, the way the contracts' encoders do.
    fn condition(module: u8, arity: u16, reserved: u64, chain: u16, index: u16) -> ConditionId {
        let mut bytes = [0u8; 31];
        bytes[0] = module;
        bytes[1..17].copy_from_slice(&[0xAB; 16]);
        bytes[17..19].copy_from_slice(&arity.to_be_bytes());
        bytes[19..27].copy_from_slice(&reserved.to_be_bytes());
        bytes[27..29].copy_from_slice(&chain.to_be_bytes());
        bytes[29..31].copy_from_slice(&index.to_be_bytes());
        ConditionId(FixedBytes(bytes))
    }

    #[test]
    fn module_bytes_round_trip() {
        for (byte, module) in
            [(1, Module::Binary), (2, Module::NegRisk), (3, Module::Combinatorial)]
        {
            assert_eq!(Module::from_byte(byte), Some(module));
            assert_eq!(module.id(), byte);
        }
        assert_eq!(Module::from_byte(0), None);
        assert_eq!(Module::from_byte(4), None);
        assert_eq!(Module::from_byte(0xFF), None);
    }

    #[test]
    fn fields_are_read_at_their_byte_offsets() {
        let id = condition(2, 0x0304, 0x0102_0304_0506_0708, 0x0007, 0x0203);
        assert_eq!(id.module_byte(), 2);
        assert_eq!(id.module(), Some(Module::NegRisk));
        assert_eq!(id.base_hash(), [0xAB; 16]);
        assert_eq!(id.arity(), 0x0304);
        assert_eq!(id.reserved(), 0x0102_0304_0506_0708);
        assert_eq!(id.resolution_chain(), 7);
        assert_eq!(id.index(), 0x0203);
        // The same fields through the engine's right-aligned integer: shifts minus eight.
        let engine = id.as_engine_id();
        assert_eq!((engine >> 240usize).to::<u8>(), 2);
        assert_eq!(((engine >> 96usize) & U256::from(0xFFFF)).to::<u16>(), 0x0304);
        assert_eq!(((engine >> 16usize) & U256::from(0xFFFF)).to::<u16>(), 7);
        assert_eq!((engine & U256::from(0xFFFF)).to::<u16>(), 0x0203);
    }

    #[test]
    fn positions_and_conditions_convert_both_ways() {
        let id = condition(1, 0, 0, 0, 0);
        let yes = id.position_id(0);
        let no = id.position_id(1);
        assert_eq!(no - yes, U256::from(1));
        assert_eq!(ConditionId::from_position(yes), id);
        assert_eq!(ConditionId::from_position(no), id);
        assert_eq!(yes.to_be_bytes::<32>()[..31], id.0[..]);
    }

    #[test]
    fn from_bytes32_requires_a_zero_outcome_byte() {
        let id = condition(3, 0, 0, 0, 0);
        let raw = B256::from(id.position_id(0));
        assert_eq!(ConditionId::from_bytes32(raw), Ok(id));
        let position = B256::from(id.position_id(1));
        assert_eq!(ConditionId::from_bytes32(position), Err(NonCanonical(position)));
        assert!(NonCanonical(position).to_string().contains("non-zero outcome byte"));
    }

    #[test]
    fn event_identifiers_derive_their_conditions() {
        let event = condition(2, 3, 0, 0, 0).event_id();
        assert_eq!(event.module(), Some(Module::NegRisk));
        assert_eq!(event.arity(), 3);
        assert_eq!(event.as_condition(), condition(2, 3, 0, 0, 0));
        assert_eq!(event.condition(2), condition(2, 3, 0, 0, 2));
        assert_eq!(event.other(), condition(2, 3, 0, 0, 3));
        let all: Vec<_> = event.conditions().collect();
        assert_eq!(all.len(), 4);
        assert_eq!(all[0], event.as_condition());
        assert_eq!(all[3], event.other());
        for id in &all {
            assert_eq!(id.event_id(), event);
        }
        // The index is masked to sixteen bits on chain; the Rust type makes that implicit.
        assert_eq!(event.condition(u16::MAX).index(), u16::MAX);
    }

    #[test]
    fn other_requires_a_negative_risk_event_with_at_least_two_candidates() {
        assert!(condition(2, 3, 0, 0, 3).is_other());
        assert!(condition(2, 2, 0, 0, 2).is_other());
        assert!(!condition(2, 3, 0, 0, 2).is_other());
        assert!(!condition(2, 3, 0, 0, 4).is_other());
        // Arity below two is not a valid event, so index == arity is not "Other".
        assert!(!condition(2, 1, 0, 0, 1).is_other());
        assert!(!condition(2, 0, 0, 0, 0).is_other());
        // Binary and combinatorial conditions have arity zero and index zero.
        assert!(!condition(1, 0, 0, 0, 0).is_other());
        assert!(!condition(3, 0, 0, 0, 0).is_other());
    }
}
