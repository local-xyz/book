//! Durable LMSR backstop permits: the nonce reservation behind every `TradingPolicy`
//! permit the service signs. A permit reserves nothing on the pool; the trader executes it,
//! and the recovery pass observes whether the pool consumed the nonce or the permit lapsed.

use alloy_primitives::{Address, B256, Bytes, U256};
use serde::{Deserialize, Serialize};
use sqlx::Row;

use super::{
    OrderBookStorage, SettlementConflict, StorageError,
    pg::{bound, clock, decode_error, parse_amount, unsigned},
};

/// Persisted permit lifecycle. A permit is `issued` until the recovery pass proves it can
/// no longer execute: the trader's pool nonce advanced past it (`consumed`), or a finalized
/// block passed its deadline or moved the policy generation or pool epoch it was signed
/// under (`expired`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermitStatus {
    /// Signed and recorded; the trader may still execute it.
    Issued,
    /// The trader's pool nonce advanced past the permit's nonce in a finalized block.
    Consumed,
    /// A finalized block proved the permit can never execute.
    Expired,
}

impl PermitStatus {
    /// Column value stored for this status; also the metrics label.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Issued => "issued",
            Self::Consumed => "consumed",
            Self::Expired => "expired",
        }
    }

    /// Parse a stored `backstop_permits.status` column value.
    pub(crate) fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "issued" => Self::Issued,
            "consumed" => Self::Consumed,
            "expired" => Self::Expired,
            _ => return None,
        })
    }
}

/// A signed permit about to be recorded. Every field is the exact value signed into the
/// policy envelope or read at the pinned block; amounts are six-decimal atomic units.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewPermit {
    /// `TradingPolicy` that admitted the pool and whose domain the envelope is signed under.
    pub policy: Address,
    /// Managed pool the trader executes against.
    pub pool: Address,
    /// Trader bound to the trade digest; the taker order's maker.
    pub trader: Address,
    /// `pool.nonces(trader)` at the pinned block.
    pub nonce: U256,
    /// Taker order whose residual the permit covers.
    pub order_hash: B256,
    /// Collateral in (buy) or position units in (sell).
    pub is_buy: bool,
    /// Native outcome index: 0 YES, 1 NO.
    pub outcome: u8,
    /// Exact input.
    pub amount: U256,
    /// Output floor the pool enforces.
    pub minimum: U256,
    /// Output quoted at the pinned block, signed into the envelope.
    pub quoted_output: U256,
    /// Inclusive last execution time (unix seconds).
    pub deadline: u64,
    /// Pinned block timestamp signed as the issuance time (unix seconds).
    pub issued_at: u64,
    /// `policy.generation(pool)` at the pinned block.
    pub generation: U256,
    /// `pool.policyEpoch()` at the pinned block, folded into the trade digest.
    pub policy_epoch: U256,
    /// Canonical block every read was pinned to.
    pub block_hash: B256,
    /// `abi.encode(Permit, signature)`, passed verbatim to `buy`/`sell`.
    pub authorization: Bytes,
}

/// A recorded permit with its lifecycle state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PermitRecord {
    /// `TradingPolicy` that admitted the pool and whose domain the envelope is signed under.
    pub policy: Address,
    /// Managed pool the trader executes against.
    pub pool: Address,
    /// Trader bound to the trade digest.
    pub trader: Address,
    /// Trader nonce reserved by this permit.
    pub nonce: U256,
    /// Taker order whose residual the permit covers.
    pub order_hash: B256,
    /// Collateral in (buy) or position units in (sell).
    pub is_buy: bool,
    /// Native outcome index: 0 YES, 1 NO.
    pub outcome: u8,
    /// Exact input.
    pub amount: U256,
    /// Output floor the pool enforces.
    pub minimum: U256,
    /// Output quoted at the pinned block.
    pub quoted_output: U256,
    /// Inclusive last execution time (unix seconds).
    pub deadline: u64,
    /// Pinned block timestamp signed as the issuance time (unix seconds).
    pub issued_at: u64,
    /// Policy generation the permit was signed under.
    pub generation: U256,
    /// Pool epoch the permit was signed under.
    pub policy_epoch: U256,
    /// Canonical block every read was pinned to.
    pub block_hash: B256,
    /// `abi.encode(Permit, signature)`; never serialized.
    pub authorization: Bytes,
    /// Durable lifecycle state.
    pub status: PermitStatus,
    /// Operator clock when the permit was recorded (unix seconds).
    pub recorded_at: u64,
    /// Operator clock when the permit left `issued` (unix seconds).
    pub resolved_at: Option<u64>,
}

/// Permit counts by status for `orderbook_health` reporting.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermitCounts {
    /// Permits the trader may still execute.
    pub issued: u64,
    /// Permits the pool consumed.
    pub consumed: u64,
    /// Permits that lapsed unexecuted.
    pub expired: u64,
}

/// Columns needed to decode a [`PermitRecord`] from `backstop_permits` aliased as `p`.
const PERMIT_COLUMNS: &str = "p.policy, p.pool, p.trader, p.nonce::text AS nonce, p.order_hash, \
    p.is_buy, p.outcome, p.amount::text AS amount, p.minimum::text AS minimum, \
    p.quoted_output::text AS quoted_output, p.deadline, p.issued_at, \
    p.generation::text AS generation, p.policy_epoch::text AS policy_epoch, p.block_hash, \
    p.encoded_authorization, p.status, p.recorded_at, p.resolved_at";

/// Deterministic oldest-first ordering for permit listings.
const OLDEST_FIRST: &str = "ORDER BY p.recorded_at, p.pool, p.trader, p.nonce";

impl OrderBookStorage {
    /// The trader's outstanding (`issued`) permit on `pool`, read from the pool without the
    /// chain lock. Admission must re-check through
    /// [`SettlementGuard::outstanding_permit`](super::SettlementGuard::outstanding_permit)
    /// before recording a new one.
    pub async fn outstanding_permit(
        &self,
        pool: Address,
        trader: Address,
    ) -> Result<Option<PermitRecord>, StorageError> {
        outstanding_permit(&self.pool, &self.chain_id, pool, trader).await
    }

    /// Every `issued` permit on this chain, oldest first, for the recovery pass.
    pub async fn issued_permits(&self, limit: usize) -> Result<Vec<PermitRecord>, StorageError> {
        let rows = sqlx::query(&format!(
            "SELECT {PERMIT_COLUMNS} FROM backstop_permits p WHERE p.chain_id=$1 AND p.status='issued' \
             {OLDEST_FIRST} LIMIT $2"
        ))
        .bind(&self.chain_id)
        .bind(bound(limit)?)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(decode).collect()
    }

    /// Move an `issued` permit to `consumed` or `expired` at operator clock `now`. Returns
    /// whether a row changed: `false` when the permit is unknown or already resolved. The
    /// caller must establish the evidence from a finalized block. Resolving to `issued` is
    /// a caller error.
    pub async fn resolve_permit(
        &self,
        pool: Address,
        trader: Address,
        nonce: U256,
        status: PermitStatus,
        now: u64,
    ) -> Result<bool, StorageError> {
        if status == PermitStatus::Issued {
            return Err(SettlementConflict::Internal(
                "a permit resolves to consumed or expired, not issued",
            )
            .into());
        }
        let updated = sqlx::query(
            "UPDATE backstop_permits SET status=$5, resolved_at=$6 \
             WHERE chain_id=$1 AND pool=$2 AND trader=$3 AND nonce=$4::text::numeric AND status='issued'",
        )
        .bind(&self.chain_id)
        .bind(pool.as_slice())
        .bind(trader.as_slice())
        .bind(nonce.to_string())
        .bind(status.as_str())
        .bind(clock(now))
        .execute(&self.pool)
        .await?;
        Ok(updated.rows_affected() == 1)
    }

    /// Permit counts by status on this chain, for `orderbook_health` reporting.
    pub async fn permit_counts(&self) -> Result<PermitCounts, StorageError> {
        let row = sqlx::query(
            "SELECT count(*) FILTER (WHERE status='issued') AS issued, \
             count(*) FILTER (WHERE status='consumed') AS consumed, \
             count(*) FILTER (WHERE status='expired') AS expired \
             FROM backstop_permits WHERE chain_id=$1",
        )
        .bind(&self.chain_id)
        .fetch_one(&self.pool)
        .await?;
        Ok(PermitCounts {
            issued: unsigned(row.try_get("issued")?, "issued permit count is negative")?,
            consumed: unsigned(row.try_get("consumed")?, "consumed permit count is negative")?,
            expired: unsigned(row.try_get("expired")?, "expired permit count is negative")?,
        })
    }

    /// Every permit issued for the taker order `order_hash`, oldest first.
    pub async fn permits_for_order(
        &self,
        order_hash: B256,
    ) -> Result<Vec<PermitRecord>, StorageError> {
        let rows = sqlx::query(&format!(
            "SELECT {PERMIT_COLUMNS} FROM backstop_permits p WHERE p.chain_id=$1 AND p.order_hash=$2 \
             {OLDEST_FIRST}"
        ))
        .bind(&self.chain_id)
        .bind(order_hash.as_slice())
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(decode).collect()
    }
}

/// Record a signed permit as `issued` at operator clock `now`. An `issued` or `consumed`
/// permit with the same `(pool, trader, nonce)` on this chain is
/// [`StorageError::PermitConflict`]; the row is left unchanged and the executor's
/// transaction stays usable. An `expired` row under the same key is superseded: the pool
/// nonce it reserved was never consumed, so the trader's next permit is signed under the
/// same nonce and takes over the reservation (the expired terms are not kept). Shared with
/// the guard so the insert runs in the same transaction as the order it belongs to.
pub(super) async fn insert_permit<'e>(
    executor: impl sqlx::PgExecutor<'e>,
    chain_id: &str,
    permit: &NewPermit,
    now: u64,
) -> Result<(), StorageError> {
    let inserted = sqlx::query(
        "INSERT INTO backstop_permits (chain_id, policy, pool, trader, nonce, order_hash, is_buy, outcome, \
         amount, minimum, quoted_output, deadline, issued_at, generation, policy_epoch, block_hash, \
         encoded_authorization, status, recorded_at) \
         VALUES ($1, $2, $3, $4, $5::text::numeric, $6, $7, $8, $9::text::numeric, $10::text::numeric, \
         $11::text::numeric, $12, $13, $14::text::numeric, $15::text::numeric, $16, $17, 'issued', $18) \
         ON CONFLICT (chain_id, pool, trader, nonce) DO UPDATE SET \
         policy=EXCLUDED.policy, order_hash=EXCLUDED.order_hash, is_buy=EXCLUDED.is_buy, \
         outcome=EXCLUDED.outcome, amount=EXCLUDED.amount, minimum=EXCLUDED.minimum, \
         quoted_output=EXCLUDED.quoted_output, deadline=EXCLUDED.deadline, \
         issued_at=EXCLUDED.issued_at, generation=EXCLUDED.generation, \
         policy_epoch=EXCLUDED.policy_epoch, block_hash=EXCLUDED.block_hash, \
         encoded_authorization=EXCLUDED.encoded_authorization, status='issued', \
         recorded_at=EXCLUDED.recorded_at, resolved_at=NULL \
         WHERE backstop_permits.status='expired'",
    )
    .bind(chain_id)
    .bind(permit.policy.as_slice())
    .bind(permit.pool.as_slice())
    .bind(permit.trader.as_slice())
    .bind(permit.nonce.to_string())
    .bind(permit.order_hash.as_slice())
    .bind(permit.is_buy)
    .bind(i16::from(permit.outcome))
    .bind(permit.amount.to_string())
    .bind(permit.minimum.to_string())
    .bind(permit.quoted_output.to_string())
    .bind(clock(permit.deadline))
    .bind(clock(permit.issued_at))
    .bind(permit.generation.to_string())
    .bind(permit.policy_epoch.to_string())
    .bind(permit.block_hash.as_slice())
    .bind(permit.authorization.as_ref())
    .bind(clock(now))
    .execute(executor)
    .await?;
    if inserted.rows_affected() == 0 {
        return Err(StorageError::PermitConflict);
    }
    Ok(())
}

/// The trader's `issued` permit on `pool`, if any. Shared by the pool-level and
/// guard-level readers so both answer the same question. The partial index on `issued`
/// rows serves this lookup; should more than one ever be recorded, the oldest wins.
pub(super) async fn outstanding_permit<'e>(
    executor: impl sqlx::PgExecutor<'e>,
    chain_id: &str,
    pool: Address,
    trader: Address,
) -> Result<Option<PermitRecord>, StorageError> {
    let row = sqlx::query(&format!(
        "SELECT {PERMIT_COLUMNS} FROM backstop_permits p WHERE p.chain_id=$1 AND p.pool=$2 AND p.trader=$3 \
         AND p.status='issued' {OLDEST_FIRST} LIMIT 1"
    ))
    .bind(chain_id)
    .bind(pool.as_slice())
    .bind(trader.as_slice())
    .fetch_optional(executor)
    .await?;
    row.map(decode).transpose()
}

fn decode(row: sqlx::postgres::PgRow) -> Result<PermitRecord, StorageError> {
    let address = |column: &str| -> Result<Address, StorageError> {
        let bytes: Vec<u8> = row.try_get(column)?;
        Address::try_from(bytes.as_slice())
            .map_err(|_| decode_error("stored address is not 20 bytes"))
    };
    let word = |column: &str| -> Result<B256, StorageError> {
        let bytes: Vec<u8> = row.try_get(column)?;
        B256::try_from(bytes.as_slice()).map_err(|_| decode_error("stored hash is not 32 bytes"))
    };
    let amount = |column: &str| -> Result<U256, StorageError> {
        parse_amount(&row.try_get::<String, _>(column)?)
    };
    let seconds = |column: &str| -> Result<u64, StorageError> {
        unsigned(row.try_get(column)?, "stored permit clock is negative")
    };
    Ok(PermitRecord {
        policy: address("policy")?,
        pool: address("pool")?,
        trader: address("trader")?,
        nonce: amount("nonce")?,
        order_hash: word("order_hash")?,
        is_buy: row.try_get("is_buy")?,
        outcome: u8::try_from(row.try_get::<i16, _>("outcome")?)
            .map_err(|_| decode_error("stored outcome is outside uint8"))?,
        amount: amount("amount")?,
        minimum: amount("minimum")?,
        quoted_output: amount("quoted_output")?,
        deadline: seconds("deadline")?,
        issued_at: seconds("issued_at")?,
        generation: amount("generation")?,
        policy_epoch: amount("policy_epoch")?,
        block_hash: word("block_hash")?,
        authorization: row.try_get::<Vec<u8>, _>("encoded_authorization")?.into(),
        status: PermitStatus::parse(&row.try_get::<String, _>("status")?)
            .ok_or_else(|| decode_error("unknown stored permit status"))?,
        recorded_at: seconds("recorded_at")?,
        resolved_at: row
            .try_get::<Option<i64>, _>("resolved_at")?
            .map(|at| unsigned(at, "stored resolved_at is negative"))
            .transpose()?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permit_status_round_trips_through_column_values() {
        for status in [PermitStatus::Issued, PermitStatus::Consumed, PermitStatus::Expired] {
            assert_eq!(PermitStatus::parse(status.as_str()), Some(status));
        }
        assert_eq!(PermitStatus::parse("cancelled"), None);
    }
}
