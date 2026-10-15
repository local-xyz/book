//! Pure recovery decisions. The worker gathers what storage and the chain report about one
//! settlement, this module says which single transition follows, and the worker applies it.
//! Nothing here performs I/O, so every arm is a unit test.

use std::time::Duration;

use alloy_primitives::B256;

use crate::{
    operator::{FinalizedOutcome, MinedOutcome, NonceOwner},
    storage::{Envelope, MinedReceipt, SettlementRecord, SettlementStatus},
};

/// Largest exponent of the rebroadcast backoff: `poll_interval × 2^6` before the
/// `stuck_after` cap applies.
const MAX_BACKOFF_EXPONENT: u32 = 6;

/// Recovery settings the decision depends on; a projection of the service state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Policy {
    /// Time between recovery passes; the base of the rebroadcast backoff.
    pub poll_interval: Duration,
    /// Age of an unmined envelope after which it is fee-bumped instead of resent.
    pub stuck_after: Duration,
    /// Replacement envelopes allowed per settlement.
    pub max_fee_bumps: u32,
    /// Consecutive missing receipts before a `mined` settlement is unmined again.
    pub max_receipt_misses: u32,
    /// Unix seconds this process started. The first send of each envelope after a restart
    /// is always due, whatever the recorded send history says.
    pub started_at: u64,
}

/// What the decision needs from a stored settlement: its lifecycle state plus the signing
/// and send history of its current envelope.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Observed {
    /// Hash of the current envelope.
    pub hash: B256,
    /// Durable lifecycle state.
    pub status: SettlementStatus,
    /// Attempt number of the current envelope.
    pub attempt: u32,
    /// The receipt recorded while `mined`.
    pub mined: Option<MinedReceipt>,
    /// Consecutive passes that found no receipt while `mined`.
    pub receipt_misses: u32,
    /// Unix seconds the current envelope was signed (its commit time when the envelope
    /// row is missing).
    pub created_at: u64,
    /// Recorded send attempts of the current envelope.
    pub broadcast_attempts: u32,
    /// Unix seconds of the latest recorded send of the current envelope.
    pub last_broadcast_at: Option<u64>,
}

impl Observed {
    /// Project a record and its envelopes. The current envelope's row supplies the signing
    /// and send history; a record without one (synthetic or pre-envelope rows) counts as
    /// signed at commit and never sent.
    pub fn of(record: &SettlementRecord, envelopes: &[Envelope]) -> Self {
        let current =
            envelopes.iter().find(|envelope| envelope.transaction_hash == record.transaction_hash);
        Self {
            hash: record.transaction_hash,
            status: record.status,
            attempt: record.attempt,
            mined: record.mined,
            receipt_misses: record.receipt_misses,
            created_at: current.map_or(record.committed_at, |envelope| envelope.created_at),
            broadcast_attempts: current.map_or(0, |envelope| envelope.broadcast_attempts),
            last_broadcast_at: current.and_then(|envelope| envelope.last_broadcast_at),
        }
    }
}

/// What the chain reported about the settlement's envelopes on this pass. Receipts are
/// looked up for the current envelope first and then every older one, so a receipt names
/// the envelope it belongs to, which may not be the current one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Evidence {
    /// A receipt for `hash` in a finalized canonical block.
    Finalized {
        /// Envelope the receipt belongs to.
        hash: B256,
        /// Finalized execution outcome.
        outcome: FinalizedOutcome,
    },
    /// A receipt for `hash` at `latest`, not yet final.
    Mined {
        /// Envelope the receipt belongs to.
        hash: B256,
        /// Observed execution outcome.
        outcome: MinedOutcome,
    },
    /// No envelope has a receipt; the operator nonce was classified instead.
    NoReceipt(NonceOwner),
}

/// The one step the worker should take for a settlement on this pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Transition {
    /// Apply a finalized outcome once: fills on success, reservations released otherwise.
    Finalize {
        /// Envelope the receipt belongs to; it becomes the settlement's current one.
        hash: B256,
        /// Finalized execution outcome.
        outcome: FinalizedOutcome,
    },
    /// Record (or refresh) an unfinalized receipt and wait for finality.
    MarkMined {
        /// Envelope the receipt belongs to; it becomes the settlement's current one.
        hash: B256,
        /// Observed receipt.
        receipt: MinedReceipt,
    },
    /// Already `mined` with exactly this receipt and no misses since; nothing to do.
    Hold,
    /// The nonce was consumed by a different finalized transaction: release everything.
    Abandon {
        /// Transaction that consumed the nonce.
        consumed_by: B256,
        /// Finalized block that included it.
        block_number: u64,
    },
    /// Our own transaction is finalized but its receipt is not visible yet: do nothing.
    AwaitReceipt,
    /// A `mined` receipt is missing but fewer than `max_receipt_misses` passes in a row:
    /// count the miss and stay `mined`.
    NoteReceiptMiss,
    /// A `mined` receipt has been missing for `max_receipt_misses` passes: a reorg dropped
    /// it. Return to unmined and resend the current bytes at once.
    Unmine,
    /// The current envelope has been unmined for `stuck_after` and the bump budget allows a
    /// replacement: sign, persist, and send one. If the bump cannot be made, fall back to
    /// resending the current bytes when `rebroadcast_if_failed`.
    Bump {
        /// Whether the unchanged bytes are due for a resend should the bump fail.
        rebroadcast_if_failed: bool,
    },
    /// Resend the current bytes unchanged.
    Rebroadcast,
    /// Unmined, but the rebroadcast backoff has not elapsed.
    Wait,
}

/// Choose the transition for one settlement from what was observed and reported, at `now`.
pub(super) fn decide(
    policy: &Policy,
    observed: &Observed,
    evidence: Evidence,
    now: u64,
) -> Transition {
    match evidence {
        Evidence::Finalized { hash, outcome } => Transition::Finalize { hash, outcome },
        Evidence::Mined { hash, outcome } => {
            let receipt = MinedReceipt {
                success: outcome.success,
                block_number: outcome.block_number,
                block_hash: outcome.block_hash,
            };
            let unchanged = observed.status == SettlementStatus::Mined
                && observed.mined == Some(receipt)
                && observed.hash == hash
                && observed.receipt_misses == 0;
            if unchanged { Transition::Hold } else { Transition::MarkMined { hash, receipt } }
        }
        // A missing receipt is not evidence on its own: a lagging endpoint may simply not
        // know the transaction yet. Only a *different* finalized transaction from the
        // operator at the same nonce proves none of the envelopes can ever be included.
        Evidence::NoReceipt(NonceOwner::Other { hash, block_number }) => {
            Transition::Abandon { consumed_by: hash, block_number }
        }
        Evidence::NoReceipt(NonceOwner::Ours) => Transition::AwaitReceipt,
        Evidence::NoReceipt(NonceOwner::Free) => {
            if observed.status == SettlementStatus::Mined {
                // The receipt vanished. One miss is a lagging read; several in a row is a
                // reorg, and inclusion is what unblocks every later nonce.
                return if observed.receipt_misses.saturating_add(1) >= policy.max_receipt_misses {
                    Transition::Unmine
                } else {
                    Transition::NoteReceiptMiss
                };
            }
            let due = rebroadcast_due(policy, observed, now);
            if is_stuck(policy, observed, now) {
                Transition::Bump { rebroadcast_if_failed: due }
            } else if due {
                Transition::Rebroadcast
            } else {
                Transition::Wait
            }
        }
    }
}

/// Minimum time between unchanged rebroadcasts of an envelope sent `attempts` times:
/// `poll_interval × 2^min(attempts, 6)`, capped at `stuck_after` so backoff can never
/// postpone a fee bump.
pub(super) fn backoff(poll_interval: Duration, stuck_after: Duration, attempts: u32) -> Duration {
    let factor = 1u32 << attempts.min(MAX_BACKOFF_EXPONENT);
    poll_interval.saturating_mul(factor).min(stuck_after)
}

/// Whether the current envelope may be resent now. The first send of an envelope, and the
/// first send after this process started, are always due; afterwards the envelope's
/// recorded `last_broadcast_at` must be at least [`backoff`] of its `broadcast_attempts`
/// ago.
fn rebroadcast_due(policy: &Policy, observed: &Observed, now: u64) -> bool {
    let Some(last) = observed.last_broadcast_at else {
        return true;
    };
    if last < policy.started_at {
        return true;
    }
    Duration::from_secs(now.saturating_sub(last))
        >= backoff(policy.poll_interval, policy.stuck_after, observed.broadcast_attempts)
}

/// Whether the current envelope has been unmined for at least `stuck_after` and the
/// settlement still has bump budget. Age is measured from the envelope's signing time,
/// never from a rebroadcast, so repeated sends cannot postpone a bump.
fn is_stuck(policy: &Policy, observed: &Observed, now: u64) -> bool {
    observed.status.is_unmined()
        && observed.attempt < policy.max_fee_bumps
        && now.saturating_sub(observed.created_at) >= policy.stuck_after.as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_700_000_000;

    fn policy() -> Policy {
        Policy {
            poll_interval: Duration::from_secs(1),
            stuck_after: Duration::from_secs(30),
            max_fee_bumps: 8,
            max_receipt_misses: 3,
            started_at: NOW - 3_600,
        }
    }

    fn pending() -> Observed {
        Observed {
            hash: B256::repeat_byte(0xA1),
            status: SettlementStatus::Pending,
            attempt: 0,
            mined: None,
            receipt_misses: 0,
            created_at: NOW - 5,
            broadcast_attempts: 0,
            last_broadcast_at: None,
        }
    }

    fn receipt() -> MinedReceipt {
        MinedReceipt { success: true, block_number: 10, block_hash: B256::repeat_byte(0xB1) }
    }

    fn mined() -> Observed {
        Observed { status: SettlementStatus::Mined, mined: Some(receipt()), ..pending() }
    }

    fn mined_evidence(hash: B256) -> Evidence {
        let MinedReceipt { success, block_number, block_hash } = receipt();
        Evidence::Mined { hash, outcome: MinedOutcome { success, block_number, block_hash } }
    }

    #[test]
    fn finalized_receipt_finalizes_whichever_envelope_it_names() {
        let older = B256::repeat_byte(0xA0);
        let outcome = FinalizedOutcome { success: false, block_number: 9, block_hash: B256::ZERO };
        assert_eq!(
            decide(&policy(), &mined(), Evidence::Finalized { hash: older, outcome }, NOW),
            Transition::Finalize { hash: older, outcome }
        );
    }

    #[test]
    fn mined_receipt_is_recorded_once_and_refreshed_after_a_miss() {
        let observed = pending();
        assert_eq!(
            decide(&policy(), &observed, mined_evidence(observed.hash), NOW),
            Transition::MarkMined { hash: observed.hash, receipt: receipt() }
        );
        let observed = mined();
        assert_eq!(
            decide(&policy(), &observed, mined_evidence(observed.hash), NOW),
            Transition::Hold
        );
        // The same receipt on an older envelope re-points the record at that envelope.
        let older = B256::repeat_byte(0xA0);
        assert_eq!(
            decide(&policy(), &observed, mined_evidence(older), NOW),
            Transition::MarkMined { hash: older, receipt: receipt() }
        );
        // A receipt that came back after a miss resets the miss count through MarkMined.
        let missed = Observed { receipt_misses: 1, ..mined() };
        assert_eq!(
            decide(&policy(), &missed, mined_evidence(missed.hash), NOW),
            Transition::MarkMined { hash: missed.hash, receipt: receipt() }
        );
        // A different block for the same hash is a new observation.
        let moved =
            Observed { mined: Some(MinedReceipt { block_number: 11, ..receipt() }), ..mined() };
        assert_eq!(
            decide(&policy(), &moved, mined_evidence(moved.hash), NOW),
            Transition::MarkMined { hash: moved.hash, receipt: receipt() }
        );
    }

    #[test]
    fn nonce_classification_decides_without_a_receipt() {
        let consumed = NonceOwner::Other { hash: B256::repeat_byte(0xC0), block_number: 7 };
        for observed in [pending(), mined()] {
            assert_eq!(
                decide(&policy(), &observed, Evidence::NoReceipt(consumed), NOW),
                Transition::Abandon { consumed_by: B256::repeat_byte(0xC0), block_number: 7 }
            );
            assert_eq!(
                decide(&policy(), &observed, Evidence::NoReceipt(NonceOwner::Ours), NOW),
                Transition::AwaitReceipt
            );
        }
    }

    #[test]
    fn missing_mined_receipt_counts_misses_before_unmining() {
        let free = Evidence::NoReceipt(NonceOwner::Free);
        let policy = policy();
        assert_eq!(decide(&policy, &mined(), free, NOW), Transition::NoteReceiptMiss);
        let once = Observed { receipt_misses: 1, ..mined() };
        assert_eq!(decide(&policy, &once, free, NOW), Transition::NoteReceiptMiss);
        let twice = Observed { receipt_misses: 2, ..mined() };
        assert_eq!(decide(&policy, &twice, free, NOW), Transition::Unmine);
        // One miss suffices when the hysteresis is disabled.
        let strict = Policy { max_receipt_misses: 1, ..policy };
        assert_eq!(decide(&strict, &mined(), free, NOW), Transition::Unmine);
        // The count cannot overflow into staying mined forever.
        let saturated = Observed { receipt_misses: u32::MAX, ..mined() };
        assert_eq!(decide(&policy, &saturated, free, NOW), Transition::Unmine);
    }

    #[test]
    fn unmined_settlement_rebroadcasts_on_backoff_and_bumps_when_stuck() {
        let free = Evidence::NoReceipt(NonceOwner::Free);
        let policy = policy();
        // Never sent: due.
        assert_eq!(decide(&policy, &pending(), free, NOW), Transition::Rebroadcast);
        // Sent moments ago: backoff of 2^1 seconds has not elapsed.
        let recent =
            Observed { broadcast_attempts: 1, last_broadcast_at: Some(NOW - 1), ..pending() };
        assert_eq!(decide(&policy, &recent, free, NOW), Transition::Wait);
        let elapsed = Observed { last_broadcast_at: Some(NOW - 2), ..recent };
        assert_eq!(decide(&policy, &elapsed, free, NOW), Transition::Rebroadcast);
        // Sent before this process started: due regardless of backoff.
        let previous_process = Observed {
            broadcast_attempts: 50,
            last_broadcast_at: Some(policy.started_at - 1),
            ..pending()
        };
        assert_eq!(decide(&policy, &previous_process, free, NOW), Transition::Rebroadcast);
        // Stuck: bump, remembering whether the unchanged bytes are due as the fallback.
        let stuck = Observed { created_at: NOW - 30, ..pending() };
        assert_eq!(
            decide(&policy, &stuck, free, NOW),
            Transition::Bump { rebroadcast_if_failed: true }
        );
        let stuck_recent =
            Observed { broadcast_attempts: 3, last_broadcast_at: Some(NOW - 1), ..stuck };
        assert_eq!(
            decide(&policy, &stuck_recent, free, NOW),
            Transition::Bump { rebroadcast_if_failed: false }
        );
        // Bump budget spent: rebroadcast unchanged instead.
        let exhausted = Observed { attempt: 8, status: SettlementStatus::Retrying, ..stuck };
        assert_eq!(decide(&policy, &exhausted, free, NOW), Transition::Rebroadcast);
        // One second short of stuck.
        let almost = Observed { created_at: NOW - 29, ..pending() };
        assert_eq!(decide(&policy, &almost, free, NOW), Transition::Rebroadcast);
    }

    #[test]
    fn observed_takes_history_from_the_current_envelope_only() {
        let hash = B256::repeat_byte(0xA1);
        let envelopes = [
            Envelope {
                attempt: 0,
                transaction_hash: B256::repeat_byte(0xA0),
                raw_transaction: Default::default(),
                fees: Default::default(),
                created_at: NOW - 100,
                broadcast_attempts: 9,
                last_broadcast_at: Some(NOW - 50),
            },
            Envelope {
                attempt: 1,
                transaction_hash: hash,
                raw_transaction: Default::default(),
                fees: Default::default(),
                created_at: NOW - 10,
                broadcast_attempts: 2,
                last_broadcast_at: Some(NOW - 3),
            },
        ];
        let record = record(hash, NOW - 100);
        let observed = Observed::of(&record, &envelopes);
        assert_eq!(
            (observed.created_at, observed.broadcast_attempts, observed.last_broadcast_at),
            (NOW - 10, 2, Some(NOW - 3))
        );
        let orphan = Observed::of(&record, &[]);
        assert_eq!(
            (orphan.created_at, orphan.broadcast_attempts, orphan.last_broadcast_at),
            (NOW - 100, 0, None)
        );
    }

    #[test]
    fn backoff_doubles_per_attempt_and_is_capped_by_stuck_after() {
        let poll = Duration::from_secs(1);
        let stuck = Duration::from_secs(30);
        assert_eq!(backoff(poll, stuck, 0), Duration::from_secs(1));
        assert_eq!(backoff(poll, stuck, 1), Duration::from_secs(2));
        assert_eq!(backoff(poll, stuck, 4), Duration::from_secs(16));
        assert_eq!(backoff(poll, stuck, 5), Duration::from_secs(30));
        assert_eq!(backoff(poll, stuck, 6), Duration::from_secs(30));
        assert_eq!(backoff(poll, stuck, u32::MAX), Duration::from_secs(30));
        assert_eq!(
            backoff(Duration::from_millis(200), Duration::from_secs(1), 2),
            Duration::from_millis(800)
        );
        assert_eq!(
            backoff(Duration::from_millis(200), Duration::from_secs(1), 3),
            Duration::from_secs(1)
        );
    }

    fn record(hash: B256, committed_at: u64) -> SettlementRecord {
        use alloy_primitives::{Address, U256};
        use book_types::{Order, Plan, RestingOrder, Side};

        let order = Order {
            id: hash,
            maker: Address::ZERO,
            token_id: U256::from(1u64 << 8),
            side: Side::Buy,
            maker_amount: U256::ZERO,
            taker_amount: U256::ZERO,
        };
        SettlementRecord {
            sequence: 1,
            transaction_hash: hash,
            operator: Address::ZERO,
            nonce: 0,
            attempt: 1,
            fees: Default::default(),
            plan: Plan {
                taker: RestingOrder { order, remaining: U256::ZERO },
                makers: Vec::new(),
                taker_fill_amount: U256::ZERO,
                taker_receive_amount: U256::ZERO,
                taker_fee_amount: U256::ZERO,
            },
            status: SettlementStatus::Retrying,
            committed_at,
            mined: None,
            receipt_misses: 0,
            receipt: None,
            confirmed_at: None,
            raw_transaction: Default::default(),
        }
    }
}
